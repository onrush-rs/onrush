//! Request timeout (30 s by default, opt-out): per policy group, negotiated 503, streaming unaffected.

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::IntoResponse,
    response::Response,
    routing::get,
};
use onrush_core::Config;
use onrush_web::{Onrush, PolicyRouter};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const D: Duration = Duration::from_millis(150);

async fn slow() -> &'static str {
    tokio::time::sleep(Duration::from_millis(700)).await;
    "done"
}

async fn sse() -> Response {
    // Headers are returned at once; the body keeps going for longer than the limit.
    use tokio_stream::StreamExt;
    let stream = tokio_stream::iter(0..3).then(|_| async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok::<_, std::io::Error>(axum::body::Bytes::from("data: x\n\n"))
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn ws_handler(ws: axum::extract::ws::WebSocketUpgrade) -> Response {
    use axum::extract::ws::Message;
    ws.on_upgrade(|mut socket| async move {
        // Talk well past the limit: a delayed server push, then echo.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = socket.send(Message::Text("late-push".into())).await;
        while let Some(Ok(msg)) = socket.recv().await {
            if let Message::Text(t) = msg {
                let _ = socket.send(Message::Text(t)).await;
            }
        }
    })
}

fn routes() -> Router<onrush_web::AppState> {
    Router::new()
        .route("/slow", get(slow))
        .route("/sse", get(sse))
        .route("/ws", get(ws_handler))
}

async fn app(
    group: impl FnOnce(PolicyRouter) -> PolicyRouter,
    default: Option<Duration>,
) -> Router {
    let mut onrush = Onrush::stateless(Config::for_test()).await.unwrap();
    if default.is_some() {
        onrush = onrush.request_timeout(default);
    }
    onrush
        .final_router(group(PolicyRouter::independently_authenticated(routes())))
        .await
        .unwrap()
}

async fn get_(
    app: &Router,
    uri: &str,
    accept: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header(header::ACCEPT, accept)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (parts, body) = resp.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    (
        parts.status,
        parts.headers,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

#[tokio::test]
async fn a_slow_handler_gets_a_html_503_with_retry_after() {
    let app = app(|g| g.timeout(D), None).await;
    let (status, headers, body) = get_(&app, "/slow", "text/html").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[header::RETRY_AFTER], "1");
    assert!(body.contains("<html"), "{body}");
}

#[tokio::test]
async fn a_slow_handler_gets_a_json_503_with_retry_after() {
    let app = app(|g| g.timeout(D), None).await;
    let (status, headers, body) = get_(&app, "/slow", "application/json").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[header::RETRY_AFTER], "1");
    assert!(!body.contains("<html"), "{body}");
    assert!(body.trim_start().starts_with('{'), "{body}");
}

#[tokio::test]
async fn the_app_default_applies_and_no_timeout_exempts_a_group() {
    let limited = app(|g| g, Some(D)).await;
    assert_eq!(
        get_(&limited, "/slow", "text/html").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let exempt = app(PolicyRouter::no_timeout, Some(D)).await;
    let (status, _, body) = get_(&exempt, "/slow", "text/html").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "done"));
}

#[tokio::test]
async fn a_group_timeout_overrides_the_app_default() {
    let app = app(|g| g.timeout(Duration::from_secs(5)), Some(D)).await;
    assert_eq!(get_(&app, "/slow", "text/html").await.0, StatusCode::OK);
}

#[tokio::test]
async fn the_default_is_thirty_seconds_so_a_slow_handler_still_passes() {
    // 30 s cannot be waited out here; `app.rs` pins that an unset app resolves to
    // `DEFAULT_REQUEST_TIMEOUT`. This pins that the default does not cut short a
    // handler well inside it, and that the opt-out works end to end.
    assert_eq!(
        onrush_web::timeout::DEFAULT_REQUEST_TIMEOUT,
        Duration::from_secs(30)
    );
    let app = app(|g| g, None).await;
    assert_eq!(get_(&app, "/slow", "text/html").await.0, StatusCode::OK);
}

#[tokio::test]
async fn request_timeout_none_opts_out_of_the_default() {
    let onrush = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .request_timeout(None);
    let app = onrush
        .final_router(PolicyRouter::independently_authenticated(routes()))
        .await
        .unwrap();
    assert_eq!(get_(&app, "/slow", "text/html").await.0, StatusCode::OK);
}

#[tokio::test]
async fn sse_with_headers_sent_is_unaffected() {
    let app = app(|g| g.timeout(D), None).await;
    let (status, _, body) = get_(&app, "/sse", "text/event-stream").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.matches("data: x").count(), 3);
}

