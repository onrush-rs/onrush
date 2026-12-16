//! Multipart uploads through the real pipeline: the `FormData` extractor, CSRF
//! over multipart bodies, the composable size limits, filename sanitization, and
//! the blessed validate-text-and-file-together pattern — all driven the way a
//! browser drives them (form GET, cookie, token, multipart POST).

use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{Request, StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use onrush_core::error::ValidationErrors;
use onrush_core::{Config, Error};
use onrush_orm::resource::Resource;
use onrush_view::form::{Field, Form};
use onrush_web::middleware::browser_pipeline;
use onrush_web::session::COOKIE_NAME;
use onrush_web::{
    AppState, FormData, Onrush, Params, Session, UploadLimits, page_template, redirect_with_flash,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// Fixture app: a Post with a required title (changeset) and a required avatar
// (handler) — the canonical upload-create shape.
// ---------------------------------------------------------------------------

#[derive(toasty::Model, onrush_orm::Resource)]
struct Post {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    title: String,
}

/// Removes a temp directory when dropped, so a panicking assertion still cleans up.
struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let dir = onrush_test::unique_temp_dir(&format!("uploads-{label}"));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Eight bytes of PNG magic — enough for `is_image()` to recognize the content.
const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// The one page template this binary renders through — a shell-extending page whose
/// whole body is the form. `templating::configure_dir` is process-global and first
/// call wins, hence the `OnceLock`.
fn engine_dir() -> &'static PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("uploads-tpl").remove_at_exit();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("new.html"),
            r#"{% extends "onrush:layout" %}{% block content %}{{ form }}{% endblock %}"#,
        )
        .unwrap();
        onrush_view::templating::configure_dir(&dir);
        dir
    })
}

fn render_new_form(session: &Session, params: &BTreeMap<String, String>) -> Response {
    render_form_with(session, params, &ValidationErrors::new())
}

fn render_form_with(
    session: &Session,
    params: &BTreeMap<String, String>,
    errors: &ValidationErrors,
) -> Response {
    engine_dir();
    let form = Form::new("/posts")
        .csrf(session.csrf_token())
        .multipart(true)
        .field(
            Field::text("title")
                .label("Title")
                .value_from(params)
                .errors(errors.get("title")),
        )
        .field(
            Field::file("avatar")
                .label("Avatar")
                .accept("image/*")
                .errors(errors.get("avatar")),
        )
        .submit("Create");
    // `Form` hands back a `SafeHtml` (finished, already-escaped HTML), which the
    // template prints with a plain `{{ form }}`.
    page_template(
        session,
        "new.html",
        onrush_view::minijinja::context! {
            title => "New post",
            form => form,
        },
    )
}

async fn new_post(session: Session) -> Response {
    render_new_form(&session, &BTreeMap::new())
}

type BoxedHandlerFuture = std::pin::Pin<Box<dyn Future<Output = Result<Response, Error>> + Send>>;

/// The blessed pattern: text fields through the changeset, the file checked in
/// the handler, one re-render carrying both error sets, and persistence keyed by
/// record id — never by the client's filename.
fn create_post(
    uploads: PathBuf,
) -> impl Fn(State<AppState>, Session, FormData) -> BoxedHandlerFuture + Clone {
    move |State(state), session, form| {
        let uploads = uploads.clone();
        Box::pin(async move {
            // 1. Validate the text fields via the changeset — without inserting yet.
            let mut errors = Post::changeset(&form.params).errors().clone();

            // 2. Validate the file in the handler — files aren't changeset columns.
            let avatar = form.file("avatar");
            match avatar {
                None => {
                    errors.add("avatar", "can't be blank");
                }
                Some(file) if !file.is_image() => {
                    errors.add("avatar", "must be a PNG, JPEG, GIF, or WebP image");
                }
                _ => {}
            }

            // 3. One re-render with both error sets.
            if !errors.is_empty() {
                return Ok(render_form_with(&session, &form.params, &errors));
            }

            // 4. All valid: insert, then persist under a name *we* choose.
            let post: Post = state.repo().create::<Post>(&form.params).await?;
            let avatar = avatar.expect("validated above");
            avatar
                .persist_as(uploads.join(format!("{}.img", post.id)))
                .await?;
            Ok(redirect_with_flash(
                &session,
                &format!("/posts/{}", post.id),
                onrush_web::Flash::Success,
                "Created!",
            ))
        })
    }
}

