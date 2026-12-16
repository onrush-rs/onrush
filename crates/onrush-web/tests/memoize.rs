//! `#[memoize]`: caching, cache misses on distinct arguments, per-function isolation,
//! sync + async functions, concurrent in-flight dedup, and reaching the same
//! per-request cache from a controller and a template global.
//!
//! Every `#[memoize]`-annotated function here (and its call counter) is declared
//! *inside* its own test function rather than at module scope — `cargo test` runs
//! `#[test]`/`#[tokio::test]` functions in parallel by default, and a call counter
//! shared across tests would race. A function-local `static` is a distinct symbol
//! per test, so tests stay independent without `--test-threads=1` or a mutex.
//!
//! The live-view call site (sharing a controller's `MemoCache` with a live view's
//! disconnected SSR mount via `live_render_with_cache`) is covered in
//! `onrush-live`'s test suite, where `LiveView`/`Socket` actually live.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use minijinja::{Environment, context};
use onrush_core::Config;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::memoize;
use onrush_web::middleware::browser_pipeline;
use onrush_web::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// Caching, distinct-args miss, per-function isolation, sync + async.
// ---------------------------------------------------------------------------

#[test]
fn repeat_call_with_same_args_hits_the_cache() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    #[memoize]
    fn add(cache: &MemoCache, x: i32, y: i32) -> i32 {
        CALLS.fetch_add(1, Ordering::SeqCst);
        x + y
    }

    let cache = MemoCache::new();
    let a = add(&cache, 1, 2);
    let b = add(&cache, 1, 2);
    assert_eq!(*a, 3);
    assert_eq!(*b, 3);
    assert_eq!(
        CALLS.load(Ordering::SeqCst),
        1,
        "body must run exactly once"
    );
}

#[test]
fn distinct_args_are_a_cache_miss() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    #[memoize]
    fn add(cache: &MemoCache, x: i32, y: i32) -> i32 {
        CALLS.fetch_add(1, Ordering::SeqCst);
        x + y
    }

    let cache = MemoCache::new();
    assert_eq!(*add(&cache, 1, 2), 3);
    assert_eq!(*add(&cache, 1, 3), 4);
    assert_eq!(*add(&cache, 2, 2), 4);
    assert_eq!(
        CALLS.load(Ordering::SeqCst),
        3,
        "three distinct keys, three runs"
    );
    // Repeating the first key is still a hit even after two misses in between.
    assert_eq!(*add(&cache, 1, 2), 3);
    assert_eq!(CALLS.load(Ordering::SeqCst), 3);
}

#[test]
fn two_functions_with_identical_signatures_never_collide() {
    static ADD_CALLS: AtomicUsize = AtomicUsize::new(0);
    static MULTIPLY_CALLS: AtomicUsize = AtomicUsize::new(0);

    // Same argument list and return type — on purpose. Only the marker type the
    // macro generates for each function keeps them from colliding.
    #[memoize]
    fn add(cache: &MemoCache, x: i32, y: i32) -> i32 {
        ADD_CALLS.fetch_add(1, Ordering::SeqCst);
        x + y
    }
    #[memoize]
    fn multiply(cache: &MemoCache, x: i32, y: i32) -> i32 {
        MULTIPLY_CALLS.fetch_add(1, Ordering::SeqCst);
        x * y
    }

    let cache = MemoCache::new();
    assert_eq!(*add(&cache, 3, 4), 7);
    assert_eq!(*multiply(&cache, 3, 4), 12); // same args, different function: still runs
    assert_eq!(ADD_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(MULTIPLY_CALLS.load(Ordering::SeqCst), 1);
    // And each keeps its own cache from here on.
    assert_eq!(*add(&cache, 3, 4), 7);
    assert_eq!(*multiply(&cache, 3, 4), 12);
    assert_eq!(ADD_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(MULTIPLY_CALLS.load(Ordering::SeqCst), 1);
}

#[test]
fn zero_argument_function_caches_across_calls() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    #[memoize]
    fn no_args(cache: &MemoCache) -> &'static str {
        CALLS.fetch_add(1, Ordering::SeqCst);
        "computed"
    }

    let cache = MemoCache::new();
    assert_eq!(*no_args(&cache), "computed");
    assert_eq!(*no_args(&cache), "computed");
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
}

