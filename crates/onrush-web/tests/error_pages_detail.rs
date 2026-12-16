//! `detail` in error templates: the real error text, development only.
//!
//! Own integration binary: the template environment is process-global.

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    routing::get,
};
use onrush_core::{Config, Error, config::Environment};
use onrush_web::{Onrush, PolicyRouter};
use tower::ServiceExt;

async fn app(env: Environment) -> Router {
    let mut config = Config::for_test();
    config.environment = env;
    let onrush = Onrush::stateless(config).await.unwrap();
    let state = onrush.state().clone();
    let raw = Router::new().route(
        "/boom",
        get(|| async { Err::<&str, _>(Error::internal("SECRET_DB_DETAIL")) }),
    );
    onrush
        .final_router(PolicyRouter::browser(raw, state))
        .await
        .unwrap()
}

async fn body(app: &Router) -> (StatusCode, String) {
    let resp = app
        .clone()
        .oneshot(Request::get("/boom").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let b = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&b).into_owned())
}

#[tokio::test]
async fn detail_reaches_error_templates_only_in_development() {
    let dir = onrush_test::ScratchDir::new("error-pages-detail");
    std::fs::create_dir_all(dir.join("errors")).unwrap();
    std::fs::write(
        dir.join("errors/default.html"),
        "TDEF {{ status }}{% if detail %} DETAIL[{{ detail }}]{% endif %}",
    )
    .unwrap();
    onrush_view::templating::configure_dir(&dir);

    let dev = app(Environment::Development).await;
    let (s, b) = body(&dev).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        b.contains("DETAIL[") && b.contains("SECRET_DB_DETAIL"),
        "{b}"
    );

    let test = app(Environment::Test).await;
    let (s, b) = body(&test).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!b.contains("SECRET_DB_DETAIL"), "{b}");
}