fn router(state: &AppState, uploads: PathBuf) -> axum::Router {
    axum::Router::new()
        .route("/posts/new", get(new_post))
        .route("/posts", post(create_post(uploads)))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state.clone())
}

async fn test_state() -> AppState {
    onrush_test::app_state().register::<Post>().build().await
}

/// A signed session cookie plus its CSRF token, built the way the pipeline would.
fn session_and_token() -> (String, String) {
    let session = Session::empty();
    let token = session.csrf_token();
    let signed = session.sign(Config::for_test().secret_key_base.as_str());
    (format!("{COOKIE_NAME}={signed}"), token)
}

/// Hand-encode a multipart body: text fields, then `(field, filename, content
/// type, bytes)` files.
fn multipart_body(
    boundary: &str,
    fields: &[(&str, &str)],
    files: &[(&str, &str, &str, &[u8])],
) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    for (name, filename, content_type, bytes) in files {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; \
                 filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

fn multipart_post(
    path: &str,
    cookie: Option<&str>,
    fields: &[(&str, &str)],
    files: &[(&str, &str, &str, &[u8])],
) -> Request<Body> {
    let boundary = "rush-upload-test-boundary";
    let mut builder = Request::builder().method("POST").uri(path).header(
        header::CONTENT_TYPE,
        format!("multipart/form-data; boundary={boundary}"),
    );
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    builder
        .body(Body::from(multipart_body(boundary, fields, files)))
        .unwrap()
}

async fn body_of(resp: Response) -> String {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

// ---------------------------------------------------------------------------
// The form
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_upload_form_is_automatically_multipart_and_csrf_protected() {
    let dir = TempDir::new("form");
    let state = test_state().await;
    let resp = router(&state, dir.0.clone())
        .oneshot(
            Request::builder()
                .uri("/posts/new")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_of(resp).await;
    // The form sets `.multipart(true)` explicitly, so it carries the file enctype.
    assert!(html.contains("enctype=\"multipart/form-data\""));
    assert!(html.contains("type=\"file\""));
    assert!(html.contains("accept=\"image/*\""));
    // The CSRF hidden field rides inside the multipart form like any other.
    assert!(html.contains("name=\"_csrf_token\""));
}

// ---------------------------------------------------------------------------
// The happy path
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_valid_multipart_create_persists_the_file_keyed_by_record_id() {
    let dir = TempDir::new("happy");
    let state = test_state().await;
    let app = router(&state, dir.0.clone());
    let (cookie, token) = session_and_token();

    let mut png = PNG.to_vec();
    png.extend_from_slice(b"rest-of-image");
    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("_csrf_token", &token), ("title", "Hello uploads")],
            &[("avatar", "cat.png", "image/png", &png)],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp.headers()[header::LOCATION].to_str().unwrap();
    let id = location.rsplit('/').next().unwrap();

    // The file landed under the app-chosen name, contents intact.
    let path = dir.0.join(format!("{id}.img"));
    assert_eq!(std::fs::read(&path).unwrap(), png);
    // The client's filename was never used for the path.
    assert!(!dir.0.join("cat.png").exists());
}

// ---------------------------------------------------------------------------
// CSRF over multipart
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_multipart_post_without_a_token_is_403_and_persists_nothing() {
    let dir = TempDir::new("no-csrf");
    let state = test_state().await;
    let app = router(&state, dir.0.clone());
    let (cookie, _token) = session_and_token();

    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("title", "Sneaky")],
            &[("avatar", "cat.png", "image/png", PNG)],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    // The handler never ran: no file was written.
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[tokio::test]
async fn a_multipart_post_with_a_forged_token_is_403() {
    let dir = TempDir::new("forged-csrf");
    let state = test_state().await;
    let app = router(&state, dir.0.clone());
    let (cookie, _token) = session_and_token();

    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("_csrf_token", "forged"), ("title", "Sneaky")],
            &[("avatar", "cat.png", "image/png", PNG)],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_multipart_post_may_send_the_token_in_the_header_instead() {
    // htmx/fetch-style: X-CSRF-Token on a multipart POST is accepted without the
    // hidden field — and the body is then not inspected at all.
    let dir = TempDir::new("header-csrf");
    let state = test_state().await;
    let app = router(&state, dir.0.clone());
    let (cookie, token) = session_and_token();

    let mut req = multipart_post(
        "/posts",
        Some(&cookie),
        &[("title", "Via header")],
        &[("avatar", "cat.png", "image/png", PNG)],
    );
    req.headers_mut()
        .insert("x-csrf-token", token.parse().unwrap());
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
}

// ---------------------------------------------------------------------------
// Validation interplay: both error sets in one re-render
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_title_and_missing_file_re_render_with_both_error_sets() {
    let dir = TempDir::new("both-errors");
    let state = test_state().await;
    let app = router(&state, dir.0.clone());
    let (cookie, token) = session_and_token();

    // An unselected <input type="file"> arrives as an empty filename with zero
    // bytes — which FormData treats as "no file", not as a file.
    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("_csrf_token", &token), ("title", "")],
            &[("avatar", "", "application/octet-stream", b"")],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_of(resp).await;
    // The changeset's error and the handler's file error render side by side.
    assert!(html.contains("can't be blank"), "{html}");
    assert!(html.contains("field--error"), "{html}");
    let avatar_error_count = html.matches("can't be blank").count();
    assert_eq!(avatar_error_count, 2, "title AND avatar errors: {html}");
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[tokio::test]
async fn a_non_image_upload_is_rejected_by_the_handler_with_fields_kept() {
    let dir = TempDir::new("not-image");
    let state = test_state().await;
    let app = router(&state, dir.0.clone());
    let (cookie, token) = session_and_token();

    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("_csrf_token", &token), ("title", "Kept title")],
            // The client *claims* image/png; the bytes say otherwise.
            &[(
                "avatar",
                "innocent.png",
                "image/png",
                b"#!/bin/sh\nrm -rf /",
            )],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_of(resp).await;
    assert!(
        html.contains("must be a PNG, JPEG, GIF, or WebP image"),
        "{html}"
    );
    // The re-render kept what the user typed (value_from).
    assert!(html.contains("Kept title"), "{html}");
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
}

// ---------------------------------------------------------------------------
// Limits — per-file, total, and the app-wide body cap
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_file_over_the_per_file_limit_is_413() {
    let dir = TempDir::new("per-file");
    let state = test_state().await;
    let app =
        router(&state, dir.0.clone()).layer(axum::Extension(UploadLimits::new().per_file(64)));
    let (cookie, token) = session_and_token();

    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("_csrf_token", &token), ("title", "Big")],
            &[("avatar", "big.png", "image/png", &[0u8; 200])],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = body_of(resp).await;
    assert!(body.contains("limit: 64 bytes"), "{body}");
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[tokio::test]
async fn files_over_the_total_limit_together_are_413() {
    let dir = TempDir::new("total");
    let state = test_state().await;
    // Each file fits per-file; together they blow the total.
    let app = router(&state, dir.0.clone()).layer(axum::Extension(
        UploadLimits::new().per_file(300).total(400),
    ));
    let (cookie, token) = session_and_token();

    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("_csrf_token", &token), ("title", "Two")],
            &[
                ("avatar", "a.png", "image/png", &[0u8; 250]),
                ("avatar", "b.png", "image/png", &[0u8; 250]),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = body_of(resp).await;
    assert!(body.contains("limit: 400 bytes"), "{body}");
}

#[tokio::test]
async fn a_text_field_over_the_per_text_field_limit_is_413() {
    // A hostile client sending one giant text field must be rejected as soon as
    // it crosses the cap — not after being buffered whole in memory.
    let dir = TempDir::new("per-text-field");
    let state = test_state().await;
    let app = router(&state, dir.0.clone())
        .layer(axum::Extension(UploadLimits::new().per_text_field(64)));
    let (cookie, token) = session_and_token();

    let huge_title = "x".repeat(200); // well over the 64-byte cap
    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("_csrf_token", &token), ("title", &huge_title)],
            &[("avatar", "cat.png", "image/png", PNG)],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = body_of(resp).await;
    assert!(body.contains("limit: 64 bytes"), "{body}");
    // Rejected before the handler ran: nothing was persisted.
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[tokio::test]
async fn a_text_field_within_the_per_text_field_limit_still_works() {
    let dir = TempDir::new("per-text-field-ok");
    let state = test_state().await;
    let app = router(&state, dir.0.clone())
        .layer(axum::Extension(UploadLimits::new().per_text_field(64)));
    let (cookie, token) = session_and_token();

    let ok_title = "x".repeat(50); // comfortably under the 64-byte cap
    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("_csrf_token", &token), ("title", &ok_title)],
            &[("avatar", "cat.png", "image/png", PNG)],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_multipart_body_over_the_app_wide_cap_is_413_at_the_pipeline() {
    // `Onrush::harden`'s DefaultBodyLimit is the outer wall: the CSRF middleware
    // streams multipart bodies under that same limit, so an oversized upload is
    // rejected the moment the limited stream trips — never buffered whole first.
    let dir = TempDir::new("body-cap");
    let state = test_state().await;
    let app = Onrush::harden(router(&state, dir.0.clone()), 1024);
    let (cookie, token) = session_and_token();

    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("_csrf_token", &token), ("title", "Huge")],
            &[("avatar", "huge.png", "image/png", &[0u8; 4096])],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

// ---------------------------------------------------------------------------
// The streaming CSRF scan: flat memory, exact replay, early stop
// ---------------------------------------------------------------------------

/// The CSRF middleware's in-memory retention threshold (mirrors the private
/// `CSRF_SCAN_SPILL_BYTES` in `onrush_web::middleware`): bodies retained past
/// this spill to the spool dir. Tests below sit on either side of it.
const CSRF_SPILL: usize = 256 * 1024;

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A pipeline-wrapped route that hashes the **raw** request body — proving the
/// replayed body is byte-identical (boundaries, ordering, everything), not just
/// multipart-equivalent.
fn raw_hash_router(state: &AppState) -> axum::Router {
    axum::Router::new()
        .route(
            "/hash",
            post(|req: Request<Body>| async move {
                let bytes = to_bytes(req.into_body(), usize::MAX).await.unwrap();
                format!("{}:{}", bytes.len(), sha256_hex(&bytes))
            }),
        )
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state.clone())
}