fn masked_text_frame(payload: &[u8]) -> Vec<u8> {
    let mask = [1u8, 2, 3, 4];
    let mut f = vec![0x81, 0x80 | payload.len() as u8];
    f.extend_from_slice(&mask);
    f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    f
}

async fn read_text_frame(s: &mut tokio::net::TcpStream) -> String {
    let mut h = [0u8; 2];
    s.read_exact(&mut h).await.unwrap();
    assert_eq!(h[0] & 0x0f, 1, "text opcode, got {:#x}", h[0]);
    let mut p = vec![0u8; (h[1] & 0x7f) as usize];
    s.read_exact(&mut p).await.unwrap();
    String::from_utf8(p).unwrap()
}

#[tokio::test]
async fn a_real_websocket_survives_past_the_timeout() {
    let app = app(|g| g.timeout(D), None).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    let t0 = std::time::Instant::now();
    assert_eq!(read_text_frame(&mut s).await, "late-push");
    tokio::time::sleep(Duration::from_millis(300)).await;
    s.write_all(&masked_text_frame(b"hello")).await.unwrap();
    assert_eq!(read_text_frame(&mut s).await, "hello");
    assert!(t0.elapsed() > D * 4);
}

#[tokio::test]
async fn a_handler_layer_can_opt_out() {
    let routes = Router::new()
        .route("/slow", get(slow))
        .layer(axum::middleware::from_fn(onrush_web::timeout::disarm));
    let onrush = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .request_timeout(Some(D));
    let app = onrush
        .final_router(PolicyRouter::independently_authenticated(routes))
        .await
        .unwrap();
    assert_eq!(get_(&app, "/slow", "text/html").await.0, StatusCode::OK);
}

