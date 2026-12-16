use axum::{Router, body::Body, http::Request, routing::get};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn representative_access_logs_and_config_debug_do_not_disclose_tokens_or_credentials() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let mut config = onrush_core::Config::for_test();
    config.secret_key_base = "LOG-SECRET-SENTINEL-3838a3838a3838a".into();
    config.secret_key_base_previous = Some("LOG-PREVIOUS-SENTINEL-929299292929".into());
    config.database_url = "postgres://log-user:LOG-DB-PASSWORD-SENTINEL@localhost/app".into();
    tracing::info!(config = ?config, "configuration");
    let router = onrush_web::Onrush::harden(
        Router::new().route("/reset/{token}", get(|| async { "ok" })),
        1024,
    );
    for path in [
        "/reset/RESET-TOKEN-SENTINEL",
        "/unknown/RESET-TOKEN-SENTINEL?token=QUERY-TOKEN-SENTINEL",
    ] {
        router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
    }
    let logs = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("/reset/{token}"));
    assert!(logs.contains("(fallback)"));
    for secret in [
        "LOG-SECRET-SENTINEL",
        "LOG-PREVIOUS-SENTINEL",
        "LOG-DB-PASSWORD-SENTINEL",
        "RESET-TOKEN-SENTINEL",
        "QUERY-TOKEN-SENTINEL",
    ] {
        assert!(!logs.contains(secret), "log disclosed a sentinel");
    }
}
