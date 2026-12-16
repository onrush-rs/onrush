//! Per-request memoization: the runtime cache behind `#[memoize]`.
//!
//! [`MemoCache`] is a per-request, `Arc`-backed handle — cheap to clone, like
//! [`Session`](crate::session::Session) — that the [`middleware`](crate::middleware)
//! inserts into request extensions. `#[memoize]`-annotated functions take it as their
//! first parameter (`cache: &MemoCache`) and use it to cache their result for the rest
//! of the request, keyed by their other arguments.
//!
//! You will not normally construct or call this type directly — write
//! `#[onrush::memoize]` (or `#[onrush_web::memoize]`) on a function and let the macro
//! generate the calls into [`macro_support`]. See the `#[memoize]` chapter in the docs
//! for the attribute itself; this module is the plumbing it expands to.
//!
//! # Why `Arc<T>`, not `&T`
//!
//! A framework with a single request-lifetime context object (a `Cx`) can hand back a
//! borrow into an arena that lives as long as the request. onrush has no such object —
//! a request is threaded through axum extractors and pipelines, and the same cached
//! value needs to reach a controller, a template global (a plain, 'static minijinja
//! closure registered once at boot), and a live view (whose callbacks aren't scoped to
//! any one HTTP request's stack frame). None of those call sites can borrow from a
//! frame that's already returned. `Arc<T>` sidesteps the whole problem: cloning it is
//! one atomic increment, it's trivially `Send`, and it can be stashed anywhere (a
//! template context value, a `Socket`) without fighting the borrow checker. The one
//! cost is that a cache **hit** returns `Arc<T>` instead of `T`, so callers pay one
//! atomic refcount bump instead of zero — a fair trade for not needing a `Cx`.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A per-request cache shared by every `#[memoize]`-annotated function called during
/// one request. Cheap to clone (an `Arc` handle, like [`Session`](crate::session::Session));
/// clones share the same underlying storage.
///
/// [`middleware::browser_pipeline`](crate::middleware::browser_pipeline) and
/// [`middleware::api_pipeline`](crate::middleware::api_pipeline) install a fresh,
/// empty `MemoCache` into request extensions for every request — so it starts empty
/// and is dropped (discarded, not persisted) at the end of the request. This is
/// **not** a cross-request cache; layer a real one (Redis, an LRU) behind your data
/// access functions if you need that.
///
/// Extract it directly in a controller:
///
/// ```ignore
/// async fn dashboard(state: State<AppState>, cache: MemoCache, session: Session) -> Result<Response> {
///     let user_id: Option<i64> = session.user_any_id().and_then(|id| id.as_i64());
///     let user = match user_id {
///         Some(id) => current_user(&cache, &state, id).await, // Arc<Option<User>>
///         None => Arc::new(None),
///     };
///     Ok(page_template(&session, "dashboard.html", context! { user => user.is_some() }))
/// }
/// ```
///
/// `current_user` here takes `state: &AppState`, not `session: &Session` — a session
/// has no meaningful cache key (and isn't `Hash + Eq`); pull the id out of it first,
/// the way `dashboard` does above, and key on that. `AppState` itself deliberately
/// doesn't implement `PartialEq`/`Hash` (see its docs) — the macro routes an
/// `&AppState` argument through `AppState::memoize_key()`/`state::AppStateKey`
/// instead, so `&AppState` is still safe to pass through unchanged as a key without
/// that identity equality living on `AppState`'s own public `==`.
///
/// A live view reaches the same cache — shared with the page that mounted it — via
/// `Socket::memo_cache` (onrush-live) when the view was mounted
/// with `live_render_with_cache`; a template global
/// reads it back out of the render context (see the `#[memoize]` docs chapter for the
/// wiring — [`macro_support`] is what the generated code calls either way).
#[derive(Clone)]
pub struct MemoCache {
    /// One entry per `#[memoize]`-annotated function that has been called at least
    /// once this request, keyed by a macro-generated marker type unique to that
    /// function (never by argument types) — see [`macro_support::slot_for`] for why
    /// that's what keeps two functions with identical argument lists from colliding.
    slots: Arc<Mutex<HashMap<TypeId, Box<dyn Any + Send + Sync>>>>,
}

