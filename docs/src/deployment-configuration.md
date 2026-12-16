# Deployment & Configuration

## Environment variables

`Config::from_env()` reads these variables at startup. The exception is `RUSH_REQUEST_TIMEOUT`. `Onrush::final_router` / `serve` reads it, before any boot hook runs.

| Variable | Default | Notes |
|---|---|---|
| `RUSH_ENV` | `development` | `development` / `test` / `production` (short forms `dev` and `prod` accepted) |
| `PORT` | `4321` | The TCP port to listen on. `RUSH_PORT` is read only when `PORT` is unset |
| `BIND_IP` | `127.0.0.1` | The IP to bind; `0.0.0.0` for all interfaces |
| `DATABASE_URL` | `sqlite:rush.db` (dev) / `sqlite::memory:` (test); **required in production** | A database URL — see [Database URLs](#database-urls) |
| `SECRET_KEY_BASE` | dev default (warns) | **Required in production** — generate with `rush gen secret` |
| `SECRET_KEY_BASE_PREVIOUS` | — | Optional prior secret, accepted for *verification only* (graceful [key rotation](#key-rotation)) |
| `DATABASE_POOL_SIZE` | Toasty's default | The most connections in the pool (a positive integer). The scaffold's `connect_repo` reads it, so the server, the seed, the console and the `db` commands share it. A PostgreSQL pool of one cannot run `db migrate`: use 2 or more. A value that is not a positive integer stops the boot and the `db` commands |
| `DATABASE_POOL_TIMEOUT` | `5` | Seconds that a request waits for a free connection (`0` waits without limit) |
| `RUSH_HOST` / `PHX_HOST` | `http://localhost:PORT` | External origin (scheme + host, no path; a trailing `/` is stripped). **Set it in production**: absolute URLs, the live and channels WebSocket origin check and the MCP `Host` pin all compare against it |
| `RUSH_MIGRATIONS_DIR` | `migrations` | The directory of the [migration files](migrations.md). Unset, the app picks `migrations/<dialect>` if it exists, else `migrations`, from `DATABASE_URL` |
| `MAX_BODY_BYTES` | `8388608` (8 MiB) | Global request-body cap; oversize requests get `413` |
| `RUSH_TIME_ZONE` | `UTC` | The zone of the app, an IANA name such as `Europe/Warsaw`. It sets where a local day starts, how a date-time is shown and how an HTML form reads one. An unknown name fails boot. See [Time zones](#time-zones) |
| `RUSH_SHUTDOWN_GRACE` | `10s` | How long `serve` lets in-flight requests finish after SIGTERM/Ctrl-C before dropping them: `30`, `30s`, `500ms`, `2m`. `Onrush::shutdown_grace(d)` overrides it. An invalid value fails boot. See [Graceful shutdown](#graceful-shutdown) |
| `RUSH_REQUEST_TIMEOUT` | `30s` | Request timeout: seconds, or with an `ms`/`s`/`m` suffix; `0`/`off` disables. See [Request timeout](#request-timeout) |

In `development` mode, a missing `SECRET_KEY_BASE` uses a well-known dev default. The app logs a warning at boot to remind you to set it. In `production` mode, a missing `SECRET_KEY_BASE` is a hard startup error. A `SECRET_KEY_BASE` that equals the dev default is also a hard startup error. The `db` commands of the app binary (`./my_app db migrate`) are the exception. They read `RUSH_ENV`, `DATABASE_URL` and the pool variables, and no secret, so a release step needs no cookie secret.

`RUSH_ENV` defaults to `development`. If you forget to set it, sessions must not stay signed with that published default. `app.serve(router)` therefore **refuses to bind** on the dev default, unless the process is demonstrably a local development run. A local development run is bound to a loopback address *and* is either started by cargo (`cargo run`/`cargo test`) or explicitly marked `RUSH_ENV=development`/`dev`/`test`. Any other listener must supply its own `SECRET_KEY_BASE`. Examples are a container entrypoint, an init-system service, and a bind on `0.0.0.0`.

### Boot refusals

The app refuses to start on a bad setup. A bad or missing variable, a placeholder `SECRET_KEY_BASE`, an unknown `RUSH_ENV` or `RUSH_TIME_ZONE`, a missing or in-memory `DATABASE_URL` in production, a database that the app cannot connect to, a database that does not match the models, a port that is in use, and a missing templates directory or a template that does not parse are all *refusals*. Each one prints one plain line and exits with code `1`:

```text
error: SECRET_KEY_BASE must be set in production (generate one with `rush gen secret`)
```

The line is advice for the operator. It has no `Internal(..)` wrapper and no backtrace. The `db` commands print refusals in the same form. A line with the label `internal error` is a bug of onrush: report it.

The scaffolded `main`, `src/bin/seed.rs` and `src/bin/console.rs` do this with one call. `onrush::exit_on_refusal(run().await)` wraps the result of the real `main` body, `run`. A refusal prints as `error: <advice>`. Any other error keeps the `Error: ..` report of Rust. An app that was scaffolded before 0.37 still prints a refusal as ``Error: <advice>``, without the `Internal(..)` label. Wrap the body of `main` as the scaffold does to get the `error:` form.

### Time zones

onrush stores every date-time as Unix epoch seconds (UTC). `RUSH_TIME_ZONE` (or `Config::with_time_zone("Europe/Warsaw")`) does not change what the database holds. It changes five things:

- **Display.** The derived pages, the admin and the `local_time` and `local_date` template filters show an instant in the app zone with its abbreviation: `2026-12-03 15:05 CET`. The `<time datetime>` attribute keeps the UTC instant. The abbreviation follows the instant, so a July value shows `CEST`.
- **HTML forms.** A `#[rush(datetime)]` input (`datetime-local`) of a derived page, the admin and `conn.form_for` shows the value in the app zone. The derived pages and the admin read a submitted value in the app zone too. A hand-written controller reads it with `conn.local_input::<R>()` (or `conn.local_input_for(&record)` on an edit page): `conn.input()` alone reads it as UTC. A local time that a clock change skips (`02:30` on the day the clocks go forward) is a field error. A local time that happens twice (`02:30` on the day the clocks go back) is the earlier instant. An edit form that the user saves unchanged keeps the stored instant.
- **Local days.** `state.today()` (or `conn.today()`) is the local day that holds now, by the clock of the app (see [The clock](testing.md#the-clock-of-the-app)). Every edge reads the same four calls (see [The time of the app on every edge](#the-time-of-the-app-on-every-edge)). A `LocalDay` prints as its date (`2026-03-29`). `.range()` gives the epoch seconds `start..end` of that day, with `end` excluded. `state.time_zone().day("2026-03-29")` does the same for a date. A day has 24 hours, except on the day of a clock change (23 or 25). Do not add `86_400` to a start.
- **Grouping.** `Payment::PAID_AT.local_day(&tz)` is a group key for `group_count`, `group_sum` and the other grouped aggregates. See [Dates, times & money](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#dates-times--money--datetime-and-decimal) in the ORM chapter.

- **Job schedules.** `Schedule::cron("0 2 * * *")` is 02:00 on the wall clock of the app zone, in winter and in summer. `Schedule::cron_utc(..)` reads the same text in UTC. A clock change fires a tick once, never twice and never zero times. See [The zone of a cron expression](jobs.md#the-zone-of-a-cron-expression).

#### Business dates and reporting months

Use `BusinessDate` when a report belongs to a calendar date regardless of the instant when it was submitted.
`conn.today().business_date()?` takes the date in the app zone. An HTML date or month input can be parsed directly.

```rust
# use onrush::prelude::*;
# fn example() -> Result<()> {
let day: BusinessDate = "2024-02-29".parse()?;
let month: BusinessMonth = "2024-02".parse()?;
assert_eq!(day.key(), 20240229);
assert_eq!(BusinessDate::from_key(day.key())?.to_string(), "2024-02-29");
assert_eq!(month.first_day().key(), 20240201);
assert_eq!(month.last_day(), day);
let civil: onrush::jiff::civil::Date = day.into();
assert_eq!(BusinessDate::try_from(civil)?, day);
# Ok(())
# }
```

Jiff dates convert directly without formatting or parsing. `BusinessDate::try_from`
rejects dates before year 1. Converting a business date to a Jiff date always succeeds.

The types print and serialize as `YYYY-MM-DD` and `YYYY-MM`.
For a sortable `i64` date column, store `day.key()` and use both inclusive bounds,
`Report::DAY.ge(month.first_day().key())` and `Report::DAY.le(month.last_day().key())`.
For an instant such as a payment timestamp, keep using the half-open epoch range of a local day.

#### The time of the app on every edge

Each place that runs your code has the same four calls, with the same types:

| Call | Type | Meaning |
|---|---|---|
| `now()` | `i64` | Unix seconds, by the clock of the app |
| `clock()` | `Clock` | the clock itself (a cheap clone) |
| `time_zone()` | `TimeZone` | the zone of the app (a cheap clone) |
| `today()` | `LocalDay` | the local day that holds now |

They exist on `AppState` (`state.now()`), `Conn` (`conn.now()`), `ActionContext`, `JobContext`, the live `Socket` and `McpCtx`. `Repo` and `TxRepo` have `now()`, `clock()` and `time_zone()` too. A call that returns a value never borrows from the context, so `let tz = ctx.time_zone();` needs no lifetime care. Use `now()` for a timestamp column and never `SystemTime::now()`: a test that sets the clock then moves your code too.

**Precedence.** `Config::with_time_zone(name)` always wins: it overrides `RUSH_TIME_ZONE`. `Config::with_default_time_zone(name)` sets the zone only when `RUSH_TIME_ZONE` is unset or blank, and no `with_time_zone` came before it. Use it in `build_app` for the zone that the app wants by default, so a deployment can still change it with the env var. Both fail on an unknown name.

A scaffolded app calls `with_default_time_zone` in one place: `configure` in `src/lib.rs` (the `// rush:config` anchor). `build_app` runs every config through `configure`. `main`, `src/bin/seed.rs` and `src/bin/console.rs` get the config from `app_config()`, which also runs `configure`. `build_app`, the seed and the console connect the repo with `connect_configured_repo(&config)`, which sets the zone of the repo. So a seed and a console work in the same zone as the server. A repo that you connect yourself with `connect_repo` works in UTC until an app boots it or you call `repo.use_time_zone(config.time_zone.clone())`.

**Print a zone abbreviation.** `TimeZone::format` gives `2026-12-03 15:05 CET`. `TimeZone::format_time` gives `15:05 CET` (for a receipt with no date). `TimeZone::format_local` gives `2026-12-03 15:05` with **no** abbreviation.

JSON and MCP are machine edges. They do not use the app zone: a zone-less value (`2026-07-04T14:00`) is UTC, and epoch seconds and a value with `Z` are read as they are. They return epoch seconds (MCP: a UTC string).

The tz database is bundled with onrush, so the answer does not depend on the host. PostgreSQL groups by a local day with its own tz database. If a zone changed its rules lately, the two databases can disagree: keep PostgreSQL current. On SQLite, the statement holds the clock changes from 1970 to 2100 only. One zone applies to the whole app. A zone for each user is not offered (ADR 0030).

```rust
use onrush::prelude::*;

let config = Config::for_test().with_default_time_zone("Europe/Warsaw")?;
let day = config.time_zone.day("2026-10-25")?; // the clocks go back: a 25 hour day
assert_eq!(day.end() - day.start(), 25 * 3600);
# Ok::<(), onrush::Error>(())
```

### Request timeout

Every route group has a 30 s request timeout, unless you change it. To change it, use one of these:

- `RUSH_REQUEST_TIMEOUT` (`RUSH_REQUEST_TIMEOUT=0` or `off` disables it).
- `Onrush::request_timeout(Some(..))` (`None` disables it). An explicit call wins over the variable.

The timeout cancels any request whose handler takes longer than the limit to *return its response*. It answers `503` with `Retry-After: 1` through the error pages (HTML or JSON, by `Accept`). A request with no `Accept`, or with `*/*`, gets the default of the group. The default is JSON for `PolicyRouter::api`. Override the timeout for each route group with `PolicyRouter::timeout(d)`, or exempt a group with `.no_timeout()`. The MCP endpoint and `POST /live/uploads` are always exempt. Bound the calls of the MCP endpoint with `Mcp::tool_timeout` (see the [MCP guide](mcp.md#limits-timeouts-a-concurrency-cap-cancellation)). Raise the limit or exempt the group for a long admin export or report. A zero duration means no timeout, like `0`. The last `timeout`/`no_timeout` call on a group wins. A nested or merged group keeps its own setting.

Know these limits:

- The limit includes the time to read the request body. A group that accepts uploads needs a larger `.timeout()` or `.no_timeout()`. Or the route can exempt itself with the `timeout::Exempt` extractor, placed before the body extractor (`async fn upload(_: timeout::Exempt, conn: Conn)`). The generated attachment upload routes do this. `POST /live/uploads` (built into `onrush-live`, capped at 100 MiB) is exempt in the same way as the MCP endpoint. Only its body limit bounds an exempt route.
- The timeout drops the handler at its current `.await`. Writes that you make outside a transaction can be half done. Keep multi-step writes in one transaction.
- SSE and WebSocket responses are not affected after their headers are returned. Nothing bounds the streaming of a response body.
- The timeout does not cover the reading of the request headers. For slow-header clients, use a fronting proxy (nginx, Caddy, a load balancer) with its own header-read timeout.

### Generating a secret

```sh
# Set it in your environment or secrets manager:
SECRET_KEY_BASE=$(rush gen secret)
export SECRET_KEY_BASE
```

The generated value is 64 cryptographically-random bytes, base64url-encoded (~86 characters).

### Database URLs

Toasty selects the driver from the URL scheme. These are the accepted SQLite forms:

```text
sqlite:rush.db                   # a file, relative to the working directory (persists)
sqlite:/var/data/app.db          # an absolute path
sqlite:///var/data/app.db        # also an absolute path (empty host + path — valid)
sqlite::memory:                  # in-memory (tests, ephemeral demos)
```

> **The `sqlite://name.db` form is auto-corrected.** In that spelling, the `//` makes
> `name.db` a URL *host* with an empty path. Toasty would then silently open an anonymous
> temporary database that is discarded on shutdown. The app appears to work but persists
> nothing. `Config::from_env` detects this form and **normalizes it to `sqlite:name.db`**. It
> prints a loud warning (to stderr *and* the log) that explains the rewrite. Still, write
> `sqlite:<path>`, with no `//`.

For PostgreSQL, build with the `postgres` feature. The `Cargo.toml` of the scaffold ships a `postgres = ["onrush/postgres"]` feature, so use `cargo run --features postgres`:

```text
postgres://user:pass@localhost:5432/mydb
```

To switch databases, change `DATABASE_URL` (and enable the matching feature). You change no code. Other backends (MySQL, Turso, DynamoDB) are available through their own Toasty features.

Note: every app that shares a working directory also shares the default `sqlite:rush.db` file. Give each app its own `DATABASE_URL` (for example `sqlite:myapp.db`) in its `.env` or environment. The `.gitignore` of the scaffold already ignores `*.db`.

## Running in production

```sh
RUSH_ENV=production \
SECRET_KEY_BASE=<your-secret> \
DATABASE_URL=<your-db-url> \
PORT=8080 \
BIND_IP=0.0.0.0 \
cargo run --release
```

The binary listens on `BIND_IP:PORT`. Run it behind a TLS-terminating reverse proxy (nginx, Caddy, a cloud load balancer). onrush does not handle TLS itself.

In production mode:

- Session cookies have the `Secure` flag (HTTPS only).
- The app suppresses dev error pages (and the dev-only CSRF/panic diagnostics). Internal errors render a generic message, never the real one.
- `SECRET_KEY_BASE` is required (and must not be the dev default).

## Graceful shutdown

On SIGTERM or Ctrl-C, `serve` stops accepting connections. It flips the shutdown token
(`AppState::shutdown()`) and waits up to the grace period for open requests to finish. At the end of the grace period, the server cancels whatever still runs:

- The handler future is dropped. It stops
  at its next `.await`, so work that it had not yet done never happens.
- The client gets `503` with `Connection: close`.
- A response body that still streams is aborted.

`serve` logs how many
connections that was (`dropped_connections`) before it flushes telemetry and returns. Anything
that you drain afterwards (job runners, services) therefore starts with no HTTP request handler still running.

Two kinds of work outlive the grace period unless they watch the shutdown token. They are the tasks that a handler spawned, and the
WebSockets that your own routes upgraded (an upgraded connection is no longer an HTTP request). Set the
period with `.shutdown_grace(Duration)` or `RUSH_SHUTDOWN_GRACE` (default 10 s). Keep it below
the kill timeout of your orchestrator (`terminationGracePeriodSeconds` of Kubernetes defaults to 30 s).

The same drain can start from code. `AppState::request_shutdown()` flips the token. `serve` then stops
accepting and waits at most the same grace period. Use it to stop a server from a test or from an
admin action.

Connections that never end on their own get a stop signal when the token flips, so they do not use up
the grace period. The dev-reload stream ends. `onrush-live` and `onrush-channels` sockets get
Close 1001. MCP `subscriptions/listen` streams send their closing response. The bundled
`onrush-live` client reconnects with backoff. A channels client should reconnect with backoff and
join its topics again. Your own SSE or long-poll handlers should end on the token in the same way:

```rust
# use onrush::prelude::*;
use std::convert::Infallible;
use onrush::web::axum::response::sse::{Event, Sse};
use futures_util::Stream;
# use futures_util::stream;
# fn my_event_stream() -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static { stream::empty() }
async fn feed(State(state): State<AppState>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let events = state.shutdown().take_stream(my_event_stream());
    Sse::new(events)
}
```

Register background work that must stop after the requests with `Onrush::service(..)`. Examples are the job runner and a cluster node (`onrush-cluster`, experimental). `serve` starts services in registration order after boot.
After the HTTP drain, it stops them in reverse order. Each has up to
`Onrush::service_grace(Duration)` (default 10 s). The server abandons a service that overruns, with a warning.
`JobRunner` is a service. `ClusterNode::service(config, pubsub)` wraps a cluster node. Before it starts a service, `serve` calls `Service::attach_state` with the managed values of the app. The job runner keeps them, so a job reads them with `ctx.get::<T>()`. Nothing starts under
`Environment::Test` unless the test calls `Onrush::start_services()`. `final_router` never
starts services.

**Set the stop timeout of your orchestrator above the worst case.** A shutdown can take up to
`shutdown_grace + 0.5 s + N × (service_grace + 0.5 s)` for `N` registered services
(10.5 s + N × 10.5 s with the defaults). The first 0.5 s is the settle time after the HTTP grace
for cut-off connections. The other 0.5 s values are the slack that the server allows a service to report back after
its deadline. Set `TimeoutStopSec=` (systemd) or `terminationGracePeriodSeconds` (Kubernetes,
default 30 s) above that value. Otherwise the supervisor kills the process during the drain. Lower
`shutdown_grace` / `service_grace` if the budget does not fit.

An app can wrap the finished router in its own layers (client-IP attribution, a locale prefix).
It then uses `serve_with` and does not call `final_router` and `axum::serve` itself. It keeps all of this behavior:

```rust
# use onrush::prelude::*;
# fn attribute_client(router: onrush::prelude::Router, _peers: Vec<std::net::IpAddr>) -> onrush::prelude::Router { router }
# async fn run(app: Onrush, router: PolicyRouter, peers: Vec<std::net::IpAddr>) -> onrush::Result<()> {
app.serve_with(router, |router| attribute_client(router, peers)).await
# }
```

`serve_on(listener, router, wrap, signal)` takes a listener that you bound yourself (socket
activation, an ephemeral port in a test) and your own shutdown future instead of the OS signals.
Pass `|r| r` as `wrap` when you have nothing to add.

To move an app that builds its own server from `final_router` and `axum::serve`, do these steps:

1. Put every layer that it added *after* `final_router` inside the `wrap` closure, in the same order. Examples are security-header layers, request logging, a locale-fallback outer
   router, an admin-path rewrite, and an access gate.
2. Call `serve_with`.

`serve_with` serves with `ConnectInfo<SocketAddr>`, as
`into_make_service_with_connect_info` did, so extractors and middleware inside `wrap` still see the
peer address. An app can have its own, stricter listener adoption (it checks `LISTEN_PID`, duplicates the
inherited descriptor with `F_DUPFD_CLOEXEC`, and verifies `local_addr`). It keeps that adoption. Build the
`TcpListener` yourself and call `serve_on(listener, router, wrap, signal)`. Pass the signal future that it
already uses (or `std::future::pending::<()>()` to stop only through `request_shutdown`).

## Schema sync

`repo.sync_schema().await?` creates tables for registered models if they do not yet exist. It then runs a **schema self-check**. The check probes the live database for the table and declared columns of every registered model. On drift, it fails boot with a named, actionable error. Examples are "table `posts` is missing …" and "table `posts` lacks column `subtitle` — the model changed after the table was created; migrate (`ALTER TABLE …`) or delete the dev database". It is idempotent and safe on every boot.

- Call `sync_schema()` at startup (the dev default). To reset the schema, delete the `*.db` file.
- For production databases, use **managed migrations** ([Migrations](migrations.md)). Run `rush db migrate` (or `cargo run -- db migrate`) on deploy, *before* the new code serves traffic. Or replace the `sync_schema()` call in `build_app` with `onrush::orm::migrations::migrate(&repo, "migrations".as_ref()).await?`, so that every boot applies what is pending. The migration is transactional. It is recorded in `schema_migrations`. It is a no-op when the database is current. It is safe with several replicas that boot together: `migrate` takes a lock (a PostgreSQL advisory lock, or a lock file next to a SQLite database), so one replica applies each file and the others wait, then find nothing to do. A long migration holds the other replicas at boot, so run it as a release step (`rush db migrate`) instead. The `serve()` pre-flight (`check_schema()`) catches anything that you missed.
- **The first deploy of a database that `sync_schema` made** needs two commands, in this order: `rush db mark-applied <baseline version> --catch-up`, then `rush db migrate`. The first one adds what the baseline file creates and the database lacks, and records the baseline. The second one applies the later files. See [the first deploy](migrations.md#the-first-deploy).
- The tables of the extensions (`onrush_jobs` with the `jobs` feature, `onrush_idempotency_keys` in every app) are part of the migration files: `rush db baseline` and `rush db diff` write them. A new database then needs no boot call, and `rush db copy` to a migrated target needs no `--skip onrush_jobs`.
- For a database that external (non-onrush) migrations manage, skip the sync and call `repo.check_schema()` instead. It is the same probe, standalone.
- For destructive changes and renames (which the differ cannot derive), write the SQL by hand in a `rush gen migration` file.

## Containerization

This is a minimal `Dockerfile` for an onrush app:

```dockerfile
FROM rust:1.95 as builder
WORKDIR /app
COPY . .
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /app/target/release/my_app /usr/local/bin/my_app
# Templates are read from disk at runtime, and `.templates("templates")` resolves
# against the *working directory* — so they must ship, and the process must start
# in the directory they sit next to. (`rush new`'s Dockerfile does both.)
COPY --from=builder /app/templates ./templates
COPY --from=builder /app/static ./static
ENV RUSH_ENV=production
EXPOSE 8080
CMD ["my_app"]
```

Pass `SECRET_KEY_BASE` and `DATABASE_URL` as environment variables or through a secrets manager. Never bake them into the image.

## The boot sequence

Everything that an app installs at boot is declared on the `Onrush` builder.
`Onrush::startup()` applies it in **one fixed order**. `serve()` calls `startup()`
itself. A `build_app` that tests share calls it directly, so the test path boots
in the same way:

1. `.assets(…)` sets the stylesheet and htmx choices of the layout.
2. `.templates(dir)` sets the template directory. It is relative to the process working
   directory, so it follows the deployment (see the Dockerfile above).
3. `.template_env(hook)` adds custom filters and functions, the i18n `t()`, and `cached_include`.
   This happens before the framework builds any engine, so every hook reaches it.
   `.manage(value)` stores app-owned state in the `AppState` when you call it. So every step after 1 can read it with `state.get::<T>()`.
4. `.boot(step)` steps run in registration order. An example is the own installer of an extension crate
   (`onrush::mailer::configure_mail_templates`).
   They run after steps 2 and 3, because they depend on those steps.
5. The schema preflight (`Repo::check_schema`) runs. A skipped `sync_schema` or a drifted
   schema is a named boot error, not a driver panic on the first query.
6. The template preflight parses every template. A syntax error or a missing
   templates directory names the file and stops the boot. Without it, the first
   render would fail with `500`. It renders no template, so it does not check the
   arguments of a `path()` call: `rush routes --check-templates` does.

`serve()` also refuses to bind at all if the sessions would be signed with the
published development `SECRET_KEY_BASE` and the process is not demonstrably a local
development run.

## Static files

Serve a directory at a URL prefix:

```rust
# use onrush::prelude::*;
let router = Router::new()
    /* … */
    .static_files("/static", "public");
```

`rush new` wires `static_assets("/static", "static", app.config().environment)?`.
Its Dockerfile builds versioned assets, including the vendored htmx file.
For a manual deployment run `rush assets digest` after building stylesheets,
then ship `static/` including `.rush-digest/`. Keep `locales/` alongside
`templates/` if you enabled translations.
See [Vendoring remote assets](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md#vendoring-remote-assets-checksum-pinned-no-cdn-trust-at-request-time).
A fresh app therefore has a working example to extend. For production, consider serving static files from a CDN or a dedicated
static server instead.

## Single-host release

Generate a checklist and scripts with `rush gen deployment`. Use a fresh release
directory with the matching CLI and your committed Cargo.lock. Set the environment
in the service manager. Keep secrets outside the repository.

1. Run `sh deploy/build.sh` to compile the release binary and digest static files.
2. On an existing installation, set an absolute `BACKUP_DIR` outside the release.
   Run `sh deploy/backup.sh` before the switch. SQLite uses `rush db backup`.
   PostgreSQL uses `pg_dump` and `pg_restore --list`. Configure `PGDATABASE`
   and libpq for the same database as `DATABASE_URL`. Only successful snapshots
   receive a `complete` marker. Schedule backups and rehearse a restore separately.
3. Review migrations and compatibility with the running version. Run `sh deploy/start.sh`
   from the checkout under a supervisor. It calls `rush doctor --production` first.
4. Test the loopback endpoint with `sh deploy/health.sh` and test HTTPS through
   the public proxy. The scripts do not configure a domain, TLS or a scheduler.

## Auto-reload for development

Use any file-watcher that runs cargo again. [`bacon`](https://dystroy.org/bacon/) and [`watchexec`](https://watchexec.github.io/) are both maintained:

```sh
bacon run
# or
watchexec -e rs -r cargo run
```

## Logging

onrush logs one line for each request (method, path, status, latency, request id) with `tracing`. To configure the log level:

```sh
RUST_LOG=info cargo run                 # info and above
RUST_LOG=onrush_web=debug cargo run     # debug for the web layer, default elsewhere
```

At `TRACE`, the `toasty` crate logs the values of each row that it reads. These values include
private columns, such as a password hash. The default filter keeps `toasty` at `info`. When you
set `RUST_LOG` to `trace`, add `toasty=info`: `RUST_LOG=trace,toasty=info`.

`Onrush::new` initializes the `tracing` subscriber if you do not configure one yourself. Without `RUST_LOG`, the filter is `onrush=<level>,info`. The level is `debug` in development and `info` in production. Other crates log at `info`. In test, the filter is `warn` for every crate, so a test boot prints no `info` lines (such as "building database schema"). Warnings and errors still show. Set `RUST_LOG=info` to see more. It keeps recent lines in an in-memory ring buffer that the `get_logs` tool of [`onrush-introspect`](introspection-observability.md) reads.

Set `RUSH_LOG_FORMAT=json` for structured logs with one JSON object on each line. This replaces
the human-friendly text format shown above. A log aggregator (Loki,
CloudWatch, Datadog, …) wants this shape. Text stays the default in every environment,
including production. JSON is opt-in through this env var. The app does not infer it from `RUSH_ENV`.
See [Structured (JSON) logs](introspection-observability.md#structured-json-logs)
for a sample line.

## Key rotation

To rotate `SECRET_KEY_BASE` without a logout of all users:

1. Move the current secret into `SECRET_KEY_BASE_PREVIOUS`.
2. Set the new secret as `SECRET_KEY_BASE`.

The app always *signs* cookies with the current `SECRET_KEY_BASE`. It *verifies* them against the current secret **and** `SECRET_KEY_BASE_PREVIOUS`. A cookie that was signed with the old secret still verifies until it expires. The app then issues it again under the new secret. The app supports exactly one previous secret. Drop `SECRET_KEY_BASE_PREVIOUS` when the old cookies have aged out.
