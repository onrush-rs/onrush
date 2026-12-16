//! The built-in error page follows the configured stylesheet: it inlines the default
//! CSS only while the app keeps the default, and carries no `<style>` once the app
//! replaces or removes it. Own integration binary: `assets::configure` is global.

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, header},
    routing::get,
};
use onrush_core::{Config, Error};
use onrush_view::assets::{self, Assets};
use onrush_web::{CspPolicy, Onrush, PolicyRouter};
use tower::ServiceExt;

/// The page at `uri` (a 404). The app has a nonce `CspPolicy`, and the built-in error
/// page embeds no nonce, so the response must carry no CSP header: a header would
/// block the inline default CSS and the Tailwind Play script.
async fn page(app: &Router, uri: &str) -> String {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 404);
    assert!(
        resp.headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .is_none(),
        "the built-in error page embeds no nonce, so it must get no CSP header"
    );
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn built_in_error_page_follows_the_stylesheet_choice() {
    let onrush = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .manage(CspPolicy::new(|nonce| {
            format!("default-src 'self'; script-src 'self' 'nonce-{nonce}'")
        }));
    let state = onrush.state().clone();
    let raw = Router::new().route(
        "/missing",
        get(|| async { Err::<&str, _>(Error::not_found("x")) }),
    );
    let app = onrush
        .final_router(PolicyRouter::browser(raw, state))
        .await
        .unwrap();

    // Two paths draw the built-in page: a handler's `Error` and the empty 404 of an
    // unrouted URL.
    for uri in ["/missing", "/no-such-route"] {
        // Default: the built-in stylesheet is inlined.
        assets::configure(Assets::default());
        let html = page(&app, uri).await;
        assert!(
            html.contains("<style>") && html.contains("--accent"),
            "{html}"
        );

        // A pre-built stylesheet: linked, and no default CSS inline.
        assets::configure(Assets::default().stylesheet_href("/static/app.css"));
        let html = page(&app, uri).await;
        assert!(html.contains(r#"href="/static/app.css""#), "{html}");
        assert!(
            !html.contains("<style") && !html.contains("--accent"),
            "{html}"
        );

        // Tailwind Play: the CDN script, as in the layout, and no default CSS.
        assets::configure(Assets::default().tailwind_play());
        let html = page(&app, uri).await;
        assert!(html.contains("cdn.tailwindcss.com"), "{html}");
        assert!(!html.contains("--accent"), "{html}");

        // No stylesheet at all.
        assets::configure(Assets::default().no_stylesheet());
        let html = page(&app, uri).await;
        assert!(
            !html.contains("<style") && !html.contains("<link") && !html.contains("--accent"),
            "{html}"
        );
        assert!(!html.contains(" style="), "{html}");
    }
    assets::configure(Assets::default());
}