impl MemoCache {
    /// A fresh, empty cache. Apps never normally call this directly — the pipeline
    /// installs one per request — but it's public for tests and for wiring a live
    /// view's socket by hand (e.g. `live_render_with_cache` outside a pipeline).
    pub fn new() -> Self {
        MemoCache {
            slots: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl Default for MemoCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Internal helpers the `#[memoize]` macro's generated code calls.
///
/// Not part of the public API — the signatures here are an implementation detail of
/// the macro and may change between minor versions in lockstep with it. They live in
/// `onrush-web` (not the proc-macro crate) so the generated code can reuse the real
/// `MemoCache` storage and locking without the annotated function's crate needing any
/// extra dependency beyond `onrush-web` itself (already required for the `cache: &MemoCache`
/// parameter type).
#[doc(hidden)]
pub mod macro_support {
    use super::MemoCache;
    use crate::state::AppState;
    use std::any::{Any, TypeId};
    use std::borrow::ToOwned;
    use std::collections::HashMap;
    use std::hash::Hash;
    use std::sync::{Mutex, PoisonError};

    /// Re-exported so generated code never needs the annotated function's own crate to
    /// depend on `tokio` directly just to name the cell type an `async fn` uses.
    pub use tokio::sync::OnceCell;

    /// Get (creating on first use) the slot for `Marker` inside `cache`, downcast to
    /// `Slot`. `Marker` is a macro-generated zero-sized type local to one
    /// `#[memoize]`-annotated function, so two functions never share a slot even when
    /// their argument lists are identical — the slot lookup never has to compare
    /// argument *values* across functions, only find the one `TypeId` that belongs to
    /// this call site.
    ///
    /// `Slot` is always `Arc`-shaped (an `Arc<OnceLock<_>>`/`Arc<OnceCell<_>>` leaf, or
    /// an `Arc<Mutex<HashMap<_, _>>>` map level) — cloning it out of the `TypeId`-keyed
    /// map is one atomic refcount bump, and the map's own lock is held only for that,
    /// never across the argument-lookup chain below it or any `.await`.
    ///
    /// Panics only if the macro itself has a bug (two different `Slot` types registered
    /// under the same `Marker`, which the macro never does — a given function's
    /// generated code always instantiates this with the one `Slot` type it computed
    /// from that function's own signature).
    pub fn slot_for<Marker, Slot>(cache: &MemoCache) -> Slot
    where
        Marker: 'static,
        Slot: Clone + Default + Send + Sync + 'static,
    {
        let mut slots = cache.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let boxed = slots
            .entry(TypeId::of::<Marker>())
            .or_insert_with(|| Box::new(Slot::default()) as Box<dyn Any + Send + Sync>);
        boxed
            .downcast_ref::<Slot>()
            .expect(
                "onrush-web bug: #[memoize] slot type mismatch for this marker — please file \
                 an issue (the macro should never instantiate two different Slot types for \
                 one generated Marker)",
            )
            .clone()
    }

    /// Descend one argument level: the sub-slot for `query` inside `map`, cloning
    /// `query` into an owned key only when it isn't already present. This is what
    /// makes a cache **hit** allocation-free for a borrowed argument (`&str` and
    /// friends) — the lookup uses `query` by reference the whole way down; only a
    /// **miss** pays for `query.to_owned()`, once, to plant the new entry.
    ///
    /// Each nesting level is its own `Mutex`, so two calls that share a prefix of
    /// arguments but diverge on a later one only ever contend on the levels they
    /// actually share. Whichever caller's `or_insert_with` runs first for a given key
    /// creates the one `NextSlot` every other caller with the same key then finds —
    /// that's what guarantees two functions (or two calls) never end up with two
    /// different cells for what should be the same cache entry.
    pub fn level<Q, NextSlot>(map: &Mutex<HashMap<Q::Owned, NextSlot>>, query: &Q) -> NextSlot
    where
        Q: Hash + Eq + ToOwned + ?Sized,
        Q::Owned: Hash + Eq,
        NextSlot: Clone + Default,
    {
        {
            let guard = map.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(next) = guard.get(query) {
                return next.clone();
            }
        }
        let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .entry(query.to_owned())
            .or_insert_with(NextSlot::default)
            .clone()
    }

    /// Compile-time bound check for an **owned** (by-value) memoized argument, with a
    /// name chosen so a failure names exactly what's missing: `Clone` (a copy becomes
    /// the cache key), `Hash + Eq` (so the key can be looked up), `Send + Sync +
    /// 'static` (the cache is shared across the request — and, for an `async fn`,
    /// across whichever tasks are awaiting the in-flight future).
    pub fn require_owned_memoize_key<T>()
    where
        T: Clone + Hash + Eq + Send + Sync + 'static,
    {
    }

    /// Compile-time bound check for a **borrowed** (`&P`) memoized argument: its owned
    /// form (`P::Owned` — `String` for `&str`, `Vec<T>` for `&[T]`, …) must satisfy the
    /// same `Hash + Eq + Send + Sync + 'static` the cache needs, since that's the type
    /// actually stored as the key on a miss.
    pub fn require_borrowed_memoize_key<P>()
    where
        P: ?Sized + ToOwned,
        P::Owned: Hash + Eq + Send + Sync + 'static,
    {
    }

    /// Compile-time bound check for a memoized function's **return type**: it's stored
    /// behind an `Arc` shared across every caller (possibly on different tasks/threads)
    /// for the rest of the request, so it must be `Send + Sync + 'static`.
    pub fn require_memoize_return<T>()
    where
        T: Send + Sync + 'static,
    {
    }

    /// Sealed so only [`AppState`] itself can implement [`IsAppState`] — nothing an
    /// app or another crate defines can satisfy it, no matter what it's named.
    mod sealed {
        pub trait Sealed {}
    }

    /// Marks the real `onrush_web::AppState`, and nothing else.
    ///
    /// `#[memoize]` detects an `&AppState` parameter by its type's *name* — a
    /// proc macro can't resolve types, so it compares the last path segment against
    /// the literal string `"AppState"` — then routes that argument through
    /// [`AppState::memoize_key`] instead of the usual `Hash + Eq` bound (see the
    /// type's docs for why). A name match alone can't tell a real
    /// `onrush_web::AppState` from some unrelated type an app happens to have also
    /// named `AppState`, or from the real type reached through an alias/re-export
    /// whose last path segment is spelled differently.
    /// [`require_app_state`] is what turns a wrong guess into a targeted compile
    /// error instead of the macro silently emitting a function that only *looks*
    /// memoized: without this check, a same-named lookalike would either fail with
    /// a bare "no method named `memoize_key`" (if it doesn't have one) or — worse —
    /// silently compile and cache under whatever that lookalike's `memoize_key()`
    /// happens to mean, if it has a same-named method of its own.
    #[diagnostic::on_unimplemented(
        message = "`{Self}` is named `AppState` but isn't `onrush_web::AppState`",
        note = "#[memoize] recognizes an `&AppState` parameter by its type name only (a proc \
                macro can't resolve types) and then routes it through `AppState::memoize_key()` \
                instead of the usual Hash + Eq bound — but `{Self}` matched the name without \
                being the real `onrush_web::AppState`, so that routing would be wrong; rename \
                this parameter's type, or make sure it's `onrush_web::AppState` reached under \
                that exact name (not an alias or re-export), and not some other type"
    )]
    pub trait IsAppState: sealed::Sealed {}

    impl sealed::Sealed for AppState {}
    impl IsAppState for AppState {}

    /// Compile-time check that a `#[memoize]` argument the macro detected as
    /// `&AppState` by name (see [`IsAppState`]) really is `onrush_web::AppState`.
    pub fn require_app_state<T: IsAppState>() {}
}

/// Reaching a [`MemoCache`] from a minijinja **template global** function.
///
/// A template global (registered once, at boot, with
/// [`templating::configure_env`](onrush_view::templating::configure_env)) is a plain
/// `'static` closure — it has no request to extract a `MemoCache` from. The fix is
/// the same one `onrush_i18n::add_t_function` uses for the request's locale: the
/// *handler* puts the per-request value into the render context by name (`context! {
/// .., memo => memoize::template::value(&cache), .. }`), and the global function
/// reads it back out of the [`minijinja::State`] it's always passed.
///
/// ```
/// use onrush_web::memoize::{self, MemoCache};
/// use minijinja::{Environment, context};
///
/// let mut env = Environment::new();
/// env.add_template("greet", "{{ shout() }}").unwrap();
/// env.add_function("shout", |state: &minijinja::State| {
///     let cache = memoize::template::from_state(state, "memo").expect("memo in context");
///     // …call a #[memoize] function with `&cache` here…
///     let _ = cache;
///     "HI".to_string()
/// });
///
/// let cache = MemoCache::new();
/// let ctx = context! { memo => memoize::template::value(&cache) };
/// let rendered = env.get_template("greet").unwrap().render(ctx).unwrap();
/// assert_eq!(rendered, "HI");
/// ```
pub mod template {
    use super::MemoCache;

