//! A live view reaches the same per-request `#[memoize]` cache as the controller
//! that rendered the page, via `Socket::memo_cache` and `live_render_with_cache`.

use onrush_live::prelude::*;
use onrush_pubsub::PubSub;
use onrush_web::memoize;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn live_render_with_cache_shares_the_controllers_cache() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    #[memoize]
    fn current_user_name(cache: &MemoCache, id: i64) -> String {
        CALLS.fetch_add(1, Ordering::SeqCst);
        format!("user-{id}")
    }

    #[derive(Default)]
    struct Greeter {
        greeting: String,
    }

    #[async_trait]
    impl LiveView for Greeter {
        async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
            // Call site: a live view's mount, reading the request's shared cache
            // off the socket — not a fresh one it made itself.
            let name = current_user_name(socket.memo_cache(), 42);
            self.greeting = format!("Hello, {name}");
        }

        fn render(&self) -> String {
            self.greeting.clone()
        }
    }

    let registry = LiveRegistry::new().register::<Greeter>("greeter");
    let session = onrush_web::Session::empty();

    // Call site: the "controller" — computes it first, exactly as a real handler
    // would before rendering the page that mounts the live view.
    let cache = MemoCache::new();
    let from_controller = current_user_name(&cache, 42);
    assert_eq!(*from_controller, "user-42");
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);

    // Call site: the live view's disconnected SSR mount, sharing that same cache.
    let markup = live_render_with_cache(&registry, &session, &cache, "greeter", &Value::Null)
        .await
        .unwrap();
    assert!(markup.contains("Hello, user-42"), "{markup}");
    assert_eq!(
        CALLS.load(Ordering::SeqCst),
        1,
        "the live view's mount must hit the controller's cache entry, not recompute it"
    );
}

#[tokio::test]
async fn plain_live_render_gets_its_own_private_cache() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    #[memoize]
    fn current_user_name(cache: &MemoCache, id: i64) -> String {
        CALLS.fetch_add(1, Ordering::SeqCst);
        format!("user-{id}")
    }

    #[derive(Default)]
    struct Greeter;

    #[async_trait]
    impl LiveView for Greeter {
        async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
            let _ = current_user_name(socket.memo_cache(), 42);
        }
        fn render(&self) -> String {
            String::new()
        }
    }

    let registry = LiveRegistry::new().register::<Greeter>("greeter");
    let session = onrush_web::Session::empty();

    // A "controller" computes it in its own cache…
    let cache = MemoCache::new();
    let _ = current_user_name(&cache, 42);
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);

    // …but plain `live_render` (no cache passed) doesn't see it — a fresh, private
    // cache is the reasonable default for a view nobody told to share one.
    let _ = live_render(&registry, &session, "greeter", &Value::Null)
        .await
        .unwrap();
    assert_eq!(
        CALLS.load(Ordering::SeqCst),
        2,
        "without live_render_with_cache, the view's mount must not see the controller's cache"
    );
}

#[tokio::test]
async fn live_session_with_memo_cache_shares_across_mount_and_events() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    #[memoize]
    fn feature_flag(cache: &MemoCache, name: &str) -> bool {
        CALLS.fetch_add(1, Ordering::SeqCst);
        name == "beta"
    }

    #[derive(Default)]
    struct Flagged {
        enabled: bool,
    }

    #[async_trait]
    impl LiveView for Flagged {
        async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
            self.enabled = *feature_flag(socket.memo_cache(), "beta");
        }
        async fn handle_event(
            &mut self,
            _event: &str,
            _payload: &Value,
            socket: &mut Socket,
        ) -> EventResult {
            // A second call site within the same connection's cache — still a hit.
            self.enabled = *feature_flag(socket.memo_cache(), "beta");
            EventResult::Handled
        }
        fn render(&self) -> String {
            self.enabled.to_string()
        }
    }

    let mut live = LiveSession::new(
        Box::new(Flagged::default()),
        PubSub::new(),
        onrush_web::Session::empty(),
    )
    .with_memo_cache(MemoCache::new());
    let rendered = live.mount(&Value::Null).await;
    assert_eq!(rendered, "true");
    let (_, rendered) = live.handle_event("check", &Value::Null).await;
    assert_eq!(rendered, "true");
    assert_eq!(
        CALLS.load(Ordering::SeqCst),
        1,
        "mount and handle_event share the socket's cache"
    );
}
