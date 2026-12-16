//! Runtime configuration, read from the environment with sane defaults.
//!
//! rush leans on the [twelve-factor](https://12factor.net/config) idea: config
//! lives in the environment, not in checked-in files. [`Config::from_env`] reads
//! the handful of variables an app needs to boot and falls back to
//! developer-friendly defaults so `rush server` runs with zero setup.

use std::any::{Any, TypeId};
use std::env;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

/// The deployment environment, mirroring Phoenix's `Mix.env` / `MIX_ENV`.
///
/// rush uses this to decide things like whether to show verbose error pages,
/// whether to enable the code reloader, and how strict the secure-defaults are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Environment {
    /// Local development: friendly error pages, debug logging.
    Development,
    /// Automated tests: quiet logging, transactional fixtures.
    Test,
    /// The real thing: locked-down defaults, structured logs.
    Production,
}

impl Environment {
    /// Read `RUSH_ENV` (default `development`).
    ///
    /// Accepts the short forms `dev` and `prod` for ergonomics.
    pub fn from_env() -> Self {
        Self::try_from_env().expect("invalid RUSH_ENV")
    }

    /// Parse the deployment environment, rejecting explicit misspellings.
    pub fn try_from_env() -> crate::Result<Self> {
        match env::var("RUSH_ENV") {
            Ok(value) => Self::parse(&value),
            Err(env::VarError::NotPresent) => Ok(Self::Development),
            Err(_) => Err(crate::Error::refusal("RUSH_ENV must be valid Unicode")),
        }
    }

    /// Parse an explicitly configured environment (no fallback for unknown values).
    pub fn parse(value: &str) -> crate::Result<Self> {
        match value {
            "development" | "dev" => Ok(Self::Development),
            "production" | "prod" => Ok(Self::Production),
            "test" => Ok(Self::Test),
            _ => Err(crate::Error::refusal(
                "invalid RUSH_ENV: use development, test, or production",
            )),
        }
    }

    /// `true` in [`Environment::Development`].
    pub fn is_dev(self) -> bool {
        matches!(self, Environment::Development)
    }

    /// `true` in [`Environment::Production`].
    pub fn is_prod(self) -> bool {
        matches!(self, Environment::Production)
    }

    /// `true` in [`Environment::Test`].
    pub fn is_test(self) -> bool {
        matches!(self, Environment::Test)
    }

    /// The lowercase canonical name (`development` / `test` / `production`).
    pub fn as_str(self) -> &'static str {
        match self {
            Environment::Development => "development",
            Environment::Test => "test",
            Environment::Production => "production",
        }
    }
}

impl fmt::Display for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One value of [`Config::manage_override`]: a managed type and a way to make a fresh copy.
#[doc(hidden)]
#[derive(Clone)]
pub struct ManagedOverride {
    type_id: TypeId,
    type_name: &'static str,
    make: Arc<MakeOverride>,
}

/// Builds the overriding value from the app's own value of the type, when it has one.
type MakeOverride =
    dyn Fn(Option<&(dyn Any + Send + Sync)>) -> Box<dyn Any + Send + Sync> + Send + Sync;

impl ManagedOverride {
    /// The [`TypeId`] of the managed type.
    pub fn type_id(&self) -> TypeId {
        self.type_id
    }

    /// The name of the managed type, for messages.
    pub fn type_name(&self) -> &'static str {
        self.type_name
    }

    /// The value to manage, boxed as the managed type. `app` is the value that the app
    /// manages itself, if it manages one.
    pub fn make(&self, app: Option<&(dyn Any + Send + Sync)>) -> Box<dyn Any + Send + Sync> {
        (self.make)(app)
    }
}

/// The values of [`Config::manage_override`]. Opaque: build it with
/// [`Default`] (no overrides) and add values with [`Config::manage_override`].
#[derive(Clone, Default)]
pub struct ManagedOverrides(Vec<ManagedOverride>);

impl ManagedOverrides {
    /// Whether no value is overridden.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for ManagedOverrides {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|o| o.type_name))
            .finish()
    }
}

