//! # onrush
//!
//! **onrush** is a productive, safe, batteries-included web framework for Rust —
//! *Rust + Ash, in the shape of Phoenix*. It marries Rust's guarantees with the
//! declarative, resource-oriented feel of Elixir's Ash and the ergonomics of
//! Phoenix, on top of `tokio`, `axum`, and the [`toasty`](https://docs.rs/toasty) ORM.
//!
//! This umbrella crate re-exports the whole framework so an application needs a
//! single dependency and a single [`prelude`]:
//!
//! ```no_run
//! use onrush::prelude::*;
//!
//! // One declaration is the single source of truth: the `#[rush(...)]` constraints
//! // generate the validating changeset, the introspectable schema, and typed field
//! // handles (`Post::TITLE`) for the query builder. The derive also provides
//! // `Debug` + `Serialize` (redacting `#[rush(private)]` fields) — don't derive those.
//! #[onrush::resource]
//! struct Post {
//!     #[key] #[auto]
//!     id: Uuid,
//!     #[rush(required, min_length = 3, max_length = 140)]
//!     title: String,
//!     #[rush(required)]
//!     body: String,
//!     published: bool,
//! }
//!
//! #[tokio::main]
//! async fn main() -> Result<()> {
//!     let config = Config::from_env()?;
//!     // `register_all()` registers every `#[derive(Resource)]` model in the binary.
//!     let repo = Repo::builder().register_all().connect(&config.database_url).await?;
//!     repo.sync_schema().await?;
//!
//!     let app = Onrush::new(config, repo);
//!     let router = Router::new().route("/", get(|| async { "Hello from onrush!" }));
//!     app.serve(router).await // one Result: `?` works in handlers and in `main`
//! }
//! ```
//!
//! ## The layers
//!
//! | Crate | Role | Inspiration |
//! |-------|------|-------------|
//! | [`core`]   | errors, config, environment           | — |
//! | [`orm`]    | resources, changesets, repo (on Toasty) | Ash / Ecto |
//! | [`view`]   | escaped HTML, forms, htmx             | Phoenix.HTML |
//! | [`web`]    | router, controllers, sessions, CSRF  | Phoenix |
//! | [`live`]   | server-rendered reactivity over WS   | Phoenix LiveView |
//! | [`pubsub`] | topic broadcast hub                   | Phoenix.PubSub |
//!
//! [`presence`] and [`channels`] ride the same `PubSub` and are always present.
//!
//! ## The extensions
//!
//! Everything else onrush ships is an **optional dependency of this crate behind
//! a same-named feature**, so an app declares one pinned dependency and a list of
//! names rather than a git line per extension:
//!
//! ```toml
//! onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["auth", "mailer"] }
//! ```
//!
//! The standard extensions are
#![cfg_attr(feature = "auth", doc = " [`auth`],")]
#![cfg_attr(not(feature = "auth"), doc = " `auth`,")]
#![cfg_attr(feature = "mailer", doc = " [`mailer`],")]
#![cfg_attr(not(feature = "mailer"), doc = " `mailer`,")]
#![cfg_attr(feature = "jobs", doc = " [`jobs`],")]
#![cfg_attr(not(feature = "jobs"), doc = " `jobs`,")]
#![cfg_attr(feature = "json", doc = " [`json`],")]
#![cfg_attr(not(feature = "json"), doc = " `json`,")]
#![cfg_attr(feature = "mcp", doc = " [`mcp`],")]
#![cfg_attr(not(feature = "mcp"), doc = " `mcp`,")]
#![cfg_attr(feature = "admin", doc = " [`admin`],")]
#![cfg_attr(not(feature = "admin"), doc = " `admin`,")]
#![cfg_attr(feature = "i18n", doc = " [`i18n`] and")]
#![cfg_attr(not(feature = "i18n"), doc = " `i18n` and")]
#![cfg_attr(feature = "introspect", doc = " [`introspect`].")]
#![cfg_attr(not(feature = "introspect"), doc = " `introspect`.")]
//! Three more extensions are **experimental** and outside the
//! compatibility policy: `webmcp`, `storage_cloud` (feature `storage-cloud`) and
#![cfg_attr(feature = "cluster", doc = " [`cluster`].")]
#![cfg_attr(not(feature = "cluster"), doc = " `cluster`.")]
//! Each extension's own opt-ins forward under `<extension>-<flag>`
//! — `mailer-smtp`, `auth-passkeys`, `i18n-error-pages`, `i18n-icu`, `introspect-jobs`,
//! `mcp-oauth-external`, `webmcp-mcp`, … — because an app that depends only on `onrush` cannot
//! name `onrush-mailer/smtp` itself. Naming one of those turns the extension on
//! too, so `features = ["mailer-smtp"]` is enough on its own.

