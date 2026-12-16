//! G-17 — the framework's own error/CSRF page copy is translated when an app
//! installs `ErrorPages::locale` (`onrush_i18n::error_pages_locale` does this
//! for real catalogs; here a tiny hand-rolled locale function stands in for one, so
//! this crate doesn't need a dev-dependency on `onrush-i18n`).
//!
//! Each test builds its own state with that function. It picks English or Polish
//! from the request signals.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use onrush_core::error::ValidationErrors;
use onrush_web::prelude::*;
use tower::ServiceExt;

fn polish_locale(head: &onrush_web::RequestHead) -> Option<onrush_web::error::ErrorLocale> {
    let signals = head.locale_signals();
    let wants_polish = signals
        .query
        .as_deref()
        .is_some_and(|q| q.contains("locale=pl"))
        || signals
            .cookie
            .as_deref()
            .is_some_and(|c| c.contains("locale=pl"))
        || signals
            .accept_language
            .as_deref()
            .is_some_and(|a| a.starts_with("pl"));
    if !wants_polish {
        return None;
    }
    Some(onrush_web::error::ErrorLocale::new("pl", |key| {
        Some(
            match key {
                "please_fix_the_following" => "Proszę popraw poniższe",
                "something_went_wrong" => "Coś poszło nie tak.",
                "csrf_invalid_or_missing" => "nieprawidłowy lub brakujący token CSRF",
                "form_body_too_large" => "treść formularza jest za duża",
                _ => return None,
            }
            .to_string(),
        )
    }))
}

async fn test_state() -> AppState {
    onrush_test::app_state()
        .build()
        .await
        .error_pages(onrush_web::error_pages::from_fn(|_, _| None).locale(polish_locale))
}