/// Everything an app needs to boot.
#[derive(Clone)]
pub struct Config {
    /// Which environment we're running in.
    pub environment: Environment,
    /// Explicit local-run evidence, recorded at configuration load time.
    pub local_dev_run: bool,
    /// The address the HTTP server binds to.
    pub bind_addr: SocketAddr,
    /// Database connection URL. Toasty selects the driver from the URL scheme.
    ///
    /// Accepted forms:
    /// - `sqlite:app.db` — a SQLite file (relative to the working directory)
    /// - `sqlite:/var/data/app.db` or `sqlite:///var/data/app.db` — an absolute path
    /// - `sqlite::memory:` — an ephemeral in-memory database
    /// - `postgres://user:pass@host/db` — PostgreSQL (requires the `postgres` feature)
    ///
    /// The Postgres-style spelling `sqlite://app.db` is a classic footgun: the `//`
    /// makes `app.db` a URL *host*, leaving an empty path, and Toasty would silently
    /// open an anonymous temporary database that is discarded on shutdown.
    /// [`Config::from_env`] detects that form, **normalizes it to `sqlite:app.db`**,
    /// and logs a loud warning — so the data actually persists.
    pub database_url: String,
    /// Secret used to sign cookies and tokens. **Must** be overridden in
    /// production; a fixed dev value is used otherwise so sessions survive
    /// reloads.
    pub secret_key_base: String,
    /// An optional *previous* signing secret, accepted for **verification only** (never
    /// used to sign new cookies). Set it to the old `SECRET_KEY_BASE` during a rotation so
    /// already-issued sessions keep working until they expire, instead of every user being
    /// logged out the moment you rotate. Drop it once the old cookies have aged out.
    pub secret_key_base_previous: Option<String>,
    /// The externally-visible origin, used to build absolute URLs and to set the
    /// WebSocket origin for the live layer.
    pub host: String,
    /// Default request-body cap, enforced for raw streaming bodies and extractors.
    /// Explicit `PolicyRouter::body_limit` route groups may override it.
    /// Defaults to [`Config::DEFAULT_MAX_BODY_BYTES`].
    pub max_body_bytes: usize,
    /// Require an explicitly certified `PolicyRouter` at finalization, rejecting
    /// opaque Axum composition before boot hooks or dispatch. Off by default;
    /// `RUSH_STRICT_PIPELINE=1`/`true`/`yes` enables it.
    pub strict_pipeline: bool,
    /// The zone of the app: where "today" starts and how a date-time is shown.
    /// Defaults to `UTC`. `RUSH_TIME_ZONE` (an IANA name) sets it; so does
    /// [`Config::with_time_zone`]. See [`crate::time`].
    pub time_zone: crate::time::TimeZone,
    /// `true` when `RUSH_TIME_ZONE` or [`Config::with_time_zone`] set the zone. Then
    /// [`Config::with_default_time_zone`] keeps it.
    pub time_zone_fixed: bool,
    /// The clock of the app: what the managed columns, `today()` and the job schedule read.
    /// The system clock, except in a test config. See [`crate::clock`].
    pub clock: crate::clock::Clock,
    /// Values that replace a managed value at boot (tests only; a production config refuses
    /// them). Add one with [`Config::manage_override`].
    pub overrides: ManagedOverrides,
    /// `true` only in a config from [`Config::for_test`]: a test drives the app in the process.
    /// With [`Environment::Test`] it opens the admin as development does. [`Config::from_env`]
    /// never sets it, so `RUSH_ENV=test` alone opens no admin on a deployed server.
    pub test_harness: bool,
}

impl Config {
    /// The dev-only placeholder secret. [`Config::from_env`] refuses to use this
    /// in production.
    pub const DEV_SECRET: &'static str =
        "rush_dev_secret_key_base_do_not_use_in_production_0000000000000000";

    /// Default request-body cap (8 MiB) when `MAX_BODY_BYTES` isn't set.
    pub const DEFAULT_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

    /// Build a config from environment variables, applying defaults.
    ///
    /// Recognized variables:
    /// - `RUSH_ENV` — environment (see [`Environment::from_env`])
    /// - `PORT` / `RUSH_PORT` / `BIND_IP` — bind address (default `127.0.0.1:4321`).
    ///   `RUSH_PORT` is checked only when `PORT` is unset — the port-side counterpart to
    ///   `RUSH_HOST`/`PHX_HOST` below, and what `rush dev` itself reads (via this same
    ///   `Config::from_env`, run in the CLI process) to know which local address to
    ///   reach for its browser-reload notifications.
    /// - `DATABASE_URL` — DB url (default `sqlite:rush.db`, a file, in dev; in-memory in test;
    ///   required in production wherever a `Repo` is built from it — see
    ///   [`Config::require_persistent_database`] — where in-memory SQLite is refused)
    /// - `SECRET_KEY_BASE` — signing secret
    /// - `SECRET_KEY_BASE_PREVIOUS` — optional prior secret, accepted for verification only
    ///   (graceful key rotation)
    /// - `PHX_HOST` / `RUSH_HOST` — external origin (default `http://localhost:PORT`); a trailing `/`
    ///   is stripped. Required in production: live views, channels and MCP compare against it
    /// - `MAX_BODY_BYTES` — max request body size (default [`Config::DEFAULT_MAX_BODY_BYTES`], 8 MiB)
    /// - `RUSH_TIME_ZONE` — the zone of the app, an IANA name (default `UTC`). An unknown
    ///   name is an error.
    ///
    /// Returns an error only when a value is present but unparseable, or when a
    /// required production value is missing.
    pub fn from_env() -> crate::Result<Self> {
        Self::read_env(false)
    }

    /// Load configuration for an explicitly invoked local development runner.
    /// Used by `rush dev` itself, before it starts the marked child process.
    /// This does not relax production or non-loopback key requirements.
    pub fn from_env_for_local_dev() -> crate::Result<Self> {
        Self::read_env(true)
    }

    /// Trim whitespace and trailing slashes from a configured `RUSH_HOST`, so
    /// `https://example.com/` and `https://example.com` are the same origin everywhere
    /// the host is compared or joined.
    fn normalize_host(raw: &str) -> String {
        raw.trim().trim_end_matches('/').to_owned()
    }

