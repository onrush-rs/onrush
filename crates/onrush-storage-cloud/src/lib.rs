//! **Experimental:** this crate is outside the compatibility policy of the release.
//!
//! Cloud object-storage adapters for the onrush [`Storage`] trait, built on
//! [`object_store`]. One backend-agnostic [`CloudStorage`] wraps any
//! `object_store::ObjectStore`. Task B1 implemented the buffered
//! `store`/`load`/`delete`/`exists`/`url` path; Task B2 (this) adds streaming
//! `store_stream` (single PUT below `multipart_threshold`, `WriteMultipart`
//! above it) and `presigned_url` (via the backend's `signer`). Task B3 (this)
//! adds the [`s3`] builder module targeting AWS S3 and S3-compatible endpoints.
//! Task B4 adds the [`gcs`] and [`azure`] builder modules; neither wires a
//! signer, so `presigned_url` returns `None` for GCS/Azure-backed storage this
//! cycle — presigning stays S3-only.
//!
//! All three backends are compiled in unconditionally: `object_store`'s `aws`,
//! `gcp` and `azure` features share one HTTP/auth/XML stack, so gating them
//! bought no dependency savings at all (see this crate's `Cargo.toml`).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
// object_store 0.13 moved the no-options convenience methods (`put`/`get`/`head`/
// `delete`) off the `ObjectStore` trait itself and onto the `ObjectStoreExt`
// extension trait — a blanket impl over every `T: ObjectStore + ?Sized`, so it
// covers the `Arc<dyn ObjectStore>` held in `self.store`. The base trait is still
// needed for the `*_opts` calls this module makes directly.
use object_store::{
    Attribute, Attributes, ObjectStore, ObjectStoreExt, PutMultipartOptions, PutOptions,
};
use onrush_core::{Context, Error, Result};
use onrush_web::Storage;
use onrush_web::axum::body::Bytes;
use onrush_web::storage::{StoreStream, sanitize_storage_key};

pub mod azure;
pub mod gcs;
pub mod s3;

/// The content types [`Storage::store_stream`] lets the object store serve an
/// object back with as-is. Anything else is stored as `application/octet-stream`
/// with `Content-Disposition: attachment`, i.e. downloaded, never rendered.
///
/// The `Content-Type` that reaches `store_stream` is **client-asserted** — for
/// an upload it is the `Content-Type` header of the multipart part, chosen by
/// whoever sent the request. Forwarding it unchecked let an uploader pick the
/// type S3/GCS/Azure serve their bytes back with, so `text/html` or
/// `image/svg+xml` carrying script executed in the serving origin (stored XSS).
///
/// This is deliberately an **allowlist of types browsers cannot be talked into
/// treating as a document**, not a denylist of the dangerous ones. A denylist is
/// evaded by the types the WHATWG MIME Sniffing rules escalate for you:
/// `unknown/unknown`, `application/unknown` and `*/*` are sniffed with
/// *sniff-scriptable* enabled, so an HTML body served under any of them computes
/// to `text/html` and renders — and `object_store` 0.11 cannot send
/// `X-Content-Type-Options: nosniff` to stop it (its `Attribute` enum has no
/// such header, only ContentDisposition/ContentEncoding/ContentLanguage/
/// ContentType/CacheControl/Metadata).
///
/// Every entry below is a type the sniffing rules never escalate to
/// `text/html`: for `image/*`, `audio/*` and `video/*` sniffing can only pick a
/// *different* image/audio/video type, and the rest are returned to the browser
/// exactly as supplied.
///
/// Deliberately **not** on this list, and therefore served as a download:
///
/// - `text/html`, `application/xhtml+xml`, `image/svg+xml` — script containers.
/// - every XML type (`application/xml`, `text/xml`, `application/rss+xml`,
///   `application/atom+xml`, any `*+xml`) — an XML document can carry an
///   `<?xml-stylesheet?>` XSLT that emits script into the serving origin. This
///   means a feed or XML document streamed through this adapter is downloaded
///   rather than parsed by a browser or feed reader; apps that need one served
///   inline must opt in explicitly with
///   [`CloudStorage::allow_inline_content_type`].
/// - `multipart/*` (e.g. `multipart/x-mixed-replace`) — Firefox renders each
///   part with the part's own declared type, so an inner `text/html` part would
///   execute.
/// - archives, Office documents and every other unlisted type: they are not
///   rendered by browsers anyway, so they only lose the type *label* (the bytes
///   still download intact). Set the label back with
///   [`CloudStorage::allow_inline_content_type`] if a non-browser client needs it.
///
/// `application/pdf` *is* on the list: browsers render it in a sandboxed viewer
/// that cannot reach the serving origin's DOM or cookies, and inline preview is
/// the common reason to upload one. Apps that would rather force PDFs to
/// download can drop it with [`CloudStorage::with_inline_content_types`].
pub const DEFAULT_INLINE_CONTENT_TYPES: &[&str] = &[
    // Text and data rendered as inert text (or handed to a download).
    "text/plain",
    "text/csv",
    "application/json",
    "application/pdf",
    // Raster images only — SVG is XML and can script.
    "image/apng",
    "image/avif",
    "image/bmp",
    "image/gif",
    "image/heic",
    "image/heif",
    "image/jpeg",
    "image/png",
    "image/tiff",
    "image/vnd.microsoft.icon",
    "image/webp",
    "image/x-icon",
    // Audio / video.
    "audio/aac",
    "audio/flac",
    "audio/mp4",
    "audio/mpeg",
    "audio/ogg",
    "audio/wav",
    "audio/webm",
    "audio/x-wav",
    "video/mp4",
    "video/mpeg",
    "video/ogg",
    "video/quicktime",
    "video/webm",
];