#[tokio::test]
async fn a_token_first_small_form_never_touches_the_spool() {
    // The everyday case: hidden token first, small body — the scan ends within
    // the first part and retention stays in memory, so the spool dir (created
    // only on spill) must never even come into existence.
    let dir = TempDir::new("csrf-no-spool");
    let spool = dir.0.join("spool");
    let state = test_state().await;
    let app = router(&state, dir.0.join("uploads")).layer(axum::Extension(
        UploadLimits::new().with_spool_dir(spool.clone()),
    ));
    let (cookie, token) = session_and_token();

    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("_csrf_token", &token), ("title", "Small")],
            &[("avatar", "cat.png", "image/png", PNG)],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(
        !spool.exists(),
        "a small scan must not create the spool dir"
    );
}

#[tokio::test]
async fn a_token_first_upload_past_the_spill_threshold_replays_byte_identical() {
    // Larger than the CSRF scan's spill threshold (but under the extractor's
    // 1 MiB spool threshold, so any spilling is the middleware's): the retained
    // prefix goes to disk, and the handler's real FormData extractor must still
    // see the exact file bytes and text fields.
    let dir = TempDir::new("csrf-spill");
    let spool = dir.0.join("spool");
    let state = test_state().await;

    let mut payload = PNG.to_vec();
    payload.extend((0..CSRF_SPILL + 150_000).map(|i| (i % 251) as u8));
    let expected = format!("{}:{}", payload.len(), sha256_hex(&payload));

    let app = axum::Router::new()
        .route(
            "/echo",
            post(|form: FormData| async move {
                let f = form.file("avatar").expect("file field");
                let bytes = f.read().await.unwrap();
                format!(
                    "{}:{}:{}",
                    bytes.len(),
                    sha256_hex(&bytes),
                    form.get("title").unwrap_or("")
                )
            }),
        )
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state.clone())
        .layer(axum::Extension(
            UploadLimits::new().with_spool_dir(spool.clone()),
        ));
    let (cookie, token) = session_and_token();

    let resp = app
        .oneshot(multipart_post(
            "/echo",
            Some(&cookie),
            &[("_csrf_token", &token), ("title", "big-ok")],
            &[("avatar", "big.bin", "application/octet-stream", &payload)],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_of(resp).await;
    assert_eq!(body, format!("{expected}:big-ok"), "replay must be exact");
    // The spill path really ran (the dir is created only when spilling), and
    // the RAII temp file is gone once the body has been consumed.
    assert!(
        spool.exists(),
        "the scan should have spilled to the spool dir"
    );
    assert_eq!(
        std::fs::read_dir(&spool).unwrap().count(),
        0,
        "spool temp files must be unlinked after the request"
    );
}

#[tokio::test]
async fn a_token_after_a_large_file_still_verifies_via_the_spill_path() {
    // Worst case: the token field comes AFTER a large file part, so the scan
    // must walk the whole file — retention spills to disk instead of RAM — and
    // the handler must still receive the byte-identical raw body.
    let dir = TempDir::new("csrf-token-last");
    let spool = dir.0.join("spool");
    let state = test_state().await;
    let app = raw_hash_router(&state).layer(axum::Extension(
        UploadLimits::new().with_spool_dir(spool.clone()),
    ));
    let (cookie, token) = session_and_token();

    // Hand-build the body so the file part precedes the token field.
    let boundary = "rush-token-last-boundary";
    let file_bytes: Vec<u8> = (0..CSRF_SPILL + 200_000).map(|i| (i % 249) as u8).collect();
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"f\"; \
             filename=\"big.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&file_bytes);
    body.extend_from_slice(
        format!(
            "\r\n--{boundary}\r\nContent-Disposition: form-data; \
             name=\"_csrf_token\"\r\n\r\n{token}\r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );
    let expected = format!("{}:{}", body.len(), sha256_hex(&body));

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/hash")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header(header::COOKIE, &cookie)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_of(resp).await, expected, "replay must be exact");
    assert!(spool.exists(), "walking the file should have spilled");
    assert_eq!(
        std::fs::read_dir(&spool).unwrap().count(),
        0,
        "spool temp files must be unlinked after the request"
    );
}

#[tokio::test]
async fn the_scan_stops_at_the_token_and_the_rest_streams_straight_through() {
    // A token-first body delivered as many frames: the scanner has its answer
    // after the first frame, so the pump must stop retaining — the spool dir is
    // never created even though the body far exceeds the spill threshold — and
    // every remaining frame must still reach the handler untouched.
    let dir = TempDir::new("csrf-early-stop");
    let spool = dir.0.join("spool");
    let state = test_state().await;
    let app = raw_hash_router(&state).layer(axum::Extension(
        UploadLimits::new().with_spool_dir(spool.clone()),
    ));
    let (cookie, token) = session_and_token();

    let boundary = "rush-early-stop-boundary";
    // Frame 0 carries the complete token field plus the next part's headers,
    // so the scanner can finish on it alone.
    let mut frames: Vec<Vec<u8>> = vec![
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; \
             name=\"_csrf_token\"\r\n\r\n{token}\r\n--{boundary}\r\n\
             Content-Disposition: form-data; name=\"f\"; filename=\"big.bin\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes(),
    ];
    // ~800 KiB of file data in 8 KiB frames — far past the spill threshold.
    for i in 0..100u32 {
        frames.push(vec![(i % 251) as u8; 8 * 1024]);
    }
    frames.push(format!("\r\n--{boundary}--\r\n").into_bytes());

    let whole: Vec<u8> = frames.iter().flatten().copied().collect();
    assert!(
        whole.len() > CSRF_SPILL,
        "test body must exceed the threshold"
    );
    let expected = format!("{}:{}", whole.len(), sha256_hex(&whole));

    let stream = tokio_stream::iter(
        frames
            .into_iter()
            .map(|f| Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(f))),
    );
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/hash")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header(header::COOKIE, &cookie)
                .body(Body::from_stream(stream))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_of(resp).await, expected, "replay must be exact");
    assert!(
        !spool.exists(),
        "early-stop must keep retention in memory: the spool dir was created"
    );
}

#[tokio::test]
async fn a_valid_header_token_on_a_body_over_the_cap_skips_the_scan_entirely() {
    // The X-CSRF-Token fast path must never touch the body: with a body far
    // over `harden`'s cap and a handler that ignores the body, only a scan (or
    // buffer) of the body could produce a 413 — so a 200 proves the fast path.
    let state = test_state().await;
    let inner = axum::Router::new()
        .route("/bodyless", post(|| async { "ok" }))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state.clone());
    let app = Onrush::harden(inner, 1024);
    let (cookie, token) = session_and_token();

    let mut req = multipart_post(
        "/bodyless",
        Some(&cookie),
        &[("title", "huge")],
        &[(
            "f",
            "big.bin",
            "application/octet-stream",
            &[7u8; 64 * 1024],
        )],
    );
    req.headers_mut()
        .insert("x-csrf-token", token.parse().unwrap());
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_of(resp).await, "ok");
}

