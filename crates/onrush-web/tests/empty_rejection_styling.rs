use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    routing::get,
};
use onrush_core::Config;
use onrush_web::{Onrush, PolicyRouter};
use tower::ServiceExt;

async fn call(
    app: Router,
    method: &str,
    uri: &str,
    accept: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(a) = accept {
        req = req.header(header::ACCEPT, a);
    }
    let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let (parts, body) = resp.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    (
        parts.status,
        parts.headers,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

#[tokio::test]
async fn browser_404_and_405_are_styled_and_keep_security_headers() {
    let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
    let state = onrush.state().clone();
    let raw = Router::new()
        .route("/only-get", axum::routing::post(|| async { "ok" }))
        .route(
            "/gone",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    [("hx-trigger", "item-gone"), ("cache-control", "no-store")],
                )
            }),
        );
    let app = onrush
        .final_router(PolicyRouter::browser(raw, state))
        .await
        .unwrap();

    let (s, h, b) = call(app.clone(), "GET", "/nope", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(h["x-frame-options"], "DENY");
    assert!(h.contains_key("referrer-policy"));
    assert!(h.contains_key("x-request-id"));
    assert!(
        b.contains("404 Not Found") && b.contains("Page not found."),
        "{b}"
    );

    let (s, h, b) = call(app.clone(), "GET", "/only-get", None).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    assert!(h.contains_key(header::ALLOW));
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(b.contains("Method not allowed."), "{b}");
    assert!(!b.contains("bad request"), "{b}");

    let (s, h, _) = call(app, "GET", "/gone", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(h["hx-trigger"], "item-gone");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
}

#[tokio::test]
async fn api_pipeline_empty_404_and_405_default_to_json() {
    let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
    let state = onrush.state().clone();
    let raw = Router::new()
        .route("/api/thing", get(|| async { "ok" }))
        .route("/api/gone", get(|| async { StatusCode::NOT_FOUND }));
    let app = onrush
        .final_router(PolicyRouter::api(raw, state))
        .await
        .unwrap();
    for (method, uri, status) in [
        ("POST", "/api/thing", StatusCode::METHOD_NOT_ALLOWED),
        ("GET", "/api/gone", StatusCode::NOT_FOUND),
        ("GET", "/api/missing", StatusCode::NOT_FOUND),
    ] {
        for accept in [None, Some("*/*")] {
            let (s, h, b) = call(app.clone(), method, uri, accept).await;
            assert_eq!(s, status, "{uri}");
            assert_eq!(h[header::CONTENT_TYPE], "application/json", "{uri} {b}");
            assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "{uri}");
            assert!(b.starts_with("{\"code\":"), "{b}");
        }
    }
}