#![doc(html_root_url = "https://docs.rs/onrush/0.63.0")]

/// `serde_json`, re-exported so an app that depends only on `onrush` can still
/// build the JSON values the framework hands it — a live view's event payload is
/// a [`serde_json::Value`], and [`prelude::json`] constructs one.
pub use serde_json;

/// Errors, config, environment.
pub use onrush_core as core;
/// Server-rendered reactive views.
pub use onrush_live as live;
/// The Ash-inspired data layer.
pub use onrush_orm as orm;
/// `#[onrush::actions]` — declare a resource's typed actions (`#[action] fn publish(&self) -> Result<Changeset<Self>>`).
pub use onrush_orm::actions;
/// `#[onrush::resource]` — the short form of `#[derive(Clone, toasty::Model, Resource)]`
/// (plus an `id` key when you declare none). The derive stays the documented long form.
pub use onrush_orm::resource;
/// Topic-based pub/sub.
pub use onrush_pubsub as pubsub;
/// Escaped HTML views, forms, htmx.
pub use onrush_view as view;
#[cfg(feature = "duckdb-linked")]
pub mod analytics;

/// The axum-based HTTP layer.
pub use onrush_web as web;
pub use onrush_web::{FormValue, FromParams, Notifier, alerts, data, operations};

// Struct-form action arguments (ADR 0004): the derive and its secret field type.
/// A text value that cannot print by accident: a password or a token in an action input.
pub use onrush_core::Secret;
/// `#[derive(onrush::ActionInput)]` — a struct of action arguments (the trait of the same name is in the prelude).
pub use onrush_orm::ActionInput;
/// `#[derive(onrush::InputEnum)]` — a fieldless enum as an action input field (the trait of the same name is in the prelude).
pub use onrush_orm::InputEnum;

/// The `routes!` item macro (declare the route table — `path!`, `ROUTE_PATTERNS`,
/// the generated `routes()`) and, alongside it in the module namespace,
/// `onrush_web::routes`'s registry (`routes::register`/`::all`, what `rush
/// routes` reads) — the same one-name, two-namespace re-export
/// `onrush_web::prelude` does, just reached one layer up. See
/// `onrush_macros::routes`'s doc for the DSL and `onrush::prelude::routes` for
/// the unqualified spelling once `use onrush::prelude::*;` is in scope.
pub use onrush_web::routes;

/// Derived HTML: the CRUD engine behind `resources "/x" => derived R;` in `routes!`, its
/// `ResourcePages` override trait and the template context contract. See
/// [`onrush_web::crud`].
pub use onrush_web::crud;

/// **Experimental.** Distributed pub/sub clustering over iroh — present only with the `cluster`
/// feature. It is outside the compatibility policy. Register a [`ClusterNode`](onrush_cluster::ClusterNode) against your
/// app's `PubSub` and an ordinary `broadcast` spans every clustered node; the
/// whole iroh dependency tree stays behind this feature, so an app that doesn't
/// opt in pulls none of it.
#[cfg(feature = "cluster")]
pub use onrush_cluster as cluster;

/// Presence tracking ("who is online, in which room") over the app's `PubSub`.
/// [`Presence::track`](onrush_presence::Presence::track) returns an RAII guard
/// whose drop is the leave; interpreted diffs arrive on a pub/sub topic a live
/// view can subscribe to. Single-node by default; spans the cluster
/// automatically when a `ClusterNode` is registered (no iroh dependency either
#[cfg_attr(
    feature = "cluster",
    doc = " way — which is why this is always here, unlike [`cluster`])."
)]
#[cfg_attr(
    not(feature = "cluster"),
    doc = " way — which is why this is always here, unlike `cluster`)."
)]
pub use onrush_presence as presence;

