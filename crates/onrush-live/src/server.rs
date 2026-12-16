//! The WebSocket endpoint and the per-connection event loop.
//!
//! [`routes`] adds `GET /live/websocket` to your app. The browser client (embedded
//! in the default layout) connects there **once per page** — protocol v2
//! multiplexes every `[data-rush-live]` element over that one socket. Each element
//! joins with a client-generated instance ref, and the loop in [`run_connection`]
//! owns one [`LiveSession`] per joined ref: it validates the join (CSRF + params
//! grant), mounts the named view, then pumps browser events and pub/sub messages
//! through the right view by ref, pushing a fresh render after each (skipped when
//! the HTML is byte-identical to the last push *for that ref*).
//!
//! Failures are **per-ref**: a refused join (bad CSRF, tampered params, unknown
//! view) kills only its ref via a fatal [`Outgoing::Error`] frame — the socket and
//! every other view on it keep working. The whole connection closes only for
//! protocol violations (an unparseable frame) and transport problems; see
//! [`crate::protocol`] for the full matrix.
//!
//! [`routes`] also adds `POST /live/uploads` — the out-of-band HTTP endpoint a
//! `rush-upload`/`rush-drop-target` binding posts a file to once a view has
//! declared a slot with [`Socket::allow_upload`](crate::Socket::allow_upload).
//! File bytes never ride the WebSocket itself (the protocol carries small JSON
//! control frames only); this plain multipart route reuses `onrush-web`'s
//! existing streaming [`FormData`]/`Storage` machinery unchanged, gated by a
//! signed ticket instead of a fixed, route-level [`UploadLimits`] — see
//! `upload_handler` and `crate::upload_grant` for the two-ticket round trip.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::task::Poll;

use axum::Json;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use futures_util::FutureExt;
use serde_json::{Value, json};

use onrush_core::AnyId;
use onrush_orm::Repo;
use onrush_pubsub::{PubSub, RecvError};
use onrush_web::authz::{
    ConnectionRecheckInterval, actor_from_session_unchecked, credential_revoked_topic,
    session_revoked,
};
use onrush_web::middleware::session_from_state;
use onrush_web::session::USER_ID_KEY;
use onrush_web::{AppState, FormData, Session, SharedStorage, UploadLimits, sanitize_storage_key};

use crate::protocol::{
    CLOSE_GOING_AWAY, CLOSE_PROTOCOL_ERROR, CLOSE_SESSION_REVOKED, ERR_FORBIDDEN, ERR_MOUNT_FAILED,
    ERR_REJECTED, ERR_UNKNOWN_VIEW, Incoming, Outgoing, UploadSlotInfo,
};
use crate::registry::LiveRegistry;
use crate::socket::UploadConfig;
use crate::upload_budget::UploadBudget;
use crate::view::{EventResult, LiveSession, LiveView, coalesce_queued};

/// Add the live WebSocket endpoint (and the `POST /live/uploads` upload
/// endpoint) to a router, carrying `registry` so the handler can build views
/// by name. Accepts the registry by value or as a shared `Arc<LiveRegistry>`
/// (so an app can keep a handle for [`live_render`](crate::live_render)).
///
/// ```no_run
/// # use onrush_live::{LiveRegistry, server};
/// # use onrush_web::AppState;
/// # fn demo(registry: LiveRegistry) -> axum::Router<AppState> {
/// axum::Router::new().merge(server::routes(registry))
/// # }
/// ```
pub fn routes(registry: impl Into<Arc<LiveRegistry>>) -> Router<AppState> {
    Router::new()
        .route("/live/websocket", get(upgrade))
        // Exempt from the request timeout (as MCP is): the timeout covers the body's
        // arrival and a file on a slow link can take minutes. UPLOAD_HARD_CAP_BYTES
        // bounds the size instead. Only this route, not the WebSocket upgrade.
        .route(
            "/live/uploads",
            post(upload_handler).layer(axum::middleware::from_fn(onrush_web::timeout::disarm)),
        )
        .layer(Extension(registry.into()))
        // One entry tally for every /live/uploads request this router serves, so
        // the route can enforce a slot's granted `max_entries` before writing
        // bytes — the connection that minted the ticket is a different task and
        // can only check the cap when a completion reaches it. See
        // `crate::upload_budget`.
        .layer(Extension(Arc::new(UploadBudget::new())))
        // The outer safety ceiling upload_handler's own per-slot check sits inside —
        // see UPLOAD_HARD_CAP_BYTES. Inert on /live/websocket (no FormData there).
        .layer(Extension(
            UploadLimits::new()
                .per_file(UPLOAD_HARD_CAP_BYTES)
                .total(UPLOAD_HARD_CAP_BYTES),
        ))
}

/// A generous, hardcoded safety ceiling on any single live-upload request,
/// independent of what any view's [`UploadConfig`] declares — the outer bound
/// [`UploadLimits`] enforces on this route so a request can never buffer past
/// this regardless of a bug in (or a forged assertion about) a slot's own
/// `max_size`. The precise, per-slot limit is enforced separately, against
/// the ticket-derived [`UploadConfig`] — see [`upload_handler`].
///
/// Not app-configurable in this version: a view wanting a larger file than
/// this needs its own plain (non-live) upload route instead. Raise this
/// constant if that turns out to be a common need.
const UPLOAD_HARD_CAP_BYTES: usize = 100 * 1024 * 1024;

/// `POST /live/uploads` — stores one file for a declared live-upload slot.
///
/// Multipart fields: `ticket` (the signed slot ticket from
/// [`Outgoing::UploadSlots`]), `entry_ref` (a client-generated id naming this
/// upload within its slot), and `file`. The ticket is the only thing trusted
/// for `(ref, name, max_entries, max_size, accept)` — none of that is read
/// from the request otherwise, so a client can't loosen the limits the
/// declaring view actually granted by editing the DOM or the request. On
/// success, stores the file via the app's [`SharedStorage`] (must be
/// `.manage`d — see `docs/src/uploads.md`) and returns
/// `{"ticket": "<signed completion ticket>"}`, which the client relays back
/// over the live socket as [`Incoming::UploadComplete`] to actually record
/// the entry (this route has no access to that connection's in-memory
/// `Socket` — a different request/task entirely).
///
/// The storage key is **server-chosen** —
/// `live-uploads/{ref}/{slot}/{128-bit random}-{sanitized filename}`, the
/// shape `onrush_web::attachments::store` already uses. Nothing the client
/// sends determines where the bytes land, so an upload can never overwrite
/// (or be silently inherited by) an object stored for another session.
///
/// Authenticated the same way the WebSocket upgrade itself is: the ticket
/// alone isn't enough, since it's a bearer string once minted (leaked via a
/// referrer header, a log, …) — the request's own session cookie must also
/// match the session the ticket was minted for (see `crate::upload_grant`).
/// There's no separate CSRF field/header check here the way a plain
/// multipart route has: the ticket's session binding already proves this
/// request carries the same session that authenticated the live join.
///
/// ## What the slot's `accept` list actually enforces
///
/// `file.content_type()` and `file.filename()` are the client's word (the
/// `onrush_web::upload` docs say so plainly), so matching them against the
/// ticket's `accept` list — [`accept_matches`], unchanged — is a filter, not a
/// boundary. Two rules therefore run against the **bytes**:
///
/// 1. Content that sniffs as markup (HTML, XHTML, SVG, XML — the one class a
///    browser parses as a *document* on the app's origin) is refused unless the
///    slot's `accept` list names such a type; see [`accept_admits_markup`].
/// 2. The stored key's extension is chosen by the server — from the sniffed
///    format, else from the slot's own `accept` list — never from the client's
///    filename; see [`stored_filename`]. That is what keeps a hostile filename
///    (`evil.html`) from turning a stored object into an HTML document under a
///    publicly served storage root, including for content the sniffer doesn't
///    recognize and for polyglots (a real GIF carrying `<script>` is stored
///    `.gif`).
///
/// What the bytes are *not* checked for is a **positive** match with the accept
/// list: a slot accepting `.pdf` still stores whatever non-markup bytes arrive
/// (under a `.pdf` key), and `image/*` still accepts any non-markup content —
/// requiring a recognized image would reject HEIC, AVIF and every other format
/// the sniffer doesn't know.
///
/// ## What the ticket's `max_entries` actually enforces
///
/// A ticket is also only worth the `max_entries` files it granted: each
/// stored file is charged against a router-wide tally keyed by the ticket
/// (see [`UploadBudget`]) *before* the bytes are persisted, and the file that
/// would exceed the grant is refused with `429`. Without that, a client that
/// simply never relayed a completion could repeat this request forever — the
/// declaring `Socket` only sees (and caps) entries when a completion reaches
/// it, by which point the object is already stored.
async fn upload_handler(
    State(state): State<AppState>,
    Extension(budget): Extension<Arc<UploadBudget>>,
    headers: HeaderMap,
    form: FormData,
) -> Response {
    let session = session_from_state(&headers, &state);
    // A slot ticket is bound to `session.csrf_token()`, which a revocation does not move — so
    // without this, a session an installed verifier rejects could still store objects here for
    // as long as its ticket lives (issue #190). The socket half of the same gap is handled at
    // upgrade by `drop_revoked_identity`; this route resolves no actor at all, so it asks
    // directly. Refusing (rather than continuing anonymously, as the socket does) is the
    // difference between reading a page and writing an object: there is no anonymous meaning
    // for a ticket that was minted for a specific session.
    if session_revoked(&session, &state).await {
        tracing::warn!("live upload rejected: session cookie rejected by the session verifier");
        return (StatusCode::FORBIDDEN, "session is no longer valid").into_response();
    }
    let Some(ticket) = form.get("ticket") else {
        return (StatusCode::BAD_REQUEST, "missing \"ticket\" field").into_response();
    };
    let Some((join_ref, name, config)) =
        crate::upload_grant::verify_slot(state.secret(), ticket, &session.csrf_token())
    else {
        return (StatusCode::FORBIDDEN, "invalid or expired upload ticket").into_response();
    };
    let Some(entry_ref) = form.get("entry_ref") else {
        return (StatusCode::BAD_REQUEST, "missing \"entry_ref\" field").into_response();
    };
    let entry_ref = entry_ref.to_string();
    let Some(file) = form.file("file") else {
        return (StatusCode::BAD_REQUEST, "missing \"file\" field").into_response();
    };

    if file.size() as u64 > config.max_size {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "file exceeds this upload slot's {}-byte limit",
                config.max_size
            ),
        )
            .into_response();
    }
    if !accept_matches(&config.accept, file.filename(), file.content_type()) {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "file type not accepted by this upload slot",
        )
            .into_response();
    }
    // …and the same question asked of the bytes, which the client can't fake.
    // Markup is the one content class that becomes script on the app's origin the
    // moment the storage root is served publicly, so a slot only stores it if its
    // accept list asks for documents at all.
    if looks_like_markup(file.header_bytes()) && !accept_admits_markup(&config.accept) {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "this upload slot does not accept HTML, XML, or SVG content",
        )
            .into_response();
    }

    let Some(storage) = state.get::<SharedStorage>() else {
        tracing::error!(
            "live upload rejected: no SharedStorage managed on AppState \
             (see docs/src/uploads.md — .manage::<SharedStorage>(...) at boot)"
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "no storage backend configured for uploads",
        )
            .into_response();
    };

    // Charge this file against what the ticket actually granted, before a byte
    // of it is persisted. `Socket::record_upload_entry` still enforces the same
    // cap when the completion is relayed, but that check happens in another
    // task, after the object exists — and a client that never relays a
    // completion never reaches it at all.
    if !budget.try_spend(ticket, config.max_entries) {
        tracing::warn!(
            max_entries = config.max_entries,
            "live upload refused: this slot ticket has already stored every entry it was granted"
        );
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "this upload slot has already stored every file it was granted",
        )
            .into_response();
    }

    let content_type = file
        .content_type()
        .unwrap_or("application/octet-stream")
        .to_string();
    let size = file.size() as u64;
    let filename = file.filename().to_string();
    // Every value the request carries is client-chosen — `join_ref` is the
    // browser's own instance ref, `entry_ref` an arbitrary multipart text
    // field, the filename a part header — so a key built from those alone is
    // fully predictable *across* sessions, and `Storage::store_stream`
    // renames the new bytes over whatever already sits at the key. That let
    // one session overwrite another's stored file, or plant an object at the
    // key a victim's later upload would land on. A 128-bit server-generated
    // random segment (the same shape `onrush_web::attachments::store` keys
    // attachment blobs with) makes each stored object unique and unguessable,
    // so no client-chosen value can aim bytes at an existing key; `entry_ref`
    // no longer appears in the key at all (it still rides the completion
    // ticket, which is where `record_upload_entry` reads it from). The whole
    // key is sanitized here rather than trusting every `Storage` adapter to
    // re-sanitize the client-chosen `join_ref` interpolated into it.
    //
    // The trailing name is server-chosen too: `stored_filename` takes the
    // extension from the sniffed bytes, or from what the slot's `accept`
    // justifies, so the client's own extension never decides how the stored
    // object is later served.
    let nonce = format!("{:032x}", rand::random::<u128>());
    let key = sanitize_storage_key(&format!(
        "live-uploads/{join_ref}/{name}/{nonce}-{}",
        stored_filename(
            &file.sanitized_filename(),
            file.header_bytes(),
            &config.accept
        )
    ));
    let stored_key = match file.store_in(storage.as_ref(), key).await {
        Ok(k) => k,
        Err(e) => {
            // Nothing was stored, so hand the entry back rather than charging a
            // backend failure to the visitor's grant.
            budget.refund(ticket);
            // `?` not `%`: the storage error can quote the key, which is built
            // from the client's own `join_ref`/`name` above (CWE-117).
            tracing::error!(error = ?e, "live upload: storing file failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "storing the file failed").into_response();
        }
    };

    let completion = crate::upload_grant::mint_completion(
        state.secret(),
        &join_ref,
        &name,
        &entry_ref,
        &filename,
        &content_type,
        size,
        &stored_key,
        &session.csrf_token(),
    );
    Json(json!({ "ticket": completion })).into_response()
}

