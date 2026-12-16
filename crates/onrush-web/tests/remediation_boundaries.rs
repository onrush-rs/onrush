use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{Request, StatusCode},
    response::IntoResponse,
    routing::{any, get, post},
};
use onrush_core::{Config, Environment, Error};
use onrush_web::{Onrush, PolicyRouter};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tower::ServiceExt;

fn config(strict: bool) -> Config {
    let mut c = Config::for_test();
    c.strict_pipeline = strict;
    c
}
async fn app(strict: bool) -> Onrush {
    Onrush::stateless(config(strict)).await.unwrap()
}

#[tokio::test]
async fn strict_rejects_opaque_composition_before_boot_or_handler_side_effects() {
    for status in [
        StatusCode::OK,
        StatusCode::NOT_FOUND,
        StatusCode::METHOD_NOT_ALLOWED,
    ] {
        let writes = Arc::new(AtomicUsize::new(0));
        let handler_writes = writes.clone();
        let boot_writes = writes.clone();
        let raw = Router::new()
            .nest(
                "/nested",
                Router::new().route(
                    "/write",
                    any(move || async move {
                        handler_writes.fetch_add(1, Ordering::SeqCst);
                        status
                    }),
                ),
            )
            .merge(Router::new().fallback(|| async { StatusCode::NOT_FOUND }));
        let outcome = app(true)
            .await
            .boot(move |_| {
                boot_writes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .final_router(raw)
            .await;
        assert!(outcome.is_err());
        assert_eq!(writes.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn certified_nested_routes_custom_verbs_and_fallbacks_execute() {
    let app = app(true).await;
    let state = app.state().clone();
    let api = PolicyRouter::api(
        Router::new()
            .route("/write", any(|| async { "ok" }))
            .fallback(|| async { "fallback" }),
        state,
    );
    let router = PolicyRouter::independently_authenticated(
        Router::new().route("/hook", post(|| async { "hook" })),
    )
    .nest("/api", api);
    let router = app.final_router(router).await.unwrap();
    for (verb, uri, expected) in [
        ("POST", "/hook", "hook"),
        ("PROPFIND", "/api/write", "ok"),
        ("POST", "/api/missing", "fallback"),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(verb)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(response.into_body(), 1024).await.unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn invalid_programmatic_keys_abort_before_boot_steps() {
    let mut c = config(false);
    c.environment = Environment::Production;
    c.secret_key_base = "short".into();
    // Stateless validates even before constructing its empty repository.
    assert!(Onrush::stateless(c).await.is_err());
    let mut c = config(false);
    c.environment = Environment::Production;
    c.secret_key_base = "8ebf2ea6e5df5598ea109cf83c48a8bbdc01440375e9a79b2fae17ab51349258d".into();
    c.secret_key_base_previous = Some("".into());
    assert!(Onrush::stateless(c).await.is_err());
}

#[tokio::test]
async fn apps_keep_error_detail_and_strictness_independent() {
    let mut dev = config(true);
    dev.environment = Environment::Development;
    let dev = Onrush::stateless(dev).await.unwrap();
    let raw = || {
        Router::new().route(
            "/boom",
            get(|| async { Error::internal("private-database-password").into_response() }),
        )
    };
    let dev_router = dev
        .final_router(PolicyRouter::independently_authenticated(raw()))
        .await
        .unwrap();
    let prod = app(false).await.final_router(raw()).await.unwrap();
    for _ in 0..2 {
        let response = dev_router
            .clone()
            .oneshot(Request::get("/boom").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = to_bytes(response.into_body(), 100_000).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("private-database-password"));
        let response = prod
            .clone()
            .oneshot(Request::get("/boom").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = to_bytes(response.into_body(), 100_000).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("private-database-password"));
    }
}

#[tokio::test]
async fn raw_streams_and_extractors_have_caps_and_group_upload_overrides() {
    let mut c = config(true);
    c.max_body_bytes = 4;
    let app = Onrush::stateless(c).await.unwrap();
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = writes.clone();
    let small = PolicyRouter::independently_authenticated(Router::new().route(
        "/raw",
        post(move |req: Request<Body>| {
            let observed = observed.clone();
            async move {
                observed.fetch_add(1, Ordering::SeqCst);
                match to_bytes(req.into_body(), usize::MAX).await {
                    Ok(_) => StatusCode::OK,
                    Err(_) => StatusCode::BAD_REQUEST,
                }
            }
        }),
    ));
    let large = PolicyRouter::independently_authenticated(
        Router::new().route("/upload", post(|_: Bytes| async { StatusCode::OK })),
    )
    .body_limit(16);
    let router = app.final_router(small.merge(large)).await.unwrap();
    let declared = Request::post("/raw")
        .header("content-length", "5")
        .body(Body::from("12345"))
        .unwrap();
    assert_eq!(
        router.clone().oneshot(declared).await.unwrap().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let chunks = tokio_stream::iter([
        Ok::<_, std::io::Error>(Bytes::from_static(b"123")),
        Ok(Bytes::from_static(b"456")),
    ]);
    assert_eq!(
        router
            .clone()
            .oneshot(
                Request::post("/raw")
                    .body(Body::from_stream(chunks))
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        router
            .oneshot(
                Request::post("/upload")
                    .header("content-length", "10")
                    .body(Body::from("1234567890"))
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn actual_serve_populates_real_peer_identity_and_ignores_forwarded_spoofing() {
    use axum::extract::ConnectInfo;
    use std::{
        net::{IpAddr, Ipv4Addr, SocketAddr},
        time::Duration,
    };
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = reservation.local_addr().unwrap();
    let mut c = config(true);
    c.bind_addr = address;
    let app = Onrush::stateless(c).await.unwrap();
    let limiter = onrush_web::RateLimit::new(1, Duration::from_secs(60));
    let raw = Router::new()
        .route("/ready", get(|| async { "ready" }))
        .route(
            "/peer",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.ip().to_string() })
                .layer(axum::middleware::from_fn_with_state(
                    limiter,
                    onrush_web::ratelimit::rate_limit_layer,
                )),
        );
    drop(reservation);
    let server = tokio::spawn(app.serve(PolicyRouter::independently_authenticated(raw)));
    let first = reqwest::Client::builder()
        .no_proxy()
        .local_address(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)))
        .build()
        .unwrap();
    let second = reqwest::Client::builder()
        .no_proxy()
        .local_address(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)))
        .build()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if first
                .get(format!("http://{address}/ready"))
                .send()
                .await
                .is_ok()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        first
            .get(format!("http://{address}/peer"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "127.0.0.1"
    );
    assert_eq!(
        second
            .get(format!("http://{address}/peer"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "127.0.0.2"
    );
    assert_eq!(
        first
            .get(format!("http://{address}/peer"))
            .header("x-forwarded-for", "198.51.100.100")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    server.abort();
}

#[tokio::test]
async fn centralized_session_loader_accepts_ring_and_rejects_removed_or_tampered_keys() {
    let app = app(false).await;
    let repo = app.repo().clone();
    let mut config = config(false);
    let old = config.secret_key_base.clone();
    config.secret_key_base = "fresh-signing-key-193d3d814d7f59d9e6c271be".into();
    config.secret_key_base_previous = Some(old.clone());
    let session = onrush_web::Session::empty();
    session.put("identity", "alice");
    let cookie = session.sign(&old);
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("cookie", format!("_rush_session={cookie}").parse().unwrap());
    let state = onrush_web::AppState::new(&config, repo.clone(), onrush_pubsub::PubSub::new());
    assert_eq!(
        onrush_web::middleware::session_from_state(&headers, &state)
            .get("identity")
            .as_deref(),
        Some("alice")
    );
    config.secret_key_base_previous = None;
    let state = onrush_web::AppState::new(&config, repo, onrush_pubsub::PubSub::new());
    assert!(
        onrush_web::middleware::session_from_state(&headers, &state)
            .get("identity")
            .is_none()
    );
    headers.insert(
        "cookie",
        format!("_rush_session={cookie}tamper").parse().unwrap(),
    );
    assert!(
        onrush_web::middleware::session_from_state(&headers, &state)
            .get("identity")
            .is_none()
    );
}

#[tokio::test]
async fn unmatched_urls_and_wrong_methods_get_the_negotiated_error_page() {
    let router = app(true)
        .await
        .final_router(PolicyRouter::independently_authenticated(
            Router::new().route("/only-get", get(|| async { "ok" })),
        ))
        .await
        .unwrap();
    let send = |method: &str, uri: &str, accept: &str| {
        let router = router.clone();
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("accept", accept)
            .body(Body::empty())
            .unwrap();
        async move {
            let resp = router.oneshot(req).await.unwrap();
            let status = resp.status();
            let allow = resp.headers().get("allow").cloned();
            let body = to_bytes(resp.into_body(), 100_000).await.unwrap();
            (status, allow, String::from_utf8_lossy(&body).to_string())
        }
    };
    let (status, _, body) = send("GET", "/prodcts/12", "text/html").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("404 Not Found"), "{body}");
    let (status, _, body) = send("GET", "/prodcts/12", "application/json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("\"error\""), "{body}");
    let (status, allow, body) = send("POST", "/only-get", "text/html").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(allow.is_some());
    assert!(body.contains("405 Method Not Allowed"), "{body}");
}