/// A [`Storage`] backend over any `object_store::ObjectStore` (S3, GCS, Azure,
/// or the in-memory test store). Build the S3 variant with `CloudStorage::s3`
/// (Task B3).
pub struct CloudStorage {
    store: Arc<dyn ObjectStore>,
    /// Set by builders whose backend can presign (S3); `None` for the in-memory
    /// store and any backend without a signer. Used only by `presigned_url` (B2).
    signer: Option<Arc<dyn object_store::signer::Signer>>,
    public_base_url: Option<String>,
    multipart_threshold: usize,
    /// Content types `store_stream` may forward to the object store as the
    /// object's served `Content-Type`; everything else becomes an
    /// `application/octet-stream` attachment. Seeded from
    /// [`DEFAULT_INLINE_CONTENT_TYPES`], normalized to lowercase
    /// `type/subtype`.
    inline_content_types: BTreeSet<String>,
}

impl CloudStorage {
    /// Default: buffer a streaming store below 8 MiB into a single PUT; above it,
    /// use a multipart upload.
    pub const DEFAULT_MULTIPART_THRESHOLD: usize = 8 * 1024 * 1024;

    /// Wrap an existing `ObjectStore` (used by the S3 builder and by tests over
    /// the in-memory backend).
    pub fn from_object_store(store: Arc<dyn ObjectStore>) -> Self {
        CloudStorage {
            store,
            signer: None,
            public_base_url: None,
            multipart_threshold: Self::DEFAULT_MULTIPART_THRESHOLD,
            inline_content_types: DEFAULT_INLINE_CONTENT_TYPES
                .iter()
                .filter_map(|t| normalize_inline_entry(t))
                .collect(),
        }
    }

    /// Replace the whole set of content types served inline (see
    /// [`DEFAULT_INLINE_CONTENT_TYPES`] for what the defaults are and why).
    /// Objects whose client-asserted type is not in the set are stored as
    /// `application/octet-stream` with `Content-Disposition: attachment`.
    ///
    /// Use this to *narrow* the defaults (e.g. drop `application/pdf` to force
    /// PDFs to download); [`allow_inline_content_type`](Self::allow_inline_content_type)
    /// widens them instead.
    ///
    /// Entries are matched case-insensitively on the `type/subtype` essence.
    /// Anything that is not one concrete essence — a wildcard like `*/*`, a
    /// value with parameters, or the sniff-scriptable `unknown/unknown` and
    /// `application/unknown` — is **ignored**, because serving those inline
    /// would hand the browser back the very sniffing path this allowlist exists
    /// to close.
    pub fn with_inline_content_types<I, S>(mut self, types: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.inline_content_types = types
            .into_iter()
            .filter_map(|t| normalize_inline_entry(t.as_ref()))
            .collect();
        self
    }

