# Introduction

**Onrush** is a Rust web framework. One resource can drive HTML pages, JSON endpoints and MCP tools. Scoped reads and writes apply the same authorization rules across all three.

Start with [a SQLite app](getting-started.md) or check the [beta scope](beta.md) before choosing a feature for production.

onrush joins the guarantees of Rust to two ideas from Elixir. The first idea is the declarative, resource-oriented design of [Ash](https://ash-hq.org). The second is the ergonomics of [Phoenix](https://www.phoenixframework.org). onrush runs on [`tokio`](https://tokio.rs), [`axum`](https://github.com/tokio-rs/axum) and the [`toasty`](https://github.com/tokio-rs/toasty) ORM. The CLI binary is `rush`.

## Why onrush?

- **Declarative resources (Ash-flavored).** Describe an entity one time. You get the actions `create`, `fetch`, `list`, `update` and `destroy`. Each action sends its input through a **changeset** (cast, validate, persist). Forms can show the per-field errors of the changeset inline. Mass-assignment is opt-in through a permitted allowlist. A typed query builder (`repo.query::<Post>().filter(Post::PUBLISHED.eq(true))…`) covers all queries from "one row" to "the whole table".

- **One declaration, every edge.** These declarations feed derived HTML pages, the JSON API, OpenAPI and MCP tools:
  - a resource
  - its `#[onrush::actions]`: member actions on one row, and *collection* actions that have no receiver and create one row
  - its `#[rush(parent)]` nesting

  An example of a derived page declaration is `resources "/posts" => derived Post { resources "/comments" => derived Comment; }`. Authorization, including the parent check, lives in the data layer. One rule holds for every edge, job and seed.

- **Safe by default.**
  - HTML is escaped by default. You write pages as HTML files. [`minijinja`](https://docs.rs/minijinja) renders them and autoescapes every interpolated value.
  - Sessions are signed (HMAC-SHA256) and show tampering.
  - CSRF protection is one middleware.
  - HTML forms use a `_method` field to send `PUT`, `PATCH` and `DELETE`. The route level dispatches them.
  - Mass-assignment is allowlisted.
  - `#[rush(private)]` keeps secrets (for example, a password hash) out of both input *and* serialized output.
  - Internal errors never leak to clients.

- **One `Result`, one `Error`.** `Result<T>` is `Result<T, onrush::Error>` everywhere. Handlers, `main` and the repo share it, and `?` works in all of them. Errors render as HTML or JSON, as the request asks.

- **Reactivity without JavaScript.** `onrush-live` is a layer in the style of Phoenix LiveView. It gives stateful, server-rendered components that push HTML over a WebSocket. It has DOM morphing, automatic reconnection and server-side first paint. [htmx](https://htmx.org) is included for request-shaped cases.

- **One prelude, one dependency.** `use onrush::prelude::*;` brings the whole framework into scope.

- **Made for the inner loop.** onrush gives:
  - a log line for each request
  - a dev error page that shows the real error in development
  - startup hints for dev defaults
  - `rush dev`, a watcher that rebuilds and reloads the app

- **Built for agents and humans.**
  - onrush derives the schema from your models. You do not write SQL migration files by hand.
  - `rush gen resource` emits CRUD code that compiles and is registered in its module.
  - `rush new` ships tests, an app `AGENTS.md` and a dev-mounted introspection MCP server.
  - Member actions read their id with `conn.id_for::<Post>()?`. You do not write id-parsing code.

## The crate family

| Crate | Role | Inspiration |
|-------|------|-------------|
| `onrush-core` | errors, config, environment, logging | — |
| `onrush-orm` | resources, changesets, repo + query builder (on Toasty) | Ash / Ecto |
| `onrush-macros` | `#[derive(Resource)]` — validations as one declaration | Ash / Spark |
| `onrush-view` | escaped HTML, layouts, forms, htmx helpers | Phoenix.HTML |
| `onrush-web` | router, controllers, sessions, CSRF, flash | Phoenix |
| `onrush-live` | server-rendered reactive views over WebSockets | Phoenix LiveView |
| `onrush-pubsub` | in-process topic broadcast hub | Phoenix.PubSub |
| `onrush-test` | browser-like request testing (cookies, CSRF, assertions) | Phoenix.ConnTest |
| `onrush-cli` | the `rush` command: `new`, `gen resource`, `gen secret` | mix / phx.gen |
| `onrush` | umbrella crate re-exporting everything | — |
| `onrush-json` | *extension*: JSON CRUD, typed and collection actions, nested mounts and OpenAPI, generated from a resource | AshJsonApi |
| `onrush-auth` | *extension*: password hashing + signed-session login | AshAuthentication |
| `onrush-mailer` | *extension*: email builder + pluggable transport adapters | Swoosh |
| `onrush-introspect` | *extension*: framework-introspection MCP (schemas, routes, logs, metrics, read-only SQL) | Tidewave |
| `onrush-mcp` | *extension*: MCP servers: `Mcp::resource::<R>()` exposes a resource as tools; your own tools, resources, prompts, OAuth | AshAi |
| `onrush-webmcp` | *experimental extension*: server-side WebMCP (browser-exposed tools) | — |
| `onrush-jobs` | *extension*: database-backed background jobs — queues, retries, scheduling | Oban |
| `onrush-i18n` | *extension*: locale-negotiated translations, built on Project Fluent | — |
| `onrush-cluster` | *experimental extension*: transparent multi-node pub/sub, over iroh | Phoenix.PubSub (clustered) |
| `onrush-presence` | *extension*: distributed "who is online" tracking, on top of pub/sub | Phoenix.Presence |
| `onrush-channels` | *extension*: JSON-over-WebSocket topics for SPA/mobile clients | Phoenix.Channels |
| `onrush-admin` | *extension*: writable, dev-gated HTML admin for a resource; acts as an explicit actor, with an actor picker | — |
| `onrush-storage-cloud` | *experimental extension*: S3/GCS/Azure adapters for the `Storage` trait | — |

## A taste

```rust,no_run
# // no_run: `serve` binds a real port.
use onrush::prelude::*;

#[onrush::resource]
struct Post {
    #[key] #[auto]
    id: Uuid,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required)]
    body: String,
    published: bool,
}

#[tokio::main]
async fn main() -> onrush::Result<()> {
    let config = Config::from_env()?;
    let repo = Repo::builder().register::<Post>().connect(&config.database_url).await?;
    repo.sync_schema().await?;
    let app = Onrush::new(config, repo);
    let router = Router::new().route("/", get(|| async { "Hello from onrush!" }));
    app.serve(router).await
}
```

One `#[onrush::resource]` declaration connects the model to the form-driven CRUD of onrush. The `#[rush(...)]` constraints are the single source of truth. They generate the validating changeset *and* the introspectable schema. An API or UI sees the same rules that the server enforces. The macro also emits typed field handles (`Post::TITLE`, `Post::PUBLISHED`) for the query builder. A mistyped column name is a compile error.

## Installation

onrush is **not yet on crates.io**. The `rush` crate name there belongs to an unrelated project. Install the CLI from git:

```sh
cargo install --locked --git https://github.com/onrush-rs/onrush --tag v0.63.0 onrush-cli
```

Apps that `rush new` scaffolds depend on the framework as a git dependency. See [Getting Started](getting-started.md).

## Toolchain & status

onrush requires **Rust 1.95+**. This is the MSRV (minimum supported Rust version). It is a Toasty 0.12 requirement, and `rust-toolchain.toml` pins it. The workspace and scaffolded apps use edition 2024. Many unit and integration tests and compiled doc examples cover the framework. The code is clippy-clean. Toasty itself is young. Track its releases when you plan production use.
