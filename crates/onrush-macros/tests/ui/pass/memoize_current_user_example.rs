//! The flagship `#[memoize]` example shown in README.md's "Per-request memoization"
//! section and docs/src/caching.md's `#[memoize]` chapter, compiled and run end to
//! end against a real (in-memory) database — so that example can never silently
//! rot into something that doesn't type-check. Keep this file, the rustdoc example
//! on `onrush_macros::memoize`, and both markdown docs in sync if you change the
//! shape here (the docs spell the key `i64`; this file uses a `Uuid` key, the default. The memoize
//! shape is the same.)
//!
//! The key lesson this file demonstrates: you cannot memoize on `session: &Session`
//! or `repo: &Repo` (neither is `Hash + Eq`, and a session's contents aren't a
//! meaningful cache key anyway) — pull out the concrete value you need (`user_id`)
//! and key on that. Data access still needs a way to reach the database, so
//! `current_user` takes `state: &AppState` too: `AppState`'s clones share one `Arc`,
//! so it's `Eq`/`Hash` by identity (see its impl docs) and costs one pointer
//! compare in the key path rather than fragmenting the cache.
use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};
use onrush_web::{AppState, MemoCache, memoize};

#[derive(Clone, toasty::Model, Resource)]
struct User {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[memoize]
async fn current_user(cache: &MemoCache, state: &AppState, user_id: Uuid) -> Option<User> {
    let _ = cache; // required first parameter; the macro is what actually reads it
    state.repo().fetch::<User>(user_id).await.ok().flatten()
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let repo = Repo::builder()
            .register::<User>()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
        let user: User = repo
            .create::<User>(&params(&[("name", "Ada")]))
            .await
            .unwrap();

        let config = onrush_core::Config::for_test();
        let state = AppState::new(&config, repo, onrush_pubsub::PubSub::new());
        let cache = MemoCache::new();

        // Three call sites within one request — a controller, a template global, a
        // live view — would each call this; here, three direct calls stand in for
        // them. The body only ever runs once per (state, user_id) key.
        let a = current_user(&cache, &state, user.id).await;
        let b = current_user(&cache, &state, user.id).await;
        let c = current_user(&cache, &state, user.id).await;
        assert_eq!((*a).as_ref().unwrap().name, "Ada");
        assert!(std::sync::Arc::ptr_eq(&a, &b), "second call must be a cache hit");
        assert!(std::sync::Arc::ptr_eq(&b, &c), "third call must be a cache hit too");

        // A different id is a different key — a genuine miss, not another hit.
        let missing = current_user(&cache, &state, Uuid::new_v4()).await;
        assert!(missing.is_none());
    });
}