    /// Production binding a non-loopback address without an explicit host.
    fn should_warn_host_unset(
        environment: Environment,
        ip: std::net::IpAddr,
        host_set: bool,
    ) -> bool {
        environment.is_prod() && !ip.is_loopback() && !host_set
    }

    /// `DATABASE_URL` with the broken `sqlite://name.db` spelling fixed, or the default of
    /// the environment when it is unset.
    fn read_database_url(environment: Environment) -> String {
        match env::var("DATABASE_URL") {
            // A user-supplied URL may use the broken `sqlite://name.db` spelling
            // (silent data loss — see `normalize_sqlite_url`); fix it and say so.
            Ok(url) => match Self::normalize_sqlite_url(&url) {
                Some(normalized) => {
                    let msg = format!(
                        "DATABASE_URL `{url}` parses `{path}` as a URL *host*, not a file — \
                         Toasty would open a throwaway temporary database and your data would \
                         vanish on restart. Normalized it to `{normalized}` (the correct SQLite \
                         form is `sqlite:<path>`, with no `//`).",
                        path = url.trim_start_matches("sqlite://"),
                    );
                    // `Config::from_env` usually runs before logging is initialized
                    // (`Onrush::new` does that), so print to stderr as well — this
                    // warning must not be droppable.
                    eprintln!("WARNING: {msg}");
                    tracing::warn!("{msg}");
                    normalized
                }
                None => url,
            },
            Err(_) => unset_database_url(environment.is_prod(), environment.is_test()),
        }
    }

    /// The `DATABASE_URL` of a `db` command: read `RUSH_ENV` and `DATABASE_URL`, and nothing else.
    ///
    /// The `db` commands of the app binary (`<app> db migrate`) call this. A migration does
    /// not serve a page, so it reads no cookie secret, bind address or host. It returns the
    /// URL that [`from_env`](Self::from_env) would hold, and it checks it as
    /// [`require_persistent_database`](Self::require_persistent_database) does. An invalid
    /// `RUSH_ENV` is still an error. It returns no `Config`, so nothing can serve, sign or
    /// mint a token with it.
    pub fn database_url_from_env() -> crate::Result<String> {
        let environment = Environment::try_from_env()?;
        let url = Self::read_database_url(environment);
        check_database_url(&url, environment.is_prod())?;
        Ok(url)
    }

    fn read_env(explicit_local_runner: bool) -> crate::Result<Self> {
        let environment = Environment::try_from_env()?;
        let local_dev_run = explicit_local_runner
            || matches!(
                env::var("RUSH_ENV").as_deref(),
                Ok("development" | "dev" | "test")
            )
            || env::var_os("CARGO").is_some_and(|value| !value.is_empty());

        let port = resolve_port(env::var("PORT").ok(), env::var("RUSH_PORT").ok())?;
        let ip: IpAddr = match env::var("BIND_IP") {
            Ok(ip) => ip
                .parse()
                .map_err(|_| crate::Error::refusal(format!("invalid BIND_IP: {ip:?}")))?,
            Err(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        };
        let bind_addr = SocketAddr::new(ip, port);

        let database_url = Self::read_database_url(environment);

        let secret_key_base = match env::var("SECRET_KEY_BASE") {
            Ok(s) => s,
            Err(_) if environment.is_prod() => {
                return Err(crate::Error::refusal(
                    "SECRET_KEY_BASE must be set in production (generate one with `rush gen secret`)",
                ));
            }
            Err(_) => Self::DEV_SECRET.to_string(),
        };

        if environment.is_prod() && secret_key_base == Self::DEV_SECRET {
            return Err(crate::Error::refusal(
                "refusing to start in production with the development SECRET_KEY_BASE",
            ));
        }

        // Every explicitly accepted previous key is validated too, including empty values.
        let secret_key_base_previous = env::var("SECRET_KEY_BASE_PREVIOUS").ok();

        let host_env = env::var("RUSH_HOST").or_else(|_| env::var("PHX_HOST")).ok();
        if Self::should_warn_host_unset(environment, ip, host_env.is_some()) {
            let msg = format!(
                "RUSH_HOST is not set while binding {ip} in production: it defaults to \
                 http://localhost:{port}, so live views, channels and MCP will reject every \
                 request from the real public origin. Set RUSH_HOST to it (e.g. https://example.com)"
            );
            // Logging is usually not initialized yet (see the DATABASE_URL warning above).
            eprintln!("WARNING: {msg}");
            tracing::warn!("{msg}");
        }
        let host = host_env
            .map(|host| Self::normalize_host(&host))
            .unwrap_or_else(|| format!("http://localhost:{port}"));

        let max_body_bytes = match env::var("MAX_BODY_BYTES") {
            Ok(v) => v
                .parse()
                .map_err(|_| crate::Error::refusal(format!("invalid MAX_BODY_BYTES: {v:?}")))?,
            Err(_) => Self::DEFAULT_MAX_BODY_BYTES,
        };

        let strict_pipeline = env::var("RUSH_STRICT_PIPELINE")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));

        let time_zone_env = env::var("RUSH_TIME_ZONE").ok();
        let time_zone_fixed = time_zone_is_fixed(time_zone_env.as_deref());
        let time_zone = resolve_time_zone(time_zone_env)?;

