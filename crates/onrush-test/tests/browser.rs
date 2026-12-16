use std::time::Duration;

use axum::{Router, routing::get};
use onrush_test::TestClient;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

#[tokio::test]
async fn parallel_servers_have_separate_loopback_ports_and_stop() {
    let client = TestClient::new(Router::new().route("/", get(|| async { "ready" })), ());
    let server = client.serve_browser().await.unwrap();
    let other = client.serve_browser().await.unwrap();
    assert_ne!(server.url(), other.url());
    assert!(server.url().starts_with("http://127.0.0.1:"));
    let addr = server.url().strip_prefix("http://").unwrap().to_string();
    let mut stream = TcpStream::connect(&addr).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.ends_with("ready"), "{response}");
    server.shutdown().await.unwrap();
    assert!(TcpStream::connect(&addr).await.is_err());
    let addr = other.url().strip_prefix("http://").unwrap().to_string();
    drop(other);
    tokio::time::timeout(Duration::from_secs(2), async {
        while TcpStream::connect(&addr).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn runner_receives_origin_and_reports_failures_and_timeouts() {
    use tokio::process::Command;
    let server = TestClient::new(Router::new(), ())
        .serve_browser()
        .await
        .unwrap();
    let mut check = Command::new("sh");
    check.args([
        "-c",
        r#"test "$ONRUSH_TEST_URL" = "$1""#,
        "check",
        server.url(),
    ]);
    server.run(check, Duration::from_secs(5)).await.unwrap();
    assert!(
        server
            .run(Command::new("false"), Duration::from_secs(5))
            .await
            .is_err()
    );
    let mut wait = Command::new("sleep");
    wait.arg("10");
    let err = server
        .run(wait, Duration::from_millis(25))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_app_sees_the_actual_listener_origin_during_boot() {
    use onrush_web::{Onrush, PolicyRouter};
    let mut origin = String::new();
    let server = onrush_test::BrowserServer::start(onrush_core::Config::for_test(), |config| {
        assert_ne!(config.bind_addr.port(), 0);
        assert_eq!(config.host, format!("http://{}", config.bind_addr));
        origin.clone_from(&config.host);
        async move {
            let repo = onrush_orm::Repo::builder()
                .connect(&config.database_url)
                .await?;
            let app = Onrush::new(config, repo);
            let routes = PolicyRouter::browser(Router::new(), app.state().clone());
            Ok((app, routes))
        }
    })
    .await
    .unwrap();
    assert_eq!(server.url(), origin);
    server.shutdown().await.unwrap();
}
