use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode},
    response::IntoResponse,
    routing::get,
};
use onrush_core::Config;
use onrush_web::{Onrush, StaticCache, StaticPage, static_cache};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tower::ServiceExt;

async fn response(
    router: &Router,
    uri: &str,
    header: Option<(&str, &str)>,
) -> axum::response::Response {
    let mut request = Request::get(uri);
    if let Some((name, value)) = header {
        request = request.header(name, value);
    }
    router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn identity_and_variant_headers_bypass_lookup_and_storage_in_final_stack() {
    let cache = StaticCache::in_memory();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let raw = Router::new()
        .route(
            "/page",
            get(move |headers: HeaderMap| {
                let seen = seen.clone();
                async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    let body = headers
                        .iter()
                        .map(|(name, value)| format!("{name}={}", value.to_str().unwrap_or("")))
                        .collect::<Vec<_>>()
                        .join(";");
                    StaticPage::new(body)
                }
            }),
        )
        .layer(axum::middleware::from_fn_with_state(
            cache.clone(),
            static_cache,
        ));
    let router = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .final_router(raw)
        .await
        .unwrap();
    assert_eq!(
        response(&router, "/page", None).await.headers()["x-rush-cache"],
        "MISS"
    );
    for header in [
        ("cookie", "alice=1"),
        ("cookie", "bob=2"),
        ("authorization", "Bearer test-token"),
        ("accept-language", "fr"),
        ("hx-request", "true"),
        ("accept", "application/json"),
        ("x-custom-variant", "secret"),
    ] {
        let response = response(&router, "/page", Some(header)).await;
        assert!(response.headers().get("x-rush-cache").is_none());
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains(header.1));
    }
    assert_eq!(
        response(&router, "/page", None).await.headers()["x-rush-cache"],
        "HIT"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn response_vetoes_are_preserved_and_nonce_markup_is_never_cached() {
    let cache = StaticCache::in_memory();
    let raw = Router::new()
        .route(
            "/{kind}",
            get(
                |axum::extract::Path(kind): axum::extract::Path<String>,
                 axum::Extension(nonce): axum::Extension<onrush_web::CspNonce>| async move {
                    let mut response = StaticPage::new(nonce.0).into_response();
                    match kind.as_str() {
                        "private" => {
                            response
                                .headers_mut()
                                .insert("cache-control", "private, max-age=60".parse().unwrap());
                        }
                        "nostore" => {
                            response
                                .headers_mut()
                                .insert("cache-control", "no-store".parse().unwrap());
                        }
                        "vary" => {
                            response
                                .headers_mut()
                                .insert("vary", "Accept-Language".parse().unwrap());
                        }
                        "star" => {
                            response.headers_mut().insert("vary", "*".parse().unwrap());
                        }
                        _ => {
                            response
                                .extensions_mut()
                                .insert(onrush_web::CspNonceApplied);
                        }
                    }
                    response
                },
            ),
        )
        .layer(axum::middleware::from_fn_with_state(
            cache.clone(),
            static_cache,
        ));
    let router = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .manage(onrush_web::CspPolicy::new(|nonce| {
            format!("script-src 'nonce-{nonce}'")
        }))
        .final_router(raw)
        .await
        .unwrap();
    for kind in ["private", "nostore", "vary", "star", "nonce"] {
        let first = response(&router, &format!("/{kind}"), None).await;
        assert!(first.headers().get("x-rush-cache").is_none());
        if kind == "nonce" {
            let csp = first.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .to_string();
            let nonce = to_bytes(first.into_body(), 1024).await.unwrap();
            assert!(csp.contains(std::str::from_utf8(&nonce).unwrap()));
        } else {
            assert!(
                first.headers().get("cache-control").is_some()
                    || first.headers().get("vary").is_some()
            );
        }
    }
    assert_eq!(cache.len(), 0);
}

#[tokio::test]
async fn unique_query_keys_obey_entry_byte_and_expiry_budgets() {
    let cache = StaticCache::bounded(None, 4, 1024, 2);
    let raw = Router::new()
        .route(
            "/page",
            get(|| async { StaticPage::new("x".repeat(128)).max_age(Duration::from_millis(25)) }),
        )
        .layer(axum::middleware::from_fn_with_state(
            cache.clone(),
            static_cache,
        ));
    let router = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .final_router(raw)
        .await
        .unwrap();
    for i in 0..100 {
        assert_eq!(
            response(&router, &format!("/page?key={i}"), None)
                .await
                .status(),
            StatusCode::OK
        );
        assert!(cache.len() <= 4);
        assert!(cache.retained_bytes() <= 1024);
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(cache.len(), 0);
}

#[tokio::test]
async fn concurrent_cache_misses_have_bounded_admission() {
    let cache = StaticCache::bounded(None, 4, 1024, 1);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let raw = Router::new()
        .route(
            "/page",
            get({
                let entered = entered.clone();
                let release = release.clone();
                move || {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        StaticPage::new("ok")
                    }
                }
            }),
        )
        .layer(axum::middleware::from_fn_with_state(cache, static_cache));
    let router = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .final_router(raw)
        .await
        .unwrap();
    let first = {
        let router = router.clone();
        tokio::spawn(async move { response(&router, "/page?a=1", None).await })
    };
    entered.notified().await;
    assert_eq!(
        response(&router, "/page?a=2", None).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    release.notify_one();
    assert_eq!(first.await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn absolute_uri_authorities_do_not_share_entries_and_conflicts_bypass() {
    let cache = StaticCache::in_memory();
    let raw = Router::new()
        .route(
            "/page",
            get(|uri: axum::http::Uri| async move { StaticPage::new(uri.to_string()) }),
        )
        .layer(axum::middleware::from_fn_with_state(cache, static_cache));
    let router = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .final_router(raw)
        .await
        .unwrap();
    for uri in ["https://a.example/page", "https://b.example/page"] {
        let response = response(&router, uri, None).await;
        assert_eq!(response.headers()["x-rush-cache"], "MISS");
        assert_eq!(to_bytes(response.into_body(), 4096).await.unwrap(), uri);
    }
    assert!(
        response(
            &router,
            "https://a.example/page",
            Some(("host", "b.example"))
        )
        .await
        .headers()
        .get("x-rush-cache")
        .is_none()
    );
}

#[tokio::test]
async fn disk_exports_and_expired_one_use_entries_are_reclaimed_within_budgets() {
    let dir =
        std::env::temp_dir().join(format!("onrush-cache-remediation-{}", uuid::Uuid::new_v4()));
    let cache = StaticCache::bounded(Some(dir.clone()), 4, 1024, 2);
    let raw = Router::new()
        .route(
            "/page",
            get(|| async { StaticPage::new("x".repeat(128)).max_age(Duration::from_millis(250)) }),
        )
        .layer(axum::middleware::from_fn_with_state(
            cache.clone(),
            static_cache,
        ));
    let router = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .final_router(raw)
        .await
        .unwrap();
    for i in 0..20 {
        response(&router, &format!("/page?key={i}"), None).await;
    }
    // Generous budgets for slow runners; the loops exit as soon as the condition
    // holds. (A missed maintenance wake-up is a worker bug, not covered by budget.)
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(files) = std::fs::read_dir(&dir) {
                let files: Vec<_> = files.flatten().collect();
                if !files.is_empty() {
                    assert!(files.len() <= 5);
                    assert!(
                        files
                            .iter()
                            .map(|file| file.metadata().unwrap().len())
                            .sum::<u64>()
                            <= 1152
                    );
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if std::fs::read_dir(&dir).is_ok_and(|mut files| files.next().is_none()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(cache.retained_bytes(), 0);
    drop(router);
    drop(cache);
    std::fs::remove_dir_all(dir).unwrap();
}
