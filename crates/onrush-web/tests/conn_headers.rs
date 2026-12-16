//! ADR 0036: a `Conn` reads the request headers, and resolves its locale through the
//! `ErrorPages::locale` of the app (here a small hand-written resolver: the real one is in
//! `onrush-admin/tests/i18n_chrome.rs`).

use axum::http::{Request, header};
use onrush_web::error::ErrorLocale;
use onrush_web::prelude::*;
use tower::ServiceExt;

async fn echo(conn: Conn) -> Result<Response> {
    let body = format!(
        "x={:?};al={:?};missing={:?};tag={};flash={};csv={}",
        conn.header("X-Thing"),
        conn.accept_language(),
        conn.header("x-missing"),
        conn.locale().tag(),
        conn.t_with("flash_created", &[("title", "Notiz")]),
        conn.t("download_csv"),
    );
    Ok(Html(body).into_response())
}

fn german(head: &onrush_web::RequestHead) -> Option<ErrorLocale> {
    let wants = head
        .locale_signals()
        .accept_language
        .is_some_and(|a| a.starts_with("de"));
    wants.then(|| {
        ErrorLocale::new("de", |key| match key {
            "flash_created" => Some("{title} gespeichert.".to_string()),
            _ => None,
        })
    })
}

async fn app() -> Router {
    let state = onrush_test::app_state()
        .build()
        .await
        .error_pages(onrush_web::error_pages::from_fn(|_, _| None).locale(german));
    Router::new()
        .route("/echo", get(echo))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state)
}

async fn body(app: Router, headers: &[(&str, &str)]) -> String {
    let mut req = Request::builder().uri("/echo");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = app
        .oneshot(req.body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn a_conn_reads_a_header_by_any_case_and_none_when_absent() {
    let text = body(
        app().await,
        &[("x-thing", "abc"), ("accept-language", "de-DE,de;q=0.8")],
    )
    .await;
    assert!(text.contains(r#"x=Some("abc")"#), "{text}");
    assert!(text.contains(r#"al=Some("de-DE,de;q=0.8")"#), "{text}");
    assert!(text.contains("missing=None"), "{text}");
}

#[tokio::test]
async fn the_locale_follows_accept_language_and_keeps_english_for_a_text_it_lacks() {
    let text = body(app().await, &[(header::ACCEPT_LANGUAGE.as_str(), "de")]).await;
    assert!(text.contains("tag=de"), "{text}");
    assert!(text.contains("flash=Notiz gespeichert."), "{text}");
    // The resolver has no `download_csv`: the English default stays.
    assert!(text.contains("csv=Download CSV"), "{text}");
}

#[tokio::test]
async fn without_a_matching_resolver_the_text_is_english() {
    let text = body(app().await, &[("accept-language", "fr")]).await;
    assert!(text.contains("tag=en"), "{text}");
    assert!(text.contains("flash=Notiz created."), "{text}");
}
