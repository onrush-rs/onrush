# App Dependencies

This chapter shows what goes in the `Cargo.toml` of an onrush app, and why. It is the manifest that `rush new` generates. Comments annotate every line:

```toml
[package]
name = "my_app"
version = "0.1.0"
edition = "2024"
# Three binaries ship with the scaffold (the app + src/bin/seed.rs +
# src/bin/console.rs); this keeps a bare `cargo run` unambiguous — without it,
# cargo refuses with "could not determine which binary to run".
default-run = "my_app"

[features]
# Swap SQLite (the default) for Postgres with no code changes: build with
# `--features postgres` and set DATABASE_URL=postgres://…  — Toasty picks the driver
# from the URL scheme; the only thing you change is the connection string.
postgres = ["onrush/postgres"]

[dependencies]
# onrush isn't on crates.io yet, so depend on it from git, pinned to the release
# commit this CLI was built from. Keep the full immutable `rev` in version control.
#
# ONE dependency, one pin: every extension ships as a FEATURE of this crate and is
# re-exported as `onrush::<name>`, so there is never a second git line to keep in
# lockstep. `introspect` and `dev-agent` are on out of the box — framework
# introspection over MCP (see .mcp.json and src/lib.rs), and the in-page dev chat
# overlay built on it. To drop one, remove it from this list AND its mount in
# src/lib.rs (the `IntrospectServer` / `AgentServer` lines) — the feature gates
# the crate, so code referencing it stops compiling once the feature is gone.
# Add any of these names to turn an extension on:
#
#   auth           password authentication (`rush gen auth`)
#   mailer         email with pluggable adapters (`rush gen mailer`)
#   jobs           database-backed background jobs (`rush gen job`)
#   json           JSON CRUD + schema API (`rush gen resource --json`)
#   mcp            MCP servers (`rush gen mcp`); resources become MCP tools through `Mcp::new(..).resource::<R>()`
#   admin          dev-gated writable HTML admin with an actor picker
#   i18n           Fluent translations
#   introspect     framework-introspection MCP server (on by default)
#   dev-agent      in-page dev chat overlay, driving the `claude` CLI (on by default)
#   storage-cloud  (experimental) S3 / GCS / Azure file storage
#   cluster        (experimental) multi-node pub/sub and live views
#
# An extension's own opt-ins forward as `<extension>-<flag>`, e.g. `mailer-smtp`,
# `auth-passkeys`, `i18n-error-pages`.
onrush = { git = "https://github.com/onrush-rs/onrush", rev = "<REV>", features = ["introspect", "dev-agent"] }
tokio = { version = "1", features = ["full"] }
# `#[derive(toasty::Model)]` resolves through the prelude, so there's no direct toasty
# dependency; views are authored as HTML templates under `templates/`.

[dev-dependencies]
# In-memory request tests with cookies + CSRF handled for you (see tests/web.rs).
onrush-test = { git = "https://github.com/onrush-rs/onrush", rev = "<REV>" }

# What `rush gen` follows for new resources, auth and jobs (`--id uuid|i64` on a
# command overrides `id`). Ids are opaque strings in URLs, JSON and MCP.
# `database = "postgres"` marks a PostgreSQL app.
[package.metadata.onrush]
id = "uuid"
```

`<REV>` stands for the full commit hash of the release that built your CLI.

## Why git dependencies?

**onrush is not published on crates.io yet.** The git repository (`https://github.com/onrush-rs/onrush`) is the source of truth. Because of this, onrush is a `git` dependency:

```toml
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0" }
```

Normally there is exactly one such line. The extensions are features of it. They are not separate git dependencies. The only other onrush entry in a scaffolded app is `onrush-test` under `[dev-dependencies]`.

Do **not** write version dependencies such as `onrush = "0.1"`. There is nothing to resolve. The `rush` crate on crates.io has a similar name, but it is an unrelated project. (Some snippets used to have `# or from crates.io` comments. They were wrong for the same reason.)

All onrush crates are in one workspace at that URL. Cargo resolves them from one clone. Their versions cannot differ from each other in one lockfile update.

### Pinned by default

Since v0.1.0, `rush new` pins every onrush dependency to the release of the CLI itself. A new app builds against a stable snapshot. The scaffold uses the immutable `rev` of the release commit. An *unpinned* git dependency tracks the default branch. Each `cargo update` can move you to a newer commit. Drop the pin only when you want to track main (pre-1.0: expect breakage). These forms are available:

```toml
# A release tag:
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0" }
# Or an exact commit:
onrush = { git = "https://github.com/onrush-rs/onrush", rev = "aac224b" }
```

`onrush-test` is the one other onrush pin in an app. Keep it on the **same** tag or rev as `onrush`. Different revisions of crates from the same workspace produce two copies of shared types. They also produce confusing "expected `X`, found `X`" trait errors. Extensions cannot have a different revision: when you enable `auth`, cargo resolves `onrush-auth` at the revision of `onrush`.