/// Whether `content_type`/`filename` satisfy an HTML-`accept`-syntax list
/// (`"image/*"`, `"image/png"`, `".pdf"`). An empty `accept` matches anything.
fn accept_matches(accept: &[String], filename: &str, content_type: Option<&str>) -> bool {
    if accept.is_empty() {
        return true;
    }
    let content_type = content_type.unwrap_or("");
    let ext = filename.rsplit('.').next().map(|e| e.to_ascii_lowercase());
    accept.iter().any(|pattern| {
        if let Some(prefix) = pattern.strip_suffix("/*") {
            content_type
                .split('/')
                .next()
                .is_some_and(|top| top.eq_ignore_ascii_case(prefix))
        } else if let Some(wanted_ext) = pattern.strip_prefix('.') {
            ext.as_deref()
                .is_some_and(|e| e.eq_ignore_ascii_case(wanted_ext))
        } else {
            content_type.eq_ignore_ascii_case(pattern)
        }
    })
}

/// [`accept_matches`] asked of a content type alone, with no filename in play —
/// used to check the type a *server-chosen* extension would imply against the
/// slot's own declaration.
fn accept_matches_type(accept: &[String], content_type: &str) -> bool {
    accept_matches(accept, "", Some(content_type))
}

/// Whether the content would be parsed as a **document** by a browser: after a
/// byte-order mark, ASCII whitespace and the NUL padding of a UTF-16 encoding,
/// the first thing in the file is `<`.
///
/// Deliberately coarser than a tag list (`<html`, `<svg`, `<?xml`, …): the HTML
/// parser is forgiving enough that any leading tag can start a document, and a
/// list is something to evade. Coarser also means it can only ever cost an
/// upload that genuinely starts with `<` — which is markup — and such a slot can
/// say so in its `accept` list.
fn looks_like_markup(header: &[u8]) -> bool {
    let body = header
        .strip_prefix(&[0xEF, 0xBB, 0xBF]) // UTF-8 BOM
        .or_else(|| header.strip_prefix(&[0xFF, 0xFE])) // UTF-16 LE
        .or_else(|| header.strip_prefix(&[0xFE, 0xFF])) // UTF-16 BE
        .unwrap_or(header);
    body.iter()
        .find(|b| **b != 0 && !b.is_ascii_whitespace())
        .is_some_and(|b| *b == b'<')
}

/// Whether a content type is markup — the family whose files a browser parses as
/// a document (and runs script from) rather than merely displaying: `text/html`,
/// `application/xhtml+xml`, `image/svg+xml`, `application/xml`, `application/…+xml`.
///
/// The XML test is the structured suffix from RFC 6839 (`xml`, `…+xml`), not a
/// substring search: `application/vnd.openxmlformats-…` is a Word document, not
/// a document the browser parses.
fn is_markup_type(content_type: &str) -> bool {
    let subtype = content_type
        .split_once('/')
        .map(|(_, sub)| sub)
        .unwrap_or_default();
    let subtype = subtype
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    subtype == "html"
        || subtype == "xhtml"
        || subtype == "xml"
        || subtype.ends_with("+xml")
        || subtype.starts_with("xml-")
}

/// Whether this slot's `accept` list asks for documents at all — the gate on
/// storing bytes that [look like markup](looks_like_markup). True when a pattern
/// names a markup type (`text/html`, `image/svg+xml`, `.svg`, `.xml`) or any
/// `text/…` type (whose files are served as text, never as a document).
///
/// A `/*` wildcard from any other family does **not** count, and neither does an
/// empty list: `image/*` is the framework's canonical photo slot, and an SVG —
/// which really is an image type — or an HTML file claiming `image/png` stored
/// under it is script on the app's own origin. A slot that wants markup opts in
/// by naming it.
fn accept_admits_markup(accept: &[String]) -> bool {
    accept.iter().any(|pattern| {
        let pattern = pattern.trim();
        match pattern.strip_prefix('.') {
            Some(ext) => implied_type(ext).is_some_and(is_text_or_markup_type),
            None => {
                let top = pattern.split('/').next().unwrap_or_default();
                top.eq_ignore_ascii_case("text") || is_markup_type(pattern)
            }
        }
    })
}

/// [`is_markup_type`] widened to the whole `text/…` family, for reading an
/// extension pattern (`.txt`, `.csv`) as "this slot wants documents".
fn is_text_or_markup_type(content_type: &str) -> bool {
    let top = content_type.split('/').next().unwrap_or_default();
    top.eq_ignore_ascii_case("text") || is_markup_type(content_type)
}

/// The name the stored object gets: the client's (already
/// [sanitized](onrush_web::UploadedFile::sanitized_filename)) filename with a
/// **server-chosen** extension — the sniffed format's, else the client's own
/// only where the slot's `accept` list justifies it, else none at all.
///
/// The extension is what decides how a publicly served storage root hands the
/// object back (`.html` → a document on the app's origin), so it is the one part
/// of the name that can't come from the client. Interior dots are collapsed for
/// the same reason: the server-chosen extension is then the only one on the name,
/// so neither a double extension (`evil.php.png`) nor a trailing dot
/// (`evil.html.`, which Windows normalizes back to `evil.html`) leaves a second
/// extension for a server to dispatch on.
///
/// Note what this does *not* do: the bytes aren't required to match the slot's
/// accept list, so an unrecognized-but-legitimate format (HEIC, AVIF, a CAD file)
/// is stored exactly as before — it just loses an extension the slot never asked
/// for.
fn stored_filename(sanitized: &str, header: &[u8], accept: &[String]) -> String {
    let (stem, client_ext) = split_extension(sanitized);
    let stem = match stem.replace('.', "_") {
        s if s.is_empty() => "upload".to_string(),
        s => s,
    };
    let extension = sniffed_extension(header).map(str::to_string).or_else(|| {
        client_ext
            .map(|e| e.to_ascii_lowercase())
            .filter(|e| accept_justifies_extension(accept, e))
    });
    match extension {
        Some(extension) => format!("{stem}.{extension}"),
        None => stem,
    }
}