    /// Add one content type to the inline set, keeping the defaults — the
    /// escape hatch for an app that genuinely needs a non-allowlisted type
    /// served with its own `Content-Type` (e.g. `application/rss+xml` for a
    /// feed it generates itself, or an Office/archive type a non-browser client
    /// dispatches on).
    ///
    /// **Only opt in for types whose bytes you control or sanitize**: an
    /// inline-served type that a browser renders as a document (`text/html`,
    /// `image/svg+xml`, any XML) turns an uploader-supplied file into script in
    /// the serving origin. Same normalization and same ignored values as
    /// [`with_inline_content_types`](Self::with_inline_content_types).
    pub fn allow_inline_content_type(mut self, content_type: impl AsRef<str>) -> Self {
        if let Some(entry) = normalize_inline_entry(content_type.as_ref()) {
            self.inline_content_types.insert(entry);
        }
        self
    }

    /// Attach the backend's signer (S3 implements `object_store::signer::Signer`),
    /// enabling `presigned_url`. Used by the S3 builder (Task B3).
    pub(crate) fn with_signer(mut self, signer: Arc<dyn object_store::signer::Signer>) -> Self {
        self.signer = Some(signer);
        self
    }

    /// Serve `url(key)` as `{base}/{key}` (a public bucket or CDN base). Trailing
    /// slash trimmed.
    pub fn with_public_base_url(mut self, base: impl Into<String>) -> Self {
        self.public_base_url = Some(base.into());
        self
    }

    pub fn with_multipart_threshold(mut self, bytes: usize) -> Self {
        self.multipart_threshold = bytes;
        self
    }

    fn path(&self, key: &str) -> object_store::path::Path {
        object_store::path::Path::from(sanitize_storage_key(key))
    }
}

/// Cap on in-flight multipart part uploads. `store_stream` calls
/// `WriteMultipart::wait_for_capacity` with this before queuing each chunk, so
/// no more than this many part uploads are ever spawned concurrently (bounds
/// memory for a large stream and surfaces a failed part early enough to abort).
///
/// Parts are 5 MiB (the `WriteMultipart` default chunk size), so the per-upload
/// memory ceiling is roughly 4 in-flight 5 MiB parts plus the 8 MiB read
/// buffer in `store_stream`: kept low so a backend slowdown with many
/// concurrent uploads cannot pin hundreds of MiB.
const MAX_CONCURRENT_PARTS: usize = 4;

/// Network timeout and retry policy shared by the S3, GCS and Azure builders.
///
/// `object_store` defaults to 10 retries over up to 3 minutes, which keeps a
/// request handler hanging well past any proxy timeout during a backend
/// outage. The defaults here suit request handlers instead: at most 3 retries
/// within 20 s overall (`object_store` retries only connection errors,
/// timeouts and 5xx/429 responses). Timeouts are `None` by default, which
/// leaves `object_store`'s own 30 s request / 5 s connect defaults in place
/// and keeps the `*_TIMEOUT` / `*_CONNECT_TIMEOUT` env settings read by
/// `from_env()` working; an explicit value wins over the env.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestPolicy {
    /// Per-attempt request timeout; `None` keeps object_store's (or env's).
    pub timeout: Option<std::time::Duration>,
    /// TCP/TLS connect timeout; `None` keeps object_store's (or env's).
    pub connect_timeout: Option<std::time::Duration>,
    /// Maximum retries per request; `0` disables retrying.
    pub max_retries: usize,
    /// Wall-clock budget from the first attempt after which no retry starts.
    pub retry_timeout: std::time::Duration,
}