## The umbrella crate: `onrush`

One dependency, one import. `onrush` re-exports these items:

- the whole framework (`onrush::core`, `::orm`, `::view`, `::web`, `::live`, `::pubsub`, `::presence`, `::channels`)
- every extension that you enable by feature (`onrush::auth`, `::mailer`, …)

`use onrush::prelude::*;` brings in everything that you write app code with. See the [prelude reference](attribute-reference.md#prelude-exports-use-onrushprelude). The `axum` crate is available as `onrush::web::axum`. The [minijinja](https://docs.rs/minijinja) template engine and its `context!` macro are available as `onrush::view::minijinja` and in the prelude. You do not add them yourself. You write pages as HTML files under `templates/`. You do not declare a template engine in `[dependencies]`.

## Why doesn't `toasty` need a direct dependency?

`toasty` is another project's crate that onrush builds on. Your app declares only `onrush` (and `tokio`). You write `#[derive(toasty::Model)]` against the `toasty` re-export in `onrush::prelude`. This is a *relative* path, and it resolves through the `use`. The code that `#[derive(Resource)]` generates finds the ORM through the route that your crate has. The derive resolves the crate path itself. This gives one version less to keep in sync, because onrush pins the toasty version for you.

The same is true for `serde_json`. The prelude has `Value` and the `json!` macro, so you build live-view mount params with `json!({ "post_id": id })` and add no `serde_json` dependency. The crate itself is `onrush::serde_json` (for `onrush::serde_json::to_string`).

## `tokio`

onrush is async at its core. Your binary owns the runtime (`#[tokio::main]`). The scaffold uses `features = ["full"]` for simplicity. An app binary gains little when you trim the tokio features.

## `introspect` and the dev MCP loop

The scaffold enables the `introspect` feature. It mounts `onrush::introspect` **in development only**. A matching `.mcp.json` is in the root of the app. Agents need no setup to do these tasks on the running app:

- list resources and routes
- read logs
- run read-only SQL

See [Introspection & Observability](introspection-observability.md). To remove it, delete these items:

- `"introspect"` and `"dev-agent"` from the features list (`dev-agent` implies `introspect`)
- the `if in_dev` block in `src/lib.rs`
- `.mcp.json`

## `onrush-test` (dev-dependency)

`onrush-test` provides `TestClient`. This is a browser-like client that runs in memory. It does these tasks:

- It keeps cookies.
- It reads CSRF tokens and injects them.
- It uses the `_method` override convention.
- It has chainable assertions (`assert_ok`, `assert_redirect`, `assert_text_contains`, `json()`, …).
- It signs in users with roles (`new_browser`, `log_in_new`), gets MCP OAuth tokens (`mcp_oauth`) and gives each test its own database (`test_config`). See [Testing](testing.md).

The default feature `mcp` adds the small `onrush-mcp` crate to the test build, for the MCP helpers. Use `default-features = false` to leave it out.

`tests/web.rs` in the scaffold drives the real `build_app` router with it. It is a `[dev-dependencies]` entry. It is for tests only, and onrush never compiles it into your release binary.

## The opt-in extensions

Each extension is its own crate. An app pays only for what it uses. You never name those crates in your manifest. Add the feature to `onrush` and the matching module appears:

| Feature | Re-exported as | What it adds | Chapter |
|---|---|---|---|
| `auth` | `onrush::auth` | Argon2id password auth on the signed session, TOTP 2FA, password reset, email confirmation | [Authentication](authentication.md) |
| `mailer` | `onrush::mailer` | Email with pluggable transports | [Mailers](mailers.md) |
| `jobs` | `onrush::jobs` | Database-backed background jobs | [Jobs](jobs.md) |
| `json` | `onrush::json` | JSON CRUD + schema endpoints generated from your resources | [JSON API](json-api.md) |
| `mcp` | `onrush::mcp` | Your own MCP server — tools/resources/prompts, OAuth (`rush gen mcp`) | [MCP servers](mcp.md) |
| `admin` | `onrush::admin` | Dev-gated writable HTML admin, acting as an explicit actor | [Admin](admin.md) |
| `i18n` | `onrush::i18n` | Fluent translations, locale negotiation | [i18n](i18n.md) |
| `introspect` | `onrush::introspect` | Framework-introspection MCP server (in the scaffold by default; implies `mcp`) | [Introspection](introspection-observability.md) |
| `dev-agent` | `onrush::introspect::AgentServer` | In-page dev chat overlay that drives the `claude` CLI (in the scaffold by default; implies `introspect`) | [Dev agent](dev-agent.md) |
| `storage-cloud` | `onrush::storage_cloud` | (Experimental) S3 / GCS / Azure adapters for the `Storage` trait | [Uploads](uploads.md) |
| `cluster` | `onrush::cluster` | (Experimental) Distributed pub/sub over iroh. It is the one feature that pulls a large dependency tree | [Clustering](clustering.md) |

To turn on the JSON API and background jobs, make one edit:

```toml
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["introspect", "json", "jobs"] }
```

`rush gen auth`, `rush gen mailer`, `rush gen job`, `rush gen mcp` and `rush gen resource --json` each extend that features list for you. If a command cannot edit the manifest safely, it prints the line to add.

`onrush::presence` and `onrush::channels` need no feature. They use the `PubSub` of the app and pull no third-party dependency. They are always available.

## Feature flags

Everything is a feature of the single `onrush` dependency. The own opt-in flags of an extension forward under the `<extension>-<flag>` name. An app that depends only on `onrush` cannot name `onrush-mailer/smtp` itself.

| Feature | Effect |
|---|---|
| `postgres` | Toasty's PostgreSQL driver. Build with `cargo run --features postgres` and point `DATABASE_URL` at `postgres://…`. You change no code. This is the *only* place where you select the driver. It cascades to everything, background jobs included |
| `alert-history` | Keeps [metric history](introspection-observability.md#keep-history-across-restarts) in a dedicated local SQLite file. |
| `duckdb-linked` | Uses a [precompiled DuckDB library](reports.md#query-a-dataset-with-duckdb) at build time and runtime. |
| `duckdb` | Builds the embedded [analytics engine](reports.md#query-a-dataset-with-duckdb) with a C++ compiler. The app still uses SQLite or PostgreSQL for storage. |
| `alert-webhook` | Adds `Webhook` for [application alerts](introspection-observability.md#notify-people-and-agents) and [scheduled deliveries](reports.md#schedule-a-delivery). Custom callbacks work without this feature. |
| `otel` | OTLP span export and W3C trace propagation (and MCP trace-context propagation when `mcp` is on). Off by default. onrush compiles none of the OpenTelemetry crates in |
| `cluster` | (Experimental) Distributed pub/sub over iroh. Off by default. It is the one extension whose absence saves a large dependency tree |
| `auth-oauth` | Social login (Google, GitHub or any OAuth2 provider) with password auth. Pulls the rustls stack of reqwest |
| `auth-passkeys` | WebAuthn passkeys as a second factor. Pulls `webauthn-rs` (and OpenSSL) |
| `mailer-smtp` | The first-party `SmtpAdapter` (lettre over rustls). Off by default. The default build pulls in no network or TLS stack |
| `mailer-resend` | The first-party `ResendAdapter` (reqwest over rustls): mail over the HTTPS API of Resend, for hosts that block outbound SMTP ports |
| `mailer-postmark` | The first-party `PostmarkAdapter`. It has the same purpose as `mailer-resend`, for a different provider |
| `mailer-sendgrid` | The first-party `SendGridAdapter`. It has the same purpose, for a third provider |
| `mailer-ses` | The first-party `SesAdapter` (reqwest over rustls, plus `hmac` and `sha2` for hand-written AWS Signature Version 4 signing): mail over the HTTPS API of AWS SES |
| `mailer-templates` | MJML mail templates compiled with `mrml`, rendered through the minijinja context of the app |
| `mailer-jobs` | `deliver_later` enqueues onto the `jobs` queue (implies `jobs`) |
| `introspect-jobs` | Adds the `jobs_stats` introspection tool (implies `jobs`) |
| `i18n-error-pages` | Translates the error and CSRF page text of onrush through your Fluent catalog |
| `i18n-icu` | Prints numbers and dates in the locale of the request (ICU4X, compiled CLDR data). It adds binary size: see ADR 0069 |
| `mcp-oauth-external` | External-IdP token verification for your MCP server. It validates JWTs against the JWKS of an OIDC issuer |
| `mcp-oauth-cimd` | Client ID Metadata Document resolution for the built-in Authorization Server |

A `<extension>-<flag>` feature also turns on the extension itself. `features = ["mailer-smtp"]` is enough. You do not list `mailer` as well.

The `[features]` table of your app forwards these features. The scaffold pre-declares the `postgres` cascade. A change from SQLite to Postgres is then a flag, not an edit:

```toml
[features]
postgres = ["onrush/postgres"]
smtp = ["onrush/mailer-smtp"]
```

## Adding an extension

`cargo add` understands git sources. To add an extension, run:

```sh
cargo add onrush --git https://github.com/onrush-rs/onrush --tag v0.63.0 --features json
```

If an app already depends on `onrush`, add a name to the existing `features` list. You need no new source and no second pin.

Manifests from `rush new` use an immutable `rev` for the source commit that
built the CLI. The tag-based installation examples in this guide select a named
release. Also commit the `Cargo.lock` of the application.