/// Split a filename at its last `.` into stem and extension. A name with no dot,
/// or one whose only dot is leading or trailing, has no extension — an empty
/// extension is not an extension.
fn split_extension(name: &str) -> (&str, Option<&str>) {
    match name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => (&name[..dot], Some(&name[dot + 1..])),
        Some(dot) if dot > 0 => (&name[..dot], None),
        _ => (name, None),
    }
}

/// Whether the slot's own declaration justifies keeping the client's extension:
/// it either names the extension outright (`.pdf`) or accepts the type that
/// extension implies (`application/pdf`, `image/*`).
///
/// A markup extension additionally needs the slot to [admit
/// markup](accept_admits_markup) — `image/*` matching `image/svg+xml` is not the
/// app asking for script on its origin. An extension this route can't place at
/// all is dropped rather than kept: an allowlist, so there is nothing for a
/// trailing dot or an unlisted XML sibling to slip past, and a miss costs a
/// served MIME type rather than safety.
fn accept_justifies_extension(accept: &[String], ext: &str) -> bool {
    let named_outright = accept.iter().any(|pattern| {
        pattern
            .trim()
            .strip_prefix('.')
            .is_some_and(|wanted| wanted.eq_ignore_ascii_case(ext))
    });
    if named_outright {
        return true;
    }
    match implied_type(ext) {
        Some(mime) if is_markup_type(mime) => {
            accept_admits_markup(accept) && accept_matches_type(accept, mime)
        }
        Some(mime) => accept_matches_type(accept, mime),
        None => false,
    }
}

/// The extension the **bytes** justify, sniffed from the resident header (the
/// first 8 KiB, present even for an upload spooled to disk).
///
/// Wider than [`UploadedFile::image_format`](onrush_web::UploadedFile::image_format),
/// which is documented as knowing only PNG/JPEG/GIF/WebP: a photo slot has to
/// keep working for the formats phones actually produce, so the common image
/// magics are all here. Recognizing a format is never a condition of *accepting*
/// an upload — only of naming it.
fn sniffed_extension(header: &[u8]) -> Option<&'static str> {
    let b = header;
    if b.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("png")
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("gif")
    } else if b.len() >= 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
        Some("webp")
    } else if b.len() >= 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WAVE" {
        Some("wav")
    } else if b.starts_with(b"II*\0") || b.starts_with(b"MM\0*") {
        Some("tiff")
    } else if b.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        Some("ico")
    } else if b.starts_with(b"%PDF-") {
        Some("pdf")
    } else if b.starts_with(b"OggS") {
        Some("ogg")
    } else if b.starts_with(b"fLaC") {
        Some("flac")
    } else if b.starts_with(b"ID3") {
        Some("mp3")
    } else if b.len() >= 12 && &b[4..8] == b"ftyp" {
        // ISO base media: HEIC/AVIF (what an iPhone camera produces) and MP4/MOV
        // all share this container, told apart by the major brand.
        ftyp_extension(&b[8..12])
    } else if b.len() >= 6 && b.starts_with(b"BM") {
        // Two bytes is a weak magic, so it goes last: anything with a stronger
        // signature has already matched. A misread here costs a served MIME type.
        Some("bmp")
    } else {
        None
    }
}

/// The extension for an ISO-base-media major brand (bytes 8..12 of the file).
fn ftyp_extension(brand: &[u8]) -> Option<&'static str> {
    match brand {
        b"avif" | b"avis" => Some("avif"),
        b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"hevm" | b"hevs" | b"mif1"
        | b"msf1" => Some("heic"),
        b"qt  " => Some("mov"),
        b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1" | b"dash" | b"M4V " => Some("mp4"),
        _ => None,
    }
}

/// The content type an extension implies, for the two questions this route asks
/// of a client-supplied extension: would the slot accept a file of that type,
/// and is that type markup?
///
/// Deliberately small and static — an extension that isn't listed is simply not
/// kept, which costs the stored object a served MIME type, never safety. (The
/// markup entries at the end are the reason a slot naming `.svg`/`.xml` is
/// recognized as asking for documents.)
fn implied_type(ext: &str) -> Option<&'static str> {
    const EXTENSION_TYPES: &[(&str, &str)] = &[
        // images
        ("png", "image/png"),
        ("jpg", "image/jpeg"),
        ("jpeg", "image/jpeg"),
        ("gif", "image/gif"),
        ("webp", "image/webp"),
        ("bmp", "image/bmp"),
        ("tif", "image/tiff"),
        ("tiff", "image/tiff"),
        ("ico", "image/x-icon"),
        ("heic", "image/heic"),
        ("heif", "image/heif"),
        ("avif", "image/avif"),
        ("jxl", "image/jxl"),
        // documents
        ("pdf", "application/pdf"),
        ("txt", "text/plain"),
        ("csv", "text/csv"),
        ("md", "text/markdown"),
        ("rtf", "application/rtf"),
        ("doc", "application/msword"),
        (
            "docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ),
        ("xls", "application/vnd.ms-excel"),
        (
            "xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ),
        ("ppt", "application/vnd.ms-powerpoint"),
        (
            "pptx",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ),
        ("odt", "application/vnd.oasis.opendocument.text"),
        ("ods", "application/vnd.oasis.opendocument.spreadsheet"),
        // archives
        ("zip", "application/zip"),
        ("gz", "application/gzip"),
        ("tar", "application/x-tar"),
        ("7z", "application/x-7z-compressed"),
        // audio / video
        ("mp3", "audio/mpeg"),
        ("m4a", "audio/mp4"),
        ("aac", "audio/aac"),
        ("wav", "audio/wav"),
        ("ogg", "audio/ogg"),
        ("flac", "audio/flac"),
        ("mp4", "video/mp4"),
        ("m4v", "video/mp4"),
        ("mov", "video/quicktime"),
        ("webm", "video/webm"),
        ("avi", "video/x-msvideo"),
        ("mkv", "video/x-matroska"),
        // markup — a slot naming one of these is asking for documents
        ("html", "text/html"),
        ("htm", "text/html"),
        ("shtml", "text/html"),
        ("xhtml", "application/xhtml+xml"),
        ("xht", "application/xhtml+xml"),
        ("svg", "image/svg+xml"),
        ("svgz", "image/svg+xml"),
        ("xml", "application/xml"),
        ("xsl", "application/xslt+xml"),
        ("xslt", "application/xslt+xml"),
        ("rss", "application/rss+xml"),
        ("atom", "application/atom+xml"),
        ("rdf", "application/rdf+xml"),
        ("xsd", "application/xml"),
        ("xspf", "application/xspf+xml"),
        ("plist", "application/xml"),
    ];
    EXTENSION_TYPES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(ext))
        .map(|(_, mime)| *mime)
}

/// Cap on a single inbound WebSocket message (256 KiB). Live frames are small JSON control
/// messages; without a cap a client could send a huge frame that's buffered and handed to
/// `serde_json` whole — a cheap memory-DoS. tungstenite closes the socket on oversize.
const MAX_WS_MESSAGE_BYTES: usize = 256 * 1024;

/// Cap on concurrently joined views per connection. Each joined ref owns a
/// [`LiveSession`] whose `Socket` may hold up to 64 topic forwarders, so an
/// unbounded join count would let one socket amass unbounded tasks. 64 views is
/// far beyond any sane page; the 65th join is refused with a fatal per-ref error
/// ([`ERR_REJECTED`]) — the rest of the connection is untouched.
const MAX_SESSIONS_PER_CONNECTION: usize = 64;

async fn upgrade(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Extension(registry): Extension<Arc<LiveRegistry>>,
    headers: HeaderMap,
) -> Response {
    // CSWSH defense in depth: WebSockets aren't bound by the same-origin policy and cookies
    // ride along, so a cross-site page could open this socket. Reject a cross-origin upgrade
    // before doing anything else. (A missing `Origin` is a non-browser client, which carries
    // no ambient cookie to hijack — allowed; the join CSRF check still gates mounting.)
    if !onrush_web::origin::websocket_origin_allowed(&headers, &state, "live") {
        return (
            StatusCode::FORBIDDEN,
            "cross-origin WebSocket upgrade rejected",
        )
            .into_response();
    }

    // Authenticate the socket the same way an HTTP request is: load and verify the signed
    // session cookie. Identity flows into every view via its socket; each join frame must
    // then present this session's CSRF token (and a params grant, if it mounts with params)
    // before its view is mounted.
    let session = session_from_state(&headers, &state);
    drop_revoked_identity(&session, &state).await;
    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| run_connection(socket, session, registry, state))
}

/// Strip the identity from a session an installed
/// [`SessionAuthVerifier`](onrush_web::authz::SessionAuthVerifier) rejects, so what follows sees
/// an anonymous visitor rather than the revoked user (issue #190).
///
/// A cookie says who signed in; only server-side state knows whether that sign-in has since been
/// revoked, and a socket is where the difference lasts longest — an HTTP request re-resolves its
/// actor on every hit, while a WebSocket resolves once and then serves reads *and writes* as that
/// identity until it closes. `Socket::actor()` and `Socket::allows()` are synchronous, so they
/// cannot consult an async verifier themselves; doing it here, once, at the one point the
/// connection is established, keeps them synchronous and non-breaking while making them agree
/// with what a checked HTTP request would have resolved.
///
/// Dropping the id rather than refusing the upgrade is deliberate: it is exactly what
/// `actor_from_session_checked` does for HTTP (a revoked cookie resolves to `Actor::Anonymous`,
/// it doesn't 401 the connection), so a public live view keeps working for a visitor whose
/// session was revoked, and an owner-scoped one sees nobody. It also reaches further than a
/// cached verdict would: `Socket::session()` hands views the raw session, so an app reading
/// `session.current_user_id_as::<K>()` directly — not going through `actor()` at all — sees the
/// revocation too. The session here is this connection's own copy, parsed from the request's
/// cookie; nothing writes it back, and no other request shares it.
///
/// **Still open:** a revocation issued *after* this runs is not seen by an already-open socket,
/// which stays authorized as its identity until it closes or reconnects. Closing that needs
/// either a re-check cadence or a revocation broadcast that tears live connections down — a
/// separate decision, and the one place an unbounded window actually hurts. `onrush-channels`
/// has the same shape (it resolves its actor once at upgrade, through `actor_from_request`).
///
/// Costs one `Repo` round trip per upgrade when a verifier is installed and the cookie names a
/// user; nothing at all when it doesn't (`actor_from_session_checked` returns immediately for an
/// anonymous session, and looks up nothing when no verifier is managed).
async fn drop_revoked_identity(session: &Session, state: &AppState) {
    if !session_revoked(session, state).await {
        return;
    }
    // Already-anonymous sessions land here too; the delete is then a no-op.
    if session.get(USER_ID_KEY).is_some() {
        tracing::warn!(
            "live: session cookie rejected by the installed session verifier — the connection \
             continues as anonymous"
        );
        session.delete(USER_ID_KEY);
    }
}