async fn body_of(resp: axum::response::Response) -> String {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn html_lang_and_copy_are_translated_when_the_locale_negotiates() {
    let state = test_state().await;

    async fn fails() -> Result<Response> {
        Err(onrush_core::Error::internal("db exploded"))
    }
    let app = Router::new()
        .route("/fails", get(fails))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/fails?locale=pl")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_of(resp).await;
    assert!(body.contains(r#"<html lang="pl">"#), "{body}");
    assert!(body.contains("Coś poszło nie tak."), "{body}");
    // The internal detail must still never leak, translated page or not.
    assert!(!body.contains("db exploded"), "{body}");
}

#[tokio::test]
async fn default_locale_is_english_without_a_locale_signal() {
    let state = test_state().await;

    async fn fails() -> Result<Response> {
        Err(onrush_core::Error::internal("db exploded"))
    }
    let app = Router::new()
        .route("/fails-en", get(fails))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/fails-en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_of(resp).await;
    assert!(body.contains(r#"<html lang="en">"#), "{body}");
    assert!(body.contains("Something went wrong on our end."), "{body}");
}

#[tokio::test]
async fn validation_page_heading_is_translated() {
    let state = test_state().await;

    async fn fails() -> Result<Response> {
        let mut errors = ValidationErrors::new();
        errors.add("title", "can't be blank");
        Err(onrush_core::Error::Validation(errors))
    }
    let app = Router::new()
        .route("/invalid", get(fails))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/invalid?locale=pl")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_of(resp).await;
    assert!(body.contains("Proszę popraw poniższe"), "{body}");
    assert!(body.contains("title"), "{body}"); // field names are app content, not translated
}

#[tokio::test]
async fn json_error_envelope_is_translated_too() {
    let state = test_state().await;

    async fn fails() -> Result<Response> {
        Err(onrush_core::Error::internal("db exploded"))
    }
    let app = Router::new()
        .route("/fails-json", get(fails))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/fails-json?locale=pl")
                .header(header::ACCEPT, "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_of(resp).await;
    // Pin the JSON envelope shape too — not just the translated phrase, which
    // would also appear (untranslatable evidence) if renegotiation regressed to
    // serving the HTML page instead.
    assert!(body.contains("\"error\""), "{body}");
    assert!(body.contains("Coś poszło nie tak."), "{body}");
}

fn form_post(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn csrf_rejection_message_is_translated_in_production() {
    let state = test_state().await;

    async fn create() -> Result<Response> {
        Ok((StatusCode::OK, "created").into_response())
    }
    let app = Router::new()
        .route("/things", post(create))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);

    let resp = app
        .oneshot(form_post("/things?locale=pl", "title=hi"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_of(resp).await;
    assert!(
        body.contains("nieprawidłowy lub brakujący token CSRF"),
        "{body}"
    );
    // Production stays terse — the dev diagnostic text must not leak here.
    assert!(!body.contains("_csrf_token"), "{body}");
}

#[tokio::test]
async fn payload_too_large_message_is_translated() {
    let state = test_state().await;

    async fn create() -> Result<Response> {
        Ok((StatusCode::OK, "created").into_response())
    }
    let app = Router::new()
        .route("/big", post(create))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);

    // Comfortably over MAX_FORM_BYTES.
    let oversized = "x".repeat(6 * 1024 * 1024);
    let resp = app
        .oneshot(form_post("/big?locale=pl", &oversized))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = body_of(resp).await;
    assert!(body.contains("treść formularza jest za duża"), "{body}");
    // The point of this variant existing: 413 now renders through the same
    // styled/localized ERROR_TEMPLATE as any other error, not a bare status-line
    // response — `<html lang="pl">` and the framework CSS only appear there.
    assert!(body.contains(r#"<html lang="pl">"#), "{body}");
    assert!(body.contains("413"), "{body}");
}

#[tokio::test]
async fn payload_too_large_json_envelope_carries_the_413_status() {
    let state = test_state().await;

    async fn create() -> Result<Response> {
        Ok((StatusCode::OK, "created").into_response())
    }
    let app = Router::new()
        .route("/big-json", post(create))
        .layer(from_fn_with_state(state.clone(), api_pipeline))
        .with_state(state);

    // `api_pipeline` only enforces CSRF (and so only buffers/caps the body) when a
    // session cookie is present — a cookie's mere presence is enough to require it,
    // no valid signature needed.
    let oversized = "x".repeat(6 * 1024 * 1024);
    let mut req = form_post("/big-json?locale=pl", &oversized);
    req.headers_mut().insert(
        header::COOKIE,
        format!("{}=anything", onrush_web::session::COOKIE_NAME)
            .parse()
            .unwrap(),
    );
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = body_of(resp).await;
    assert!(body.contains("\"error\""), "{body}");
    assert!(body.contains("treść formularza jest za duża"), "{body}");
}

/// `conn.t` reads two key spaces: a built-in key (`login_required`) and an app message by its
/// catalogue id (`clinic-greeting`, with `{ $name }` filled by `t_with`).
#[tokio::test]
async fn conn_t_resolves_built_in_keys_and_app_messages() {
    fn resolver(head: &onrush_web::RequestHead) -> Option<onrush_web::error::ErrorLocale> {
        let polish = head
            .locale_signals()
            .query
            .as_deref()
            .is_some_and(|q| q.contains("locale=pl"));
        let (tag, greeting) = if polish {
            ("pl", "Cześć, { $name }!")
        } else {
            ("en", "Hello, { $name }!")
        };
        Some(
            onrush_web::error::ErrorLocale::new(tag, move |key| {
                (polish && key == "login_required").then(|| "Zaloguj się".to_string())
            })
            .with_messages(move |id, args| {
                // An app message with the id of a built-in key never replaces the built-in text.
                if id == "login_required" {
                    return Some("app shadow".to_string());
                }
                (id == "clinic-greeting").then(|| {
                    let name = args
                        .iter()
                        .find(|(k, _)| *k == "name")
                        .map_or("", |(_, v)| v);
                    greeting.replace("{ $name }", name)
                })
            }),
        )
    }
    async fn words(conn: Conn) -> Result<Response> {
        Ok(Html(format!(
            "{} | {} | {}",
            conn.t("login_required"),
            conn.t_with("clinic-greeting", &[("name", "Ola")]),
            conn.t("clinic-typo"),
        ))
        .into_response())
    }
    let state = onrush_test::app_state()
        .build()
        .await
        .error_pages(onrush_web::error_pages::from_fn(|_, _| None).locale(resolver));
    let app = Router::new()
        .route("/words", get(words))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);
    let get = |uri: &'static str| {
        app.clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
    };
    let pl = body_of(get("/words?locale=pl").await.unwrap()).await;
    assert_eq!(pl, "Zaloguj się | Cześć, Ola! | clinic-typo");
    let en = body_of(get("/words").await.unwrap()).await;
    // The built-in key falls back to its English default, the app key to its English message,
    // and a key that is nowhere prints as it is.
    assert_eq!(
        en,
        "You must log in to access this page. | Hello, Ola! | clinic-typo"
    );
}