/// A path that no route matches is answered by one group. The order of `merge` must not
/// decide the format: a router with a browser group answers in front of an API-only one.
#[tokio::test]
async fn unmatched_path_in_merged_groups_is_html_whatever_the_merge_order() {
    for api_last in [true, false] {
        let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
        let state = onrush.state().clone();
        let browser = PolicyRouter::browser(
            Router::new().route("/page", get(|| async { "ok" })),
            state.clone(),
        );
        let api = PolicyRouter::api(
            Router::new().route("/api/thing", get(|| async { "ok" })),
            state,
        );
        let merged = if api_last {
            browser.merge(api)
        } else {
            api.merge(browser)
        };
        let app = onrush.final_router(merged).await.unwrap();

        let (s, _, b) = call(app.clone(), "GET", "/nope", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert!(b.contains("<html"), "api_last={api_last}: {b}");
        let (_, _, b) = call(app, "GET", "/nope", Some("application/json")).await;
        assert!(b.contains("\"code\""), "api_last={api_last}: {b}");
    }
}

/// Every shape of `merge`: the fallback of a group with a browser (or independent) group wins
/// over an API-only one at any depth and in any order; API-only routers stay JSON; a route's own
/// 405 keeps the format of its group; an app's own `.fallback(..)` wins whatever the order.
#[tokio::test]
async fn merged_fallback_matrix() {
    fn browser(state: &onrush_web::AppState) -> PolicyRouter {
        PolicyRouter::browser(
            Router::new().route("/page", get(|| async { "ok" })),
            state.clone(),
        )
    }
    fn api(state: &onrush_web::AppState, at: &str) -> PolicyRouter {
        PolicyRouter::api(
            Router::new().route(at, get(|| async { "ok" })),
            state.clone(),
        )
    }
    fn independent() -> PolicyRouter {
        PolicyRouter::independently_authenticated(
            Router::new().route("/mcp", get(|| async { "ok" })),
        )
    }
    type Shape = fn(&onrush_web::AppState) -> PolicyRouter;
    let html_shapes: [(&str, Shape); 7] = [
        ("browser+api", |s| browser(s).merge(api(s, "/api/a"))),
        ("api+browser", |s| api(s, "/api/a").merge(browser(s))),
        ("api+independent", |s| api(s, "/api/a").merge(independent())),
        ("api+(browser+api)", |s| {
            api(s, "/api/a").merge(browser(s).merge(api(s, "/api/b")))
        }),
        ("(api+api)+browser", |s| {
            api(s, "/api/a").merge(api(s, "/api/b")).merge(browser(s))
        }),
        ("(browser+api)+api", |s| {
            browser(s).merge(api(s, "/api/a")).merge(api(s, "/api/b"))
        }),
        ("browser+api+independent", |s| {
            browser(s).merge(api(s, "/api/a")).merge(independent())
        }),
    ];
    for (name, shape) in html_shapes {
        let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
        let state = onrush.state().clone();
        let app = onrush.final_router(shape(&state)).await.unwrap();
        // An unmatched path, also one under the API prefix, gets the HTML page without `Accept`.
        for uri in ["/nope", "/api/nope"] {
            let (s, h, b) = call(app.clone(), "GET", uri, None).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{name} {uri}");
            assert!(b.contains("<html"), "{name} {uri}: {b}");
            assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "{name}");
            let (_, h, b) = call(app.clone(), "GET", uri, Some("application/json")).await;
            assert_eq!(h[header::CONTENT_TYPE], "application/json", "{name} {uri}");
            assert!(b.starts_with("{\"code\":"), "{name} {uri}: {b}");
        }
        // The 405 of an API route stays JSON: the route's own group answers it.
        let (s, h, b) = call(app.clone(), "POST", "/api/a", None).await;
        assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED, "{name}");
        assert_eq!(h[header::CONTENT_TYPE], "application/json", "{name} {b}");
    }

    // Only API groups: JSON, whatever the shape.
    let json_shapes: [(&str, Shape); 2] = [
        ("api", |s| api(s, "/api/a")),
        ("api+api", |s| api(s, "/api/a").merge(api(s, "/api/b"))),
    ];
    for (name, shape) in json_shapes {
        let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
        let state = onrush.state().clone();
        let app = onrush.final_router(shape(&state)).await.unwrap();
        let (s, h, b) = call(app, "GET", "/nope", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{name}");
        assert_eq!(h[header::CONTENT_TYPE], "application/json", "{name} {b}");
    }

    // An app's own fallback in an API group wins in either order (axum keeps a custom one).
    for api_last in [true, false] {
        let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
        let state = onrush.state().clone();
        let custom = PolicyRouter::api(
            Router::new()
                .route("/api/a", get(|| async { "ok" }))
                .fallback(|| async { (StatusCode::NOT_FOUND, "my own fallback") }),
            state.clone(),
        );
        let merged = if api_last {
            browser(&state).merge(custom)
        } else {
            custom.merge(browser(&state))
        };
        let app = onrush.final_router(merged).await.unwrap();
        let (s, _, b) = call(app, "GET", "/nope", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert!(b.contains("my own fallback"), "api_last={api_last}: {b}");
    }
}
