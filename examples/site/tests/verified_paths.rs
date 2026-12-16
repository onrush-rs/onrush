//! Verified paths for the marketing site — now that `landing.html`/`features.html`
//! live under `templates/` and link with `{{ path(...) }}`, both halves of
//! "Verified paths" (see `docs/src/controllers-routing.md`) apply here exactly as
//! they do for `examples/blog`: the router-side proof that a declared pattern is
//! actually wired, and the template-side lint that every `href`/`path(...)`
//! candidate resolves against the declared table.
//!
//! Plus a plain "both pages come back 200" smoke test, so a template that panics
//! or 500s (a bad `{% extends %}`, a missing context key) fails `cargo test`
//! instead of waiting for someone to load the page.

use onrush::prelude::*;

/// The assertion form of `rush routes --check-templates`. Re-seeds the declared-
/// route table itself (`cargo test` gives no ordering guarantee that some other
/// test in this binary already called `site::routes()` — see `examples/blog`'s
/// identically-named test for the same reasoning): an empty table would make
/// `assert_templates_link_to_known_paths` panic loudly rather than pass
/// vacuously, but only if nothing populated it first.
#[test]
fn templates_link_only_to_declared_routes() {
    let _ = site::routes();
    onrush_test::assert_templates_link_to_known_paths(crate_dir!("templates"));
}

/// Drives the real, fully-wired router (exactly what `main` serves) and proves
/// every entry in `ROUTE_PATTERNS` is actually reachable — catching a pattern
/// that's declared but never merged into `build_router`, not just a `path!`/`path()`
/// call site that agrees with the table on paper.
#[tokio::test]
async fn declared_routes_are_actually_wired() {
    let (app, router) = site::build_app(Config::for_test())
        .await
        .expect("build_app");
    let router = app.final_router(router).await.expect("final_router");
    onrush_test::assert_paths_reachable(router, site::ROUTE_PATTERNS).await;
}

/// Both pages render without error — a template typo (a bad `{% extends %}`, a
/// context key the template expects but the handler never supplies) is a 500,
/// not a silent gap.
#[tokio::test]
async fn landing_and_features_pages_return_200() {
    let (app, router) = site::build_app(Config::for_test())
        .await
        .expect("build_app");
    let state = app.state().clone();
    let router = app.final_router(router).await.expect("final_router");
    let client = onrush_test::TestClient::from_final(router, state);

    client.get("/").await.assert_status(200);
    client.get("/features").await.assert_status(200);

    // The local example serves the same fonts and highlighter as the Pages export.
    for path in ["/static/typography.css", "/static/prism-1.30.0.min.js"] {
        client.get(path).await.assert_ok();
    }
    for weight in [200, 300, 400, 500] {
        client
            .get(&format!("/static/fonts/barlow-sc-{weight}.woff2"))
            .await
            .assert_ok();
    }
}

/// The pages describe the current resource story (derived pages, nesting, typed and
/// collection actions, data-layer authorization), not just the controller-era one.
#[tokio::test]
async fn pages_describe_derived_nested_and_action_surfaces() {
    let (app, router) = site::build_app(Config::for_test())
        .await
        .expect("build_app");
    let state = app.state().clone();
    let router = app.final_router(router).await.expect("final_router");
    let client = onrush_test::TestClient::from_final(router, state);

    client
        .get("/")
        .await
        .assert_ok()
        .assert_text_contains(concat!("--tag v", env!("CARGO_PKG_VERSION"), " onrush-cli"))
        .assert_text_contains("cargo test --test notes_crud")
        .assert_text_contains("derived Post")
        .assert_text_contains("collection draft")
        .assert_text_contains("PolicyRouter::browser")
        .assert_text_contains("HasMany&lt;Comment&gt;");
    client
        .get("/features")
        .await
        .assert_ok()
        .assert_text_contains("rush(parent)")
        .assert_text_contains("collection action")
        .assert_text_contains("under::")
        .assert_text_contains("purge_all")
        .assert_text_contains("OAuth token");
}

/// `routes!` lives in the `site` library; this integration test is a different
/// crate. `site::path!` must expand from here (the arms are emitted into the
/// macro directly, with no hidden helper macro the caller would have to have in
/// scope).
#[test]
fn path_macros_work_from_another_crate() {
    assert_eq!(site::path!("/features").as_str(), "/features");
    assert_eq!(site::path!("/", ?src = "x").as_str(), "/?src=x");
}
