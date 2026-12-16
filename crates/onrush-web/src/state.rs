//! [`AppState`] — the shared application context threaded through every request.
//!
//! Phoenix hands controllers a `conn` carrying the endpoint's configuration and
//! the repo. rush hands handlers an [`AppState`] (via axum's `State`) holding the
//! database [`Repo`], the [`PubSub`] hub, and the signing secret. Sub-extractors
//! (`State<Repo>`, `State<PubSub>`) work too, thanks to [`axum::extract::FromRef`].

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::FromRef;
use onrush_core::Config;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use tokio::sync::watch;

use crate::shutdown::Shutdown;

/// Everything a handler might need, cloneable and shared. Clones are cheap (an
/// `Arc` bump); stash it wherever you like.
///
/// Beyond the framework's own slots (repo, pubsub, secrets, host), apps attach
/// their **own** shared state at boot with [`manage`](Self::manage) and read it
/// anywhere the state travels with [`get`](Self::get) — controllers included.
/// No `OnceLock` statics, no `Extension` layers a `Controller` action can't
/// extract.
///
/// Deliberately **not** `PartialEq`/`Eq`/`Hash`: `a == b` on two `AppState`s would
/// have to mean *something*, and the only meaning cheap enough to give it (pointer
/// identity — "are these clones of the same app") is a surprising thing for a
/// public type's `==` to carry silently. `#[memoize]` needs exactly that identity
/// check to let a memoized function take `state: &AppState` for data access — see
/// [`AppStateKey`], which carries it instead, off the public API.
///
/// ```compile_fail
/// use onrush_web::AppState;
/// fn requires_partial_eq<T: PartialEq>() {}
/// requires_partial_eq::<AppState>(); // must not compile — see the module docs
/// ```
#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

struct Inner {
    repo: Repo,
    pubsub: PubSub,
    secret_key_base: String,
    secret_key_base_previous: Option<String>,
    host: String,
    time_zone: onrush_core::time::TimeZone,
    clock: onrush_core::Clock,
    is_dev: bool,
    is_test: bool,
    /// The test environment, from a [`Config::for_test`](onrush_core::Config::for_test) config.
    test_harness: bool,
    /// `true` only in [`Environment::Production`](onrush_core::Environment::Production) —
    /// see [`AppState::hardened_cookies`].
    hardened_cookies: bool,
    /// App-owned values, one per type, attached at boot via [`AppState::manage`].
    /// Read-only after boot, so lookups take no lock.
    extensions: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
    /// The shutdown flag: flipped once by `Onrush::serve` (or [`AppState::request_shutdown`]).
    shutdown: watch::Sender<bool>,
}

impl onrush_core::service::StateLookup for AppState {
    fn lookup(&self, id: TypeId) -> Option<&(dyn Any + Send + Sync)> {
        self.inner.extensions.get(&id).map(|boxed| &**boxed)
    }
}

impl AppState {
    /// Build application state from its parts. Usually you call this via
    /// [`crate::Onrush::new`] rather than directly.
    pub fn new(config: &Config, repo: Repo, pubsub: PubSub) -> Self {
        // Every committed write now reaches live views and other subscribers as a change
        // notice (ids and column names only; see `onrush_orm::changes`). Installed on the
        // shared hub of the repo, so clones made before this call publish too.
        // Keyed on the hub: a second `AppState` over the same repo and hub (a test harness, a
        // second router from one boot) must not deliver every notice twice.
        // The repo stamps by the clock of the app, so a test clock reaches every write.
        repo.use_clock(config.clock.clone());
        repo.use_time_zone(config.time_zone.clone());
        repo.add_change_sink_keyed(
            pubsub.hub_key(),
            std::sync::Arc::new(crate::change_sink::PubSubChangeSink::new(pubsub.clone())),
        );
        AppState {
            inner: Arc::new(Inner {
                repo,
                pubsub,
                secret_key_base: config.secret_key_base.clone(),
                secret_key_base_previous: config.secret_key_base_previous.clone(),
                host: config.host.clone(),
                time_zone: config.time_zone.clone(),
                clock: config.clock.clone(),
                is_dev: config.environment.is_dev(),
                is_test: config.environment.is_test(),
                test_harness: config.environment.is_test() && config.test_harness,
                hardened_cookies: config.environment.is_prod(),
                extensions: HashMap::new(),
                shutdown: watch::channel(false).0,
            }),
        }
    }

    /// The shutdown token: resolves once the server begins draining. Hold it in a
    /// long-lived handler (an SSE stream, a WebSocket loop) and end when it fires,
    /// otherwise the handler runs until the serve grace period cuts it off. See
    /// [`Shutdown`].
    pub fn shutdown(&self) -> Shutdown {
        Shutdown::new(self.inner.shutdown.subscribe())
    }