#[tokio::test]
async fn garbage_with_a_multipart_content_type_is_400() {
    let dir = TempDir::new("csrf-malformed");
    let state = test_state().await;
    let app = router(&state, dir.0.clone());
    let (cookie, _token) = session_and_token();

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/posts")
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=nope")
                .header(header::COOKIE, &cookie)
                .body(Body::from("this is not multipart at all"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    // Nothing was persisted and nothing leaked.
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[tokio::test]
async fn a_multi_megabyte_csrf_token_field_fails_closed_without_buffering() {
    // A hostile client sends a huge "_csrf_token" text field. The scanner must
    // not buffer it (the old `field.text()` would have, bounded only by the
    // body cap) — it stops at the 4 KiB token cap and fails closed as
    // malformed multipart, quickly, with the handler never running.
    let dir = TempDir::new("csrf-huge-token");
    let state = test_state().await;
    // Raise the outer wall so the token cap — not DefaultBodyLimit — is what
    // rejects (the branch's raised-cap deployment scenario).
    let app = Onrush::harden(router(&state, dir.0.clone()), 8 * 1024 * 1024);
    let (cookie, _token) = session_and_token();

    let huge_token = "a".repeat(3 * 1024 * 1024); // ~3 MiB "token"
    let started = std::time::Instant::now();
    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("_csrf_token", &huge_token), ("title", "Sneaky")],
            &[],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the capped read must reject promptly, not hang: {:?}",
        started.elapsed()
    );
    // The handler never ran: nothing persisted.
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[tokio::test]
async fn a_rejected_token_less_body_cleans_up_its_spool_file() {
    // A token-less body larger than the spill threshold: the scan walks (and
    // spools) the whole body before concluding "no token" — the 403 path must
    // then drop the RAII spool temp file, leaving nothing on disk.
    let dir = TempDir::new("csrf-403-cleanup");
    let spool = dir.0.join("spool");
    let state = test_state().await;
    let app = router(&state, dir.0.join("uploads")).layer(axum::Extension(
        UploadLimits::new().with_spool_dir(spool.clone()),
    ));
    let (cookie, _token) = session_and_token();

    let big = vec![7u8; CSRF_SPILL + 150_000];
    let resp = app
        .oneshot(multipart_post(
            "/posts",
            Some(&cookie),
            &[("title", "no token here")],
            &[("avatar", "big.bin", "application/octet-stream", &big)],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(
        spool.exists(),
        "walking a token-less body past the threshold should have spilled"
    );
    assert_eq!(
        std::fs::read_dir(&spool).unwrap().count(),
        0,
        "the 403 path must unlink the spool temp file"
    );
}

// ---------------------------------------------------------------------------
// Filename sanitization end to end
// ---------------------------------------------------------------------------

#[tokio::test]
async fn traversal_filenames_cannot_escape_the_upload_directory() {
    let outer = TempDir::new("traversal-outer");
    let uploads = outer.0.join("uploads");
    std::fs::create_dir_all(&uploads).unwrap();

    // A route that (unwisely but conveniently) persists under the client's
    // filename — `persist_to` must still confine it to the directory.
    let uploads_for_handler = uploads.clone();
    let app = axum::Router::new().route(
        "/stash",
        post(move |form: FormData| {
            let uploads = uploads_for_handler.clone();
            async move {
                let file = form.file("f").expect("file field present");
                let path = file.persist_to(&uploads).await.unwrap();
                path.display().to_string().into_response()
            }
        }),
    );

    let resp = app
        .oneshot(multipart_post(
            "/stash",
            None,
            &[],
            &[("f", "../../../evil.sh", "text/x-sh", b"#!/bin/sh")],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let path = PathBuf::from(body_of(resp).await);
    // Confined: written as `evil.sh` inside the uploads dir, nowhere else.
    assert_eq!(path, uploads.join("evil.sh"));
    assert!(path.exists());
    assert!(!outer.0.join("evil.sh").exists());
}

// ---------------------------------------------------------------------------
// Extractor cross-compatibility (url-encoded keeps working; no silent surprises)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn urlencoded_posts_still_reach_form_data_handlers() {
    // FormData accepts a url-encoded body transparently (no files) — so the same
    // create handler serves a form that doesn't (yet) have a file input. Here the
    // text fields validate but the required file is absent, so it re-renders.
    let dir = TempDir::new("urlencoded");
    let state = test_state().await;
    let app = router(&state, dir.0.clone());
    let (cookie, token) = session_and_token();

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/posts")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, &cookie)
                .body(Body::from(format!("title=No+file+yet&_csrf_token={token}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_of(resp).await;
    assert!(html.contains("can't be blank"), "{html}"); // the avatar
    assert!(html.contains("No file yet"), "{html}"); // title kept
}

#[tokio::test]
async fn params_on_a_multipart_post_yields_the_text_fields() {
    // `Params` parses multipart text fields into the same map (files are dropped
    // — with a development warning — since only `FormData` exposes them). This is
    // what keeps `_method` overrides and text-only handlers working when a form
    // gains a file input.
    let state = test_state().await;
    let app = axum::Router::new()
        .route(
            "/echo",
            post(|Params(params): Params| async move {
                params
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            }),
        )
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);
    let (cookie, token) = session_and_token();

    let resp = app
        .oneshot(multipart_post(
            "/echo",
            Some(&cookie),
            &[("_csrf_token", &token), ("title", "text came through")],
            &[("avatar", "cat.png", "image/png", PNG)],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_of(resp).await;
    assert!(body.contains("title=text came through"), "{body}");
    // The file's bytes are not in the params map.
    assert!(!body.contains("avatar="), "{body}");
}

#[tokio::test]
async fn form_data_on_a_non_form_content_type_is_415_with_guidance() {
    let app = axum::Router::new().route("/upload", post(|_form: FormData| async { "unreachable" }));
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let body = body_of(resp).await;
    assert!(body.contains("Unsupported form encoding"), "{body}");
}

#[tokio::test]
async fn an_empty_named_file_is_kept_but_an_unselected_input_is_not() {
    // A real (named) zero-byte file is a legitimate upload; an unselected input
    // (empty filename AND empty bytes) is "no file".
    let app = axum::Router::new().route(
        "/probe",
        post(|form: FormData| async move {
            format!(
                "files={} empty_named={:?}",
                form.files.len(),
                form.file("real")
                    .map(|f| (f.filename().to_string(), f.size()))
            )
        }),
    );
    let resp = app
        .oneshot(multipart_post(
            "/probe",
            None,
            &[],
            &[
                ("real", "empty.txt", "text/plain", b""),
                ("unselected", "", "application/octet-stream", b""),
            ],
        ))
        .await
        .unwrap();
    let body = body_of(resp).await;
    assert!(
        body.contains("files=1") && body.contains("(\"empty.txt\", 0)"),
        "{body}"
    );
}