impl Default for RequestPolicy {
    fn default() -> Self {
        Self {
            timeout: None,
            connect_timeout: None,
            max_retries: 3,
            retry_timeout: std::time::Duration::from_secs(20),
        }
    }
}

impl RequestPolicy {
    /// The timeouts as `ClientConfigKey` entries. Applied with the builders'
    /// `with_config` so the rest of the builder's client options (allow-http,
    /// proxy, CA certificates, anything `from_env()` read) are kept:
    /// `with_client_options` would replace the whole set.
    pub(crate) fn client_config(&self) -> Vec<(object_store::ClientConfigKey, String)> {
        let mut out = Vec::new();
        if let Some(t) = self.timeout {
            out.push((
                object_store::ClientConfigKey::Timeout,
                format!("{}ms", t.as_millis()),
            ));
        }
        if let Some(t) = self.connect_timeout {
            out.push((
                object_store::ClientConfigKey::ConnectTimeout,
                format!("{}ms", t.as_millis()),
            ));
        }
        out
    }

    pub(crate) fn retry_config(&self) -> object_store::RetryConfig {
        object_store::RetryConfig {
            max_retries: self.max_retries,
            retry_timeout: self.retry_timeout,
            ..Default::default()
        }
    }
}

/// Percent-encode set for one path *segment* of a `url()` locator (Fix B):
/// [`percent_encoding::NON_ALPHANUMERIC`] minus the RFC 3986 "unreserved" marks
/// that are safe and idiomatic to leave literal in a URL path (`-`, `.`, `_`,
/// `~`) — so `photo-1.png` stays readable while a space, `#`, `?`, or
/// non-ASCII byte still gets escaped.
const PATH_SEGMENT_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn os_err(context: &str, e: object_store::Error) -> Error {
    Error::internal(format!("cloud storage: {context}: {e}"))
}

/// `token` characters per RFC 9110 §5.6.2, **minus `*`**: a content type this
/// adapter is willing to serve inline has to name one concrete type, never a
/// wildcard (`*/*` is one of the values browsers sniff with *sniff-scriptable*
/// enabled).
fn is_mime_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Normalize one allowlist entry to the lowercased `type/subtype` essence that
/// [`CloudStorage::inline_content_type`] compares against, or `None` if it is
/// not a concrete, servable essence.
///
/// Rejected: anything with a parameter or non-token character, any wildcard,
/// and the values the WHATWG MIME Sniffing rules run the *unknown type* rules on
/// with sniff-scriptable enabled (`unknown/unknown`, `application/unknown`, and
/// `*/*` via the token check). Those can never be inline-safe — a body of
/// `<html>…` served under them is computed as `text/html` and rendered — so not
/// even an explicit opt-in may re-enable them.
fn normalize_inline_entry(raw: &str) -> Option<String> {
    let essence = raw.trim().to_ascii_lowercase();
    let (ty, sub) = essence.split_once('/')?;
    if !is_mime_token(ty) || !is_mime_token(sub) {
        return None;
    }
    if matches!(essence.as_str(), "unknown/unknown" | "application/unknown") {
        return None;
    }
    Some(essence)
}

/// Does this parameter section declare `charset=utf-8` (quoted or not, any
/// case)? The one parameter worth carrying over onto a served text type — a
/// UTF-8 text file rendered under the browser's default encoding is mojibake.
fn declares_utf8_charset(params: &str) -> bool {
    params.split(';').any(|param| {
        param.split_once('=').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("charset")
                && value.trim().trim_matches('"').eq_ignore_ascii_case("utf-8")
        })
    })
}