#[test]
fn a_fresh_cache_never_sees_another_caches_entries() {
    // The "per request, not cross-request" guarantee, exercised directly.
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    #[memoize]
    fn add(cache: &MemoCache, x: i32, y: i32) -> i32 {
        CALLS.fetch_add(1, Ordering::SeqCst);
        x + y
    }

    let first = MemoCache::new();
    assert_eq!(*add(&first, 9, 9), 18);
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);

    let second = MemoCache::new();
    assert_eq!(*add(&second, 9, 9), 18);
    assert_eq!(
        CALLS.load(Ordering::SeqCst),
        2,
        "a new request's cache must not inherit a previous request's entries"
    );
}

#[tokio::test]
async fn async_function_caches_across_calls() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    #[memoize]
    async fn upper(cache: &MemoCache, name: &str) -> String {
        CALLS.fetch_add(1, Ordering::SeqCst);
        name.to_uppercase()
    }

    let cache = MemoCache::new();
    assert_eq!(*upper(&cache, "alice").await, "ALICE");
    assert_eq!(*upper(&cache, "alice").await, "ALICE");
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    // A different borrowed argument is still a distinct key.
    assert_eq!(*upper(&cache, "bob").await, "BOB");
    assert_eq!(CALLS.load(Ordering::SeqCst), 2);
}

// ---------------------------------------------------------------------------
// Concurrent same-key callers share a single in-flight future; distinct keys
// still run independently (no false dedup).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrency_dedups_same_key_but_not_distinct_keys() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
    static MAX_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

    #[memoize]
    async fn slow_lookup(cache: &MemoCache, id: i64) -> i64 {
        CALLS.fetch_add(1, Ordering::SeqCst);
        let now = IN_FLIGHT.fetch_add(1, Ordering::SeqCst) + 1;
        MAX_IN_FLIGHT.fetch_max(now, Ordering::SeqCst);
        // Actually yield, so concurrent callers really do overlap in time instead
        // of running back-to-back on the same poll.
        tokio::time::sleep(Duration::from_millis(30)).await;
        IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
        id * 2
    }

    // Same key: three concurrent callers must share one in-flight computation.
    let cache = MemoCache::new();
    let (a, b, c) = tokio::join!(
        slow_lookup(&cache, 7),
        slow_lookup(&cache, 7),
        slow_lookup(&cache, 7),
    );
    assert_eq!(*a, 14);
    assert_eq!(*b, 14);
    assert_eq!(*c, 14);
    assert!(
        Arc::ptr_eq(&a, &b) && Arc::ptr_eq(&b, &c),
        "all three share the same Arc"
    );
    assert_eq!(
        CALLS.load(Ordering::SeqCst),
        1,
        "the body must run exactly once across three concurrent callers"
    );
    assert_eq!(
        MAX_IN_FLIGHT.load(Ordering::SeqCst),
        1,
        "only one execution should ever be in flight at a time"
    );

    // Distinct keys: no false dedup — each key still runs its own computation,
    // concurrently with the others.
    let (d, e) = tokio::join!(slow_lookup(&cache, 1), slow_lookup(&cache, 2));
    assert_eq!(*d, 2);
    assert_eq!(*e, 4);
    assert_eq!(
        CALLS.load(Ordering::SeqCst),
        3,
        "two more distinct keys, two more runs"
    );
}

// ---------------------------------------------------------------------------
// The same request's cache reaches a controller *and* a template global.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn controller_and_template_global_share_one_request_cache() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    #[memoize]
    fn page_lookup(cache: &MemoCache, key: &str) -> String {
        CALLS.fetch_add(1, Ordering::SeqCst);
        format!("value-for-{key}")
    }

    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());

    async fn handler(cache: MemoCache) -> Result<Response> {
        // Call site #1: the controller.
        let from_controller = page_lookup(&cache, "greeting");
        assert_eq!(*from_controller, "value-for-greeting");

        // Call site #2: a template global, reached the same way a real page would —
        // the cache handle riding in the render context, read back by name inside
        // the registered function.
        let mut env = Environment::new();
        env.add_template("page", "{{ from_template() }}").unwrap();
        env.add_function("from_template", |state: &minijinja::State| {
            let cache = memoize::template::from_state(state, "memo")
                .expect("handler put a MemoCache in the render context");
            (*page_lookup(&cache, "greeting")).clone()
        });
        let ctx = context! { memo => memoize::template::value(&cache) };
        let rendered = env.get_template("page").unwrap().render(ctx).unwrap();

        Ok((StatusCode::OK, rendered).into_response())
    }

    let app = Router::new()
        .route("/page", get(handler))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            browser_pipeline,
        ))
        .with_state(state);

    let resp = app
        .oneshot(Request::builder().uri("/page").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body, "value-for-greeting");
    assert_eq!(
        CALLS.load(Ordering::SeqCst),
        1,
        "the controller and the template global must share the same cache entry"
    );
}