/// Why a `join` frame was refused. Carries the `ERR_*` code the client uses to
/// decide retry semantics (it never re-joins a ref refused with a `44xx` code —
/// see [`crate::protocol`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct JoinRejection {
    pub(crate) code: u16,
    /// Server-authored text; it may quote client-supplied values, but only via a
    /// `{:?}` interpolation. Both of its sinks escape it anyway — the
    /// join-rejected log line records it with the `?` sigil, and the dev-mode
    /// error frame is JSON-encoded — so a peer can't push CR/LF or other control
    /// characters into a plain-text log stream through it (CWE-117).
    pub(crate) reason: String,
}

/// Validate a `join` frame against the connection's session and the registry:
/// the CSRF token must match the session's, the params (if any) must carry a grant
/// the server stored when it rendered the mount, and the view name must be
/// registered. Returns the freshly-built view plus the parsed params.
#[cfg(test)]
pub(crate) fn validate_join(
    registry: &LiveRegistry,
    session: &Session,
    view: &str,
    csrf: &str,
    params: Option<&str>,
    params_sig: Option<&str>,
    secrets: &[String],
) -> Result<(Box<dyn LiveView>, Value), JoinRejection> {
    validate_join_localized(
        registry, session, view, csrf, params, params_sig, None, secrets,
    )
    .map(|(view, params, _)| (view, params))
}

/// A validated join: the built view, its params and the authentic locale tag, if any.
type ValidJoin = (Box<dyn LiveView>, Value, Option<String>);

/// [`validate_join`] for a frame that may carry a `locale` (`data-rush-locale`). The tag
/// is covered by the signature or grant together with the params. It comes back when it is
/// authentic and well formed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_join_localized(
    registry: &LiveRegistry,
    session: &Session,
    view: &str,
    csrf: &str,
    params: Option<&str>,
    params_sig: Option<&str>,
    locale: Option<&str>,
    secrets: &[String],
) -> Result<ValidJoin, JoinRejection> {
    if !session.verify_csrf(csrf) {
        return Err(JoinRejection {
            code: ERR_FORBIDDEN,
            reason: "invalid or missing CSRF token".to_string(),
        });
    }
    let raw = params.filter(|p| !p.is_empty());
    let locale = locale.filter(|l| !l.is_empty());
    if locale.is_some_and(|l| !crate::params::valid_locale_tag(l)) {
        return Err(JoinRejection {
            code: ERR_REJECTED,
            reason: "malformed locale tag".to_string(),
        });
    }
    if raw.is_some() || locale.is_some() {
        // The grant check runs on the *verbatim* string before parsing, so the
        // digest covers exactly the bytes `live_container` rendered — no
        // canonicalization to get subtly wrong. The locale tag joins it.
        // Either the stateless signature (bound to this session's CSRF token,
        // which was just verified) or a grant in the upgrade-time session.
        let covered = crate::params::covered(raw.unwrap_or(""), locale);
        let signed = params_sig
            .is_some_and(|sig| crate::params::verify_sig(secrets, view, &covered, csrf, sig));
        if !signed && !crate::params::verify(session, view, &covered) {
            return Err(JoinRejection {
                code: ERR_FORBIDDEN,
                reason: "mount params rejected: not granted to this session (tampered, foreign, or expired)".to_string(),
            });
        }
    }
    let params_value = match raw {
        None => Value::Null,
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(v) => v,
            Err(_) => {
                return Err(JoinRejection {
                    code: ERR_REJECTED,
                    reason: "malformed mount params".to_string(),
                });
            }
        },
    };
    match registry.build(view) {
        Some(v) => Ok((v, params_value, locale.map(str::to_string))),
        None => Err(JoinRejection {
            code: ERR_UNKNOWN_VIEW,
            reason: format!("unknown live view {view:?} (is it registered?)"),
        }),
    }
}

/// One joined view instance on a connection: its [`LiveSession`] plus the last
/// HTML pushed for its ref, so unchanged renders are skipped per view.
struct JoinedView {
    live: LiveSession,
    last_html: String,
}