impl CloudStorage {
    /// The `Content-Type` this adapter is willing to have the object store
    /// serve `raw` back with, or `None` when `raw` is not on the inline
    /// allowlist (see [`DEFAULT_INLINE_CONTENT_TYPES`]).
    ///
    /// `raw` is untrusted (client-asserted), so nothing derived from its bytes
    /// is ever returned: the essence is lowercased only to *look up* an
    /// allowlist entry, and it is that entry — a string this crate or the app
    /// chose — that gets served. Parameters are dropped, except that a
    /// `charset=utf-8` on a `text/*` type is re-emitted as a fixed literal.
    fn inline_content_type(&self, raw: &str) -> Option<String> {
        let (essence, params) = raw.split_once(';').unwrap_or((raw, ""));
        let essence = essence.trim().to_ascii_lowercase();
        let allowed = self.inline_content_types.get(essence.as_str())?;
        if allowed.starts_with("text/") && declares_utf8_charset(params) {
            Some(format!("{allowed}; charset=utf-8"))
        } else {
            Some(allowed.clone())
        }
    }

    /// Build the `object_store` `Attributes` for an object whose (untrusted)
    /// asserted content type is `content_type`. Used by `store_stream` on both
    /// the single-put and multipart paths.
    ///
    /// - On the inline allowlist: served with that type, as before (Fix A).
    /// - Anything else: `application/octet-stream` **plus**
    ///   `Content-Disposition: attachment`. The attachment disposition is what
    ///   actually closes the hole for a type we cannot vouch for — a resource
    ///   served with it is downloaded, never rendered or sniffed into a
    ///   document, in a top-level navigation or an `<iframe>` alike — and it
    ///   does not depend on `X-Content-Type-Options`, which `object_store`
    ///   cannot set.
    /// - No asserted type at all: no attributes, exactly as before; the
    ///   backends then apply their own `application/octet-stream` default,
    ///   which is not one of the sniff-scriptable values.
    fn content_type_attributes(&self, content_type: Option<&str>) -> Attributes {
        let mut attrs = Attributes::new();
        let Some(raw) = content_type else {
            return attrs;
        };
        match self.inline_content_type(raw) {
            Some(safe) => {
                attrs.insert(Attribute::ContentType, safe.into());
            }
            None => {
                attrs.insert(Attribute::ContentType, "application/octet-stream".into());
                attrs.insert(Attribute::ContentDisposition, "attachment".into());
            }
        }
        attrs
    }
}

#[async_trait]
impl Storage for CloudStorage {
    /// Buffered store. Like `store_stream`, a client-asserted `content_type`
    /// is forwarded to `object_store` as `Attribute::ContentType` through the
    /// same inline allowlist ([`CloudStorage::with_inline_content_types`] /
    /// [`CloudStorage::allow_inline_content_type`]); any other type is stored
    /// as an `application/octet-stream` attachment. `None` writes no attributes.
    async fn store(&self, key: &str, bytes: Bytes, content_type: Option<String>) -> Result<String> {
        let sanitized = sanitize_storage_key(key);
        let path = object_store::path::Path::from(sanitized.clone());
        // `put_opts` (not `put`, which writes empty attributes) so the
        // allowlisted content type is kept. `Bytes` converts to a
        // `PutPayload` via `.into()`.
        let opts = PutOptions {
            attributes: self.content_type_attributes(content_type.as_deref()),
            ..Default::default()
        };
        self.store
            .put_opts(&path, bytes.into(), opts)
            .await
            .map_err(|e| os_err("put", e))?;
        Ok(sanitized)
    }

    async fn load(&self, key: &str) -> Result<Option<Bytes>> {
        let path = self.path(key);
        match self.store.get(&path).await {
            Ok(res) => {
                let bytes = res.bytes().await.map_err(|e| os_err("get body", e))?;
                Ok(Some(bytes))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(os_err("get", e)),
        }
    }

    async fn delete(&self, key: &str) -> Result<bool> {
        let path = self.path(key);
        // `ObjectStore::delete` is unconditionally idempotent — it succeeds even
        // when nothing is at `path` (true for the in-memory backend and for S3's
        // DeleteObject alike), so it can't tell us whether anything was actually
        // removed. Storage::delete's contract requires that signal, so check
        // existence first via `head` (accepting the inherent check-then-act race:
        // a concurrent store between the two calls just means this delete removes
        // the new object and still (correctly) reports `true`).
        match self.store.head(&path).await {
            Ok(_) => {
                self.store
                    .delete(&path)
                    .await
                    .map_err(|e| os_err("delete", e))?;
                Ok(true)
            }
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(os_err("head", e)),
        }
    }

    async fn exists(&self, key: &str) -> Result<bool> {
        let path = self.path(key);
        match self.store.head(&path).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(os_err("head", e)),
        }
    }