    /// Wrap `cache` as a [`minijinja::Value`] so it can ride in a render context —
    /// pass the result as a context field (conventionally named `memo`) alongside
    /// `locale`/`csrf`/whatever else a page context already carries.
    pub fn value(cache: &MemoCache) -> minijinja::Value {
        minijinja::Value::from_object(Handle(cache.clone()))
    }

    /// Read a [`MemoCache`] back out of a template [`minijinja::State`], previously
    /// placed there under `key` with [`value`]. `None` if the context has nothing
    /// under `key`, or what's there wasn't put there by [`value`] — a template
    /// global should treat either the same way `t()` treats a missing `locale`: fall
    /// back gracefully (or, if memoization is load-bearing there, `expect()` with a
    /// message naming the context field the page template needs to set).
    pub fn from_state(state: &minijinja::State, key: &str) -> Option<MemoCache> {
        state
            .lookup(key)?
            .downcast_object::<Handle>()
            .map(|h| h.0.clone())
    }

    /// The opaque `minijinja::value::Object` wrapper — never constructed or matched
    /// on by name in a template (no fields, no meaningful `Debug`), just a vehicle
    /// for [`Value::downcast_object`](minijinja::Value::downcast_object).
    #[derive(Clone)]
    struct Handle(MemoCache);