/// JSON-over-WebSocket topic messaging for SPA/mobile/non-browser clients. A
/// thin relay over the app's `PubSub`: [`routes`](onrush_channels::routes)
/// mounts the upgrade endpoint, a
/// [`ChannelPolicy`](onrush_channels::policy::ChannelPolicy) authorizes
/// joins/publishes (secure by default — install one). Distinct from [`live`],
/// which pushes server-rendered HTML diffs instead of raw JSON.
pub use onrush_channels as channels;

/// Argon2id password authentication on the signed session — present only with
/// the `auth` feature. Register/login/logout on top of any `Resource` that
/// implements [`AuthUser`](onrush_auth::AuthUser), plus password reset, email
/// confirmation, and TOTP two-factor
/// ([`mfa`](onrush_auth::mfa)). `onrush::auth::routes` serves the whole flow
/// and `rush gen auth` wires it. Turn on `auth-oauth` for social login and `auth-passkeys` for WebAuthn as
/// a second factor.
#[cfg(feature = "auth")]
pub use onrush_auth as auth;

/// Composable email — present only with the `mailer` feature. An
/// [`Email`](onrush_mailer::Email) builder over a pluggable
/// [`MailerAdapter`](onrush_mailer::MailerAdapter) seam: logger, memory,
/// sendmail and the retaining dev mailbox are built in, and the
/// `mailer-smtp`/`mailer-resend`/`mailer-postmark`/`mailer-sendgrid`/`mailer-ses`
/// features each add one first-party transport. `mailer-templates` renders MJML;
/// `mailer-jobs` makes `deliver_later` enqueue onto [`jobs`].
#[cfg(feature = "mailer")]
pub use onrush_mailer as mailer;

/// Database-backed background jobs — present only with the `jobs` feature.
/// Oban-shaped queues, workers, retries, unique jobs, cron-style scheduling and
/// a test harness, all on the app's *existing* database rather than a separate
/// broker. Ships a dev-gated `/dev/jobs` dashboard.
#[cfg(feature = "jobs")]
pub use onrush_jobs as jobs;
#[cfg(feature = "jobs")]
pub mod scheduled;
#[cfg(feature = "alert-webhook")]
pub use onrush_web::Webhook;

/// JSON:CRUD API endpoints generated from any `Resource` — present only with the
/// `json` feature. `JsonApi::new().resource::<R>(base)` mounts list/show/create/update/delete,
/// typed member and collection actions, a schema endpoint and OpenAPI (a `#[rush(parent)]`
/// resource nests under `/api/posts/{post_id}/comments`), honouring the same changeset
/// validations and `#[rush(private)]` redaction the HTML pages do.
#[cfg(feature = "json")]
pub use onrush_json as json;

/// The Model Context Protocol framework — present only with the `mcp` feature.
/// Author your own tools/resources/prompts with `#[mcp_tool]`, serve them over
/// Streamable HTTP, and protect them with pluggable OAuth (a built-in HMAC
/// verifier and Authorization Server, or an external IdP via
/// `mcp-oauth-external`). `Mcp::new("app").resource::<R>()` exposes a resource's CRUD, typed
/// member actions and collection actions as tools (the token's user is the actor). `rush gen
/// mcp` scaffolds a server against it.
#[cfg(feature = "mcp")]
pub use onrush_mcp as mcp;

/// **Experimental.** Server-side [WebMCP](https://github.com/webmachinelearning/webmcp) — present
/// only with the `webmcp` feature. It is outside the compatibility policy. Describe tools in Rust with
/// [`WebMcpTool`](onrush_webmcp::WebMcpTool)'s builder, validate them against the spec before
/// they ever reach a browser, and render the JS bootstrap that registers them with
/// `document.modelContext`/`navigator.modelContext` via
/// [`WebMcpRegistry::script`](onrush_webmcp::WebMcpRegistry::script). Turn on `webmcp-mcp` for
/// `From<&onrush_mcp::tool::ToolDef> for WebMcpTool` — projecting an existing MCP tool's
/// metadata into a WebMCP draft — which additionally pulls in [`mcp`].
#[cfg(feature = "webmcp")]
pub use onrush_webmcp as webmcp;

/// A writable, dev-gated HTML admin generated from any `Resource` — present only with
/// the `admin` feature. Mount a resource and it gets an index, new, show, edit and
/// delete pages and a form for each typed action. Every call runs as an explicit actor
/// (the signed-in user, or one the operator picks), never as `System`.
#[cfg(feature = "admin")]
pub use onrush_admin as admin;