#[tokio::test]
async fn the_exempt_extractor_opts_a_route_out_before_its_body_is_read() {
    async fn slow_upload(_: onrush_web::timeout::Exempt) -> &'static str {
        tokio::time::sleep(Duration::from_millis(700)).await;
        "stored"
    }
    let routes = Router::new()
        .route("/upload", get(slow_upload))
        .route("/slow", get(slow));
    let onrush = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .request_timeout(Some(D));
    let app = onrush
        .final_router(PolicyRouter::independently_authenticated(routes))
        .await
        .unwrap();
    assert_eq!(get_(&app, "/upload", "text/html").await.0, StatusCode::OK);
    // A neighbouring route in the same group still gets the timeout.
    assert_eq!(
        get_(&app, "/slow", "text/html").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

// ---- policy-group defaults, last-call-wins, zero, nesting, error kind ----

async fn pipeline_app(group: PolicyRouter, onrush: Onrush) -> Router {
    onrush.final_router(group).await.unwrap()
}

async fn api_group(timeout: Duration) -> Router {
    let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
    let state = onrush.state().clone();
    pipeline_app(PolicyRouter::api(routes(), state).timeout(timeout), onrush).await
}

async fn raw_get(
    app: &Router,
    uri: &str,
    accept: Option<&str>,
    extra: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut req = Request::builder().uri(uri);
    if let Some(a) = accept {
        req = req.header(header::ACCEPT, a);
    }
    for (k, v) in extra {
        req = req.header(*k, *v);
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = resp.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    (
        parts.status,
        parts.headers,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

#[tokio::test]
async fn an_api_group_times_out_in_json_without_or_with_a_wildcard_accept() {
    let app = api_group(D).await;
    for accept in [None, Some("*/*")] {
        let (status, headers, body) = raw_get(&app, "/slow", accept, &[]).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{accept:?}");
        assert_eq!(headers[header::RETRY_AFTER], "1");
        assert_eq!(headers[header::CONTENT_TYPE], "application/json", "{body}");
        assert!(body.trim_start().starts_with('{'), "{body}");
    }
    // An explicit HTML Accept still wins.
    let (_, _, body) = raw_get(&app, "/slow", Some("text/html"), &[]).await;
    assert!(body.contains("<html"), "{body}");
}

#[tokio::test]
async fn a_browser_group_still_times_out_in_html_and_htmx_gets_the_fragment() {
    let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
    let state = onrush.state().clone();
    let app = pipeline_app(PolicyRouter::browser(routes(), state).timeout(D), onrush).await;
    let (status, _, body) = raw_get(&app, "/slow", None, &[]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("<html"), "{body}");
    let (status, h, body) =
        raw_get(&app, "/slow", Some("text/html"), &[("HX-Request", "true")]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!body.contains("<html"), "{body}");
    assert_eq!(h["hx-retarget"], "#rush-flash");
}

#[tokio::test]
async fn an_api_group_answers_a_declared_oversize_413_in_json_too() {
    let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
    let state = onrush.state().clone();
    let app = pipeline_app(PolicyRouter::api(routes(), state).body_limit(4), onrush).await;
    let (status, headers, body) = raw_get(&app, "/slow", None, &[("content-length", "100")]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(headers[header::CONTENT_TYPE], "application/json", "{body}");
}

#[tokio::test]
async fn the_last_body_limit_call_on_a_group_wins() {
    let oversize = |status: StatusCode| status == StatusCode::PAYLOAD_TOO_LARGE;
    for (first, last, refused) in [(4, 1000, false), (1000, 4, true)] {
        let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
        let state = onrush.state().clone();
        let group = PolicyRouter::api(routes(), state)
            .body_limit(first)
            .body_limit(last);
        let app = pipeline_app(group, onrush).await;
        let (status, _, body) = raw_get(&app, "/slow", None, &[("content-length", "100")]).await;
        assert_eq!(
            oversize(status),
            refused,
            "{first} then {last}: {status} {body}"
        );
    }
}

#[tokio::test]
async fn the_last_timeout_call_on_a_group_wins() {
    let a = app(|g| g.timeout(D).timeout(Duration::from_secs(5)), None).await;
    assert_eq!(get_(&a, "/slow", "text/html").await.0, StatusCode::OK);
    let b = app(|g| g.timeout(Duration::from_secs(5)).timeout(D), None).await;
    assert_eq!(
        get_(&b, "/slow", "text/html").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let c = app(|g| g.no_timeout().timeout(D), None).await;
    assert_eq!(
        get_(&c, "/slow", "text/html").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let d = app(|g| g.timeout(D).no_timeout(), None).await;
    assert_eq!(get_(&d, "/slow", "text/html").await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_zero_duration_means_no_timeout() {
    let a = app(|g| g.timeout(Duration::ZERO), Some(D)).await;
    assert_eq!(get_(&a, "/slow", "text/html").await.0, StatusCode::OK);
    let onrush = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .request_timeout(Some(Duration::ZERO));
    let b = onrush
        .final_router(PolicyRouter::independently_authenticated(routes()))
        .await
        .unwrap();
    assert_eq!(get_(&b, "/slow", "text/html").await.0, StatusCode::OK);
}

fn slow_at(path: &'static str) -> Router<onrush_web::AppState> {
    Router::new().route(path, get(slow))
}

fn three_groups() -> [PolicyRouter; 3] {
    [
        PolicyRouter::independently_authenticated(slow_at("/a")).timeout(Duration::from_secs(5)),
        PolicyRouter::independently_authenticated(slow_at("/b")),
        PolicyRouter::independently_authenticated(slow_at("/c")).no_timeout(),
    ]
}

async fn assert_groups(app: &Router, prefix: &str) {
    let get = |p: &str| format!("{prefix}{p}");
    assert_eq!(get_(app, &get("/a"), "text/html").await.0, StatusCode::OK);
    assert_eq!(
        get_(app, &get("/b"), "text/html").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(get_(app, &get("/c"), "text/html").await.0, StatusCode::OK);
}

#[tokio::test]
async fn merged_groups_keep_their_own_setting() {
    let [a, b, c] = three_groups();
    let onrush = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .request_timeout(Some(D));
    let app = onrush.final_router(a.merge(b).merge(c)).await.unwrap();
    assert_groups(&app, "").await;
}

#[tokio::test]
async fn nested_groups_keep_their_own_setting_in_both_directions() {
    let [a, b, c] = three_groups();
    let onrush = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .request_timeout(Some(D));
    // Outer default group nests the specific ones, and the other way round.
    let outer =
        PolicyRouter::independently_authenticated(Router::new()).nest("/x", a.merge(b).merge(c));
    let app = onrush.final_router(outer).await.unwrap();
    assert_groups(&app, "/x").await;

    let [a, b, c] = three_groups();
    let onrush = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .request_timeout(Some(D));
    let outer = a.nest("/y", b.nest("/z", c));
    let app = onrush.final_router(outer).await.unwrap();
    assert_eq!(get_(&app, "/a", "text/html").await.0, StatusCode::OK);
    assert_eq!(
        get_(&app, "/y/b", "text/html").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(get_(&app, "/y/z/c", "text/html").await.0, StatusCode::OK);
}

#[tokio::test]
async fn the_timeout_error_page_sees_kind_timeout() {
    use onrush_web::error_pages;
    let onrush = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .error_pages(error_pages::from_fn(|_, page| {
            Some((StatusCode::OK, format!("KIND={}", page.kind.as_str())).into_response())
        }));
    let app = onrush
        .final_router(PolicyRouter::independently_authenticated(routes()).timeout(D))
        .await
        .unwrap();
    let (status, headers, body) = get_(&app, "/slow", "text/html").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[header::RETRY_AFTER], "1");
    assert_eq!(body, "KIND=timeout");
}