    fn url(&self, key: &str) -> Option<String> {
        self.public_base_url.as_deref().map(|base| {
            // Percent-encode each `/`-separated segment (not the `/` separators
            // themselves) so a key containing a space, `#`, `?`, or non-ASCII
            // character produces a well-formed URL instead of one that gets
            // truncated or misparsed by the receiving HTTP client (Fix B).
            let encoded = sanitize_storage_key(key)
                .split('/')
                .map(|segment| {
                    percent_encoding::utf8_percent_encode(segment, PATH_SEGMENT_ENCODE_SET)
                        .to_string()
                })
                .collect::<Vec<_>>()
                .join("/");
            format!("{}/{}", base.trim_end_matches('/'), encoded)
        })
    }

    /// Streaming store. `StoreStream::content_type` is client-asserted, so it
    /// becomes the object's served `Content-Type` only when it is on the inline
    /// allowlist ([`DEFAULT_INLINE_CONTENT_TYPES`], adjustable per store with
    /// [`CloudStorage::with_inline_content_types`] /
    /// [`CloudStorage::allow_inline_content_type`]); every other type is stored
    /// as `application/octet-stream` with `Content-Disposition: attachment`, so
    /// the bytes download intact but no browser ever renders them in the
    /// serving origin.
    async fn store_stream(&self, key: &str, mut stream: StoreStream) -> Result<String> {
        use tokio::io::AsyncReadExt;

        let sanitized = sanitize_storage_key(key);
        let path = object_store::path::Path::from(sanitized.clone());

        let small = matches!(stream.len, Some(n) if (n as usize) <= self.multipart_threshold);
        if small {
            let mut buf = Vec::with_capacity(stream.len.unwrap_or(0) as usize);
            stream
                .reader
                .read_to_end(&mut buf)
                .await
                .context("cloud storage: reading stream")?;
            // Forward `content_type` as `Attribute::ContentType` via `put_opts`
            // (Fix A) — plain `put` always writes with empty attributes, which
            // is what silently produced `application/octet-stream` responses.
            // The type is client-asserted, so it only survives if it is on the
            // inline allowlist; anything else is stored as an
            // `application/octet-stream` attachment.
            let opts = PutOptions {
                attributes: self.content_type_attributes(stream.content_type.as_deref()),
                ..Default::default()
            };
            self.store
                .put_opts(&path, Bytes::from(buf).into(), opts)
                .await
                .map_err(|e| os_err("put", e))?;
            return Ok(sanitized);
        }

        // Streaming multipart: pump reader chunks into WriteMultipart. In
        // object_store 0.11, `WriteMultipart::write` is sync (it copies the
        // chunk into an internal buffer and spawns a part-upload task once a
        // chunk fills) and `wait_for_capacity`/`finish`/`abort` are async.
        use object_store::WriteMultipart;
        // Forward `content_type` here too (Fix A), through the same allowlist —
        // `put_multipart_opts` is the multipart equivalent of `put_opts` above;
        // plain `put_multipart` always uploads with empty attributes.
        let multipart_opts = PutMultipartOptions {
            attributes: self.content_type_attributes(stream.content_type.as_deref()),
            ..Default::default()
        };
        let upload = self
            .store
            .put_multipart_opts(&path, multipart_opts)
            .await
            .map_err(|e| os_err("put_multipart", e))?;
        let mut writer = WriteMultipart::new(upload);
        let mut chunk = vec![0u8; 8 * 1024 * 1024];
        loop {
            // Bound the number of in-flight part uploads (backpressure) AND
            // surface a failed part *early* — while we still own `writer` and
            // can abort. `wait_for_capacity` polls the spawned part tasks, so a
            // part error propagates here rather than getting buried until
            // `finish()` (which consumes the writer, leaving nothing to abort).
            if let Err(e) = writer.wait_for_capacity(MAX_CONCURRENT_PARTS).await {
                let _ = writer.abort().await;
                return Err(os_err("multipart part", e));
            }
            let n = match stream.reader.read(&mut chunk).await {
                Ok(n) => n,
                Err(e) => {
                    let _ = writer.abort().await;
                    return Err(Error::internal(format!(
                        "cloud storage: reading stream: {e}"
                    )));
                }
            };
            if n == 0 {
                break;
            }
            writer.write(&chunk[..n]);
        }
        // Drain all fully-buffered part uploads *before* `finish()`. `finish`
        // consumes `writer`, so a part that fails here can no longer be aborted
        // afterward — draining now lets us abort while we still own the writer.
        if let Err(e) = writer.wait_for_capacity(0).await {
            let _ = writer.abort().await;
            return Err(os_err("multipart drain", e));
        }
        // The drain above covers every fully-buffered part, but the final
        // sub-chunk-size remainder is flushed as a new part *inside* `finish()`
        // (which consumes the writer), so if that last part fails we cannot abort
        // it here — and a process crash can orphan a multipart upload at any point
        // regardless. Client-side abort is best-effort; operators MUST set an S3
        // `AbortIncompleteMultipartUpload` lifecycle rule as the backstop (this is
        // object_store's own recommended mitigation).
        writer
            .finish()
            .await
            .map_err(|e| os_err("multipart finish", e))?;
        Ok(sanitized)
    }