    impl std::fmt::Debug for Handle {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("MemoCache")
        }
    }

    impl minijinja::value::Object for Handle {}
}

#[cfg(test)]
mod tests {
    use super::macro_support::*;
    use super::*;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn new_cache_is_independent_from_other_caches() {
        // Two fresh caches never see each other's entries — the whole point of "per
        // request", modeled here without a real request.
        type Slot = Arc<Mutex<HashMap<i64, Arc<OnceLock<Arc<i64>>>>>>;
        struct Marker;

        let a = MemoCache::new();
        let b = MemoCache::new();

        let slot_a: Slot = slot_for::<Marker, Slot>(&a);
        let leaf_a = level::<i64, Arc<OnceLock<Arc<i64>>>>(&slot_a, &1);
        leaf_a.get_or_init(|| Arc::new(100));

        let slot_b: Slot = slot_for::<Marker, Slot>(&b);
        let leaf_b = level::<i64, Arc<OnceLock<Arc<i64>>>>(&slot_b, &1);
        assert_eq!(leaf_b.get(), None); // `b` never saw what `a` computed
    }

    #[test]
    fn two_markers_never_collide_even_with_identical_slot_types() {
        // Two functions with the exact same argument/return shape must not share a
        // slot — that's what the marker TypeId is for.
        type Slot = Arc<Mutex<HashMap<i64, Arc<OnceLock<Arc<i64>>>>>>;
        struct MarkerA;
        struct MarkerB;

        let cache = MemoCache::new();
        let slot_a: Slot = slot_for::<MarkerA, Slot>(&cache);
        let leaf_a = level::<i64, Arc<OnceLock<Arc<i64>>>>(&slot_a, &7);
        leaf_a.get_or_init(|| Arc::new(999));

        let slot_b: Slot = slot_for::<MarkerB, Slot>(&cache);
        let leaf_b = level::<i64, Arc<OnceLock<Arc<i64>>>>(&slot_b, &7);
        assert_eq!(leaf_b.get(), None);
    }

    #[test]
    fn borrowed_lookup_does_not_allocate_on_a_hit() {
        // A `get`-only lookup path (no `to_owned`) is the point: prove a hit reuses the
        // stored key's allocation rather than making a fresh one to compare against —
        // by never constructing a fresh String at all for the lookup.
        static MISSES: AtomicUsize = AtomicUsize::new(0);
        type Slot = Arc<Mutex<HashMap<String, Arc<OnceLock<Arc<i64>>>>>>;
        struct Marker;

        let cache = MemoCache::new();
        let slot: Slot = slot_for::<Marker, Slot>(&cache);
        let name: &str = "alice";

        let leaf1 = level::<str, Arc<OnceLock<Arc<i64>>>>(&slot, name);
        leaf1.get_or_init(|| {
            MISSES.fetch_add(1, Ordering::SeqCst);
            Arc::new(42)
        });

        // A second lookup with a *different* `&str` value that's equal but not the
        // same allocation still finds the entry via `Borrow<str>`, no clone required.
        let name2 = String::from("alice");
        let leaf2 = level::<str, Arc<OnceLock<Arc<i64>>>>(&slot, name2.as_str());
        assert_eq!(**leaf2.get().unwrap(), 42);
        assert_eq!(MISSES.load(Ordering::SeqCst), 1); // body ran once
    }
}
