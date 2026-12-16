//! In-process data/fragment cache: `cache.fetch(key, ttl, || async { … })`.
//!
//! The per-node companion to [`StaticCache`](crate::StaticCache): where the static
//! cache stores whole rendered pages keyed by URL, this one stores **typed values**
//! (query results, view models, rendered fragments) keyed by app-chosen strings.
//! Entries are bounded ([`DEFAULT_MAX_ENTRIES`], expired-first eviction on
//! overflow), expire by TTL (lazily, on access), and can be purged directly or
//! reactively from a [`PubSub`] topic ([`Cache::watch_purges`]).
//!
//! Values live as `Arc<dyn Any>` — no serialization — so anything `Send + Sync +
//! 'static` caches, including ORM query results. Cross-node consistency is
//! *advisory*: a PubSub purge is best-effort (messages can drop under load or
//! cluster partitions), so the TTL is always the correctness backstop. Locally,
//! though, a purge that races an in-flight load is honored — the load's result is
//! not stored. Size your TTLs for how stale you can afford to be if a purge is
//! missed.

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use onrush_pubsub::{PubSub, RecvError};

use crate::Result;

/// Default cap on stored entries. On overflow, expired entries are dropped first,
/// then the oldest live one (the same policy as the rate limiter's table).
pub const DEFAULT_MAX_ENTRIES: usize = 10_000;

struct Entry {
    value: Arc<dyn Any + Send + Sync>,
    stored_at: Instant,
    ttl: Duration,
}

impl Entry {
    fn fresh(&self) -> bool {
        self.stored_at.elapsed() <= self.ttl
    }
}

struct Inner {
    entries: Mutex<HashMap<String, Entry>>,
    /// Per-key single-flight locks for `fetch` (Task 2). Only in-flight keys live here.
    flights: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Bumped by every purge (under the entries lock) so an in-flight `fetch` can
    /// tell that a purge landed while its loader ran and skip the store — otherwise
    /// the purge would be silently negated and the stale value would live a full TTL.
    generation: AtomicU64,
    max_entries: usize,
    hits: AtomicU64,
    misses: AtomicU64,
}

/// A cheaply-cloneable handle to the data/fragment cache. Construct one at boot,
/// `manage` it, and `state.get::<Cache>()` it anywhere.
#[derive(Clone)]
pub struct Cache {
    inner: Arc<Inner>,
}

impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

impl Cache {
    /// A cache holding at most [`DEFAULT_MAX_ENTRIES`] entries.
    pub fn new() -> Self {
        Self::with_max_entries(DEFAULT_MAX_ENTRIES)
    }

    /// Cap the entry table at `max_entries` keys (minimum 1). On overflow, expired
    /// entries are dropped first, then the oldest live one.
    pub fn with_max_entries(max_entries: usize) -> Self {
        Cache {
            inner: Arc::new(Inner {
                entries: Mutex::new(HashMap::new()),
                flights: Mutex::new(HashMap::new()),
                generation: AtomicU64::new(0),
                max_entries: max_entries.max(1),
                hits: AtomicU64::new(0),
                misses: AtomicU64::new(0),
            }),
        }
    }