/// Internationalization on Project Fluent — present only with the `i18n`
/// feature. Runtime-loaded `.ftl` catalogs, Accept-Language negotiation, a `t()`
/// helper inside templates and an axum extractor for the negotiated locale.
/// `i18n-error-pages` additionally translates onrush's own error/CSRF pages. `i18n-icu` formats
/// numbers and dates in the request locale and accepts decimal commas in HTML amount fields
/// where the locale uses them. See "Formatting numbers and dates" in the i18n chapter.
#[cfg(feature = "i18n")]
pub use onrush_i18n as i18n;

/// The framework-introspection MCP server (à la Tidewave) — present only with
/// the `introspect` feature, which also turns on [`mcp`]. Exposes schemas,
/// routes, logs, metrics and read-only SQL to an AI agent, dev-gated so it never
/// mounts in production. `introspect-jobs` adds a `jobs_stats` tool over
/// [`jobs`]. The scaffold wires this one in by default, with a matching
/// `.mcp.json`.
#[cfg(feature = "introspect")]
pub use onrush_introspect as introspect;

// The in-page dev agent rides the same crate as introspection (it offers those very tools to
// the model), so it needs no re-export of its own — `onrush::introspect::AgentServer` is the
// mount point, present with the `dev-agent` feature.

/// **Experimental.** Cloud object-storage adapters for the `Storage` trait — present only with
/// the `storage-cloud` feature. It is outside the compatibility policy. One backend-agnostic `CloudStorage` over
/// [`object_store`](https://docs.rs/object_store), with S3, GCS and Azure
/// builders (all three compiled in — they share one dependency stack), buffered
/// and streaming writes, and presigned URLs on S3.
#[cfg(feature = "storage-cloud")]
pub use onrush_storage_cloud as storage_cloud;

/// `jiff`, re-exported so an app depending only on `onrush` can build the
/// `jiff::Timestamp` that `jobs::enqueue_at` and `Mailer::deliver_later_at` take:
/// `onrush::jiff::Timestamp::now()`. Built with its `std` feature and a bundled tz
/// database (for the app time zone, [`time`]); an app that needs more adds its own
/// `jiff = "1"` with those features, which Cargo unifies with this one.
///
/// ```no_run
/// // no_run: enqueueing needs the jobs table on a real database.
/// use onrush::jiff::{SignedDuration, Timestamp};
///
/// let tomorrow = Timestamp::now() + SignedDuration::from_hours(24);
/// # #[cfg(feature = "jobs")]
/// # async fn demo<J: onrush::jobs::Job>(repo: &onrush::prelude::Repo, job: J, at: Timestamp) -> onrush::Result<()> {
/// onrush::jobs::enqueue_at(repo, job, at).await?;
/// # Ok(())
/// # }
/// # let _ = tomorrow;
/// ```
pub use jiff;
/// The [`Context`] trait: `.context("...")` on any fallible call.
pub use onrush_core::Context;
/// The framework-wide [`Error`] type.
pub use onrush_core::Error;
/// The framework-wide [`Result`] alias.
pub use onrush_core::Result;
/// End of `fn main`: print a refusal as one `error: <advice>` line and exit `1`. See
/// [`Error::refusal`].
pub use onrush_core::exit_on_refusal;
/// The app time zone: [`time::TimeZone`] (`RUSH_TIME_ZONE`) and [`time::LocalDay`], the
/// epoch-second range of a local day. See the "Time zones" section of the deployment chapter.
pub use onrush_core::time;
/// `uuid`, re-exported so an app depending only on `onrush` can write `id: Uuid`.
pub use onrush_core::uuid;
/// The exact decimal field type (`price: Decimal`), re-exported so an app needs no direct
/// `rust_decimal` dependency. See the "Decimal" section of the resources chapter.
pub use onrush_core::{Decimal, RoundingStrategy};
pub use onrush_core::{form_draft::FormDraft, strict_json};

// The book-only chapters, compiled as doctests (see the module docs).
#[cfg(doctest)]
mod doc_guides;

/// A translatable message for `conn.flash`, validation errors and policies.
/// Example: `t!("items-saved", "Saved { $count } items.", count = 3)`.
#[macro_export]
macro_rules! t {
    ($id:literal, $default:literal $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::core::error::MessageKey::new($id, $default)$(.arg(stringify!($name), $value))*
    };
}