    /// Begin shutdown: every [`Shutdown`] taken from this state resolves.
    /// [`Onrush::serve`](crate::Onrush::serve) calls this when the process receives
    /// Ctrl-C or SIGTERM; call it yourself to stop a server from code, or from a
    /// test to drive the shutdown path of a handler. Idempotent.
    pub fn request_shutdown(&self) {
        self.inner.shutdown.send_replace(true);
    }

    /// Whether this application's environment is test.
    pub fn is_test(&self) -> bool {
        self.inner.is_test
    }

    /// Whether a test drives this app in the process: the test environment, and a config from
    /// [`Config::for_test`](onrush_core::Config::for_test) (its `test_harness` flag). The admin
    /// opens here as in development. `RUSH_ENV=test` with [`Config::from_env`](onrush_core::Config::from_env)
    /// is `false`, so a deployed server in the test environment keeps the admin closed.
    pub fn is_test_harness(&self) -> bool {
        self.inner.test_harness
    }

    /// Install this app's [`ErrorPages`](crate::error_pages::ErrorPages) on a bare state, the
    /// way [`Onrush::error_pages`](crate::Onrush::error_pages) does on the builder; for tests and
    /// hosts that build an `AppState` without `Onrush`. Same boot-time contract as
    /// [`manage`](Self::manage).
    pub fn error_pages(self, pages: impl crate::error_pages::ErrorPages) -> Self {
        self.manage(crate::error_pages::ErrorPagesHandle(std::sync::Arc::new(
            pages,
        )))
    }

