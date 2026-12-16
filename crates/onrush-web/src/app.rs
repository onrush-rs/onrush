//! [`Onrush`] — hold the wiring and serve.
//!
//! Because Toasty needs every model registered up front, the application builds its
//! [`Repo`] (registering resources, connecting, syncing the schema) and hands it to
//! [`Onrush::new`]. `Onrush` then owns the shared [`AppState`] and runs the HTTP server.
//!
//! ```no_run
//! # use onrush_web::prelude::*;
//! # use onrush_core::Config;
//! # use onrush_orm::Repo;
//! # use axum::{Router, routing::get};
//! # async fn run() -> onrush_core::Result<()> {
//! # use onrush_orm::Resource;
//! # #[derive(toasty::Model, Resource)] struct Post { #[key] #[auto] id: Uuid, title: String }
//! let config = Config::from_env()?;
//! let repo = Repo::builder().register::<Post>().connect(&config.database_url).await?;
//! repo.sync_schema().await?;
//!
//! let app = Onrush::new(config, repo).templates("templates");
//! let router = Router::new().route("/", get(|| async { "Hello from rush!" }));
//! app.serve(router).await
//! # }
//! ```
//!
//! The process-global installers an app used to call by hand (the assets config, the
//! template dir and its env hooks) are *declared* on the builder and applied by
//! [`Onrush::startup`] in one fixed, documented order — see that method. Work owned by
//! an extension crate (compiling mail templates, installing translated error pages)
//! joins the same ordered sequence through [`Onrush::boot`].

use std::path::{Path, PathBuf};

use axum::Router;
use axum::extract::DefaultBodyLimit;
use onrush_core::service::Service;
use onrush_core::{Config, Context, logging};
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_view::assets::Assets;
use onrush_view::minijinja::Environment;
use tokio::net::TcpListener;
use tower_http::catch_panic::CatchPanicLayer;

use crate::PolicyRouter;
use crate::middleware::security_headers;
use crate::state::AppState;

/// A hook registered with [`Onrush::template_env`], applied to every template
/// environment onrush builds.
type EnvHook = Box<dyn Fn(&mut Environment<'static>) + Send + Sync + 'static>;

/// Boot work an app (or an extension crate) registers with [`Onrush::boot`]; run by
/// [`Onrush::startup`] once the template dir and its env hooks are installed.
///
/// A plain closure rather than a trait, deliberately: the crates that own this kind
/// of work (`onrush-mailer`, `onrush-i18n`, …) already *depend on* onrush-web, so a
/// trait defined here could only be implemented by them behind their optional
/// `onrush-web` feature — whereas a closure needs no coordination at all, and their
/// installers already speak [`onrush_core::Result`].
type BootStep = Box<dyn Fn(&AppState) -> onrush_core::Result<()> + Send + Sync + 'static>;

/// A booted rush application: configuration plus shared state, ready to serve.
pub struct Onrush {
    config: Config,
    state: AppState,
    /// Declared wiring, applied by [`Onrush::startup`] in one fixed order.
    assets: Option<Assets>,
    templates: Option<PathBuf>,
    env_hooks: Vec<EnvHook>,
    boot_steps: Vec<BootStep>,
    /// Set by the first [`startup`](Self::startup), which makes a second one a no-op —
    /// so an app whose `build_app` starts up (for the test path) can still hand the
    /// same value to [`serve`](Self::serve).
    started: bool,
    /// Set by [`shutdown_grace`](Self::shutdown_grace); `None` falls back to
    /// `RUSH_SHUTDOWN_GRACE`, then the 10 s default.
    shutdown_grace: Option<std::time::Duration>,
    /// `Some` once [`request_timeout`](Self::request_timeout) was called; beats the env var.
    request_timeout: Option<Option<std::time::Duration>>,
    /// Background services, started by `serve` in registration order.
    /// Behind a `Mutex` so `Onrush` stays `Sync` (`Service` is only `Send`).
    services: std::sync::Mutex<Vec<Box<dyn Service>>>,
    /// Set by [`service_grace`](Self::service_grace); `None` means [`DEFAULT_SERVICE_GRACE`].
    service_grace: Option<std::time::Duration>,
    /// Set by [`start_services`](Self::start_services): start services under `Environment::Test`.
    start_services_in_test: bool,
}

/// How long each background service gets to shut down after the HTTP drain.
const DEFAULT_SERVICE_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Extra time the server allows a service beyond the deadline it was handed, so a
/// service that enforces its own deadline can finish reporting before it is dropped.
const SERVICE_SHUTDOWN_SLACK: std::time::Duration = std::time::Duration::from_millis(500);

/// The app-wide request timeout: an explicit `request_timeout(..)` call wins, then
/// `RUSH_REQUEST_TIMEOUT`, then the 30 s default. `None` means no timeout.
pub(crate) fn resolve_request_timeout(
    explicit: Option<Option<std::time::Duration>>,
    raw: Option<&str>,
) -> Result<Option<std::time::Duration>, String> {
    match explicit {
        Some(explicit) => Ok(explicit),
        None => crate::timeout::parse_request_timeout(raw),
    }
}

/// Boot warning: a registered resource prints a user (the History of an `audited` resource, an
/// `#[rush(actor)]` owner column), but the repo does not know the user model, so the pages print
/// the raw user id. Here, not in `Repo::connect`: the subscriber exists only after
/// `Onrush::new`. Once per process, so a test binary that boots an app per test prints one line.
fn warn_unknown_actor_model(repo: &onrush_orm::Repo) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    let names = repo.resources_without_actor_model();
    if names.is_empty() || WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::warn!(
        resources = %names.join(", "),
        "these resources print a user (an `#[rush(actor)]` owner column or the History of \
         `audited`), but the repo does not know the user model, so the pages print the raw user \
         id: name the model with `Repo::builder().actor_model::<User>()` (or `claims_from`) \
         where you build the repo. To print a label, not the id, give the model a \
         `#[rush(label)]` column or `label_with`: every viewer who may read a user row reads \
         it, so label no private column (an email) of a user model that anyone may read"
    );
}

impl Onrush {
    /// Assemble the application from a [`Config`] and a ready [`Repo`]. Initializes
    /// logging and the pub/sub hub.
    pub fn new(config: Config, repo: Repo) -> Self {
        Self::build(config, repo, true)
    }

    fn build(config: Config, repo: Repo, repo_from_config: bool) -> Self {
        logging::init(config.environment);
        tracing::info!(env = %config.environment, "booting onrush");
        // `Config::from_env` runs before logging exists, so say here (once the
        // subscriber is installed) which file the data actually lives in.
        if repo_from_config
            && !config.environment.is_test()
            && let Some(path) = config.sqlite_file_path()
        {
            tracing::info!("database: SQLite file {}", path.display());
        }

        // Surface the easy-to-miss dev defaults so "where did this .db file come
        // from / why do my sessions reset" never becomes a debugging session.
        if config.environment.is_dev() {
            tracing::info!("using configured database");
            if config.secret_key_base == Config::DEV_SECRET {
                tracing::warn!(
                    "using the development SECRET_KEY_BASE — set SECRET_KEY_BASE (try `rush gen secret`) before deploying"
                );
            }
        }

        let pubsub = PubSub::new();
        let state = AppState::new(&config, repo, pubsub);
        Onrush {
            config,
            state,
            assets: None,
            templates: None,
            env_hooks: Vec::new(),
            boot_steps: Vec::new(),
            started: false,
            shutdown_grace: None,
            request_timeout: None,
            services: std::sync::Mutex::new(Vec::new()),
            service_grace: None,
            start_services_in_test: false,
        }
    }