/// Common application types and macros.
pub mod prelude {
    pub use crate::t;
    #[cfg(feature = "i18n-error-pages")]
    pub use onrush_i18n::Locales;
    // Core. There is ONE `Result` and ONE `Error`: `Result<T>` is
    // `Result<T, onrush_core::Error>`, and `Error` implements `IntoResponse` — so
    // handlers write `Result<Response>`, `main` writes `Result<()>`, and `?` works
    // in both. (The web layer's `Result` alias, re-exported via the glob below, is
    // the same type.)
    pub use onrush_core::time::{BusinessDate, BusinessMonth};
    pub use onrush_core::{AnyId, Decimal, IdKind, RecordId, RoundingStrategy, uuid::Uuid}; // definable ids and the exact decimal
    pub use onrush_core::{Config, Context, Environment, Error, Result};

    // ORM (Ash-flavored, on Toasty). The low-level `Value`/`FromValue` are left out
    // (apps go through `Changeset`); reach for them as `onrush::orm::Value` if needed.
    pub use onrush_core::Secret; // a text value that cannot print: a `Secret` input field is a secret
    pub use onrush_core::error::MessageKey; // a translatable message: key + English default + args
    pub use onrush_orm::ActionInput; // the trait *and* the `#[derive(ActionInput)]` macro (different namespaces)
    pub use onrush_orm::InputEnum; // the trait *and* the `#[derive(InputEnum)]` macro
    pub use onrush_orm::InvariantCtx; // the read-only view of an aggregate `#[invariant]`
    pub use onrush_orm::{Access, Action, Actor, ActorRepo, ClaimKey, Claims}; // actor authorization (Ash-style); `Access` is a record-level `#[policy]` answer
    pub use onrush_orm::{
        ActionCall, ActionContext, ActionOutput, ActionRef, Actions, CollectionActionRef,
    }; // uniform action dispatch + typed actions
    pub use onrush_orm::{
        AnyField, FieldRef, Filter, ManyRel, OneRel, RelationRef, SortDir, all_of, any_of,
    }; // typed fields + queries
    pub use onrush_orm::{BelongsTo, HasMany, HasOne, ManyToMany}; // relation field types (aliases of Toasty's)
    pub use onrush_orm::{ChangeKind, Changed}; // after-commit change notices (`Changed::<Post>::from_info`)
    pub use onrush_orm::{
        Changeset, NestedEdit, PoolOptions, Repo, Resource, TxRepo, ValidationErrors,
    };
    pub use onrush_orm::{Json as JsonDoc, JsonColumn, StoredDraft};
    pub use onrush_orm::{Page, PageMeta}; // `repo.query::<T>().paginate(...)`'s return type
    pub use onrush_orm::{resource, toasty}; // the bridge macro + the Toasty re-export

    // Views: pages are authored as HTML files (the one onrush template system) and
    // helpers return escaped HTML strings.
    pub use onrush_view::assets::{self, Assets, HtmxChoice, Stylesheet};
    // `crate_dir!("templates")` — a path under the *calling crate's* source tree,
    // for code that must boot from any working directory (a workspace example, a
    // test binary). An application wants the plain relative path instead.
    pub use onrush_view::SafeHtml;
    pub use onrush_view::crate_dir;
    pub use onrush_view::form::{Field, Fieldset, Form, SubmitRow};
    pub use onrush_view::{escape_html, htmx, layout};
    // Verified path building: `path::build(...)`/`path::table()`/`path::Path`.
    // Deliberately re-exported as the module only, not `path::Path` unqualified —
    // `onrush_web::prelude::*` below already brings in `axum::extract::Path` (the
    // extractor every `Path(id): Path<Uuid>` handler signature in this codebase
    // spells unqualified, an explicit `use` here would shadow it for every app
    // using this prelude). Reach for the built-path type as `path::Path`.
    pub use onrush_view::path;
    // HTML-file templating: the engine module plus minijinja's `context!` macro for
    // building template contexts.
    pub use onrush_view::minijinja::context;
    pub use onrush_view::{minijinja, templating};

    // `json!`, to construct the `Value` this prelude already hands out (a live
    // view's event payload). Without it an app depending only on `onrush` can
    // read those payloads but not build one.
    pub use serde_json::json;

    // Web
    pub use onrush_web::prelude::*;