    async fn presigned_url(&self, key: &str, ttl: Duration) -> Result<Option<String>> {
        // Presigning requires a signer (S3); the in-memory/local backends have
        // none -> Ok(None). Sign for exactly the caller-requested TTL.
        let Some(signer) = &self.signer else {
            return Ok(None);
        };
        // `Signer::signed_url` takes `reqwest::Method` in object_store 0.11; no
        // `use` needed — `signer` is already the `dyn Signer` trait object.
        let url = signer
            .signed_url(reqwest::Method::GET, &self.path(key), ttl)
            .await
            .map_err(|e| os_err("signed_url", e))?;
        Ok(Some(url.to_string()))
    }
}

#[cfg(test)]
mod request_policy_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn defaults_are_bounded_for_request_handlers() {
        let p = RequestPolicy::default();
        // Unset: object_store's 30 s / 5 s apply and env settings survive.
        assert_eq!((p.timeout, p.connect_timeout), (None, None));
        assert!(p.client_config().is_empty());
        let rc = p.retry_config();
        assert_eq!(rc.max_retries, 3);
        assert_eq!(rc.retry_timeout, Duration::from_secs(20));
        assert!(rc.retry_timeout < Duration::from_secs(3 * 60));
        const { assert!(MAX_CONCURRENT_PARTS <= 4) };
    }

    #[test]
    fn builders_override_policy() {
        let b = CloudStorage::s3()
            .timeout(Duration::from_secs(7))
            .connect_timeout(Duration::from_secs(2))
            .retry(1, Duration::from_secs(4));
        assert_eq!(b.policy.timeout, Some(Duration::from_secs(7)));
        assert_eq!(b.policy.connect_timeout, Some(Duration::from_secs(2)));
        assert_eq!(b.policy.client_config().len(), 2);
        assert_eq!(
            (b.policy.max_retries, b.policy.retry_timeout),
            (1, Duration::from_secs(4))
        );
        let g = CloudStorage::gcs().retry(0, Duration::ZERO);
        assert_eq!(g.policy.max_retries, 0);
        let a = CloudStorage::azure().timeout(Duration::from_secs(9));
        assert_eq!(a.policy.timeout, Some(Duration::from_secs(9)));
        assert_eq!(CloudStorage::s3().policy, RequestPolicy::default());
    }
}
