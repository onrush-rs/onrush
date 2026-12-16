//! Proves `onrush_macros::routes!`'s "app depends only on the umbrella"
//! hygiene path — `onrush::routes! { ... }`, exactly as written in the crate's
//! own doc example and in `docs/src/controllers-routing.md`'s "Verified paths"
//! section.
//!
//! This has to live in a crate whose own `Cargo.toml` has no direct
//! `onrush-web` dependency at all, or the proof doesn't prove anything:
//! `routes!` resolves its one runtime path (`resolve_web_crate` in
//! `onrush-macros/src/routes.rs`) by asking `proc-macro-crate` whether
//! *this crate* (by `CARGO_MANIFEST_DIR`) depends on `onrush-web` directly —
//! and that check succeeds by **package-name match alone**, not by actually
//! being listed as a dependency, for any crate whose own `[package] name` is
//! literally `onrush-web` (that's how `#[derive(Resource)]`'s own
//! `orm_path()`/`web_path()` helpers let a crate's *own* tests reach it via
//! `::onrush_web` with no self-dependency — see their doc comments). So a test
//! living inside `onrush-web` itself — even one that writes `onrush::routes!
//! { ... }` — would *always* take the "direct dependency" branch and never
//! exercise the umbrella fallback at all.
//!
//! `blog` (this crate) is the real thing instead: its `Cargo.toml` lists
//! exactly one dependency, `onrush` — "the same shape `rush new` scaffolds",
//! per its own doc comment — so this file's `crate_name("onrush-web")` lookup
//! genuinely fails, and `routes!` has to fall back to `crate_name("onrush")` +
//! `::onrush::web` (which *is* `onrush_web`, via `onrush`'s `pub use
//! onrush_web as web;`). If that fallback were ever broken, this file simply
//! wouldn't compile.
//!
//! Deliberately **not** wired into `blog`'s own `build_app` —
//! that conversion (and `declare`ing the routes `blog`'s templates actually
//! link to) is its own piece of work; this file only has to prove the
//! hygiene path, with its own routes, independent of the app's real ones.

use onrush::prelude::*;

async fn ping() -> &'static str {
    "pong"
}

async fn item() -> &'static str {
    "item"
}

onrush::routes! {
    fn umbrella_test_routes;
    get "/__routes_umbrella_test/ping" => ping;
    get "/__routes_umbrella_test/item/{id}" => item;
}

#[test]
fn p_renders_the_declared_pattern() {
    assert_eq!(
        path!("/__routes_umbrella_test/ping").as_str(),
        "/__routes_umbrella_test/ping"
    );
}

/// `use onrush::prelude::*;` exports a *module* named `path`
/// (`onrush_view::path`); the generated `path!` macro lives in the macro
/// namespace, so the two never collide — `path!` resolves to the generated
/// macro, and `path::build` still reaches the module.
#[test]
fn path_macro_coexists_with_the_prelude_path_module() {
    // Named spelling and normalized spelling agree.
    assert_eq!(
        path!("/__routes_umbrella_test/item/{id}", 7).as_str(),
        "/__routes_umbrella_test/item/7"
    );
    assert_eq!(
        path!("/__routes_umbrella_test/item/{}", 7).as_str(),
        path!("/__routes_umbrella_test/item/{id}", 7).as_str()
    );
    // The prelude's `path` module is still reachable next to the macro.
    let built = path::build(&["/__routes_umbrella_test/item/", ""], &[&7], &[]);
    assert_eq!(built.as_str(), "/__routes_umbrella_test/item/7");
}

#[test]
fn route_patterns_carries_the_declared_entries() {
    assert_eq!(
        ROUTE_PATTERNS,
        &[
            ("GET", "/__routes_umbrella_test/item/{id}"),
            ("GET", "/__routes_umbrella_test/ping"),
        ]
    );
}

#[tokio::test]
async fn the_generated_router_actually_resolves_the_route() {
    use onrush::web::axum::body::Body;
    use onrush::web::axum::http::Request;
    use tower::ServiceExt;

    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let router = umbrella_test_routes().with_state(state);

    let response = router
        .oneshot(
            Request::builder()
                .uri("/__routes_umbrella_test/ping")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