    /// Attach an app-owned value to the state, keyed by its **type** — the way an
    /// app carries its own shared services (a client, a registry, a cache handle)
    /// without process-global statics. Chainable, boot-time only:
    ///
    /// ```ignore
    /// let app = Onrush::new(config, repo).manage(MyRegistry::new());
    /// // …later, in any controller action:
    /// let registry = state.get::<MyRegistry>().expect("managed in main");
    /// ```
    ///
    /// One value per type: managing the same type twice replaces the first value
    /// (with a warning — wrap distinct values in newtypes instead).
    ///
    /// # Panics
    ///
    /// Panics if called after the state has been cloned/shared (a router, a
    /// spawned task…) — the state is immutable once it starts traveling, which is
    /// what makes [`get`](Self::get) lock-free. Manage everything right after
    /// [`Onrush::new`](crate::Onrush::new) / `AppState::new`.
    pub fn manage<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect(
            "AppState::manage must run at boot, before the state is cloned or shared — \
             call it immediately after Onrush::new / AppState::new",
        );
        if inner
            .extensions
            .insert(TypeId::of::<T>(), Box::new(value))
            .is_some()
        {
            tracing::warn!(
                managed_type = %std::any::type_name::<T>(),
                "AppState::manage replaced an existing value of the same type — \
                 wrap distinct values in newtypes"
            );
        }
        self
    }

    /// Put a boxed value of `id` in the extension map, replacing one silently: the boot-time
    /// half of `Config::manage_override`. Same contract as [`manage`](Self::manage).
    pub(crate) fn override_boxed(
        mut self,
        id: TypeId,
        type_name: &str,
        value: Box<dyn Any + Send + Sync>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect(
            "Config::manage_override must apply at boot, before the state is cloned or shared — \
             do not clone the state before `startup()`",
        );
        if inner.extensions.insert(id, value).is_some() {
            tracing::debug!(managed_type = %type_name, "a Config override replaced a managed value");
        }
        self
    }

    /// The managed value of type `id`, type-erased: what `Config::manage_override_with` hands
    /// to its closure.
    pub(crate) fn managed_erased(&self, id: TypeId) -> Option<&(dyn Any + Send + Sync)> {
        self.inner.extensions.get(&id).map(|boxed| &**boxed)
    }

    /// An app-owned value previously attached with [`manage`](Self::manage), or
    /// `None` if no value of that type was managed.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.inner
            .extensions
            .get(&TypeId::of::<T>())
            .and_then(|boxed| boxed.downcast_ref::<T>())
    }

    /// A handle on this state's managed values, for a background [`Service`] that cannot
    /// name `AppState` (the job runner). `Onrush::serve` hands one to every service.
    ///
    /// [`Service`]: onrush_core::service::Service
    pub fn handle(&self) -> onrush_core::service::StateHandle {
        onrush_core::service::StateHandle::new(self.clone())
    }

    /// The database repository.
    pub fn repo(&self) -> &Repo {
        &self.inner.repo
    }

    /// The pub/sub hub.
    pub fn pubsub(&self) -> &PubSub {
        &self.inner.pubsub
    }

    /// The secret used to sign sessions and tokens (always the current one).
    pub fn secret(&self) -> &str {
        &self.inner.secret_key_base
    }

    /// All secrets accepted when *verifying* a session, current first: the current secret,
    /// then the previous one if a rotation is in progress. New cookies are always signed
    /// with [`secret`](Self::secret); the extra key only lets already-issued cookies keep
    /// verifying across a `SECRET_KEY_BASE` rotation.
    pub fn secrets(&self) -> Vec<&str> {
        let mut out = vec![self.inner.secret_key_base.as_str()];
        if let Some(prev) = &self.inner.secret_key_base_previous {
            out.push(prev.as_str());
        }
        out
    }

    /// The externally-visible origin (used to build absolute URLs).
    pub fn host(&self) -> &str {
        &self.inner.host
    }

    /// The zone of the app (`RUSH_TIME_ZONE`, default `UTC`). It decides where a local day
    /// starts and how a date-time is shown. See [`onrush_core::time`].
    pub fn time_zone(&self) -> onrush_core::time::TimeZone {
        self.inner.time_zone.clone()
    }

    /// The clock of the app (`Config::clock`). The system clock, except in a test that set
    /// another. The managed timestamp columns, [`today`](Self::today) and the job schedule read
    /// it. See [`onrush_core::clock`].
    pub fn clock(&self) -> onrush_core::Clock {
        self.inner.clock.clone()
    }

    /// Now, as Unix seconds, by the [clock](Self::clock) of the app. The same as `ctx.now()` in
    /// an action, a job, an MCP tool and a live view.
    pub fn now(&self) -> i64 {
        self.inner.clock.now_secs()
    }

    /// The local day that holds now, in the zone of the app, by the [clock](Self::clock) of the
    /// app. `state.today().range()` is the epoch-second range for "today's sales". A day that
    /// has a clock change is 23 or 25 hours long.
    pub fn today(&self) -> onrush_core::time::LocalDay {
        self.inner.time_zone.today_by(&self.inner.clock)
    }

    /// Whether we're running in development (controls verbose error pages).
    pub fn is_dev(&self) -> bool {
        self.inner.is_dev
    }

    /// Whether the session cookie is issued in its hardened, production form:
    /// [`session::COOKIE_NAME_PROD`](crate::session::COOKIE_NAME_PROD) (the
    /// `__Host-` prefix) with `Secure` set. `true` only in
    /// [`Environment::Production`](onrush_core::Environment::Production) —
    /// `Development` needs a cookie that survives plain HTTP on localhost
    /// (`cargo run`), and `Test` needs one the in-memory `TestClient` (which
    /// never negotiates real TLS) can round-trip. See
    /// [`session::cookie_name`](crate::session::cookie_name) and the "HTTPS and
    /// `Secure` cookies" section of the sessions docs.
    ///
    /// This one flag is deliberately what drives *both* the name and `Secure`
    /// together (see `middleware::finalize`) — an earlier version of this check
    /// computed `Secure` from [`is_dev`](Self::is_dev) alone, which made
    /// `Environment::Test` (neither dev nor prod) fall into the `else` branch and
    /// get `Secure` while still keeping the unprefixed name. That combination was
    /// never sound: a `Secure` cookie issued under a plain HTTP response is one a
    /// real browser won't store at all, so a `Test`-mode smoke run hitting a real
    /// (non-TLS) server would have silently failed to keep its session — the
    /// in-memory `TestClient` merely never noticed, because it doesn't enforce
    /// `Secure` semantics on the cookies it replays. Tying `Secure` to this flag
    /// instead of `is_dev` fixes that: `Test`, like `Development`, now gets
    /// neither the prefix nor `Secure`, which is the only combination that
    /// actually round-trips over plain HTTP. See `CHANGELOG.md` (0.5.0) for the
    /// callout.
    pub fn hardened_cookies(&self) -> bool {
        self.inner.hardened_cookies
    }
}