    fn lock_entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.inner
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The cached value for `key` as a `T`, if present, fresh, and actually a `T`.
    /// A stale entry found here is evicted (lazy expiry, StaticCache-style). A
    /// same-key-different-type entry is a miss but is left in place — only a store
    /// overwrites it.
    pub fn get<T: Send + Sync + 'static>(&self, key: &str) -> Option<Arc<T>> {
        let mut entries = self.lock_entries();
        match entries.get(key) {
            Some(entry) if entry.fresh() => {
                let value = entry.value.clone();
                drop(entries);
                match value.downcast::<T>() {
                    Ok(v) => {
                        self.inner.hits.fetch_add(1, Ordering::Relaxed);
                        Some(v)
                    }
                    Err(_) => {
                        self.inner.misses.fetch_add(1, Ordering::Relaxed);
                        None
                    }
                }
            }
            Some(_) => {
                // Expired — evict so the map can't grow without bound.
                entries.remove(key);
                drop(entries);
                self.inner.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
            None => {
                drop(entries);
                self.inner.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Store `value` under `key` for `ttl`, replacing whatever was there.
    pub fn put<T: Send + Sync + 'static>(&self, key: &str, value: T, ttl: Duration) {
        self.put_arc(key, Arc::new(value), ttl);
    }

    pub(crate) fn put_arc(&self, key: &str, value: Arc<dyn Any + Send + Sync>, ttl: Duration) {
        let mut entries = self.lock_entries();
        Self::insert(&mut entries, self.inner.max_entries, key, value, ttl);
    }

    /// Insert under an already-held entries lock, evicting first if the table is full.
    fn insert(
        entries: &mut HashMap<String, Entry>,
        max_entries: usize,
        key: &str,
        value: Arc<dyn Any + Send + Sync>,
        ttl: Duration,
    ) {
        if !entries.contains_key(key) && entries.len() >= max_entries {
            Self::evict(entries);
        }
        entries.insert(
            key.to_string(),
            Entry {
                value,
                stored_at: Instant::now(),
                ttl,
            },
        );
    }

    /// The cached value for `key`, loading it with `loader` on a miss.
    ///
    /// Concurrent fetches of the same missing key are **single-flight**: one caller
    /// runs the loader, the rest await it and take the stored value. A loader error
    /// propagates to its own caller only and caches nothing — the next caller
    /// re-runs its own loader. The stored entry lives for `ttl`; a fetch of a fresh
    /// entry ignores its own `ttl` argument (the stored TTL governs).
    pub async fn fetch<T, F, Fut>(&self, key: &str, ttl: Duration, loader: F) -> Result<Arc<T>>
    where
        T: Send + Sync + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        if let Some(hit) = self.get::<T>(key) {
            return Ok(hit);
        }
        let flight = self.flight(key);
        // RAII: every exit from here on — return, error, or *cancellation* while
        // parked at `lock().await` or inside `loader().await` (client disconnect,
        // timeout) — releases this fetch's claim on the flight slot. The flights
        // map is unbounded, so a leaked slot would live forever. Declared before
        // `_guard` so it drops after it (unlock, then release — locals drop in
        // reverse order).
        let _slot = FlightGuard {
            cache: self,
            key,
            flight: &flight,
        };
        let _guard = flight.lock().await;
        // Double-check: the flight we waited on may have populated the key.
        if let Some(hit) = self.get::<T>(key) {
            return Ok(hit);
        }
        // Snapshot before the loader runs: a purge landing mid-load invalidates
        // whatever the loader read, so its result must not be stored.
        let generation = self.inner.generation.load(Ordering::Acquire);
        let result = loader().await;
        match result {
            Ok(value) => {
                let value = Arc::new(value);
                // Store only if no purge landed since the snapshot (checked under
                // the entries lock, which purges also increment under, so the
                // check can't race one). The counter is global: a purge of an
                // *unrelated* key also skips this store — acceptable coarse
                // conservatism (an extra reload, never a resurrected stale value).
                // The caller still gets the loaded value; the next fetch reloads.
                let mut entries = self.lock_entries();
                if self.inner.generation.load(Ordering::Acquire) == generation {
                    Self::insert(
                        &mut entries,
                        self.inner.max_entries,
                        key,
                        value.clone(),
                        ttl,
                    );
                }
                drop(entries);
                Ok(value)
            }
            // Never cached: the next waiter re-runs its own loader.
            Err(e) => Err(e),
        }
    }

    /// The single-flight lock for `key`, creating it on first use.
    fn flight(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.inner
            .flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Drop `key`'s flight slot once no other fetch holds it (map + us = 2 refs).
    /// A racing fetch that already cloned the Arc keeps the mutex alive and removes
    /// the slot via its own [`FlightGuard`]. Called only from `FlightGuard::drop`.
    fn release_flight(&self, key: &str, flight: &Arc<tokio::sync::Mutex<()>>) {
        let mut flights = self
            .inner
            .flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(current) = flights.get(key)
            && Arc::ptr_eq(current, flight)
            && Arc::strong_count(current) <= 2
        {
            flights.remove(key);
        }
    }

    /// Make room for one insert: drop expired entries; if none were expired, drop
    /// the single oldest live entry (mirrors `ratelimit::RateLimit::evict`).
    fn evict(entries: &mut HashMap<String, Entry>) {
        let before = entries.len();
        entries.retain(|_, e| e.fresh());
        if entries.len() < before {
            return;
        }
        // Order on the stored instants themselves, not on `elapsed()`. `elapsed()`
        // reads the clock once *per entry*, as the iterator reaches it, so two
        // entries are compared against two different "now"s. If the thread is
        // descheduled mid-iteration for longer than the gap between two entries'
        // insert times, the later entry's `elapsed()` overtakes the earlier one's
        // and the *newer* entry is evicted. Entries inserted microseconds apart
        // (the common case for a burst) need only a microsecond of preemption to
        // invert. `stored_at` is fixed at insert, so comparing it is exact and
        // independent of when — or how slowly — this loop runs.
        if let Some(oldest) = entries
            .iter()
            .min_by_key(|(_, e)| e.stored_at)
            .map(|(k, _)| k.clone())
        {
            entries.remove(&oldest);
        }
    }

    /// Drop the entry for `key`, if any. Also invalidates any in-flight `fetch`
    /// load (its result will not be stored — see [`Cache::fetch`]).
    pub fn purge(&self, key: &str) {
        let mut entries = self.lock_entries();
        self.bump_generation();
        entries.remove(key);
    }

    /// Drop every entry whose key starts with `prefix`. Also invalidates any
    /// in-flight `fetch` load.
    pub fn purge_prefix(&self, prefix: &str) {
        let mut entries = self.lock_entries();
        self.bump_generation();
        entries.retain(|k, _| !k.starts_with(prefix));
    }

    /// Drop everything. Also invalidates any in-flight `fetch` load.
    pub fn purge_all(&self) {
        let mut entries = self.lock_entries();
        self.bump_generation();
        entries.clear();
    }

    /// Record that a purge happened. Callers hold the entries lock, so `fetch`'s
    /// generation-check-then-insert (under the same lock) can never miss a purge.
    fn bump_generation(&self) {
        self.inner.generation.fetch_add(1, Ordering::Release);
    }

    /// `(hits, misses)` since startup. Approximate under contention: a `fetch`
    /// that races another flight can count an extra miss before taking the hit.
    pub fn stats(&self) -> (u64, u64) {
        (
            self.inner.hits.load(Ordering::Relaxed),
            self.inner.misses.load(Ordering::Relaxed),
        )
    }

    /// Number of currently-stored entries (fresh or stale).
    pub fn len(&self) -> usize {
        self.lock_entries().len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Spawn a task that purges entries in response to messages on a [`PubSub`]
    /// topic: `*` purges everything, `<prefix>*` purges that prefix, anything else
    /// purges that exact key — the same grammar as
    /// [`StaticCache::watch_purges`](crate::StaticCache::watch_purges).
    ///
    /// Two hard rules:
    /// - **The topic must not be client-reachable.** Live-socket topic policies are
    ///   allow-by-default; a client that can broadcast `*` here can flush the cache
    ///   at will. Use a server-only topic (convention: `onrush:cache`) and deny it
    ///   in your `TopicPolicy` for both actions. Don't blanket-deny *subscribing*
    ///   to every `onrush:`-prefixed topic, though — presence delivers its diffs on
    ///   `onrush:presence:diff:{topic}`, which live clients must stay able to
    ///   subscribe to. See the caching guide for a policy that composes.
    /// - Purge delivery is **best-effort** (cluster forwarding can drop messages).
    ///   TTL is the correctness backstop. On a lagged subscription this watcher
    ///   purges *everything* — missed purges mean unknown staleness, and a cold
    ///   cache beats a wrong one.
    pub fn watch_purges(&self, pubsub: &PubSub, topic: &str) {
        let cache = self.clone();
        let mut sub = pubsub.subscribe(topic);
        tokio::spawn(async move {
            loop {
                match sub.recv().await {
                    Ok(msg) => {
                        let key = String::from_utf8_lossy(&msg);
                        if key == "*" {
                            cache.purge_all();
                        } else if let Some(prefix) = key.strip_suffix('*') {
                            cache.purge_prefix(prefix);
                        } else {
                            cache.purge(&key);
                        }
                    }
                    Err(RecvError::Lagged(_)) => cache.purge_all(),
                    Err(RecvError::Closed) => break,
                }
            }
        });
    }
}

/// Releases one `fetch`'s claim on a single-flight slot on drop — however the
/// fetch exits, including a future cancelled while parked at the flight lock or
/// inside the loader (client disconnect, timeout). Keeps the last-one-out
/// semantics: the slot is removed only when no other fetch still holds the Arc
/// (a waiter's own guard cleans up after it).
struct FlightGuard<'a> {
    cache: &'a Cache,
    key: &'a str,
    flight: &'a Arc<tokio::sync::Mutex<()>>,
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        self.cache.release_flight(self.key, self.flight);
    }
}

/// A cached rendered fragment. Fragments share the cache's keyspace with
/// handler-side data, and `cached_include` re-emits a hit as *safe* (unescaped)
/// HTML — so fragment entries get their own private type: a data `String` some
/// handler cached under the same key is a type mismatch (a miss), never served
/// as HTML.
struct CachedFragment(String);

/// Register the `cached_include(name, key, ttl_secs, **ctx)` template function on
/// `env`, backed by `cache`. Call it from your `templating::configure_env` hook:
///
/// ```ignore
/// let cache = Cache::new();
/// onrush_view::templating::configure_env({
///     let cache = cache.clone();
///     move |env| add_cached_include(env, cache.clone())
/// });
/// ```
///
/// In a template: `{{ cached_include('_recent_posts.html', 'recent:en', 300,
/// posts=posts) }}` — renders the named partial with the trailing kwargs as its
/// context and caches the HTML under the key for `ttl_secs`.
///
/// Rules the caller owns:
/// - **The key alone governs caching.** Kwargs are consulted only on a miss, so
///   they must be deterministic given the key: vary the data (or the locale, or
///   the user) → vary the key.
/// - The partial does **not** inherit the enclosing template's context — only the
///   kwargs you pass.
/// - Synchronous only: cache the *render*. Data loading belongs in the handler
///   (see [`Cache::fetch`]).
///
/// The fragment comes back marked **safe** (so it is not escaped a second time),
/// which trusts that `env` escapes every template regardless of name — as onrush's
/// engine does (see `onrush_view::templating`). On an environment using minijinja's
/// stock extension-based autoescape, only name partials with `.html`/`.htm`/`.xml`
/// suffixes; a partial escaped by neither side would be injected raw (XSS).
///
/// Hot reload: `configure_env` hooks re-run on every template rebuild, and this
/// function purges the whole cache each time it registers — an edited partial
/// never serves stale HTML in dev. (Boot's first registration purges an empty
/// cache; if the same `Cache` also holds handler-side data, a dev-mode template
/// edit clears that too — acceptable, and only in dev.)
pub fn add_cached_include(env: &mut minijinja::Environment<'static>, cache: Cache) {
    cache.purge_all();
    env.add_function(
        "cached_include",
        move |state: &minijinja::State,
              name: String,
              key: String,
              ttl_secs: u64,
              kwargs: minijinja::value::Kwargs|
              -> Result<minijinja::Value, minijinja::Error> {
            if let Some(fragment) = cache.get::<CachedFragment>(&key) {
                return Ok(minijinja::Value::from_safe_string(fragment.0.clone()));
            }
            let mut pairs: Vec<(String, minijinja::Value)> = Vec::new();
            for k in kwargs.args() {
                pairs.push((k.to_string(), kwargs.get::<minijinja::Value>(k)?));
            }
            let ctx = minijinja::Value::from_iter(pairs);
            let html = state.get_template(&name)?.render(&ctx)?;
            cache.put(
                &key,
                CachedFragment(html.clone()),
                Duration::from_secs(ttl_secs),
            );
            Ok(minijinja::Value::from_safe_string(html))
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering as AOrd};
    use std::time::Duration;

    #[test]
    fn put_get_round_trips_typed_values() {
        let cache = Cache::new();
        cache.put("k", vec![1u32, 2, 3], Duration::from_secs(60));
        let v = cache.get::<Vec<u32>>("k").expect("hit");
        assert_eq!(*v, vec![1, 2, 3]);
        assert_eq!(cache.stats(), (1, 0));
    }

    #[test]
    fn type_mismatch_is_a_miss() {
        let cache = Cache::new();
        cache.put("k", 7u32, Duration::from_secs(60));
        assert!(cache.get::<String>("k").is_none());
        // The entry survives (only fetch's store overwrites).
        assert!(cache.get::<u32>("k").is_some());
    }

    #[test]
    fn stale_entries_are_evicted_on_access() {
        let cache = Cache::new();
        cache.put("k", 1u8, Duration::from_millis(0));
        assert_eq!(cache.len(), 1);
        assert!(cache.get::<u8>("k").is_none());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn overflow_evicts_expired_first_then_oldest() {
        let cache = Cache::with_max_entries(2);
        cache.put("expired", 1u8, Duration::from_millis(0));
        cache.put("old", 2u8, Duration::from_secs(60));
        // Full (2 entries). Inserting a third drops only the expired one.
        cache.put("new", 3u8, Duration::from_secs(60));
        assert_eq!(cache.len(), 2);
        assert!(cache.get::<u8>("old").is_some());
        assert!(cache.get::<u8>("new").is_some());
        // Full again with both live. Now the oldest live entry goes.
        std::thread::sleep(Duration::from_millis(5)); // make "old" measurably older
        cache.put("newer", 4u8, Duration::from_secs(60));
        assert_eq!(cache.len(), 2);
        assert!(cache.get::<u8>("old").is_none());
        assert!(cache.get::<u8>("newer").is_some());
    }

    /// Pins the eviction contract directly, on hand-built entries whose
    /// `stored_at` values are fixed up front: the entry with the earliest
    /// `stored_at` is the one that goes, and the ranking reads that field alone.
    ///
    /// Note what this does *not* do: it cannot reproduce the race it guards
    /// against. The original bug ranked entries by `stored_at.elapsed()`, which
    /// re-reads the clock once per entry mid-iteration, so two entries stored
    /// microseconds apart could be ordered by which sample happened to be taken
    /// later — a preemption of about a microsecond was enough to invert them.
    /// Reproducing that needs the scheduler to deschedule this thread at one
    /// exact point, which no test can arrange deterministically. The evidence
    /// the fix works is elsewhere: the sibling test above stopped failing under
    /// full-workspace load, where it had been failing roughly one run in three.
    /// This test's job is narrower and permanent — keep the ranking keyed on the
    /// stored instant, so the clock is never consulted during the comparison.
    #[test]
    fn evict_drops_the_entry_with_the_earliest_stored_at() {
        let now = Instant::now();
        let entry = |secs_ago: u64| Entry {
            value: Arc::new(0u8) as Arc<dyn Any + Send + Sync>,
            // Unwrap-free: a fixed offset from a just-read Instant is always
            // representable on every supported platform.
            stored_at: now.checked_sub(Duration::from_secs(secs_ago)).unwrap(),
            ttl: Duration::from_secs(3600),
        };

        let mut entries = HashMap::new();
        entries.insert("newest".to_string(), entry(1));
        entries.insert("oldest".to_string(), entry(30));
        entries.insert("middle".to_string(), entry(10));

        Cache::evict(&mut entries);

        assert_eq!(entries.len(), 2);
        assert!(!entries.contains_key("oldest"));
        assert!(entries.contains_key("middle"));
        assert!(entries.contains_key("newest"));
    }

    #[test]
    fn purge_trio() {
        let cache = Cache::new();
        cache.put("posts:1", 1u8, Duration::from_secs(60));
        cache.put("posts:2", 2u8, Duration::from_secs(60));
        cache.put("users:1", 3u8, Duration::from_secs(60));
        cache.purge("posts:1");
        assert_eq!(cache.len(), 2);
        cache.purge_prefix("posts:");
        assert_eq!(cache.len(), 1);
        cache.purge_all();
        assert!(cache.is_empty());
    }

    #[tokio::test]
    async fn concurrent_fetches_run_the_loader_once() {
        let cache = Cache::new();
        let calls = Arc::new(AtomicU32::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = cache.clone();
            let calls = calls.clone();
            handles.push(tokio::spawn(async move {
                cache
                    .fetch("answer", Duration::from_secs(60), || async move {
                        calls.fetch_add(1, AOrd::SeqCst);
                        // Widen the race window so every task reaches the flight lock.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Ok(42u32)
                    })
                    .await
                    .unwrap()
            }));
        }
        for h in handles {
            assert_eq!(*h.await.unwrap(), 42);
        }
        assert_eq!(calls.load(AOrd::SeqCst), 1);
        // The flights map holds only in-flight keys — nothing after completion.
        assert!(cache.inner.flights.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelled_fetches_release_their_flight_slots() {
        let cache = Cache::new();
        let mut handles = Vec::new();
        for _ in 0..100 {
            let cache = cache.clone();
            handles.push(tokio::spawn(async move {
                // Never completes: one task is cancelled inside the loader, the
                // rest while parked at the flight lock.
                let _ = cache
                    .fetch::<u32, _, _>("k", Duration::from_secs(60), || {
                        std::future::pending::<Result<u32>>()
                    })
                    .await;
            }));
        }
        // Let the tasks reach the flight lock / the loader, then cancel them all.
        tokio::task::yield_now().await;
        for h in &handles {
            h.abort();
        }
        // Abort is asynchronous — poll briefly until every guard has dropped.
        for _ in 0..200 {
            if cache.inner.flights.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            cache.inner.flights.lock().unwrap().is_empty(),
            "cancelled fetches must not leak single-flight slots"
        );
        // The key is still fetchable afterwards (no poisoned/stuck slot).
        let v = cache
            .fetch("k", Duration::from_secs(60), || async { Ok(1u32) })
            .await
            .unwrap();
        assert_eq!(*v, 1);
    }

    #[tokio::test]
    async fn purge_racing_an_in_flight_fetch_is_honored() {
        let cache = Cache::new();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let c = cache.clone();
        let fetch = tokio::spawn(async move {
            c.fetch("k", Duration::from_secs(60), || async move {
                started_tx.send(()).ok(); // the generation snapshot is taken
                release_rx.await.ok(); // park until the purge has landed
                Ok(9u32)
            })
            .await
            .unwrap()
        });
        started_rx.await.unwrap();
        cache.purge("k"); // mid-flight: after the loader started, before the store
        release_tx.send(()).unwrap();
        // The caller still gets the loaded value…
        assert_eq!(*fetch.await.unwrap(), 9);
        // …but it was NOT stored: the purge invalidated it.
        assert!(cache.get::<u32>("k").is_none());
        assert!(cache.is_empty());
        // The next fetch reloads.
        let v = cache
            .fetch("k", Duration::from_secs(60), || async { Ok(10u32) })
            .await
            .unwrap();
        assert_eq!(*v, 10);
        assert_eq!(cache.len(), 1);
    }

    #[tokio::test]
    async fn loader_errors_are_not_cached_and_the_next_call_retries() {
        let cache = Cache::new();
        let calls = Arc::new(AtomicU32::new(0));
        let c = calls.clone();
        let err = cache
            .fetch::<u32, _, _>("k", Duration::from_secs(60), || async move {
                c.fetch_add(1, AOrd::SeqCst);
                Err(onrush_core::Error::internal("db down"))
            })
            .await;
        assert!(err.is_err());
        assert!(cache.is_empty()); // nothing cached
        let c = calls.clone();
        let v = cache
            .fetch("k", Duration::from_secs(60), || async move {
                c.fetch_add(1, AOrd::SeqCst);
                Ok(7u32)
            })
            .await
            .unwrap();
        assert_eq!(*v, 7);
        assert_eq!(calls.load(AOrd::SeqCst), 2);
    }

    #[tokio::test]
    async fn expired_entries_reload() {
        let cache = Cache::new();
        let calls = Arc::new(AtomicU32::new(0));
        for _ in 0..2 {
            let c = calls.clone();
            let v = cache
                .fetch("k", Duration::from_millis(0), || async move {
                    c.fetch_add(1, AOrd::SeqCst);
                    Ok(1u8)
                })
                .await
                .unwrap();
            assert_eq!(*v, 1);
        }
        assert_eq!(calls.load(AOrd::SeqCst), 2); // ttl 0 → second call reloads
    }

    /// Poll until `f` holds (the watcher task processes messages asynchronously).
    async fn wait_until(f: impl Fn() -> bool) {
        for _ in 0..200 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition not reached within 1s");
    }

    #[tokio::test]
    async fn watch_purges_applies_the_message_grammar() {
        let cache = Cache::new();
        cache.put("posts:1", 1u8, Duration::from_secs(60));
        cache.put("posts:2", 2u8, Duration::from_secs(60));
        cache.put("users:1", 3u8, Duration::from_secs(60));
        let pubsub = PubSub::new();
        cache.watch_purges(&pubsub, "cache:purge"); // subscribes before returning

        pubsub.broadcast("cache:purge", b"posts:1".to_vec()); // exact
        wait_until(|| cache.len() == 2).await;
        pubsub.broadcast("cache:purge", b"posts:*".to_vec()); // prefix
        wait_until(|| cache.len() == 1).await;
        pubsub.broadcast("cache:purge", b"*".to_vec()); // all
        wait_until(|| cache.is_empty()).await;
    }

    #[tokio::test]
    async fn watch_purges_lag_clears_everything() {
        let cache = Cache::new();
        cache.put("sentinel", 1u8, Duration::from_secs(60));
        // Capacity 1: a burst without an intervening poll forces RecvError::Lagged.
        let pubsub = PubSub::with_capacity(1);
        cache.watch_purges(&pubsub, "cache:purge");
        for _ in 0..10 {
            // Purges for keys we don't hold — only the lag should clear the sentinel.
            pubsub.broadcast("cache:purge", b"unrelated".to_vec());
        }
        wait_until(|| cache.is_empty()).await; // Lagged → conservative purge_all
    }

    #[test]
    fn cached_include_caches_the_fragment_by_key() {
        let cache = Cache::new();
        let mut env = minijinja::Environment::new();
        env.add_template("_frag.html", "n={{ n }}").unwrap();
        env.add_template(
            "page.html",
            "{{ cached_include('_frag.html', 'frag', 300, n=n) }}",
        )
        .unwrap();
        add_cached_include(&mut env, cache.clone());

        let page = env.get_template("page.html").unwrap();
        assert_eq!(page.render(minijinja::context! { n => 1 }).unwrap(), "n=1");
        // Same key, new kwargs: the cached copy wins — kwargs matter only on a miss.
        assert_eq!(page.render(minijinja::context! { n => 2 }).unwrap(), "n=1");
        assert_eq!(cache.stats().0, 1); // one hit
    }

    #[test]
    fn cached_include_reregistration_purges_for_hot_reload() {
        let cache = Cache::new();
        let mut env = minijinja::Environment::new();
        env.add_template("_frag.html", "n={{ n }}").unwrap();
        env.add_template(
            "page.html",
            "{{ cached_include('_frag.html', 'frag', 300, n=n) }}",
        )
        .unwrap();
        add_cached_include(&mut env, cache.clone());
        let page = env.get_template("page.html").unwrap();
        assert_eq!(page.render(minijinja::context! { n => 1 }).unwrap(), "n=1");
        // configure_env hooks re-run on hot reload; re-registration purges.
        // `Template<'env, 'env>` borrows `env`, so `page` must be dropped and
        // re-fetched around the mutable `add_cached_include` call — a borrow-checker
        // necessity, not a behavior change (page is still the same "page.html").
        drop(page);
        add_cached_include(&mut env, cache.clone());
        let page = env.get_template("page.html").unwrap();
        assert_eq!(page.render(minijinja::context! { n => 3 }).unwrap(), "n=3");
    }

    #[test]
    fn cached_include_never_serves_a_colliding_data_string_as_html() {
        // Fragments share the keyspace with handler data. A data `String` cached
        // under a fragment's key must be a miss (fragments are typed
        // `CachedFragment`), never re-emitted as pre-escaped HTML.
        let cache = Cache::new();
        let mut env = minijinja::Environment::new();
        env.add_template("_frag.html", "safe").unwrap();
        env.add_template(
            "page.html",
            "{{ cached_include('_frag.html', 'frag', 300) }}",
        )
        .unwrap();
        add_cached_include(&mut env, cache.clone());
        // Planted *after* registration (which purges): a handler caching data
        // under the fragment's key.
        cache.put(
            "frag",
            "<script>alert(1)</script>".to_string(),
            Duration::from_secs(60),
        );
        let page = env.get_template("page.html").unwrap();
        // Type mismatch → miss → the partial renders; the data String is not served.
        assert_eq!(page.render(minijinja::context! {}).unwrap(), "safe");
    }

    #[test]
    fn cached_include_html_is_not_double_escaped() {
        let cache = Cache::new();
        let mut env = minijinja::Environment::new();
        env.add_template("_frag.html", "<b>{{ n }}</b>").unwrap();
        env.add_template(
            "page.html",
            "{{ cached_include('_frag.html', 'frag', 300, n=n) }}",
        )
        .unwrap();
        add_cached_include(&mut env, cache.clone());
        let page = env.get_template("page.html").unwrap();
        // .html templates autoescape by default; the fragment must come back marked
        // safe (its own render already escaped `n`), so the <b> survives.
        assert_eq!(
            page.render(minijinja::context! { n => "<i>" }).unwrap(),
            "<b>&lt;i&gt;</b>"
        );
    }
}