        let config = Config {
            environment,
            local_dev_run,
            bind_addr,
            database_url,
            secret_key_base,
            secret_key_base_previous,
            host,
            max_body_bytes,
            strict_pipeline,
            time_zone,
            time_zone_fixed,
            clock: crate::clock::Clock::system(),
            overrides: ManagedOverrides::default(),
            test_harness: false,
        };
        config.validate()?;
        Ok(config)
    }

    /// Validate both environment-loaded and programmatic configuration before boot.
    /// Weak signing keys are permitted only on a loopback development/test listener.
    /// A 32-byte minimum is not an entropy guarantee; use `rush gen secret`.
    pub fn validate(&self) -> crate::Result<()> {
        let local =
            !self.environment.is_prod() && self.bind_addr.ip().is_loopback() && self.local_dev_run;
        if !local {
            for (name, key) in std::iter::once(("SECRET_KEY_BASE", self.secret_key_base.as_str()))
                .chain(
                    self.secret_key_base_previous
                        .as_deref()
                        .map(|key| ("SECRET_KEY_BASE_PREVIOUS", key)),
                )
            {
                let normalized = key.to_ascii_lowercase();
                if key.len() < 32
                    || key.trim().len() < 32
                    || key == Self::DEV_SECRET
                    || normalized.contains("do_not_use")
                    || normalized.contains("changeme")
                    || normalized.contains("change_me")
                    || normalized.contains("placeholder")
                    || key.bytes().all(|b| Some(b) == key.bytes().next())
                {
                    return Err(crate::Error::refusal(format!(
                        "{name} must be a non-placeholder secret of at least 32 bytes unless this is a local \
                         development run (loopback bind, not production, and either started by \
                         cargo or RUSH_ENV=development|dev|test). For a local run of the built \
                         binary, set RUSH_ENV=development. Otherwise set {name} \
                         (generate one with `rush gen secret`)"
                    )));
                }
            }
        }
        if self.max_body_bytes == 0 {
            return Err(crate::Error::refusal(
                "MAX_BODY_BYTES must be greater than zero",
            ));
        }
        if self.environment.is_prod() && self.clock.is_settable() {
            return Err(crate::Error::refusal(
                "a production config must use the system clock: a clock from \
                 `Clock::for_test()` can be set, so it must not run in production",
            ));
        }
        if self.environment.is_prod() && !self.overrides.is_empty() {
            return Err(crate::Error::refusal(format!(
                "Config::manage_override is for tests and development: a production config \
                 must not replace managed values (found: {})",
                self.overrides
                    .0
                    .iter()
                    .map(|o| o.type_name)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        Ok(())
    }

    /// Replace the managed value of type `T` at boot, or add it when the app manages none.
    ///
    /// `Onrush::startup` applies every override **after** the app's own `.manage(..)` calls and
    /// **before** its boot steps, so an override wins whatever the order in `build_app`, and a
    /// boot step or a request handler that reads `state.get::<T>()` sees it. A test can swap a
    /// mailer or a client without a test branch in `build_app`:
    ///
    /// ```ignore
    /// let config = Config::for_test().manage_override(MemoryMailer::new());
    /// let (app, router) = my_app::build_app(config).await?;
    /// ```
    ///
    /// Each build clones the value, so keep a clone to look at what the app did with it. Several
    /// types can be overridden; a second override of the same type replaces the first. Only
    /// values that the app reads from the state **after** `startup()` see it: a value that
    /// `build_app` copies into a router before then does not.
    ///
    /// A production config is refused at [`validate`](Self::validate).
    ///
    /// The value **replaces** the one of the app as a whole. If the app configured that value
    /// (a `Mailer` with a `default_from`), the double must carry the same configuration. To
    /// keep the configuration of the app, use [`manage_override_with`](Self::manage_override_with).
    #[must_use]
    pub fn manage_override<T: Clone + Send + Sync + 'static>(self, value: T) -> Self {
        self.manage_override_with(move |_| value.clone())
    }

    /// Like [`manage_override`](Self::manage_override), but build the replacement from the
    /// value that the app manages itself. `app` is `None` when the app manages no value of
    /// the type. Use it to swap one part of a configured value and keep the rest:
    ///
    /// ```ignore
    /// // Deliver to a memory adapter, and keep the `default_from` that `build_app` set.
    /// let mem = MemoryAdapter::new();
    /// // The closure is `'static`: it owns a clone of the adapter (`move`).
    /// let double = mem.clone();
    /// let config = Config::for_test().manage_override_with(move |app: Option<&Mailer>| match app {
    ///     Some(app) => app.with_adapter(double.clone()),
    ///     None => Mailer::new(double.clone()).with_default_from("test@example.com"),
    /// });
    /// ```
    ///
    /// The closure runs once at each `startup()`. Every other rule of
    /// [`manage_override`](Self::manage_override) holds.
    #[must_use]
    pub fn manage_override_with<T, F>(mut self, make: F) -> Self
    where
        T: Send + Sync + 'static,
        F: Fn(Option<&T>) -> T + Send + Sync + 'static,
    {
        let type_id = TypeId::of::<T>();
        self.overrides.0.retain(|o| o.type_id != type_id);
        self.overrides.0.push(ManagedOverride {
            type_id,
            type_name: std::any::type_name::<T>(),
            make: Arc::new(move |app| {
                let app = app.and_then(|a| a.downcast_ref::<T>());
                Box::new(make(app)) as Box<dyn Any + Send + Sync>
            }),
        });
        self
    }

    /// The overrides of [`manage_override`](Self::manage_override), in the order they were
    /// added. `Onrush::startup` reads them.
    #[doc(hidden)]
    pub fn managed_overrides(&self) -> &[ManagedOverride] {
        &self.overrides.0
    }

    /// Refuse a production configuration that has no persistent database: an unset
    /// or empty `DATABASE_URL`, or in-memory SQLite. Call it where a `Repo` is
    /// built from [`database_url`](Self::database_url) (the scaffold's `build_app`,
    /// seed and console binaries and `migrations::maybe_run_cli` do), *not* for an
    /// app that has no database (`Onrush::stateless`). A no-op outside production.
    ///
    pub fn require_persistent_database(&self) -> crate::Result<()> {
        check_database_url(&self.database_url, self.environment.is_prod())
    }

    /// The absolute path of the SQLite file `database_url` points at, or `None`
    /// for in-memory and non-SQLite URLs. `Onrush::new` logs it at startup, so
    /// a cwd-relative URL never hides where the data actually lives.
    pub fn sqlite_file_path(&self) -> Option<std::path::PathBuf> {
        let path = sqlite_file_path(&self.database_url)?;
        Some(std::path::absolute(&path).unwrap_or(path))
    }

    /// Rewrite the broken `sqlite://name.db` URL form to the working `sqlite:name.db`.
    ///
    /// Returns `Some(fixed)` when the URL needed fixing, `None` when it was already
    /// fine. The footgun: in `sqlite://name.db` the `//` makes `name.db` a URL
    /// *host* with an empty path, and Toasty opens an anonymous temporary database
    /// that's discarded on shutdown — the app appears to work but persists nothing.
    ///
    /// Left untouched (already valid):
    /// - `sqlite:name.db` / `sqlite:/abs/path.db` — path forms
    /// - `sqlite:///abs/path.db` — empty host, absolute path (valid)
    /// - `sqlite::memory:` — in-memory
    /// - any non-SQLite scheme (`postgres://…`)
    pub fn normalize_sqlite_url(url: &str) -> Option<String> {
        let rest = url.strip_prefix("sqlite://")?;
        // `sqlite:///path` has an empty host and a real path — already valid.
        // `sqlite://` alone is degenerate either way; leave it to the driver.
        if rest.is_empty() || rest.starts_with('/') {
            return None;
        }
        Some(format!("sqlite:{rest}"))
    }

    /// A ready-to-use config for tests: in-memory SQLite, ephemeral port, the dev
    /// secret. No environment variables required.
    pub fn for_test() -> Self {
        Config {
            environment: Environment::Test,
            local_dev_run: true,
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            database_url: "sqlite::memory:".to_string(),
            secret_key_base: Self::DEV_SECRET.to_string(),
            secret_key_base_previous: None,
            host: "http://localhost".to_string(),
            max_body_bytes: Self::DEFAULT_MAX_BODY_BYTES,
            strict_pipeline: false,
            time_zone: crate::time::TimeZone::utc(),
            time_zone_fixed: false,
            clock: crate::clock::Clock::for_test(),
            overrides: ManagedOverrides::default(),
            test_harness: true,
        }
    }

    /// Set the zone of the app by IANA name (`"Europe/Warsaw"`), and **override** `RUSH_TIME_ZONE`.
    /// A later [`with_default_time_zone`](Self::with_default_time_zone) does not change it.
    /// An unknown name is an error. To let `RUSH_TIME_ZONE` win, use `with_default_time_zone`.
    pub fn with_time_zone(mut self, name: &str) -> crate::Result<Self> {
        self.time_zone = crate::time::TimeZone::parse(name)?;
        self.time_zone_fixed = true;
        Ok(self)
    }

    /// Set the zone of the app by IANA name, but only when `RUSH_TIME_ZONE` is not set (and no
    /// [`with_time_zone`](Self::with_time_zone) came first). Use it
    /// in `build_app` for the zone that the app wants by default: a deployment can still change
    /// it with the env var. An unknown name is an error, also when the env var wins.
    ///
    /// ```
    /// # use onrush_core::Config;
    /// let config = Config::for_test().with_default_time_zone("Europe/Warsaw").unwrap();
    /// assert_eq!(config.time_zone.name(), "Europe/Warsaw"); // no env var in a test config
    /// ```
    pub fn with_default_time_zone(mut self, name: &str) -> crate::Result<Self> {
        let zone = crate::time::TimeZone::parse(name)?;
        if !self.time_zone_fixed {
            self.time_zone = zone;
        }
        Ok(self)
    }

    /// Use `clock` as the clock of the app. For tests: keep a clone, and set it to backdate a
    /// write or to test a report over "yesterday". A production config refuses a clock that can
    /// be set (see [`validate`](Self::validate)). `Config::for_test()` already has one:
    /// read it with [`clock`](Self::clock).
    #[must_use]
    pub fn with_clock(mut self, clock: crate::clock::Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The clock of the app. All clones share one state, so `config.clock().set(..)` moves the
    /// time of the app that this config boots.
    pub fn clock(&self) -> crate::clock::Clock {
        self.clock.clone()
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("environment", &self.environment)
            .field("local_dev_run", &self.local_dev_run)
            .field("bind_addr", &self.bind_addr)
            .field("database_url", &"[redacted]")
            .field("secret_key_base", &"[redacted]")
            .field(
                "secret_key_base_previous",
                &self.secret_key_base_previous.as_ref().map(|_| "[redacted]"),
            )
            .field("host", &"[redacted]")
            .field("max_body_bytes", &self.max_body_bytes)
            .field("strict_pipeline", &self.strict_pipeline)
            .field("time_zone", &self.time_zone)
            .field("overrides", &self.overrides)
            .field("test_harness", &self.test_harness)
            .finish()
    }
}

/// Resolve the app zone from the `RUSH_TIME_ZONE` value: unset or blank is `UTC`, an unknown
/// name is an error that names the variable.
/// `true` when the `RUSH_TIME_ZONE` value names a zone: a blank value is unset.
fn time_zone_is_fixed(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.trim().is_empty())
}

fn resolve_time_zone(value: Option<String>) -> crate::Result<crate::time::TimeZone> {
    match value {
        Some(name) if !name.trim().is_empty() => crate::time::TimeZone::parse(&name)
            .map_err(|e| crate::Error::refusal(format!("RUSH_TIME_ZONE: {}", e.cli_line()))),
        _ => Ok(crate::time::TimeZone::utc()),
    }
}

/// Resolve the bind port from the `PORT`/`RUSH_PORT` values [`Config::from_env`]
/// read (`PORT` wins when both are set; the default is `4321` when neither is),
/// naming whichever variable actually held the bad value in the error.
///
/// A free function taking the already-read values, rather than reading
/// `std::env::var` itself, so the precedence is unit-testable — mutating process
/// env vars from a test is not safe under `cargo test`'s parallel execution.
fn resolve_port(port: Option<String>, rush_port: Option<String>) -> crate::Result<u16> {
    match port
        .map(|v| ("PORT", v))
        .or_else(|| rush_port.map(|v| ("RUSH_PORT", v)))
    {
        Some((name, v)) => v
            .parse()
            .map_err(|_| crate::Error::refusal(format!("invalid {name}: {v:?}"))),
        None => Ok(4321),
    }
}

/// The `DATABASE_URL` default when the variable is unset. Production has no
/// default (empty, refused by `check_database_url`) (a cwd-relative file in a container's writable layer silently loses
/// data on the next deploy); test gets in-memory; dev gets a local file.
fn unset_database_url(prod: bool, test: bool) -> String {
    if prod {
        // Empty on purpose: `Config::require_persistent_database` refuses it where a
        // `Repo` is actually built, so database-less (`Onrush::stateless`) apps
        // still boot without a `DATABASE_URL`.
        return String::new();
    }
    if test {
        return "sqlite::memory:".to_string();
    }
    // `sqlite:<path>` (no `//`): Toasty parses the URL with the `url` crate and
    // reads `url.path()`. With `sqlite://rush.db` the `//` makes `rush.db` the
    // *host*, leaving an empty path — Toasty then opens an anonymous temporary
    // database that's discarded on shutdown (so data never persists). The
    // `sqlite:rush.db` form puts `rush.db` in the path, creating a real file.
    "sqlite:rush.db".to_string()
}

/// Production must not run on a throwaway database.
fn check_database_url(url: &str, prod: bool) -> crate::Result<()> {
    if !prod {
        return Ok(());
    }
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(crate::Error::refusal(
            "DATABASE_URL is empty; it must be set in production",
        ));
    }
    if trimmed.contains(":memory:") {
        return Err(crate::Error::refusal(
            "refusing to start in production with an in-memory SQLite DATABASE_URL (data would vanish on restart)",
        ));
    }
    Ok(())
}

/// The file a `sqlite:` URL points at, or `None` for in-memory and non-SQLite URLs.
fn sqlite_file_path(url: &str) -> Option<std::path::PathBuf> {
    let rest = url.strip_prefix("sqlite:")?;
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let path = rest.split(['?', '#']).next().unwrap_or(rest);
    if path.is_empty() || path.contains(":memory:") {
        return None;
    }
    Some(std::path::PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_short_forms() {
        // Can't safely mutate process env in parallel tests, so test the mapping
        // logic via the public predicates on constructed values instead.
        assert!(Environment::Development.is_dev());
        assert!(Environment::Production.is_prod());
        assert!(Environment::Test.is_test());
        assert_eq!(Environment::Production.as_str(), "production");
        assert_eq!(Environment::Development.to_string(), "development");
    }

    #[test]
    fn test_config_is_self_contained() {
        let cfg = Config::for_test();
        assert!(cfg.environment.is_test());
        assert_eq!(cfg.database_url, "sqlite::memory:");
        assert_eq!(cfg.bind_addr.port(), 0);
    }

    #[test]
    fn a_default_time_zone_yields_to_the_env_var_and_with_time_zone_overrides_it() {
        // Not from the env: the default applies.
        let cfg = Config::for_test()
            .with_default_time_zone("Asia/Tokyo")
            .unwrap();
        assert_eq!(cfg.time_zone.name(), "Asia/Tokyo");
        // From `RUSH_TIME_ZONE`: the default does not apply, but a bad name still fails.
        assert!(time_zone_is_fixed(Some("Europe/Warsaw")));
        assert!(!time_zone_is_fixed(Some("  ")));
        assert!(!time_zone_is_fixed(None));
        let mut cfg = Config::for_test();
        cfg.time_zone = crate::time::TimeZone::parse("Europe/Warsaw").unwrap();
        cfg.time_zone_fixed = true;
        let cfg = cfg.with_default_time_zone("Asia/Tokyo").unwrap();
        assert_eq!(cfg.time_zone.name(), "Europe/Warsaw");
        assert!(cfg.with_default_time_zone("Mars/Base").is_err());
        // `with_time_zone` is explicit: it wins over the env var.
        let mut cfg = Config::for_test();
        cfg.time_zone_fixed = true;
        let cfg = cfg.with_time_zone("Asia/Tokyo").unwrap();
        assert_eq!(cfg.time_zone.name(), "Asia/Tokyo");
        // ... and over a later default, in either order.
        let cfg = Config::for_test()
            .with_time_zone("Asia/Tokyo")
            .unwrap()
            .with_default_time_zone("Europe/Warsaw")
            .unwrap();
        assert_eq!(cfg.time_zone.name(), "Asia/Tokyo");
    }

    #[test]
    fn the_time_zone_defaults_to_utc_and_an_unknown_name_fails_boot() {
        assert!(Config::for_test().time_zone.is_utc());
        assert!(resolve_time_zone(None).unwrap().is_utc());
        assert!(resolve_time_zone(Some("  ".into())).unwrap().is_utc());
        assert_eq!(
            resolve_time_zone(Some("Europe/Warsaw".into()))
                .unwrap()
                .name(),
            "Europe/Warsaw"
        );
        let err = resolve_time_zone(Some("Mars/Base".into()))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("RUSH_TIME_ZONE") && err.contains("Mars/Base"),
            "{err}"
        );
        let cfg = Config::for_test().with_time_zone("Asia/Tokyo").unwrap();
        assert_eq!(cfg.time_zone.name(), "Asia/Tokyo");
        assert!(Config::for_test().with_time_zone("nope").is_err());
    }

    #[test]
    fn unset_host_warning_condition() {
        let public: std::net::IpAddr = "0.0.0.0".parse().unwrap();
        let loopback: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        assert!(Config::should_warn_host_unset(
            Environment::Production,
            public,
            false
        ));
        assert!(!Config::should_warn_host_unset(
            Environment::Production,
            public,
            true
        ));
        assert!(!Config::should_warn_host_unset(
            Environment::Production,
            loopback,
            false
        ));
        assert!(!Config::should_warn_host_unset(
            Environment::Development,
            public,
            false
        ));
    }

    #[test]
    fn rush_host_trailing_slash_and_whitespace_are_stripped() {
        assert_eq!(Config::normalize_host(" https://x.com/ "), "https://x.com");
        assert_eq!(
            Config::normalize_host("http://localhost:4321"),
            "http://localhost:4321"
        );
    }

    #[test]
    fn sqlite_host_form_is_normalized() {
        // The footgun: `sqlite://name.db` would silently hit a throwaway temp db.
        assert_eq!(
            Config::normalize_sqlite_url("sqlite://app.db").as_deref(),
            Some("sqlite:app.db")
        );
        assert_eq!(
            Config::normalize_sqlite_url("sqlite://data/app.db").as_deref(),
            Some("sqlite:data/app.db")
        );
    }

    #[test]
    fn valid_database_urls_are_left_alone() {
        assert_eq!(Config::normalize_sqlite_url("sqlite:app.db"), None);
        assert_eq!(Config::normalize_sqlite_url("sqlite:/abs/app.db"), None);
        assert_eq!(Config::normalize_sqlite_url("sqlite:///abs/app.db"), None);
        assert_eq!(Config::normalize_sqlite_url("sqlite::memory:"), None);
        assert_eq!(
            Config::normalize_sqlite_url("postgres://u:p@localhost/db"),
            None
        );
        assert_eq!(Config::normalize_sqlite_url("sqlite://"), None);
    }

    #[test]
    fn prod_requires_database_url() {
        let unset = unset_database_url(true, false);
        assert!(unset.is_empty());
        assert!(check_database_url(&unset, true).is_err());
        assert_eq!(unset_database_url(false, false), "sqlite:rush.db");
        assert_eq!(unset_database_url(false, true), "sqlite::memory:");
    }

    #[test]
    fn require_persistent_database_only_bites_in_production() {
        let mut cfg = Config::for_test();
        assert!(cfg.require_persistent_database().is_ok());
        cfg.environment = Environment::Production;
        cfg.database_url = String::new();
        assert!(cfg.require_persistent_database().is_err());
        cfg.database_url = "sqlite:/data/app.db".into();
        assert!(cfg.require_persistent_database().is_ok());
        assert_eq!(
            cfg.sqlite_file_path().as_deref(),
            Some(std::path::Path::new("/data/app.db"))
        );
    }

    #[test]
    fn prod_rejects_memory_and_empty_database_url() {
        assert!(check_database_url("sqlite::memory:", true).is_err());
        assert!(check_database_url("sqlite:file::memory:?cache=shared", true).is_err());
        assert!(check_database_url("  ", true).is_err());
        assert!(check_database_url("sqlite::memory:", false).is_ok());
        assert!(check_database_url("sqlite:/data/app.db", true).is_ok());
        assert!(check_database_url("postgres://u@h/db", true).is_ok());
    }

    #[test]
    fn sqlite_file_path_extracts_files_only() {
        use std::path::PathBuf;
        assert_eq!(
            sqlite_file_path("sqlite:rush.db"),
            Some(PathBuf::from("rush.db"))
        );
        assert_eq!(
            sqlite_file_path("sqlite:///data/a.db?mode=rwc"),
            Some(PathBuf::from("/data/a.db"))
        );
        assert_eq!(sqlite_file_path("sqlite::memory:"), None);
        assert_eq!(sqlite_file_path("postgres://h/db"), None);
    }

    /// R9-8: every refusal of the config reads as a refusal, so the scaffolded `main` prints
    /// `error: <advice>` and not `Internal(..)`.
    #[test]
    fn config_refusals_are_refusals_with_plain_advice() {
        let cases: Vec<crate::Error> = vec![
            Environment::parse("staging").unwrap_err(),
            resolve_port(Some("http".to_string()), None).unwrap_err(),
            resolve_time_zone(Some("Mars/Olympus".to_string())).unwrap_err(),
            check_database_url("", true).unwrap_err(),
            check_database_url("sqlite::memory:", true).unwrap_err(),
        ];
        for e in cases {
            assert!(e.is_refusal(), "{e}");
            let line = e.cli_line();
            assert!(!line.contains("internal error"), "{line}");
            assert_eq!(format!("{e:?}"), line);
        }
    }

    #[test]
    fn resolve_port_prefers_port_over_rush_port() {
        assert_eq!(
            resolve_port(Some("8080".to_string()), Some("9090".to_string())).unwrap(),
            8080
        );
    }

    #[test]
    fn resolve_port_falls_back_to_rush_port() {
        assert_eq!(resolve_port(None, Some("9090".to_string())).unwrap(), 9090);
    }

    #[test]
    fn resolve_port_defaults_when_neither_is_set() {
        assert_eq!(resolve_port(None, None).unwrap(), 4321);
    }

    #[test]
    fn resolve_port_names_whichever_variable_was_bad() {
        let err = resolve_port(Some("nope".to_string()), None).unwrap_err();
        assert!(err.to_string().contains("invalid PORT"), "got: {err}");
        let err = resolve_port(None, Some("nope".to_string())).unwrap_err();
        assert!(err.to_string().contains("invalid RUSH_PORT"), "got: {err}");
    }
}

#[cfg(test)]
mod security_tests {
    use super::*;
    const STRONG: &str = "6d38b22a374397726329f061da13c420d6c760f566ec692495c6df8d44aeab15b";
    #[test]
    fn production_validates_the_entire_ring_and_redacts_debug() {
        let mut config = Config::for_test();
        config.environment = Environment::Production;
        // A production config must not carry the settable clock of `for_test`, even with a
        // good key.
        config.secret_key_base = "k3j9Zq7vXw2pLm8Rt5Yb1Nc6Hd4Fs0Ga".repeat(2);
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("system clock"), "{err}");
        config.clock = crate::clock::Clock::system();
        for key in [
            "",
            "short",
            Config::DEV_SECRET,
            "placeholder-secret-placeholder-secret",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            config.secret_key_base = key.to_string();
            assert!(config.validate().is_err());
            config.secret_key_base = STRONG.to_string();
            config.secret_key_base_previous = Some(key.to_string());
            assert!(config.validate().is_err());
            config.secret_key_base_previous = None;
        }
        config.secret_key_base = STRONG.to_string();
        config.secret_key_base_previous = Some(format!("old-{STRONG}"));
        config.database_url = "postgres://alice:db-password@localhost/app".into();
        assert!(config.validate().is_ok());
        let debug = format!("{config:?}");
        for secret in [STRONG, "db-password", "alice"] {
            assert!(!debug.contains(secret));
        }
    }
    #[test]
    fn local_exception_and_unknown_environment_are_explicit() {
        assert!(Config::for_test().validate().is_ok());
        let mut unmarked = Config::for_test();
        unmarked.local_dev_run = false;
        let message = unmarked.validate().unwrap_err().to_string();
        assert!(message.contains("RUSH_ENV=development"), "got: {message}");
        unmarked.bind_addr = "[::1]:1234".parse().unwrap();
        assert!(unmarked.validate().is_err());
        let mut public = Config::for_test();
        public.bind_addr = "0.0.0.0:1234".parse().unwrap();
        assert!(public.validate().is_err());
        for unknown in ["", "produciton", "staging", "PRODUCTION"] {
            assert!(Environment::parse(unknown).is_err());
        }
        for known in ["development", "dev", "production", "prod", "test"] {
            assert!(Environment::parse(known).is_ok());
        }
    }
}