/// The identity key [`memoize`](macro@crate::memoize) uses for a `&AppState`
/// argument — get one with [`AppState::memoize_key`]. `#[doc(hidden)]`: an
/// implementation detail of the macro's generated code, not something app code
/// constructs or names directly (like [`memoize::macro_support`](crate::memoize::macro_support),
/// which this is the `AppState`-specific counterpart to).
///
/// Two `AppStateKey`s compare/hash equal iff they were derived from clones of the
/// same `Arc<Inner>` — never by comparing the secrets, the repo, or anything else
/// inside. `AppState` is normally a process-wide singleton (one built at boot,
/// cloned into every request), so this is almost always "is this the app," not a
/// meaningful way to distinguish two different apps.
///
/// This exists so `&AppState` can be a [`memoize`](macro@crate::memoize) argument
/// without putting identity equality on `AppState` itself: a memoized function that
/// needs data access (`state.repo()`) can take `state: &AppState` alongside its
/// real key (an id, a code), and the macro routes that argument through
/// `state.memoize_key()` behind the scenes — every caller within one process
/// passes the same handle, so it costs one pointer compare and never fragments the
/// cache. An earlier version of this put `PartialEq`/`Eq`/`Hash` directly on
/// `AppState`, so `a == b` on two ordinary `AppState` values silently meant
/// "same process" — a surprising thing for a public type's `==` to mean, and not
/// a promise this crate wants to make outside the memoize machinery. Request-scoped
/// values reconstructed per request (like [`Session`](crate::session::Session))
/// don't get this treatment: two "equal" sessions built independently wouldn't
/// share a pointer, so identity equality would be worse than useless there — pull
/// the concrete value you need (a user id, a locale code) out of them instead and
/// key on that.
#[doc(hidden)]
#[derive(Clone)]
pub struct AppStateKey(Arc<Inner>);

impl PartialEq for AppStateKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for AppStateKey {}

impl std::hash::Hash for AppStateKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

impl AppState {
    /// The [`AppStateKey`] `#[memoize]`'s generated code uses when this state is
    /// (part of) a memoized function's cache key. `#[doc(hidden)]`: call sites are
    /// macro-generated, never hand-written — see [`AppStateKey`]'s docs for why
    /// this lives here instead of on `AppState`'s own `PartialEq`/`Hash`.
    #[doc(hidden)]
    pub fn memoize_key(&self) -> AppStateKey {
        AppStateKey(self.inner.clone())
    }
}

impl FromRef<AppState> for Repo {
    fn from_ref(state: &AppState) -> Repo {
        state.inner.repo.clone()
    }
}

impl FromRef<AppState> for PubSub {
    fn from_ref(state: &AppState) -> PubSub {
        state.inner.pubsub.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_orm::Repo;

    async fn state() -> AppState {
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        AppState::new(&Config::for_test(), repo, PubSub::new())
    }

    #[tokio::test]
    async fn memoize_keys_of_clones_are_equal_by_shared_identity() {
        // `assert!(a == b)`, not `assert_eq!` — `AppStateKey` deliberately doesn't
        // derive `Debug` (it wraps the same `Inner` that carries
        // `secret_key_base`), so a failed `assert_eq!` would refuse to compile
        // rather than risk printing it.
        let a = state().await;
        let b = a.clone();
        assert!(
            a.memoize_key() == b.memoize_key(),
            "a clone shares the same Arc<Inner> — its memoize key must compare equal"
        );
    }

    #[tokio::test]
    async fn memoize_keys_of_two_independently_built_states_are_not_equal() {
        // Same config, same in-memory dsn, but two distinct `Inner`s — identity
        // equality (not structural) means these must NOT compare equal, or a
        // memoized function keyed on `&AppState` could cross-contaminate two
        // different apps (e.g. two test harnesses running in one process).
        let a = state().await;
        let b = state().await;
        assert!(a.memoize_key() != b.memoize_key());
    }

    /// Hashes `key` the same way `#[memoize]`'s `macro_support::level` would when
    /// `&AppState` is (part of) a cache key.
    fn hash_of(key: &AppStateKey) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        hasher.finish()
    }

    #[tokio::test]
    async fn memoize_key_hash_agrees_with_eq() {
        // Not a `HashSet<AppStateKey>` — clippy's `mutable_key_type` (correctly, in
        // general) distrusts a key type with interior mutability buried inside it
        // (the pool's atomics), even though our `Hash`/`Eq` only ever look at the
        // `Arc`'s address and are therefore immune to it. Hash by hand instead.
        let a = state().await;
        let b = a.clone();
        let c = state().await;

        assert_eq!(
            hash_of(&a.memoize_key()),
            hash_of(&b.memoize_key()),
            "a clone's memoize key must hash the same as the original's"
        );
        // A distinct instance is *extremely* unlikely to collide (a real hash
        // over a pointer value, not a crafted adversarial one), which is the
        // property that keeps two unrelated apps' entries from colliding.
        assert_ne!(hash_of(&a.memoize_key()), hash_of(&c.memoize_key()));
    }
}
