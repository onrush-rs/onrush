//! Integration tests for onrush-i18n: catalog loading, lookup/fallback,
//! negotiation, and the axum `Translator` extractor.

use std::path::PathBuf;

use axum::body::Body;
use axum::extract::FromRequestParts;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Extension, Router};
use onrush_i18n::{Args, I18n, Locale, Translator, fluent_bundle::FluentValue, langid};
use tower::ServiceExt; // for `oneshot`

fn locales_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/locales")
}

fn load() -> I18n {
    I18n::from_dir(locales_dir(), langid!("en-US")).expect("catalog loads")
}

/// Fluent wraps interpolated `{ $var }` values in Unicode bidi isolation marks
/// (U+2068 … U+2069). Strip them so assertions can match plain text.
fn strip_isolates(s: &str) -> String {
    s.chars()
        .filter(|c| *c != '\u{2068}' && *c != '\u{2069}')
        .collect()
}

#[test]
fn loads_from_dir_and_lists_locales() {
    let i18n = load();
    let mut available: Vec<String> = i18n.available().iter().map(|l| l.to_string()).collect();
    available.sort();
    assert_eq!(available, vec!["en-US".to_string(), "pl".to_string()]);
}

#[test]
fn translates_per_locale() {
    let i18n = load();
    assert_eq!(i18n.t(&langid!("en-US"), "farewell"), "Goodbye");
    assert_eq!(i18n.t(&langid!("pl"), "farewell"), "Do widzenia");
}

#[test]
fn t_args_interpolates() {
    let i18n = load();
    let mut args = Args::new();
    args.insert("name".into(), FluentValue::from("Ada"));

    let en = strip_isolates(&i18n.t_args(&langid!("en-US"), "greeting", &args));
    assert_eq!(en, "Hello, Ada!");

    let pl = strip_isolates(&i18n.t_args(&langid!("pl"), "greeting", &args));
    assert_eq!(pl, "Cześć, Ada!");
}

#[test]
fn missing_key_falls_back_to_the_key() {
    let i18n = load();
    assert_eq!(
        i18n.t(&langid!("en-US"), "does.not.exist"),
        "does.not.exist"
    );
    let args = Args::new();
    assert_eq!(
        i18n.t_args(&langid!("pl"), "nope", &args),
        "nope",
        "missing key with args still returns the key"
    );
}

#[test]
fn negotiate_picks_best_available() {
    let i18n = load();
    // pl is listed first and is available.
    assert_eq!(i18n.negotiate("pl,en;q=0.8"), langid!("pl"));
    // pl-PL matches loaded `pl` by primary subtag.
    assert_eq!(i18n.negotiate("pl-PL"), langid!("pl"));
    // Unavailable language ⇒ default.
    assert_eq!(i18n.negotiate("de,fr;q=0.5"), langid!("en-US"));
    // Empty / wildcard ⇒ default.
    assert_eq!(i18n.negotiate("*"), langid!("en-US"));
}

#[test]
fn negotiate_follows_q_weights() {
    let i18n = load();
    // The weight wins over the order of the header.
    assert_eq!(i18n.negotiate("en;q=0.1, pl;q=0.9"), langid!("pl"));
    // `q=0` is "not acceptable".
    assert_eq!(i18n.negotiate("pl;q=0, de"), langid!("en-US"));
    // Equal weights keep the order; a broken weight counts as 1.
    assert_eq!(i18n.negotiate("pl, en-US"), langid!("pl"));
    assert_eq!(i18n.negotiate("en-US;q=0.5, pl;q=zz"), langid!("pl"));
    // Garbage and a huge header neither panic nor match.
    assert_eq!(i18n.negotiate(";;;,,,=q;q=;\u{0}"), langid!("en-US"));
    assert_eq!(
        i18n.negotiate(&"xx-YY;q=0.5,".repeat(10_000)),
        langid!("en-US")
    );
}

// ---- extractor tests ----

async fn handler(t: Translator) -> impl IntoResponse {
    let mut args = Args::new();
    args.insert("name".into(), FluentValue::from("Ada"));
    let body = strip_isolates(&t.t_args("greeting", &args));
    // Prefix with the resolved locale so tests can assert both.
    format!("{}|{}", t.lang(), body)
}

fn app() -> Router {
    let i18n = load().shared();
    Router::new()
        .route("/", get(handler))
        .layer(Extension(i18n))
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn extractor_resolves_from_query_param() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/?locale=pl")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_string(resp).await, "pl|Cześć, Ada!");
}

#[tokio::test]
async fn extractor_resolves_from_cookie() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/")
                .header("cookie", "session=abc; locale=pl; theme=dark")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(body_string(resp).await, "pl|Cześć, Ada!");
}

/// HTTP/2 may split the cookies of one request over several `cookie` fields.
#[tokio::test]
async fn extractor_reads_a_locale_cookie_in_a_second_cookie_header() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/")
                .header("cookie", "session=abc")
                .header("cookie", "locale=pl")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(body_string(resp).await, "pl|Cześć, Ada!");
}

#[tokio::test]
async fn extractor_resolves_from_accept_language() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/")
                .header("accept-language", "pl,en;q=0.8")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(body_string(resp).await, "pl|Cześć, Ada!");
}

#[tokio::test]
async fn extractor_query_beats_cookie_and_header() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/?locale=en-US")
                .header("cookie", "locale=pl")
                .header("accept-language", "pl")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(body_string(resp).await, "en-US|Hello, Ada!");
}

#[tokio::test]
async fn extractor_falls_back_to_default() {
    let resp = app()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(body_string(resp).await, "en-US|Hello, Ada!");
}

#[tokio::test]
async fn missing_extension_yields_clear_error() {
    // No `.layer(Extension(...))` installed.
    let app = Router::new().route("/", get(handler));
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_string(resp).await;
    assert!(body.contains("onrush-i18n"), "got: {body}");
    assert!(body.contains(".layer"), "got: {body}");
}

#[tokio::test]
async fn locale_extractor_resolves_language() {
    async fn loc_handler(Locale(lang): Locale) -> String {
        lang.to_string()
    }
    let i18n = load().shared();
    let app = Router::new()
        .route("/", get(loc_handler))
        .layer(Extension(i18n));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/?locale=pl")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(body_string(resp).await, "pl");
}

// Confirm `Translator: FromRequestParts` is generic over arbitrary state.
#[allow(dead_code)]
fn assert_generic_over_state<S: Send + Sync>() {
    fn is_extractor<S: Send + Sync, T: FromRequestParts<S>>() {}
    is_extractor::<S, Translator>();
    is_extractor::<S, Locale>();
}