    /// Default request timeout for every route group. Without this call the default
    /// is [`DEFAULT_REQUEST_TIMEOUT`](crate::timeout::DEFAULT_REQUEST_TIMEOUT)
    /// (30 s, or `RUSH_REQUEST_TIMEOUT`); `None` means no timeout. Overrides `RUSH_REQUEST_TIMEOUT`; a group overrides this with
    /// [`PolicyRouter::timeout`] or [`PolicyRouter::no_timeout`]. On expiry the
    /// handler is cancelled at an await point and the client gets a `503` with
    /// `Retry-After`. Reading request headers is not covered: that needs a
    /// fronting proxy. `Some(Duration::ZERO)` means no timeout, like
    /// `RUSH_REQUEST_TIMEOUT=0`.
    ///
    /// The limit includes reading the request body. The handler is dropped at an
    /// await point, so writes made outside a transaction may be half done: keep
    /// multi-step writes in one transaction.
    pub fn request_timeout(mut self, limit: Option<std::time::Duration>) -> Self {
        self.request_timeout = Some(limit.filter(|d| !d.is_zero()));
        self
    }

    /// Assemble an application that has **no database**: a marketing site, a status
    /// page, a webhook relay — anything whose handlers never touch [`Repo`].
    ///
    /// The state still carries a repo (it is what `Conn`/`AppState` hand to a
    /// handler, and making it optional would push an `unwrap` into every caller), so
    /// this connects a private, empty in-memory SQLite with **no models registered**.
    /// Nothing is stored in it and nothing can be queried out of it: the point is
    /// that the app doesn't have to declare a dummy model just to satisfy
    /// [`new`](Self::new) and the schema preflight — with no models registered,
    /// [`check_schema`](onrush_orm::Repo::check_schema) has nothing to verify and
    /// passes trivially.
    ///
    /// Reach for [`new`](Self::new) the moment a real model appears.
    pub async fn stateless(config: Config) -> onrush_core::Result<Self> {
        config.validate()?;
        let repo = Repo::builder().connect("sqlite::memory:").await?;
        Ok(Self::build(config, repo, false))
    }