    // Live. `Value` here is `serde_json::Value` — the payload type live-view event
    // handlers receive.
    pub use onrush_live::prelude::Value;
    pub use onrush_live::{
        EventResult, LiveConn, LiveRegistry, LiveSession, LiveView, Socket, StreamAt, StreamOp,
        UploadConfig, UploadEntry, async_trait, live_container, live_container_with, live_render,
        live_render_with_cache, live_render_with_repo,
    };

    // Pub/sub
    pub use onrush_pubsub::PubSub;

    // Jobs (the `jobs` feature): the traits that give `ctx.enqueue(..)` in an action and
    // `tx.enqueue(..)` in `repo.transaction`. A method of a trait needs the trait in scope.
    #[cfg(feature = "jobs")]
    pub use onrush_jobs::{ActionJobs, TxJobs};
}

#[cfg(test)]
mod tests {
    //! A smoke test proving the umbrella's prelude is internally consistent and
    //! that the layers compose: define a resource, render a view, build a router.
    use super::prelude::*;
    use std::collections::BTreeMap;

    #[derive(toasty::Model, Resource)]
    struct Widget {
        #[key]
        #[auto]
        id: Uuid,
        name: String,
    }

    #[tokio::test]
    async fn layers_compose_end_to_end() {
        // ORM: connect + sync schema + create + count.
        let repo = Repo::builder()
            .register::<Widget>()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();

        let mut params = BTreeMap::new();
        params.insert("name".to_string(), "gadget".to_string());
        let widget: Widget = repo.create::<Widget>(&params).await.unwrap();
        assert!(!widget.id.is_nil());
        assert_eq!(widget.name, "gadget");
        assert_eq!(repo.count::<Widget>().await.unwrap(), 1);

        // View: render a fragment with escaping.
        let markup = format!("<h1>{}</h1>", escape_html(&widget.name));
        assert!(markup.contains("gadget"));

        // Web: a router type-checks against AppState.
        let _router: Router<AppState> = Router::new().route("/widgets", get(|| async { "ok" }));
    }

    #[tokio::test]
    async fn serve_preflight_catches_a_skipped_sync_schema() {
        // Boot with a registered model but WITHOUT sync_schema: serve() must fail
        // at the pre-flight with a named, actionable error — not boot silently and
        // let the first query die in the database driver.
        let repo = Repo::builder()
            .register::<Widget>()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let app = Onrush::new(Config::for_test(), repo);
        let err = app.serve(Router::new()).await.unwrap_err();
        let msg = format!("{err:?}");
        assert!(msg.contains("widget"), "should name the table: {msg}");
        assert!(msg.contains("sync_schema"), "should name the fix: {msg}");
    }

    #[test]
    fn prelude_brings_live_and_pubsub() {
        let _ps = PubSub::new();
        let markup = live_container(&Session::empty(), "counter", &Value::Null);
        assert!(markup.contains("data-rush-live"));
    }

    #[test]
    fn the_prelude_can_build_the_values_it_hands_out() {
        // `json!` was *unreachable* from an app depending only on `onrush`, because the
        // umbrella pulled no serde_json, so the prelude handed out a `Value` (a live
        // view's event payload) that the app had no way to construct.
        let v: Value = json!({ "count": 1 });
        assert_eq!(v["count"], 1);
    }

    #[test]
    fn the_prelude_has_one_result_whose_error_is_the_prelude_error() {
        // H11 regression: the "explicit" spelling an agent naturally writes —
        // `Result<Response, Error>` with both names from the prelude — must be a
        // valid axum handler, and must be the same type as the shorthand
        // `Result<Response>`. Before the fix the prelude's `Error` was not the
        // error of the prelude's `Result`, and this didn't compile.
        async fn explicit() -> Result<Response, Error> {
            Err(Error::not_found("nope"))
        }
        async fn shorthand() -> Result<Response> {
            explicit().await // same type: no conversion needed
        }
        let _router: Router<AppState> = Router::new()
            .route("/explicit", get(explicit))
            .route("/shorthand", get(shorthand));

        // And `main`-style code uses the same alias with non-response payloads.
        fn boots() -> Result<()> {
            Err(Error::internal("nope"))
        }
        assert!(boots().is_err());

        // Typed flash kinds ride along in the prelude.
        let session = Session::empty();
        session.flash(Flash::Success, "Saved!");
        assert_eq!(session.take_flash().unwrap().0, "success");
    }
}