/// Drive one live connection — and **all** the views joined on it — until the
/// socket closes.
///
/// No view is mounted until a `join` frame arrives carrying this session's CSRF
/// token (and, for parameterized mounts, a params grant the server previously stored
/// in the session): an unauthenticated or cross-site socket can neither mount a view
/// nor drive a mutating event. Each join is validated independently, and a rejected
/// join kills only its own ref (fatal per-ref error frame) — never its neighbors.
///
/// `dev` controls failure visibility: rejection *reasons*, unhandled events, and
/// handler panics push [`Outgoing::Error`] detail the browser logs loudly in dev;
/// in prod the browser sees only the bare `ERR_*` code (join failures) or nothing
/// (diagnostics), with the detail logged server-side.
///
/// Returning from this function (any path) drops every joined [`LiveSession`],
/// whose `Socket` aborts its pub/sub forwarders — whole-connection cleanup closes
/// all sessions.
///
/// **Identity is re-checked for the connection's whole life, not just at the upgrade.** The
/// upgrade resolves the cookie once through
/// [`actor_from_session_checked`](onrush_web::authz::actor_from_session_checked); after that a
/// socket can outlive the session it was opened with, and — unlike an HTTP request, which
/// re-resolves on every hit — nothing would notice. So a connection carrying an identity
/// re-asks the installed verifier every
/// [`ConnectionRecheckInterval`], and immediately whenever
/// a `rush:credential_revoked:<id>` broadcast arrives for it. A rejection closes the whole socket
/// with [`CLOSE_SESSION_REVOKED`]: identity belongs to the connection, not to any one joined
/// ref, and every view on it was mounted as that user.
///
/// Made public (and state-parameterized) so it can be exercised directly in tests.
pub async fn run_connection(
    mut ws: WebSocket,
    session: Session,
    registry: Arc<LiveRegistry>,
    state: AppState,
) {
    let pubsub = state.pubsub().clone();
    // Handed to every view's `Socket::repo()`, so a view can re-read after a change notice.
    let repo = state.repo().clone();
    let shutdown = state.shutdown();
    let dev = state.is_dev();
    // Threaded through to mint/verify upload tickets (see `upload_grant`) — the
    // same secret that signs sessions, under its own MAC context.
    let secret = state.secret().to_string();
    // Current first, then the previous one mid-rotation: params signatures minted
    // under either still verify.
    let secrets: Vec<String> = state.secrets().into_iter().map(String::from).collect();
    // Every joined view, keyed by its client-generated instance ref.
    let mut views: HashMap<String, JoinedView> = HashMap::new();
    // Computed once (stable for the session's lifetime — see Session::csrf_token)
    // and threaded everywhere an upload ticket is minted or verified, so a
    // ticket only ever works for the exact session it was minted for, not
    // merely anyone who obtains the ticket string.
    let session_csrf = session.csrf_token();

    // Revocation watch, armed only for a connection that actually carries an identity: an
    // anonymous socket has nothing to revoke, so it pays neither the subscription nor the
    // periodic verifier call. The id is read once, here, because that is the identity the
    // connection was established with — the thing whose continued validity is in question.
    let watched_user = actor_from_session_unchecked(&session).user_any_id();
    let mut revoke_rx = watched_user.map(|id| pubsub.subscribe(credential_revoked_topic(id)));
    let mut recheck = tokio::time::interval(ConnectionRecheckInterval::effective(&state));
    // A connection blocked past several ticks (a slow handler, a stalled peer) must not come
    // back to a burst of catch-up verifier calls — one re-check is worth exactly as much as
    // five, and the burst would land on the database at the worst moment.
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick of a tokio interval fires immediately; the upgrade just checked, so skip
    // straight to the cadence rather than re-asking the database on every connect.
    recheck.tick().await;

    loop {
        tokio::select! {
            biased;

            // The server is draining: tell the client to reconnect (to the next process)
            // rather than leave the socket for the grace period to sever. First, so a
            // chatty peer cannot starve it.
            () = shutdown.requested() => {
                close_going_away(&mut ws).await;
                return;
            }

            // **Ahead of the ws arm on purpose.** `biased` polls in source order, so an arm
            // that is always ready starves everything below it — and `ws.recv()` is ready as
            // often as the peer chooses to make it. Below the ws arm, an unrelenting ping flood
            // kept a revoked connection alive for the full length of a 10-second test: the one
            // client that must not get a vote on its own eviction had the deciding one. Ticks
            // are rare, so checking them first costs a timer poll per iteration.
            //
            // No test in *this* crate pins the ordering: every flood a test client can produce
            // either fails to starve the loop or kills the connection through the client's own
            // backpressure, so the observation isn't stable enough to assert on. The equivalent
            // ordering in `onrush-channels` *is* pinned (`a_flooding_channels_client_cannot_
            // outrun_its_revocation`), and both loops are the same shape — if you move these
            // arms, move that test's expectations too and watch it fail.
            //
            // Both triggers land on the same check, so neither can act on its own: the tick
            // asks on a cadence, the notice asks the moment an app says something changed, and
            // in both cases it is the *verifier* that decides. That is what keeps a notice from
            // being a remote logout button — one for a session that still verifies costs a
            // lookup and changes nothing.
            _ = recheck.tick(), if watched_user.is_some() => {
                if session_revoked(&session, &state).await {
                    close_revoked(&mut ws, watched_user).await;
                    return;
                }
            }

            notice = async { match revoke_rx.as_mut() {
                Some(rx) => rx.recv().await.map(|_| ()),
                // No identity on this connection: nothing subscribes, and this arm parks
                // forever rather than spinning the select.
                None => std::future::pending().await,
            } }, if revoke_rx.is_some() => {
                if matches!(notice, Err(RecvError::Closed)) {
                    // Terminal: a closed subscription returns immediately and forever, which
                    // would turn this arm into a hot loop issuing a database query per
                    // iteration. Disarm and let the periodic check carry the guarantee — it
                    // always could. (`Subscription` holds its topic alive, so this is a
                    // can't-happen today; it is handled because the failure mode if it ever
                    // does is far worse than the two lines that rule it out.)
                    revoke_rx = None;
                } else if session_revoked(&session, &state).await {
                    // `Lagged` lands here too, and should: dropped notices are exactly when a
                    // revocation may have gone unseen.
                    close_revoked(&mut ws, watched_user).await;
                    return;
                }
            }

            ws_msg = ws.recv() => {
                match ws_msg {
                    Some(Ok(Message::Text(text))) => {
                        let frame = match serde_json::from_str::<Incoming>(&text) {
                            Ok(frame) => frame,
                            Err(e) => {
                                // v1 ignored malformed frames; v2 is stricter: the only
                                // legitimate client is the one we ship, so an unparseable
                                // frame means a confused or malicious peer — close the
                                // whole socket as a protocol violation.
                                //
                                // Logged with `?` (Debug), not `%` (Display): serde's
                                // message echoes the offending input verbatim (an
                                // unrecognized `t` tag prints as ``unknown variant
                                // `<peer bytes>` ``), and Debug escapes CR/LF and other
                                // control characters that a plain-text formatter would
                                // otherwise write straight into the log stream, letting
                                // the peer forge or split log lines (CWE-117). Every
                                // string a peer frame carries — refs, view names, event
                                // names — is logged with `?` below for the same reason.
                                tracing::warn!(error = ?e, "malformed live frame; closing connection");
                                let _ = ws
                                    .send(Message::Close(Some(CloseFrame {
                                        code: CLOSE_PROTOCOL_ERROR,
                                        reason: "unparseable live frame".into(),
                                    })))
                                    .await;
                                return;
                            }
                        };
                        match frame {
                            Incoming::Join { r#ref: join_ref, view, csrf, params, params_sig, locale } => {
                                if handle_join(
                                    &mut ws, &mut views, join_ref, &view, &csrf,
                                    params.as_deref(), params_sig.as_deref(), locale.as_deref(), &session, &registry, &pubsub, &repo, dev,
                                    &secret, &secrets, &session_csrf, &state,
                                )
                                .await
                                .is_err()
                                {
                                    return;
                                }
                            }
                            Incoming::Event { r#ref: join_ref, event, payload, hook_ref } => {
                                let Some(joined) = views.get_mut(&join_ref) else {
                                    // Never joined, already left, or killed by a fatal join
                                    // error — the v2 stance matching v1's "events before a
                                    // join are ignored".
                                    tracing::debug!(r#ref = ?join_ref, event = ?event, "live event for unknown ref; ignoring");
                                    continue;
                                };
                                joined.live.parts_mut().1.refresh_claims().await;
                                let (view, socket, _) = joined.live.parts_mut();
                                let tag = crate::view::RenderScope::of(socket);
                                // A panicking handler must not freeze the widget with no
                                // signal: catch it, report it, and keep serving.
                                let outcome = std::panic::AssertUnwindSafe(
                                    crate::view::locale_scope(tag, view.handle_event(&event, &payload, socket))
                                ).catch_unwind().await;
                                match outcome {
                                    Ok(EventResult::Handled) => {}
                                    // `rush:upload_error` is reserved like `rush:upload_complete`: the
                                    // client reports a failed upload with it, and a view that doesn't
                                    // care isn't running a typo'd rush-click.
                                    Ok(EventResult::Unhandled) if event == "rush:upload_error" => {}
                                    Ok(EventResult::Unhandled) => {
                                        tracing::warn!(event = ?event, "unhandled live event (typo'd rush-click/rush-input name?)");
                                        send_dev_error(&mut ws, dev, &join_ref, &format!("no handler for event {event:?} (typo between the rush-* attribute and the match arm?)")).await;
                                    }
                                    Err(_) => {
                                        tracing::error!(event = ?event, "live event handler panicked");
                                        send_dev_error(&mut ws, dev, &join_ref, &format!("handler for event {event:?} panicked (see server log)")).await;
                                    }
                                }
                                // Drain unconditionally, whether or not this event carried a
                                // hook_ref: Socket::reply is a queue like redirect/patch, and a
                                // left-over Some from a reply() call on a NON-hook event (or from
                                // mount/handle_info, which never drain it) would otherwise sit in
                                // the socket and get misdelivered to the next hook-originated
                                // event's callback.
                                let reply = socket.take_reply();
                                if let Some(to) = socket.take_redirect() {
                                    // A redirect is whole-page navigation: deliver it for the
                                    // requesting ref and close the connection — the browser is
                                    // leaving, taking every joined view with it. A queued reply
                                    // has no page left to answer into — dropped, same "redirect
                                    // wins" precedent a queued patch follows.
                                    let _ = send_msg(&mut ws, &Outgoing::Redirect { r#ref: join_ref, to }).await;
                                    return;
                                }
                                if push_render(&mut ws, &join_ref, joined, false, dev, &secret, &session_csrf).await.is_err() {
                                    return;
                                }
                                // Sent after the render/stream/patch/push-event frames, so a
                                // pushEvent callback observes the same call's DOM update rather
                                // than firing against stale state. Only ships for a
                                // hook-originated event (hook_ref present) whose handler actually
                                // called reply() — a plain rush-click has no callback to address.
                                if let Some(hook_ref) = hook_ref
                                    && let Some(reply) = reply
                                {
                                    let _ = send_msg(&mut ws, &Outgoing::Reply { r#ref: join_ref, hook_ref, payload: reply }).await;
                                }
                            }
                            Incoming::UploadComplete { r#ref: join_ref, name, ticket } => {
                                let Some(joined) = views.get_mut(&join_ref) else {
                                    tracing::debug!(r#ref = ?join_ref, name = ?name, "live upload-complete for unknown ref; ignoring");
                                    continue;
                                };
                                // The ticket alone is authoritative for ref/name (it's what the
                                // upload route signed); the frame's own ref/name fields must
                                // still match it, or a client could relay a legitimately-earned
                                // completion for one slot as if it belonged to a different
                                // ref/slot on the same connection.
                                let Some((cref, cname, entry)) = crate::upload_grant::verify_completion(&secret, &ticket, &session_csrf) else {
                                    tracing::warn!(r#ref = ?join_ref, name = ?name, "invalid or expired upload completion ticket");
                                    send_dev_error(&mut ws, dev, &join_ref, "invalid or expired upload completion ticket").await;
                                    continue;
                                };
                                if cref != join_ref || cname != name {
                                    tracing::warn!(r#ref = ?join_ref, name = ?name, "upload completion ticket doesn't match its claimed ref/slot");
                                    send_dev_error(&mut ws, dev, &join_ref, "upload completion ticket doesn't match its claimed ref/slot").await;
                                    continue;
                                }
                                joined.live.parts_mut().1.refresh_claims().await;
                                let (view, socket, _) = joined.live.parts_mut();
                                if !socket.record_upload_entry(&name, entry.clone()) {
                                    tracing::warn!(r#ref = ?join_ref, name = ?name, "upload completion for an unknown or full slot");
                                    send_dev_error(&mut ws, dev, &join_ref, &format!("upload slot {name:?} is unknown or already at its max_entries cap")).await;
                                    continue;
                                }
                                // A reserved, framework-synthesized event name — not a
                                // rush-click typo, so an app that doesn't implement it gets no
                                // "unhandled event" warning (unlike Incoming::Event's Unhandled
                                // path). The entry is already recorded on the socket regardless;
                                // this call is only the view's chance to react (cache the entry
                                // into its own state for render(), attach it to a draft record,
                                // …).
                                let payload = serde_json::json!({"name": name, "entry": entry});
                                let tag = crate::view::RenderScope::of(socket);
                                let outcome = std::panic::AssertUnwindSafe(
                                    crate::view::locale_scope(tag, view.handle_event("rush:upload_complete", &payload, socket))
                                ).catch_unwind().await;
                                if outcome.is_err() {
                                    tracing::error!(r#ref = ?join_ref, name = ?name, "rush:upload_complete handler panicked");
                                    send_dev_error(&mut ws, dev, &join_ref, "rush:upload_complete handler panicked (see server log)").await;
                                }
                                if push_render(&mut ws, &join_ref, joined, false, dev, &secret, &session_csrf).await.is_err() {
                                    return;
                                }
                            }
                            Incoming::Leave { r#ref: join_ref } => {
                                // Dropping the LiveSession drops its Socket, which aborts the
                                // view's pub/sub forwarders and frees their budget; the
                                // connection's other views are untouched.
                                if views.remove(&join_ref).is_none() {
                                    tracing::debug!(r#ref = ?join_ref, "live leave for unknown ref; ignoring");
                                }
                            }
                            Incoming::Ping => {
                                if send_msg(&mut ws, &Outgoing::Pong).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => return,
                    Some(Ok(_)) => { /* ws-level ping/pong/binary ignored */ }
                    Some(Err(e)) => {
                        // Also `?`: a transport error is raised while handling the peer's
                        // own bytes and may quote them, so its text isn't ours to trust.
                        tracing::debug!(error = ?e, "live socket error");
                        return;
                    }
                }
            }

            (join_ref, topic, message) = next_info(&mut views) => {
                let joined = views.get_mut(&join_ref).expect("info only arrives for joined refs");
                joined.live.parts_mut().1.refresh_claims().await;
                let (view, socket, info_rx) = joined.live.parts_mut();
                // Notices that queued while the view was busy merge for each resource. A burst
                // of writes then causes one callback and one render (`change_coalesce`).
                let batch = coalesce_queued((topic, message), info_rx);
                for (topic, message) in batch {
                    let tag = crate::view::RenderScope::of(socket);
                    let outcome = std::panic::AssertUnwindSafe(
                        crate::view::locale_scope(tag, view.handle_info(&topic, &message, socket))
                    ).catch_unwind().await;
                    if outcome.is_err() {
                        tracing::error!(topic = %topic, "live handle_info panicked");
                        send_dev_error(&mut ws, dev, &join_ref, &format!("handle_info for topic {topic:?} panicked (see server log)")).await;
                    }
                }
                // Same discard as mount: handle_info isn't answering a hook-tagged
                // event either, so a stray reply() call here must not survive to
                // misdeliver into a later, unrelated hook event.
                let _ = socket.take_reply();
                if push_render(&mut ws, &join_ref, joined, false, dev, &secret, &session_csrf).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// Send Close 1001 ("going away") because the server is shutting down. Bounded: a
/// peer that stopped reading must not hold the drain for the whole grace period.
async fn close_going_away(ws: &mut WebSocket) {
    let close = ws.send(Message::Close(Some(CloseFrame {
        code: CLOSE_GOING_AWAY,
        reason: "server shutting down".into(),
    })));
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), close).await;
}

/// Close a connection whose session stopped being valid, with the code the client reloads on.
///
/// Best-effort: the peer may already be gone, and there is nothing to do about it if the close
/// frame doesn't land — the connection is being dropped either way, which is what actually ends
/// the socket's access. Logged at `info`, not `warn`: this is the control working, and on a
/// "log out everywhere" it fires once per open tab.
async fn close_revoked(ws: &mut WebSocket, user: Option<AnyId>) {
    // Log rule: an i64 user keeps its numeric `user_id` field (and nothing else, so an i64 app's
    // log lines are unchanged); a uuid user logs `user_uuid` instead.
    match user {
        Some(AnyId::Uuid(uuid)) => tracing::info!(
            user_uuid = %uuid,
            "live connection closed: its session is no longer valid"
        ),
        other => tracing::info!(
            user_id = ?other.and_then(AnyId::as_i64),
            "live connection closed: its session is no longer valid"
        ),
    }
    let _ = ws
        .send(Message::Close(Some(CloseFrame {
            code: CLOSE_SESSION_REVOKED,
            reason: "session revoked".into(),
        })))
        .await;
}

/// Await the next pub/sub message across every joined view's inbound channel,
/// tagged with the ref it belongs to. Each view keeps its own bounded channel, so
/// **per-view ordering is that channel's FIFO** — this future just picks whichever
/// ref has a message ready (map order; a saturated channel sheds at the forwarder
/// rather than starving the loop). Pending forever while nothing is joined or
/// nothing is queued: the select's ws arm keeps the connection responsive, and the
/// future is rebuilt each loop iteration, so a freshly-joined view's channel is
/// polled from the next iteration on.
fn next_info(
    views: &mut HashMap<String, JoinedView>,
) -> impl Future<Output = (String, Arc<str>, Vec<u8>)> + '_ {
    std::future::poll_fn(move |cx| {
        for (join_ref, joined) in views.iter_mut() {
            let (_, _, info_rx) = joined.live.parts_mut();
            match info_rx.poll_recv(cx) {
                Poll::Ready(Some((topic, message))) => {
                    return Poll::Ready((join_ref.clone(), topic, message));
                }
                // `None` can't happen while the session owns its Socket (which holds
                // a sender); `Pending` registered our waker. Either way: next view.
                Poll::Ready(None) | Poll::Pending => {}
            }
        }
        Poll::Pending
    })
}

/// Process one `join` frame: validate, mount, push the first render, and remember
/// the session under its ref — or refuse it with a **per-ref** error frame (the v2
/// replacement for v1's close codes: same numeric code, same retry semantics, but
/// only this ref is affected). Returns `Err` only when the socket itself is gone,
/// telling the caller to stop the connection.
#[allow(clippy::too_many_arguments)]
async fn handle_join(
    ws: &mut WebSocket,
    views: &mut HashMap<String, JoinedView>,
    join_ref: String,
    view_name: &str,
    csrf: &str,
    params: Option<&str>,
    params_sig: Option<&str>,
    locale: Option<&str>,
    session: &Session,
    registry: &LiveRegistry,
    pubsub: &PubSub,
    repo: &Repo,
    dev: bool,
    secret: &str,
    secrets: &[String],
    session_csrf: &str,
    state: &AppState,
) -> Result<(), axum::Error> {
    // A join for an already-live ref is a resync request: push current state
    // unconditionally (v1 treated a re-join on a live connection the same way).
    if let Some(joined) = views.get_mut(&join_ref) {
        return push_render(ws, &join_ref, joined, true, dev, secret, session_csrf).await;
    }

    if views.len() >= MAX_SESSIONS_PER_CONNECTION {
        tracing::warn!(r#ref = ?join_ref, view = ?view_name, limit = MAX_SESSIONS_PER_CONNECTION, "live join refused: too many views on one connection");
        return send_msg(
            ws,
            &join_error(
                &join_ref,
                ERR_REJECTED,
                "too many live views on one connection",
                dev,
            ),
        )
        .await;
    }

    let (view, params_value, locale_tag) = match validate_join_localized(
        registry, session, view_name, csrf, params, params_sig, locale, secrets,
    ) {
        Ok(built) => built,
        Err(rejection) => {
            tracing::warn!(r#ref = ?join_ref, view = ?view_name, code = rejection.code, reason = ?rejection.reason, "live join rejected");
            // v1 closed the whole socket with this code; v2 sends a fatal per-ref
            // error frame carrying the same code, so the client kills only this
            // ref (it never re-joins a 44xx-refused ref — no reconnect storm) and
            // every other view on the socket keeps working. The reason text stays
            // server-side in prod, exactly as v1's close reasons did.
            return send_msg(
                ws,
                &join_error(&join_ref, rejection.code, &rejection.reason, dev),
            )
            .await;
        }
    };

    // The session is `Arc`-shared, so every view on the connection sees the same
    // (mutable) identity — a mid-connection login/logout reaches all of them.
    let mut live = LiveSession::new(view, pubsub.clone(), session.clone())
        .with_repo(repo.clone())
        .with_topic_policy(registry.topic_policy_handle());
    if let Some(tag) = locale_tag {
        live = live.with_locale(std::sync::Arc::new(resolve_join_locale(state, &tag)));
    }

    // Mount (async — views load initial data here). A panic during mount may be
    // transient (database down, say), so it's reported *non*-fatal: the client
    // retries this ref's join with backoff over the healthy socket. (v1 closed the
    // whole connection with retryable code 1011 for the same case.)
    {
        live.parts_mut().1.refresh_claims().await;
        let (view, socket, _) = live.parts_mut();
        let tag = crate::view::RenderScope::of(socket);
        let mounted = std::panic::AssertUnwindSafe(crate::view::locale_scope(
            tag,
            view.mount(&params_value, socket),
        ))
        .catch_unwind()
        .await;
        // mount has no incoming hook-tagged event to answer, so a reply() call
        // here (misuse — Socket::reply documents this) is discarded rather than
        // left queued to misdeliver as the answer to some later, unrelated hook
        // event once this ref starts handling events.
        let _ = socket.take_reply();
        if mounted.is_err() {
            tracing::error!(r#ref = ?join_ref, view = ?view_name, "live view panicked during mount");
            return send_msg(
                ws,
                &Outgoing::Error {
                    r#ref: join_ref,
                    code: Some(ERR_MOUNT_FAILED),
                    reason: dev_reason("view panicked during mount (see server log)", dev),
                    fatal: false,
                },
            )
            .await;
        }
    }

    let mut joined = JoinedView {
        live,
        last_html: String::new(),
    };
    push_render(ws, &join_ref, &mut joined, true, dev, secret, session_csrf).await?;
    views.insert(join_ref, joined);
    Ok(())
}

/// The locale of a joined view: the app resolver (`ErrorPages::locale`) run on a request that
/// asks for `tag` (`?locale=<tag>`), which is the first signal that a page resolver reads. It is
/// the resolver that built the page, so the catalogue lookups agree.
fn resolve_join_locale(state: &AppState, tag: &str) -> onrush_web::error::ErrorLocale {
    let uri = format!("/?locale={tag}")
        .parse()
        .unwrap_or_else(|_| axum::http::Uri::from_static("/"));
    let head = onrush_web::RequestHead::new(axum::http::Method::GET, uri, HeaderMap::new());
    onrush_web::error_pages::resolve_locale(state, &head)
}

/// Serialize and send one protocol message.
async fn send_msg(ws: &mut WebSocket, msg: &Outgoing) -> Result<(), axum::Error> {
    ws.send(Message::Text(msg.to_json().into())).await
}

/// The reason text a failure frame may carry: the real description in dev, empty
/// in prod (where the detail lives in the server log instead).
fn dev_reason(reason: &str, dev: bool) -> String {
    if dev {
        reason.to_string()
    } else {
        String::new()
    }
}

/// The fatal per-ref error frame replacing a v1 rejection close: same `ERR_*`
/// code, reason redacted outside dev — exactly the information a v1 prod close
/// frame carried, scoped to one ref.
fn join_error(join_ref: &str, code: u16, reason: &str, dev: bool) -> Outgoing {
    Outgoing::Error {
        r#ref: join_ref.to_string(),
        code: Some(code),
        reason: dev_reason(reason, dev),
        fatal: true,
    }
}

/// In dev, push a code-less diagnostic [`Outgoing::Error`] frame so the failure is
/// visible in the browser (console + element badge); in prod the caller has
/// already logged it server-side. Send failures are ignored — the close path will
/// notice.
async fn send_dev_error(ws: &mut WebSocket, dev: bool, join_ref: &str, reason: &str) {
    if dev {
        let _ = send_msg(
            ws,
            &Outgoing::Error {
                r#ref: join_ref.to_string(),
                code: None,
                reason: reason.to_string(),
                fatal: false,
            },
        )
        .await;
    }
}

/// Push a joined view's updates for its ref: the freshly-rendered container HTML
/// (unless byte-identical to the last push — `force` overrides, for the post-join
/// resync) followed by any stream ops the callback queued.
///
/// The two paths are complementary: `render()` owns everything **except** the
/// children of `rush-stream` containers (the client's morph skips those), and the
/// stream ops own exactly those children. So a handler that only appended a chat
/// line produces an identical render (skipped — no wire cost) plus one small
/// `Stream` frame. `render()` returns the wire `String` directly; escaping is the
/// renderer's job (auto-escaped templates or `escape_html` on interpolated values;
/// see [`LiveView::render`](crate::view::LiveView::render)). A panicking `render`
/// is caught and reported rather than killing the connection task.
#[allow(clippy::too_many_arguments)]
async fn push_render(
    ws: &mut WebSocket,
    join_ref: &str,
    joined: &mut JoinedView,
    force: bool,
    dev: bool,
    secret: &str,
    session_csrf: &str,
) -> Result<(), axum::Error> {
    let rendered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| joined.live.render()));
    let html = match rendered {
        Ok(html) => Some(html),
        Err(_) => {
            tracing::error!("live view render panicked");
            send_dev_error(ws, dev, join_ref, "render() panicked (see server log)").await;
            // `None`, not "": still flush stream ops below (a panicking render must
            // not swallow a valid append the same callback queued) without wiping
            // the DOM the way an empty render would.
            None
        }
    };
    // Render frame first (updates the non-stream DOM), then stream ops mutate the
    // stream containers' children. Skip an unchanged render to save bytes.
    if let Some(html) = html
        && (force || html != joined.last_html)
    {
        send_msg(
            ws,
            &Outgoing::Render {
                r#ref: join_ref.to_string(),
                html: html.clone(),
            },
        )
        .await?;
        joined.last_html = html;
    }
    let ops = joined.live.parts_mut().1.take_stream_ops();
    if !ops.is_empty() {
        send_msg(
            ws,
            &Outgoing::Stream {
                r#ref: join_ref.to_string(),
                ops,
            },
        )
        .await?;
    }
    if let Some((to, replace)) = joined.live.parts_mut().1.take_patch() {
        send_msg(
            ws,
            &Outgoing::Patch {
                r#ref: join_ref.to_string(),
                to,
                replace,
            },
        )
        .await?;
    }
    // Server → hook pushes queued via Socket::push_event, from any callback
    // (mount, handle_event, handle_info) — not just the per-call Reply above.
    for (event, payload) in joined.live.parts_mut().1.take_push_events() {
        send_msg(
            ws,
            &Outgoing::PushEvent {
                r#ref: join_ref.to_string(),
                event,
                payload,
            },
        )
        .await?;
    }
    // Upload slots declared via Socket::allow_upload (from any callback, most
    // commonly mount) that don't have a client-known ticket yet: mint one per
    // slot and announce them all in one frame. Minting happens here — not
    // inside Socket — because only the connection loop holds the signing
    // secret; Socket::allow_upload just records the config.
    let socket = joined.live.parts_mut().1;
    let to_mint: Vec<(String, UploadConfig)> = socket
        .upload_slots()
        .filter(|(name, _)| socket.needs_upload_ticket(name))
        .map(|(name, config)| (name.to_string(), config.clone()))
        .collect();
    if !to_mint.is_empty() {
        let mut slots = Vec::with_capacity(to_mint.len());
        for (name, config) in &to_mint {
            let ticket =
                crate::upload_grant::mint_slot(secret, join_ref, name, config, session_csrf);
            socket.set_upload_ticket(name, ticket.clone());
            slots.push(UploadSlotInfo {
                name: name.clone(),
                ticket,
                max_entries: config.max_entries,
                max_size: config.max_size,
                accept: config.accept.clone(),
            });
        }
        send_msg(
            ws,
            &Outgoing::UploadSlots {
                r#ref: join_ref.to_string(),
                slots,
            },
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    // ---- log-injection safety ----------------------------------------------

    /// `Incoming` is internally tagged, so an unrecognized `t` lands in serde's
    /// message *verbatim* — the peer's bytes end up in the error the
    /// malformed-frame arm logs. Pin the property that arm relies on: `Debug`
    /// escapes the CR/LF a peer would use to forge a second log line (CWE-117),
    /// while `Display` does not. If a serde_json upgrade ever changed this, the
    /// `?` sigil there would silently stop protecting the log stream.
    #[test]
    fn frame_parse_error_debug_escapes_peer_supplied_control_characters() {
        let err = serde_json::from_str::<Incoming>(r#"{"t":"x\nINFO forged log line"}"#)
            .expect_err("an unknown tag is a parse error");
        assert!(
            err.to_string().contains('\n'),
            "Display echoes the peer's bytes unescaped"
        );
        let debug = format!("{err:?}");
        assert!(!debug.contains('\n') && !debug.contains('\r'), "{debug}");
        assert!(debug.contains("\\n"), "{debug}");
    }

    // ---- upload slot enforcement -------------------------------------------

    fn accept(patterns: &[&str]) -> Vec<String> {
        patterns.iter().map(|p| p.to_string()).collect()
    }

    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
    const HEIC: &[u8] = b"\0\0\0\x18ftypheic\0\0\0\0";
    const HTML: &[u8] = b"<!DOCTYPE html><script>alert(1)</script>";

    /// The finding's exploit: an `image/*` slot, a client asserting `image/png`,
    /// and an HTML document in the body. The assertions match; the bytes don't.
    #[test]
    fn html_bytes_are_refused_by_a_slot_that_does_not_ask_for_documents() {
        assert!(looks_like_markup(HTML));
        assert!(!accept_admits_markup(&accept(&["image/*"])));
        // Every shape of "markup" a browser would parse as a document, including
        // the encodings a tag-list check would miss.
        assert!(looks_like_markup(b"  \n\t<html>"));
        assert!(looks_like_markup(b"\xEF\xBB\xBF<svg onload=alert(1)>"));
        assert!(looks_like_markup(b"\xFF\xFE<\0h\0t\0m\0l\0"));
        assert!(looks_like_markup(b"<?xml version=\"1.0\"?><svg/>"));
        assert!(looks_like_markup(b"<?php system($_GET['c']); ?>"));
        // …and content that isn't a document, which stays acceptable.
        assert!(!looks_like_markup(PNG));
        assert!(!looks_like_markup(b"%PDF-1.4"));
        assert!(!looks_like_markup(b""));
        assert!(!looks_like_markup(b"GIF89a<script>alert(1)</script>"));
    }

    #[test]
    fn a_slot_that_names_markup_still_takes_it() {
        assert!(accept_admits_markup(&accept(&[".svg"])));
        assert!(accept_admits_markup(&accept(&["image/svg+xml"])));
        assert!(accept_admits_markup(&accept(&["text/html"])));
        assert!(accept_admits_markup(&accept(&["text/*"])));
        assert!(accept_admits_markup(&accept(&[".xml"])));
        // The XML siblings a browser renders as documents, all named.
        for sibling in [".rss", ".atom", ".rdf", ".xsd", ".xspf", ".xsl", ".xslt"] {
            assert!(accept_admits_markup(&accept(&[sibling])), "{sibling}");
        }
        // A text slot's files are served as text, never as a document.
        assert!(accept_admits_markup(&accept(&["text/plain", ".csv"])));
        // …but nothing else opts in, an empty (unrestricted) list included.
        assert!(!accept_admits_markup(&accept(&[])));
        assert!(!accept_admits_markup(&accept(&["image/*", ".pdf"])));
        assert!(!accept_admits_markup(&accept(&["application/pdf"])));
    }

    /// The other half of the finding: the client filename decided the stored
    /// key's extension. Now the bytes do.
    #[test]
    fn the_stored_extension_comes_from_the_bytes_not_the_client_filename() {
        let images = accept(&["image/*"]);
        assert_eq!(stored_filename("evil.html", PNG, &images), "evil.png");
        // A polyglot — real image magic, script in the body — is stored as the
        // image it is, so it can't come back as a document.
        assert_eq!(
            stored_filename("evil.html", b"GIF89a<script>alert(1)</script>", &images),
            "evil.gif"
        );
        // Formats the sniffer knows keep their true extension.
        assert_eq!(stored_filename("photo.heic", HEIC, &images), "photo.heic");
        assert_eq!(
            stored_filename("x", b"\0\0\0\x18ftypavif\0\0\0\0", &images),
            "x.avif"
        );
        assert_eq!(stored_filename("x.png", b"BM\0\0\0\0", &images), "x.bmp");
        assert_eq!(stored_filename("x.png", b"II*\0rest", &images), "x.tiff");
        assert_eq!(
            stored_filename("x.png", &[0x00, 0x00, 0x01, 0x00, 1, 0], &images),
            "x.ico"
        );
        assert_eq!(
            stored_filename("resume.pdf", b"%PDF-1.4", &accept(&["application/pdf"])),
            "resume.pdf"
        );
    }

    /// An upload the sniffer can't place keeps its extension only where the
    /// slot's own declaration accounts for it — an allowlist, so there's nothing
    /// for a trailing dot or a double extension to slip past.
    #[test]
    fn an_unsniffable_upload_keeps_only_an_extension_its_slot_asked_for() {
        let pdfs = accept(&["application/pdf"]);
        let bytes = b"not a format anything here recognizes";
        assert_eq!(stored_filename("resume.pdf", bytes, &pdfs), "resume.pdf");
        // …and loses one the slot never asked for, however it's dressed up.
        assert_eq!(stored_filename("evil.html", bytes, &pdfs), "evil");
        assert_eq!(stored_filename("evil.html.", bytes, &pdfs), "evil_html");
        assert_eq!(stored_filename("evil.html.png", bytes, &pdfs), "evil_html");
        assert_eq!(stored_filename("evil.php", bytes, &pdfs), "evil");
        assert_eq!(stored_filename("evil.xhtml", bytes, &pdfs), "evil");
        assert_eq!(stored_filename("evil.svg", bytes, &pdfs), "evil");
        // A wildcard slot accounts for the whole family, so an exotic image
        // (or a photo the sniffer doesn't know) still keeps a usable name.
        let images = accept(&["image/*"]);
        assert_eq!(stored_filename("photo.jxl", bytes, &images), "photo.jxl");
        assert_eq!(stored_filename("cat.png", bytes, &images), "cat.png");
        // …but not the markup half of that family: `image/*` matches
        // `image/svg+xml`, which is exactly the case that must not stick.
        assert_eq!(stored_filename("logo.svg", bytes, &images), "logo");
        // A slot that does name SVG keeps it — the app asked for it.
        assert_eq!(
            stored_filename("logo.svg", bytes, &accept(&["image/svg+xml"])),
            "logo.svg"
        );
        assert_eq!(
            stored_filename("logo.svg", bytes, &accept(&[".svg"])),
            "logo.svg"
        );
        // An unrestricted slot names nothing, so it justifies no markup
        // extension either — but keeps the ordinary ones.
        assert_eq!(stored_filename("evil.html", bytes, &[]), "evil");
        assert_eq!(stored_filename("report.docx", bytes, &[]), "report.docx");
        // Degenerate names still produce something storable.
        assert_eq!(stored_filename("upload", bytes, &[]), "upload");
        assert_eq!(stored_filename("", bytes, &[]), "upload");
    }

    /// The client's two assertions are still filtered against the slot's list —
    /// unchanged behaviour, and still the only thing standing between a slot and
    /// content whose *bytes* nothing here recognizes.
    #[test]
    fn accept_matching_of_the_client_assertions_is_unchanged() {
        assert!(accept_matches(&[], "anything.bin", None));
        assert!(accept_matches(
            &accept(&["image/*"]),
            "c.png",
            Some("image/png")
        ));
        assert!(accept_matches(
            &accept(&["image/*"]),
            "p.heic",
            Some("image/heic")
        ));
        assert!(!accept_matches(
            &accept(&["image/*"]),
            "r.pdf",
            Some("application/pdf")
        ));
        assert!(accept_matches(&accept(&[".pdf"]), "r.pdf", None));
        assert!(accept_matches(
            &accept(&["application/pdf"]),
            "r.pdf",
            Some("application/pdf")
        ));
    }

    // ---- join validation ---------------------------------------------------

    #[derive(Default)]
    struct Probe;
    #[crate::async_trait]
    impl LiveView for Probe {
        fn render(&self) -> String {
            "probe".to_string()
        }
    }

    fn registry() -> LiveRegistry {
        LiveRegistry::new().register::<Probe>("probe")
    }

    /// `unwrap_err` needs `Ok: Debug`, which `Box<dyn LiveView>` isn't — unwrap by hand.
    #[allow(clippy::type_complexity)]
    fn rejection(result: Result<(Box<dyn LiveView>, Value), JoinRejection>) -> JoinRejection {
        match result {
            Err(e) => e,
            Ok(_) => panic!("expected the join to be rejected"),
        }
    }

    #[test]
    fn join_with_valid_csrf_and_no_params_succeeds() {
        let session = Session::empty();
        let csrf = session.csrf_token();
        let (view, params) = validate_join(&registry(), &session, "probe", &csrf, None, None, &[])
            .expect("join accepted");
        assert!(params.is_null());
        assert!(view.render().contains("probe"));
    }

    #[test]
    fn join_with_bad_csrf_is_forbidden() {
        let session = Session::empty();
        let _ = session.csrf_token();
        let err = rejection(validate_join(
            &registry(),
            &session,
            "probe",
            "wrong",
            None,
            None,
            &[],
        ));
        assert_eq!(err.code, ERR_FORBIDDEN);
    }

    #[test]
    fn join_with_unknown_view_is_rejected_with_its_own_code() {
        let session = Session::empty();
        let csrf = session.csrf_token();
        let err = rejection(validate_join(
            &registry(),
            &session,
            "probr",
            &csrf,
            None,
            None,
            &[],
        ));
        assert_eq!(err.code, ERR_UNKNOWN_VIEW);
        assert!(err.reason.contains("probr"));
    }

    #[test]
    fn join_with_granted_params_succeeds() {
        let session = Session::empty();
        let csrf = session.csrf_token();
        // `live_container` grants the params as part of rendering the live container.
        let _ = crate::live_container(&session, "probe", &serde_json::json!({"post_id": 42}));
        let raw = r#"{"post_id":42}"#;
        let (_, params) =
            validate_join(&registry(), &session, "probe", &csrf, Some(raw), None, &[])
                .expect("granted");
        assert_eq!(params["post_id"], 42);
    }

    #[test]
    fn join_with_tampered_params_is_refused() {
        let session = Session::empty();
        let csrf = session.csrf_token();
        let _ = crate::live_container(&session, "probe", &serde_json::json!({"post_id": 42}));
        // The client edited 42 → 7: no grant for those bytes, so the join dies
        // before the params are even parsed.
        let err = rejection(validate_join(
            &registry(),
            &session,
            "probe",
            &csrf,
            Some(r#"{"post_id":7}"#),
            None,
            &[],
        ));
        assert_eq!(err.code, ERR_FORBIDDEN);
    }

    #[test]
    fn join_with_ungranted_params_is_refused() {
        // Params out of thin air — nothing was ever rendered for this session.
        let session = Session::empty();
        let csrf = session.csrf_token();
        let err = rejection(validate_join(
            &registry(),
            &session,
            "probe",
            &csrf,
            Some(r#"{"admin":true}"#),
            None,
            &[],
        ));
        assert_eq!(err.code, ERR_FORBIDDEN);
    }

    const SECRET: &str = "test-secret-key-base-0000000000000000000000";

    fn piped_session() -> Session {
        let session = Session::empty();
        session.set_signing_secret(SECRET);
        session
    }

    #[test]
    fn join_with_signed_params_not_in_session_grants_succeeds() {
        // The htmx-swap case: the mount was rendered (and signed) after the
        // socket's session snapshot was taken, so the snapshot holds no grant.
        let rendering = piped_session();
        let csrf = rendering.csrf_token();
        let html = crate::live_container(&rendering, "probe", &serde_json::json!({"post_id": 42}));
        assert!(html.contains("data-rush-params-sig="));
        let sig = crate::params::sign(&rendering, "probe", r#"{"post_id":42}"#).unwrap();
        // The socket's snapshot: same CSRF token, but no grants.
        let snapshot = Session::empty();
        snapshot.put("_csrf", csrf.clone());
        assert!(snapshot.verify_csrf(&csrf));
        let secrets = [SECRET.to_string()];
        let (_, params) = validate_join(
            &registry(),
            &snapshot,
            "probe",
            &csrf,
            Some(r#"{"post_id":42}"#),
            Some(&sig),
            &secrets,
        )
        .expect("signed params accepted");
        assert_eq!(params["post_id"], 42);
    }

    #[test]
    fn join_with_tampered_params_or_signature_is_refused() {
        let rendering = piped_session();
        let csrf = rendering.csrf_token();
        let sig = crate::params::sign(&rendering, "probe", r#"{"post_id":42}"#).unwrap();
        let snapshot = Session::empty();
        snapshot.put("_csrf", csrf.clone());
        let secrets = [SECRET.to_string()];
        for (params, sig) in [
            (r#"{"post_id":7}"#, sig.as_str()),
            (r#"{"post_id":42}"#, "forged"),
        ] {
            let err = rejection(validate_join(
                &registry(),
                &snapshot,
                "probe",
                &csrf,
                Some(params),
                Some(sig),
                &secrets,
            ));
            assert_eq!(err.code, ERR_FORBIDDEN);
        }
    }

    /// The locale tag of a container travels under the grant (or signature) of its params.
    fn localized(
        session: &Session,
        csrf: &str,
        params: Option<&str>,
        locale: Option<&str>,
    ) -> Result<Option<String>, JoinRejection> {
        validate_join_localized(
            &registry(),
            session,
            "probe",
            csrf,
            params,
            None,
            locale,
            &[],
        )
        .map(|(_, _, tag)| tag)
    }

    #[test]
    fn a_granted_locale_joins_and_an_edited_or_dropped_one_is_refused() {
        let session = Session::empty();
        let csrf = session.csrf_token();
        let _ = crate::container(
            &session,
            "probe",
            &serde_json::json!({"post_id": 42}),
            Some("pl"),
            onrush_view::SafeHtml::from_trusted(String::new()),
        );
        let raw = Some(r#"{"post_id":42}"#);
        assert_eq!(
            localized(&session, &csrf, raw, Some("pl"))
                .ok()
                .flatten()
                .as_deref(),
            Some("pl")
        );
        // Another tag, or no tag, is not what the server granted.
        let err = localized(&session, &csrf, raw, Some("de")).unwrap_err();
        assert_eq!(err.code, ERR_FORBIDDEN);
        let err = localized(&session, &csrf, raw, None).unwrap_err();
        assert_eq!(err.code, ERR_FORBIDDEN);
        // A tag on a container that had none is refused too.
        let other = Session::empty();
        let other_csrf = other.csrf_token();
        let err = localized(&other, &other_csrf, None, Some("pl")).unwrap_err();
        assert_eq!(err.code, ERR_FORBIDDEN);
    }

    #[test]
    fn a_malformed_locale_tag_is_rejected_before_the_grant_check() {
        let session = Session::empty();
        let csrf = session.csrf_token();
        // The tag goes into a synthetic `?locale=` query: no `&`, `=`, `/` or space passes.
        for bad in ["pl&x=1", "pl/..", "p l", "a\u{0}b", &"x".repeat(36)] {
            let err = localized(&session, &csrf, None, Some(bad)).unwrap_err();
            assert_eq!(err.code, ERR_REJECTED, "{bad}");
        }
    }

    #[test]
    fn the_container_drops_a_malformed_locale_tag() {
        let session = Session::empty();
        let html = crate::container(
            &session,
            "probe",
            &Value::Null,
            Some("pl\"><script>"),
            onrush_view::SafeHtml::from_trusted(String::new()),
        )
        .to_string();
        assert!(!html.contains("data-rush-locale"), "{html}");
        let html = crate::container(
            &session,
            "probe",
            &Value::Null,
            Some("pt-BR"),
            onrush_view::SafeHtml::from_trusted(String::new()),
        )
        .to_string();
        assert!(html.contains(r#"data-rush-locale="pt-BR""#), "{html}");
    }
}