    /// Attach app-owned shared state (a registry, a client, a cache…), readable
    /// anywhere the [`AppState`] travels via `state.get::<T>()`. Chainable; call
    /// right after [`new`](Self::new), before the state is cloned into a router.
    /// See [`AppState::manage`] for the full contract.
    ///
    /// A [`Config::manage_override`] of `T` wins: after [`startup`](Self::startup) has applied
    /// it, a later `manage` of the same type keeps the override.
    pub fn manage<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        let id = std::any::TypeId::of::<T>();
        if self.started
            && self
                .config
                .managed_overrides()
                .iter()
                .any(|o| o.type_id() == id)
        {
            tracing::debug!(
                managed_type = %std::any::type_name::<T>(),
                "a Config override keeps its value over a later Onrush::manage"
            );
            return self;
        }
        self.state = self.state.manage(value);
        self
    }

    /// Install this app's error-page renderer: it sees the request, the session
    /// and the app state, and can pick the locale per request. Without a renderer, `errors/{status}.html`
    /// (then `errors/default.html`) is used when the app's templates have it, and
    /// otherwise the built-in page. See [`crate::error_pages`].
    pub fn error_pages(self, pages: impl crate::error_pages::ErrorPages) -> Self {
        self.manage(crate::error_pages::ErrorPagesHandle(std::sync::Arc::new(
            pages,
        )))
    }

    /// Choose the [`Assets`] every rendered layout links (htmx, the stylesheet, a
    /// CSS framework). Applied by [`startup`](Self::startup); replaces
    /// [`onrush_view::assets::configure`], which stays available as an escape hatch
    /// for code that has no `Onrush` to hang it on.
    pub fn assets(mut self, assets: Assets) -> Self {
        self.assets = Some(assets);
        self
    }

    /// Render `.html` pages from `dir`. Applied by [`startup`](Self::startup) —
    /// which then also *parses* every template there, so a typo is a named boot
    /// failure rather than a `500` on the first render.
    ///
    /// # A relative `dir` follows the working directory, not the crate
    ///
    /// The path is absolutized against the process working directory, so
    /// `.templates("templates")` means "a `templates/` directory next to wherever
    /// this process was started". That is the right thing for an application —
    /// templates ship beside the binary and the path follows the deployment — and it
    /// is what `rush new` scaffolds.
    ///
    /// It is the wrong thing for code that must boot from *any* directory: an
    /// example inside a Cargo workspace (`cargo run -p blog` runs with *your* cwd,
    /// not the crate root) or a test binary. Those pin the path to their own source
    /// tree at compile time with [`crate_dir!`](onrush_view::crate_dir):
    ///
    /// ```ignore
    /// use onrush_view::crate_dir;
    /// let app = Onrush::new(config, repo).templates(crate_dir!("templates"));
    /// ```
    ///
    /// This crate can't do that resolution for you: `CARGO_MANIFEST_DIR` is set per
    /// *compiled crate*, so read here it would name onrush-web's own source
    /// directory — only a macro expanded in the caller sees the app's. And it is a
    /// build-time path baked into the binary, so a deployed app must not use it: the
    /// directory exists only on the machine that compiled it.
    ///
    /// Under the hood this is [`onrush_view::templating::configure_dir`], whose
    /// first call wins process-wide. Several `Onrush` values in one process (test
    /// binaries build one per test) therefore share the first dir configured;
    /// pointing them at the same dir — the normal case — is a no-op, and a second,
    /// *different* dir is ignored with a warning.
    pub fn templates(mut self, dir: impl AsRef<Path>) -> Self {
        self.templates = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Extend every template [`Environment`] onrush builds — custom filters and
    /// functions, an i18n `t()`, the cached-fragment `cached_include`. Applied by
    /// [`startup`](Self::startup); chainable, and hooks run in registration order.
    ///
    /// ```ignore
    /// let app = Onrush::new(config, repo)
    ///     .templates("templates")
    ///     .template_env(|env| env.add_filter("shout", |s: String| s.to_uppercase()));
    /// ```
    ///
    /// Under the hood this is [`onrush_view::templating::configure_env`], which
    /// registers into a process-global list: engines are built lazily and hooks
    /// registered after the first build are ignored (with a warning), so in a test
    /// binary that builds many apps only the hooks of the first one to start up
    /// actually reach the engine.
    pub fn template_env(
        mut self,
        hook: impl Fn(&mut Environment<'static>) + Send + Sync + 'static,
    ) -> Self {
        self.env_hooks.push(Box::new(hook));
        self
    }

    /// Register boot work that must run in the framework's fixed startup order —
    /// the hook extension crates plug their own process-global installers into,
    /// instead of the app calling them by hand at exactly the right moment:
    ///
    /// ```ignore
    /// let app = Onrush::new(config, repo)
    ///     .templates("templates")
    ///     // Compiles templates/mail/*.mjml. Needs the templates dir *and* the env
    ///     // hooks above to be installed first — which is precisely what running
    ///     // here, rather than at some line in `main`, guarantees.
    ///     .boot(|_state| onrush_mailer::configure_mail_templates().map(drop));
    /// ```
    ///
    /// Steps run in registration order, after the assets/templates/env-hook
    /// installs and before the preflights (see [`startup`](Self::startup)). A step
    /// gets the [`AppState`], so it can reach the repo, the pub/sub hub and any
    /// `manage`d value; returning an `Err` aborts the boot with that error.
    pub fn boot(
        mut self,
        step: impl Fn(&AppState) -> onrush_core::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.boot_steps.push(Box::new(step));
        self
    }

    /// Register a background [`Service`] (a job runner, a cluster node, ...) that
    /// lives as long as the server. [`serve`](Self::serve) and its variants start
    /// services in registration order once the app has booted and the listener is
    /// bound, and, after the HTTP drain, shut them down in **reverse** order, each
    /// within [`service_grace`](Self::service_grace). A service that fails to start
    /// aborts `serve` (the ones already started are shut down first).
    ///
    /// Nothing starts under [`Environment::Test`](onrush_core::Environment::Test)
    /// unless the test asks with [`start_services`](Self::start_services), and
    /// [`final_router`](Self::final_router) never starts services: a router built for
    /// `oneshot` calls must not spawn workers behind the test's back.
    ///
    /// ```ignore
    /// let runner = onrush::jobs::JobRunner::new(app.repo().clone()).register::<SendWelcomeEmail>();
    /// app.service(runner).serve(router).await
    /// ```
    pub fn service(mut self, service: impl Service) -> Self {
        self.services
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Box::new(service));
        self
    }

    /// How long each [`service`](Self::service) gets to shut down after the HTTP
    /// drain (default 10 s). A service still running past its deadline is abandoned.
    pub fn service_grace(mut self, grace: std::time::Duration) -> Self {
        self.service_grace = Some(grace);
        self
    }

    /// Start registered services even under [`Environment::Test`](onrush_core::Environment::Test),
    /// for a test that drives [`serve_on`](Self::serve_on) and wants the real thing.
    pub fn start_services(mut self) -> Self {
        self.start_services_in_test = true;
        self
    }

    /// Apply everything declared on the builder, in **one fixed order**, and run the
    /// boot preflights:
    ///
    /// 1. [`assets`](Self::assets) — the layout's script/stylesheet choices;
    /// 2. [`templates`](Self::templates) — the template dir (first call wins
    ///    process-wide);
    /// 3. [`template_env`](Self::template_env) hooks, in registration order — before
    ///    any engine is built, so every hook reaches it;
    /// 4. [`boot`](Self::boot) steps, in registration order — after 2 and 3, which is
    ///    the ordering contract `onrush_mailer::configure_mail_templates` needs (it
    ///    resolves `mail/` under the configured dir and snapshots the env hooks into
    ///    the mail environment);
    /// 5. the schema preflight — the registered models verified against the live
    ///    database ([`Repo::check_schema`](onrush_orm::Repo)), catching a skipped
    ///    `sync_schema` or a drifted schema before it becomes a driver panic;
    /// 6. the template preflight — every template under the configured dir parsed
    ///    ([`templating::check`](onrush_view::templating::check)), so a broken
    ///    template (or a dir that doesn't exist) fails here with the file named
    ///    instead of `500`ing the first page render.
    ///
    /// [`serve`](Self::serve) calls this itself, so an app that just serves never
    /// has to. Call it directly when the app is driven **without a listener** — a
    /// test harness building a router around `app.state()` — so the test path boots
    /// through the same sequence production does. A second call is a no-op, which is
    /// what lets a `build_app()` helper start up and its caller still `serve()`.
    pub async fn startup(mut self) -> onrush_core::Result<Self> {
        self.config.validate()?;
        if self.started {
            return Ok(self);
        }
        self.started = true;

        // `Config::manage_override`: after the app's own `.manage(..)`, before any boot step.
        for o in self.config.managed_overrides() {
            let value = o.make(self.state.managed_erased(o.type_id()));
            self.state = self.state.override_boxed(o.type_id(), o.type_name(), value);
        }
        if let Some(assets) = self.assets.take() {
            onrush_view::assets::configure(assets);
        }
        // Before any template loads: the engine variant follows the app's environment.
        onrush_view::templating::configure_development(self.config.environment.is_dev());
        if let Some(dir) = self.templates.take() {
            onrush_view::templating::configure_dir(dir);
        }
        for hook in std::mem::take(&mut self.env_hooks) {
            onrush_view::templating::configure_env(hook);
        }
        for step in std::mem::take(&mut self.boot_steps) {
            step(&self.state)?;
        }

        // Toasty's SQLite driver panics on its own connection thread for missing
        // schema, where no error mapping can reach it — pre-flight here instead.
        self.state.repo().check_schema().await?;
        warn_unknown_actor_model(self.state.repo());
        // Same fail-at-boot contract for the view layer: parse every configured
        // template now, while the error can still name the file and stop the boot.
        // A refusal: the fix is in the app's templates or in the deploy (a missing or
        // cwd-relative templates dir), never in onrush.
        onrush_view::templating::check()
            .map_err(|e| onrush_core::Error::refusal(format!("template preflight failed: {e}")))?;
        Ok(self)
    }

    /// The shared application state — pass clones into your router/middleware.
    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Shortcut to the database repository.
    pub fn repo(&self) -> &Repo {
        self.state.repo()
    }

    /// Shortcut to the pub/sub hub.
    pub fn pubsub(&self) -> &PubSub {
        self.state.pubsub()
    }

    /// The resolved configuration.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Wrap a state-bound router in rush's app-wide guards (used by [`serve`](Self::serve);
    /// exposed so custom servers and tests get the same hardening):
    ///
    /// * `DefaultBodyLimit` caps the request body at `max_body_bytes` so one oversized
    ///   request can't exhaust memory (over-limit → `413 Payload Too Large`).
    /// * `CatchPanicLayer` (with [`PanicResponder`](crate::error::PanicResponder)) turns
    ///   a panic in a handler into a logged `500` instead of dropping the connection
    ///   with no response. In development the panic message is rendered on the styled
    ///   error page (with hints for the common Toasty boot mistakes); in production the
    ///   message is never sent to the client.
    /// * [`security_headers`] sets conservative
    ///   security response headers (`X-Content-Type-Options`, `X-Frame-Options`,
    ///   `Referrer-Policy`) on every response.
    /// * [`observe`](crate::observe::observe) assigns a per-request `x-request-id`,
    ///   times the request into the [`metrics`](crate::metrics) registry, and logs one
    ///   structured access line tagged with that id.
    /// * [`pipeline_coverage_guard`](crate::middleware::pipeline_coverage_guard)
    ///   checks every state-changing (`POST`/`PUT`/`PATCH`/`DELETE`) response for the
    ///   [`PipelineCovered`](crate::middleware::PipelineCovered) marker the pipelines
    ///   insert. A route accidentally wired outside `browser_pipeline`/`api_pipeline`
    ///   — where the session doesn't persist and CSRF is silently off — is warned
    ///   about once per route in development, error-logged once per route in
    ///   production. This response-time diagnostic cannot prevent side effects;
    ///   strict enforcement belongs to `final_router` and `PolicyRouter` before
    ///   startup. Deliberately pipeline-free routes (webhooks with their
    ///   own auth) certify themselves with
    ///   [`mark_pipeline_covered`](crate::middleware::mark_pipeline_covered).
    pub fn harden(router: Router, max_body_bytes: usize) -> Router {
        router
            // Innermost of the app-wide layers: a panic unwinds *past* the guard to
            // CatchPanicLayer, so a panicking pipelined route isn't misflagged as
            // uncovered just because its marker never got inserted.
            .layer(axum::middleware::from_fn(
                crate::middleware::pipeline_coverage_guard,
            ))
            .layer(DefaultBodyLimit::max(max_body_bytes))
            .layer(axum::middleware::from_fn_with_state(
                max_body_bytes,
                crate::body_limit::limit,
            ))
            .layer(CatchPanicLayer::custom(crate::error::PanicResponder))
            .layer(axum::middleware::from_fn(security_headers))
            .layer(axum::middleware::from_fn(crate::observe::observe))
    }

    /// Merge the dev-only browser-reload endpoints (see [`crate::dev_reload`])
    /// onto `router` when `is_dev` — the **only** place they are ever mounted, so
    /// a production process (`is_dev == false`, always, for
    /// [`Environment::Production`](onrush_core::Environment::Production)) serves
    /// no such route at all: not "refuses it", genuinely does not have it.
    /// Certified pipeline-free with `mark_pipeline_covered`: the endpoint sits
    /// outside `browser_pipeline`/`api_pipeline` on purpose (see the module doc
    /// for why that's fine here), so [`serve`](Self::serve)'s pipeline-coverage
    /// guard doesn't warn about it. Factored out of `serve` so the gating itself
    /// is unit-testable without binding a real listener.
    fn merge_dev_reload(router: Router<AppState>, is_dev: bool) -> Router<AppState> {
        if !is_dev {
            return router;
        }
        router.merge(crate::dev_reload::routes().layer(axum::middleware::from_fn(
            crate::middleware::mark_pipeline_covered,
        )))
    }

    /// Boot and build the exact application router used by `serve`, without binding.
    ///
    /// This **consumes** the app. Take what a test needs before the call: `app.state().clone()`,
    /// and `job_runner(&app)` (the runner that `rush gen job` wires) to drain jobs.
    /// Strict mode requires a `PolicyRouter`; an opaque Axum router is rejected
    /// before boot hooks or handlers run because its pipeline coverage is unknowable.
    pub async fn final_router(
        self,
        router: impl Into<PolicyRouter>,
    ) -> onrush_core::Result<Router> {
        let raw = std::env::var("RUSH_REQUEST_TIMEOUT").ok();
        self.final_router_with(router, raw.as_deref()).await
    }

    /// [`final_router`](Self::final_router) with the `RUSH_REQUEST_TIMEOUT` value
    /// passed in, so the boot order is testable without touching the environment.
    pub(crate) async fn final_router_with(
        self,
        router: impl Into<PolicyRouter>,
        raw_timeout: Option<&str>,
    ) -> onrush_core::Result<Router> {
        let router = router.into();
        self.config.validate()?;
        if !self
            .services
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
        {
            tracing::info!(
                "background services are registered but final_router never starts them; \
                 only Onrush::serve / serve_on start services (under Environment::Test, \
                 also call Onrush::start_services())"
            );
        }
        // Before `startup()`: boot hooks must not run on an invalid configuration.
        let timeout = resolve_request_timeout(self.request_timeout, raw_timeout)
            .map_err(onrush_core::Error::refusal)?;
        if self.config.strict_pipeline && !router.certified {
            return Err(onrush_core::Error::refusal(
                "strict pipeline startup rejected an opaque Axum router; construct PolicyRouter::browser, ::api, or ::independently_authenticated after composing all raw routes and fallbacks",
            ));
        }
        let this = self.startup().await?;
        let outer_body_limit = this.config.max_body_bytes.max(router.max_body_bytes);
        let router = Self::merge_dev_reload(
            router.run(crate::policy_router::GroupDefaults {
                max_body: this.config.max_body_bytes,
                timeout,
            }),
            this.config.environment.is_dev(),
        )
        .layer(axum::middleware::from_fn_with_state(
            this.state.clone(),
            crate::csp::csp_nonce_middleware,
        ));
        let app = Self::harden(router.with_state(this.state.clone()), outer_body_limit);
        let dev = this.config.environment.is_dev();
        let test = this.config.environment.is_test();
        let state = this.state.clone();
        Ok(app.layer(axum::middleware::from_fn(
            move |mut req: axum::extract::Request, next: axum::middleware::Next| {
                let state = state.clone();
                async move {
                    req.extensions_mut().insert(crate::middleware::FinalizedApp);
                    // Captured now: the request is consumed by `next`. One shared
                    // head serves the pipeline and this layer (error pages render
                    // from the original URI, whatever routing did to it).
                    let head =
                        std::sync::Arc::new(crate::error_pages::RequestHead::from_request(&req));
                    req.extensions_mut().insert(head.clone());
                    let alerts = state.get::<crate::alerts::AlertStatus>();
                    let start = alerts.map(|_| std::time::Instant::now());
                    let resp = onrush_core::error::with_environment(dev, test, next.run(req)).await;
                    if let (Some(alerts), Some(start)) = (alerts, start) {
                        alerts.request(resp.status().is_server_error(), start.elapsed());
                    }
                    // Whatever no pipeline rendered: axum's empty 404/405 for an
                    // unmatched URL or wrong method, and errors raised outside one.
                    let locale = crate::error_pages::LazyLocale::new(head.clone(), &state);
                    let session = resp.extensions().get::<crate::session::Session>().cloned();
                    let cx = crate::error_pages::RenderCx {
                        state: &state,
                        head: &head,
                        locale: &locale,
                        session: session.as_ref(),
                        in_pipeline: false,
                        default_json: false,
                    };
                    onrush_core::error::with_environment(dev, test, async {
                        crate::error_pages::render_error_response(&cx, resp)
                    })
                    .await
                }
            },
        )))
    }

    /// How long [`serve`](Self::serve) waits for in-flight requests after a shutdown
    /// signal before dropping the rest. Without this, the `RUSH_SHUTDOWN_GRACE`
    /// environment variable (`30`, `30s`, `500ms`, `2m`) applies, else 10 seconds.
    /// Streams that watch [`AppState::shutdown`] end as soon as the drain begins;
    /// the grace period bounds everything that does not.
    pub fn shutdown_grace(mut self, grace: std::time::Duration) -> Self {
        self.shutdown_grace = Some(grace);
        self
    }

    /// Bind the configured address and serve `router` until Ctrl-C **or** SIGTERM,
    /// draining in-flight requests gracefully for at most the
    /// [`shutdown_grace`](Self::shutdown_grace) period.
    ///
    /// Uses [`final_router`](Self::final_router) for validation and all middleware,
    /// then binds with real connection peer metadata. Invalid configurations and
    /// uncertified strict routers fail before boot hooks or listener binding.
    pub async fn serve(self, router: impl Into<PolicyRouter>) -> onrush_core::Result<()> {
        self.serve_with(router, |router| router).await
    }

    /// [`serve`](Self::serve) for apps that wrap the finished router in their own
    /// layers (client-IP attribution, a locale prefix, ...): `wrap` receives the
    /// router [`final_router`](Self::final_router) built and returns the one to
    /// serve. An app that used to add layers after `final_router` and then call
    /// `axum::serve` itself moves those layers, in the same order, into `wrap`.
    /// Connection peer metadata (`ConnectInfo<SocketAddr>`), the shutdown
    /// token and the bounded drain are all kept.
    pub async fn serve_with(
        self,
        router: impl Into<PolicyRouter>,
        wrap: impl FnOnce(Router) -> Router,
    ) -> onrush_core::Result<()> {
        self.serve_impl(router.into(), wrap, None, shutdown_signal())
            .await
    }

    /// [`serve_with`](Self::serve_with) on a listener you already hold (your own
    /// socket-activation handling, an ephemeral port in a test) and a shutdown
    /// trigger of your choosing instead of Ctrl-C/SIGTERM. When `signal` resolves
    /// the shutdown token fires and the drain starts, exactly as for a signal.
    ///
    /// Pass `|r| r` as `wrap` when there is nothing to add. An app that wraps the
    /// router in its own layers moves each of them into `wrap`, and one that has its
    /// own stricter listener adoption (`LISTEN_PID` checks, `F_DUPFD_CLOEXEC`, a
    /// `local_addr` check) keeps it by passing the listener it built here.
    pub async fn serve_on(
        self,
        listener: TcpListener,
        router: impl Into<PolicyRouter>,
        wrap: impl FnOnce(Router) -> Router,
        signal: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> onrush_core::Result<()> {
        self.serve_impl(router.into(), wrap, Some(listener), signal)
            .await
    }

    async fn serve_impl(
        mut self,
        router: PolicyRouter,
        wrap: impl FnOnce(Router) -> Router,
        listener: Option<TcpListener>,
        signal: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> onrush_core::Result<()> {
        let config = self.config.clone();
        let grace = crate::shutdown::resolve_grace(
            self.shutdown_grace,
            std::env::var_os(crate::shutdown::GRACE_ENV).as_deref(),
        )
        .map_err(onrush_core::Error::refusal)?;
        let state = self.state.clone();
        let mut services = std::mem::take(
            self.services
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let service_grace = self.service_grace.unwrap_or(DEFAULT_SERVICE_GRACE);
        if config.environment.is_test() && !self.start_services_in_test {
            if !services.is_empty() {
                tracing::info!(
                    services = services.len(),
                    "not starting the registered background services under Environment::Test \
                     (call Onrush::start_services() to start them in a test)"
                );
            }
            services.clear();
        }
        let app = wrap(self.final_router(router).await?);
        // A listener handed down by whoever started us (`rush dev`, systemd socket
        // activation, systemfd) is preferred over binding our own — see
        // `inherited_listener`. Falling back to `bind` is not an error path: it is the
        // ordinary case for `cargo run` and for production without socket activation.
        let listener = match listener {
            Some(listener) => listener,
            None => match inherited_listener(config.bind_addr) {
                Some(std_listener) => {
                    std_listener
                        .set_nonblocking(true)
                        .context("could not set the inherited listener non-blocking")?;
                    TcpListener::from_std(std_listener)
                        .context("could not adopt the inherited listener")?
                }
                // A refusal: the address is in use or not ours, which the operator fixes.
                None => TcpListener::bind(config.bind_addr).await.map_err(|e| {
                    onrush_core::Error::refusal(format!("could not bind {}: {e}", config.bind_addr))
                })?,
            },
        };

        let addr = listener.local_addr().context("could not read local addr")?;
        tracing::info!(%addr, "onrush is listening — visit {}", config.host);

        let mut signal = Box::pin(signal);
        let mut running = Vec::with_capacity(services.len());
        let mut start_error = None;
        let mut signalled_during_start = false;
        for mut service in services {
            let name = service.name().to_owned();
            service.attach_state(state.handle());
            if !service.enabled() {
                tracing::debug!(service = %name, "background service is disabled; not starting it");
                continue;
            }
            // A `start` that hangs (a cluster node waiting on the network) must not
            // make the process ignore SIGTERM: the signal races each start.
            let started = tokio::select! {
                started = service.start() => started,
                () = &mut signal => {
                    tracing::warn!(
                        service = %name,
                        "shutdown signal received while a background service was starting; \
                         stopping the ones already started"
                    );
                    signalled_during_start = true;
                    break;
                }
            };
            match started.with_context(|| format!("service `{name}` failed to start")) {
                Ok(started) => {
                    tracing::info!(service = %name, "background service started");
                    running.push((name, started));
                }
                Err(err) => {
                    start_error = Some(err);
                    break;
                }
            }
        }
        // On the two early exits the HTTP server never ran, so flip the app's shutdown
        // token here: anything a boot hook spawned on `requested()` must see the stop too.
        let result = match start_error {
            Some(err) => {
                state.request_shutdown();
                Err(err)
            }
            None if signalled_during_start => {
                state.request_shutdown();
                Ok(())
            }
            None => crate::serve::run(listener, app, state, grace, signal).await,
        };
        // After the HTTP drain: stop services in reverse start order.
        while let Some((name, started)) = running.pop() {
            match tokio::time::timeout(
                service_grace.saturating_add(SERVICE_SHUTDOWN_SLACK),
                started.shutdown(service_grace),
            )
            .await
            {
                Ok(()) => tracing::info!(service = %name, "background service stopped"),
                Err(_) => tracing::warn!(
                    service = %name,
                    grace_ms = service_grace.as_millis() as u64,
                    "background service did not stop within its deadline; abandoning it \
                     (raise Onrush::service_grace to wait longer)"
                ),
            }
        }

        // Flush any buffered OpenTelemetry spans before exit (no-op without the `otel` feature).
        onrush_core::logging::shutdown_otel();
        result
    }
}

/// Resolve when the process receives Ctrl-C **or** SIGTERM — whichever comes first.
/// Every container orchestrator (Docker, Kubernetes, systemd, Fly, Render) stops a
/// process with SIGTERM, not Ctrl-C's SIGINT; without this, `axum::serve`'s graceful
/// drain never engages under a real deploy and in-flight requests are severed
/// mid-response the instant the orchestrator's kill timeout expires.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("shutdown signal received (Ctrl-C)"),
        _ = terminate => tracing::info!("shutdown signal received (SIGTERM)"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    /// `Onrush` must stay `Sync` (apps hold `&Onrush` across awaits in `Send` futures).
    #[test]
    fn onrush_is_sync() {
        fn assert_sync<T: Sync>() {}
        assert_sync::<super::Onrush>();
    }

    /// The receiving half of the socket handoff, exercised on a real socket.
    ///
    /// One test rather than several because `adopt_listener` reads process globals — the
    /// environment and a take-once flag — and cargo runs tests as threads of one process, so
    /// separate tests would race each other's `LISTEN_FDS`. Sequencing them here makes that
    /// explicit instead of flaky.
    ///
    /// It hands over a descriptor it owns rather than the literal fd 3. Writing onto fd 3
    /// would close whatever this process already has there (the harness's, the runtime's), and
    /// Rust's I/O safety checks abort on that — which is precisely what happened: the first
    /// version passed locally, where fd 3 was free, and killed the whole test binary on CI,
    /// where it wasn't.
    #[cfg(unix)]
    #[test]
    fn socket_handoff_is_adopted_only_when_it_is_ours() {
        use std::net::{SocketAddr, TcpListener};
        use std::os::fd::IntoRawFd;

        let held = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr: SocketAddr = held.local_addr().expect("addr");
        // Give up ownership: from here the raw number is ours to hand to `adopt_listener`,
        // and nothing else in this process believes it owns it.
        let fd = held.into_raw_fd();

        // No announcement: nothing is adopted, however real the socket is.
        unsafe { std::env::remove_var("LISTEN_FDS") };
        assert!(
            super::adopt_listener(fd, addr).is_none(),
            "a socket must not be adopted without LISTEN_FDS announcing it"
        );

        // Announced, but for a different address than this app is configured to bind: refused,
        // because serving a port the developer did not configure is worse than no handoff.
        unsafe { std::env::set_var("LISTEN_FDS", "1") };
        let elsewhere: SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert!(
            super::adopt_listener(fd, elsewhere).is_none(),
            "a handoff for another address must be refused"
        );

        // …and refusing it must leave the descriptor open for its real owner, not close it.
        // SAFETY: reading the flags of a descriptor this test owns and still expects to exist.
        assert!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0,
            "a refused handoff closed the socket it declined"
        );

        // The matching case: adopted, and it is the same socket.
        unsafe { std::env::set_var("LISTEN_FDS", "1") };
        let adopted = super::adopt_listener(fd, addr).expect("a matching handoff is adopted");
        assert_eq!(adopted.local_addr().unwrap(), addr);
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );

        // Reading it consumed the announcement, so a subprocess cannot re-adopt it.
        assert!(
            std::env::var("LISTEN_FDS").is_err(),
            "LISTEN_FDS must be cleared once consumed"
        );

        // And even re-announced, a second adoption is refused: two owners of one descriptor
        // would close it twice.
        unsafe { std::env::set_var("LISTEN_FDS", "1") };
        assert!(
            super::adopt_listener(fd, addr).is_none(),
            "the same process must never adopt a handoff twice"
        );
        unsafe { std::env::remove_var("LISTEN_FDS") };
        // `adopted` owns the descriptor now and closes it on drop.
    }

    use super::shutdown_signal;
    use std::time::Duration;

    /// The regression this test pins: before this fix, `shutdown_signal` only
    /// awaited `ctrl_c()`, so every orchestrator (Docker/Kubernetes/systemd/Fly/
    /// Render) — which all stop containers with SIGTERM, never Ctrl-C's SIGINT —
    /// killed the process outright instead of engaging axum's graceful drain.
    #[tokio::test]
    async fn resolves_on_sigterm_not_just_ctrl_c() {
        let handle = tokio::spawn(shutdown_signal());
        // Give the spawned task a moment to install the signal listener before
        // raising — tokio's listener takes over SIGTERM's disposition once
        // installed, so this does not kill the test process.
        tokio::time::sleep(Duration::from_millis(50)).await;
        // SAFETY: raising a signal at our own process is not memory-unsafe; it's
        // exactly what a container orchestrator's `kill` does from outside.
        unsafe {
            libc::raise(libc::SIGTERM);
        }
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("shutdown_signal did not resolve on SIGTERM")
            .unwrap();
    }
}

#[cfg(test)]
mod dev_reload_merge_tests {
    //! `rush dev`'s browser-reload endpoint must exist if and only if `is_dev` —
    //! this exercises [`Onrush::merge_dev_reload`] directly (not through
    //! `serve()`, which blocks on a real listener) so both sides of that gate are
    //! pinned by a test.

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use onrush_core::Config;
    use onrush_orm::Repo;
    use onrush_pubsub::PubSub;
    use tower::ServiceExt;

    use super::Onrush;
    use crate::state::AppState;

    async fn state() -> AppState {
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        AppState::new(&Config::for_test(), repo, PubSub::new())
    }

    #[tokio::test]
    async fn the_route_does_not_exist_outside_development() {
        let router = Onrush::merge_dev_reload(Router::new(), false).with_state(state().await);
        let resp = router
            .oneshot(
                Request::get("/__rush/dev/reload")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_route_exists_in_development() {
        let router = Onrush::merge_dev_reload(Router::new(), true).with_state(state().await);
        let resp = router
            .oneshot(
                Request::get("/__rush/dev/reload")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}

#[cfg(test)]
mod startup_tests {
    //! [`Onrush::startup`] is the one place boot-time wiring is applied, shared by
    //! `serve()` and by any test harness that drives the router without a listener —
    //! so what it guarantees (order, single application, error propagation) is pinned
    //! here rather than only exercised through an app that happens to serve.
    //!
    //! These deliberately avoid `.assets`/`.templates`/`.template_env`: those write
    //! process-global slots this crate's other unit tests share (see
    //! `response::tests::test_templates`), and the contract under test is the
    //! sequencing, which the boot steps observe directly.

    use std::sync::{Arc, Mutex};

    use onrush_core::Config;

    use super::{Onrush, resolve_request_timeout};

    async fn app() -> Onrush {
        Onrush::stateless(Config::for_test())
            .await
            .expect("a stateless app connects its empty repo")
    }

    #[tokio::test]
    async fn a_stateless_app_boots_with_no_models_registered() {
        // The point of `stateless`: no dummy model to satisfy `new`, and the schema
        // preflight has nothing to verify rather than something to fail on.
        app().await.startup().await.expect("stateless app boots");
    }

    #[derive(Clone, Debug, PartialEq)]
    struct Mailer(&'static str);

    /// `Config::manage_override` (ADR 0020): the override wins over the app's own `.manage(..)`,
    /// whichever comes first, and a boot step already sees it.
    #[tokio::test]
    async fn a_config_override_replaces_a_managed_value_before_the_boot_steps() {
        let seen = Arc::new(Mutex::new(None));
        let seen_by_step = seen.clone();
        let config = Config::for_test().manage_override(Mailer("memory"));
        let app = Onrush::stateless(config)
            .await
            .unwrap()
            .manage(Mailer("smtp"))
            .boot(move |state| {
                *seen_by_step.lock().unwrap() = state.get::<Mailer>().cloned();
                Ok(())
            })
            .startup()
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), Some(Mailer("memory")));
        assert_eq!(app.state().get::<Mailer>(), Some(&Mailer("memory")));
    }

    /// `Config::manage_override_with` builds the double from the value of the app, so the
    /// configuration of the app survives the swap (R3-16: a `Mailer` double lost `default_from`).
    #[tokio::test]
    async fn a_config_override_with_keeps_the_configuration_of_the_app() {
        #[derive(Clone, Debug, PartialEq)]
        struct Sender {
            adapter: &'static str,
            from: &'static str,
        }
        let config = Config::for_test().manage_override_with(|app: Option<&Sender>| Sender {
            adapter: "memory",
            from: app.map_or("none", |a| a.from),
        });
        let build = |config: Config, managed: bool| async move {
            let mut app = Onrush::stateless(config).await.unwrap();
            if managed {
                app = app.manage(Sender {
                    adapter: "smtp",
                    from: "no-reply@example.com",
                });
            }
            app.startup().await.unwrap()
        };
        let app = build(config.clone(), true).await;
        assert_eq!(
            app.state().get::<Sender>(),
            Some(&Sender {
                adapter: "memory",
                from: "no-reply@example.com"
            })
        );
        // The app manages no value: the closure gets `None`.
        let app = build(config, false).await;
        assert_eq!(app.state().get::<Sender>().unwrap().from, "none");
    }

    /// A `.manage(..)` after `startup()` does not undo an override.
    #[tokio::test]
    async fn a_config_override_wins_over_a_manage_after_startup() {
        let config = Config::for_test().manage_override(Mailer("memory"));
        let app = Onrush::stateless(config)
            .await
            .unwrap()
            .startup()
            .await
            .unwrap()
            .manage(Mailer("smtp"));
        assert_eq!(app.state().get::<Mailer>(), Some(&Mailer("memory")));
    }

    #[tokio::test]
    async fn a_config_override_adds_a_value_and_survives_a_second_build() {
        let config = Config::for_test().manage_override(Mailer("one"));
        for _ in 0..2 {
            let app = Onrush::stateless(config.clone())
                .await
                .unwrap()
                .startup()
                .await
                .unwrap();
            assert_eq!(app.state().get::<Mailer>(), Some(&Mailer("one")));
        }
        // A later override of the same type replaces the earlier one.
        let config = config.manage_override(Mailer("two"));
        assert_eq!(config.managed_overrides().len(), 1);
    }

    #[tokio::test]
    async fn a_production_config_refuses_an_override() {
        let mut config = Config::for_test().manage_override(Mailer("x"));
        config.environment = onrush_core::Environment::Production;
        config.clock = onrush_core::Clock::system();
        config.secret_key_base = "k3j9Zq7vXw2pLm8Rt5Yb1Nc6Hd4Fs0Ga".repeat(2);
        let err = Onrush::stateless(config).await.err().expect("refused");
        assert!(err.to_string().contains("manage_override"), "{err}");
    }

    #[tokio::test]
    async fn boot_steps_run_once_in_registration_order() {
        let seen: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let app = app().await;
        let app = ["first", "second", "third"]
            .into_iter()
            .fold(app, |app, name| {
                let seen = Arc::clone(&seen);
                app.boot(move |_state| {
                    seen.lock().unwrap().push(name);
                    Ok(())
                })
            })
            .startup()
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), ["first", "second", "third"]);

        // A second startup is a no-op — which is what lets a `build_app` that starts
        // up (for the test path) still hand the same value to `serve`.
        app.startup().await.unwrap();
        assert_eq!(*seen.lock().unwrap(), ["first", "second", "third"]);
    }

    #[test]
    fn the_request_timeout_defaults_to_30s_and_can_be_opted_out() {
        use std::time::Duration;
        let thirty = Some(Duration::from_secs(30));
        assert_eq!(resolve_request_timeout(None, None), Ok(thirty));
        assert_eq!(resolve_request_timeout(None, Some("0")), Ok(None));
        assert_eq!(resolve_request_timeout(None, Some("off")), Ok(None));
        assert_eq!(
            resolve_request_timeout(None, Some("5s")),
            Ok(Some(Duration::from_secs(5)))
        );
        // An explicit call beats the environment, including `request_timeout(None)`.
        assert_eq!(resolve_request_timeout(Some(None), Some("5s")), Ok(None));
        assert_eq!(
            resolve_request_timeout(Some(Some(Duration::from_secs(9))), None),
            Ok(Some(Duration::from_secs(9)))
        );
    }

    /// What limit `final_router` armed for a request to `/limit`: the app default flows through
    /// `GroupDefaults` into `timeout::enforce`, so this pins the wiring that a 30 s sleep
    /// cannot (tokio's `test-util` is not a dev-dependency here).
    async fn armed_limit(
        onrush: Onrush,
        raw: Option<&str>,
        group: impl FnOnce(crate::PolicyRouter) -> crate::PolicyRouter,
    ) -> String {
        use axum::body::{Body, to_bytes};
        use tower::ServiceExt;
        let routes = axum::Router::new().route(
            "/limit",
            axum::routing::get(|req: axum::extract::Request| async move {
                match req.extensions().get::<crate::timeout::EffectiveTimeout>() {
                    Some(t) => format!("{:?}", t.0),
                    None => "none".to_string(),
                }
            }),
        );
        let router = onrush
            .final_router_with(
                group(crate::PolicyRouter::independently_authenticated(routes)),
                raw,
            )
            .await
            .unwrap();
        let resp = router
            .oneshot(
                axum::http::Request::builder()
                    .uri("/limit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        String::from_utf8(
            to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn final_router_arms_the_thirty_second_default_end_to_end() {
        assert_eq!(armed_limit(app().await, None, |g| g).await, "30s");
        // The opt-outs and overrides reach the same layer.
        assert_eq!(
            armed_limit(app().await.request_timeout(None), None, |g| g).await,
            "none"
        );
        assert_eq!(armed_limit(app().await, Some("0"), |g| g).await, "none");
        assert_eq!(
            armed_limit(app().await, None, |g| g
                .timeout(std::time::Duration::from_secs(120)))
            .await,
            "120s"
        );
        assert_eq!(
            armed_limit(app().await, None, |g| g.no_timeout()).await,
            "none"
        );
    }

    #[tokio::test]
    async fn an_invalid_request_timeout_fails_before_boot_hooks_run() {
        let ran = Arc::new(Mutex::new(false));
        let flag = Arc::clone(&ran);
        let err = app()
            .await
            .boot(move |_state| {
                *flag.lock().unwrap() = true;
                Ok(())
            })
            .final_router_with(axum::Router::new(), Some("soon"))
            .await
            .expect_err("an invalid timeout must stop the boot");
        assert!(err.to_string().contains("RUSH_REQUEST_TIMEOUT"), "{err}");
        assert!(!*ran.lock().unwrap(), "boot hooks must not run");
    }

    #[tokio::test]
    async fn a_failing_boot_step_aborts_the_boot_with_its_error() {
        let ran_after = Arc::new(Mutex::new(false));
        let flag = Arc::clone(&ran_after);
        let err = app()
            .await
            .boot(|_state| Err(onrush_core::Error::internal("mail templates are broken")))
            .boot(move |_state| {
                *flag.lock().unwrap() = true;
                Ok(())
            })
            .startup()
            .await
            // `Onrush` isn't `Debug` (it holds the app's state and closures), so
            // unwrap the Result by hand rather than through `expect_err`.
            .err()
            .expect("a boot step's error must stop the boot");
        assert!(err.to_string().contains("mail templates are broken"));
        assert!(
            !*ran_after.lock().unwrap(),
            "the steps after a failing one must not run"
        );
    }
}

/// The listening socket a supervisor handed down to this process, if there is one and it is
/// the socket this app actually wants.
///
/// This is the **receiving half of a socket handoff**: the parent (`rush dev`, systemd socket
/// activation, `systemfd`) opens the listener once and keeps it open across process restarts,
/// passing the file descriptor to each child. The port therefore never closes — a client that
/// connects while the app is being replaced is queued in the kernel's accept backlog and served
/// by the new process, instead of getting `ECONNREFUSED` because nothing held the socket for
/// the moment between `kill` and `bind`.
///
/// The protocol is systemd's, so this interoperates with the existing ecosystem rather than
/// inventing a private one: `LISTEN_FDS` counts the descriptors passed starting at fd 3, and
/// `LISTEN_PID` — when present — names the process they were meant for.
///
/// Four things it refuses to do, each of which would be a way to break an app that never asked
/// for any of this:
///
/// * **Take a socket for the wrong address.** The inherited listener's `local_addr` must equal
///   the address this app was configured to bind. A supervisor that guessed the port wrong
///   (`rush dev` derives it from the same `Config`, but an app can bind somewhere else in code)
///   is ignored, and the app binds for itself exactly as before. Serving a port the developer
///   did not configure would be a far stranger failure than a lost handoff.
/// * **Take more than one.** `LISTEN_FDS` must be exactly `1`. Several passed descriptors means
///   a supervisor with a socket layout this code has no way to interpret.
/// * **Take it twice.** Guarded by an atomic, because the descriptor is *owned* once adopted;
///   a second `from_raw_fd` on the same number would hand out two owners of one fd and close it
///   twice.
/// * **Leak it to grandchildren.** The environment variables are removed once read, so a
///   subprocess this app spawns doesn't inherit the claim and try to adopt the socket too —
///   the same `unsetenv` discipline systemd documents.
///
/// Returns `None` on any of those, and on every non-unix platform.
#[cfg(unix)]
fn inherited_listener(expected: std::net::SocketAddr) -> Option<std::net::TcpListener> {
    /// The first descriptor systemd's protocol passes (`SD_LISTEN_FDS_START`).
    const LISTEN_FDS_START: std::os::fd::RawFd = 3;
    adopt_listener(LISTEN_FDS_START, expected)
}

/// [`inherited_listener`], with the descriptor as a parameter.
///
/// Split out for one reason, and it is a real one: a test that exercised adoption on the
/// literal fd 3 would have to `dup2` a socket onto a descriptor **this process may already
/// own** — the test harness's, the runtime's — closing it out from under its owner. Rust's
/// I/O safety checks catch that and abort the process (`IO Safety violation: owned file
/// descriptor already closed`), which is exactly how this was discovered: the test passed
/// locally, where fd 3 happened to be free, and aborted the whole test binary on CI, where it
/// wasn't. Taking the number as an argument lets the test own the descriptor it hands over.
#[cfg(unix)]
fn adopt_listener(
    fd: std::os::fd::RawFd,
    expected: std::net::SocketAddr,
) -> Option<std::net::TcpListener> {
    use std::os::fd::{FromRawFd, IntoRawFd};
    use std::sync::atomic::{AtomicBool, Ordering};

    static TAKEN: AtomicBool = AtomicBool::new(false);

    let count = std::env::var("LISTEN_FDS").ok()?;
    let addressed_pid = std::env::var("LISTEN_PID").ok();
    // Read once, then clear both: whatever happens below, this process has consumed the offer.
    unsafe {
        std::env::remove_var("LISTEN_FDS");
        std::env::remove_var("LISTEN_PID");
    }
    if count.trim() != "1" {
        tracing::warn!(
            listen_fds = %count,
            "ignoring a socket handoff: expected exactly one passed descriptor"
        );
        return None;
    }
    // `LISTEN_PID` is optional here. A supervisor that execs the app directly can set it; one
    // with a process in between (a watcher, a shell) cannot know the final pid, which is why
    // `systemfd` grew `--no-pid`. Absent means "unchecked", present means it must match us.
    if let Some(pid) = addressed_pid
        && pid.trim() != std::process::id().to_string()
    {
        tracing::warn!(%pid, "ignoring a socket handoff addressed to another process");
        return None;
    }
    if TAKEN.swap(true, Ordering::SeqCst) {
        tracing::warn!("ignoring a second socket handoff: this process already adopted one");
        return None;
    }

    // SAFETY: `fd` is the descriptor the handoff protocol specifies, this process has not
    // adopted it before (the `TAKEN` guard above), and the environment variable that announced
    // it has been cleared, so nothing else in this process will claim the same number.
    let listener = unsafe { std::net::TcpListener::from_raw_fd(fd) };
    match listener.local_addr() {
        Ok(addr) if addr == expected => {
            // SAFETY: the listener owns this valid descriptor. Preserve existing flags.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0
            {
                tracing::warn!(error = %std::io::Error::last_os_error(), "cannot protect inherited listener from subprocess inheritance");
                return None;
            }
            tracing::info!(%addr, "adopted a listening socket from the parent process");
            Some(listener)
        }
        Ok(addr) => {
            tracing::warn!(
                %addr, %expected,
                "ignoring a socket handoff for a different address; binding as configured"
            );
            // Leave the descriptor open rather than closing a socket that is not ours to
            // close — the parent still owns it and may hand it to the next process. Releasing
            // the guard too: the invariant is "TAKEN means this process owns fd 3", and we
            // just gave it back, so a later, correct handoff must not be refused as a double.
            let _ = listener.into_raw_fd();
            TAKEN.store(false, Ordering::SeqCst);
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, "ignoring an unusable socket handoff");
            let _ = listener.into_raw_fd();
            TAKEN.store(false, Ordering::SeqCst);
            None
        }
    }
}

/// Socket handoff is a unix mechanism; every other platform binds normally.
#[cfg(not(unix))]
fn inherited_listener(_expected: std::net::SocketAddr) -> Option<std::net::TcpListener> {
    None
}
