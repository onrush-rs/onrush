# Core Concepts

`onrush-core` is the shared foundation of the [rush](https://github.com/onrush-rs/onrush) web framework. It has four parts:

- the canonical `Error` type
- the `Result` alias that all crates use
- the runtime `Config`uration
- the `Environment` notion, which comes from `Mix.env` in Phoenix

Nothing in this crate depends on the HTTP, database or view layers. For this reason every other `onrush-*` crate can share one error vocabulary without dependency cycles. There is one deliberate exception. The optional `axum` feature (which `onrush-web` enables) implements `IntoResponse` for `Error`. The single `Result` alias then works as a handler return type and in `main`.

This guide is also the framework-wide "Core Concepts" guide. It covers the 30-second mental model and the request lifecycle. It also shows how `Error`/`Result` and `onrush_web::AppState` fit together. For this reason its examples use more than this one crate.

## The 30-second mental model

Every onrush app has three pieces:

1. **A resource.** This is a Toasty model struct with `#[onrush::resource]` (which adds `#[derive(Resource)]`). The `#[rush(...)]` field attributes are the single source of truth for validation rules and the introspectable schema.
2. **A controller.** This is a unit struct that implements the `Controller` trait. Override only the actions that you need.
3. **`build_app`.** Build a `Repo` (register models, connect), create an `Onrush` app and assemble the router. `main` only serves it.

```rust,no_run
// This is a whole `src/lib.rs` + `src/main.rs` shape (what `rush new` scaffolds),
// so it's shown `no_run`: it binds a real listener and expects a real database at
// `config.database_url`, neither of which belong in a doctest.
use onrush::prelude::*;

// The app's route table, declared once near the top of the crate: this one
// `resources "/posts" => PostsController;` entry feeds the router below *and*
// `path!`/`path()`/the template linter — see "Verified paths" in Controllers &
// Routing.
onrush::routes! {
    resources "/posts" => PostsController;
}

// 1. Resource
#[onrush::resource]
struct Post {
    #[key] #[auto] id: Uuid,
    #[rush(required, max_length = 140)] title: String,
    #[rush(required)] body: String,
    published: bool,
}

// 2. Controller
struct PostsController;
impl Controller for PostsController {
    fn base_path() -> &'static str { "/posts" }

    // Every action takes one `Conn`: the request already unpacked (state,
    // session, path segments, params, uploads).
    async fn index(conn: Conn) -> Result<Response> {
        let posts = conn.repo().list::<Post>().await?;
        // `templates/posts/index.html` extends `onrush:layout` and fills its
        // `{% block content %}`; `conn.render` injects the CSRF token, any
        // pending flash, and the configured assets around it.
        Ok(conn.render("posts/index.html", context! {
            title => "Posts",
            posts => posts.iter().map(|p| p.title.clone()).collect::<Vec<_>>(),
        }))
    }
}

// 3. Wiring (the scaffold puts this in src/lib.rs as `build_app`)
pub async fn build_app(config: Config) -> onrush::Result<(Onrush, PolicyRouter)> {
    let repo = Repo::builder().register::<Post>().connect(&config.database_url).await?;
    repo.sync_schema().await?;
    // Boot-time wiring is declared on the builder; `startup()` applies it in one
    // fixed order and runs the schema + template preflights, so the tests that
    // drive this router (never calling `serve`) boot exactly like production does.
    let app = Onrush::new(config, repo).templates("templates").startup().await?;
    let state = app.state().clone();
    // Compose raw routes, then certify them with a pipeline: `PolicyRouter::browser`
    // wraps them in `browser_pipeline` (use `::api` for JSON routes).
    let router = PolicyRouter::browser(routes(), state);
    Ok((app, router))
}

#[tokio::main]
async fn main() -> onrush::Result<()> {
    let (app, router) = build_app(Config::from_env()?).await?;
    app.serve(router).await
}
```

`rush new` scaffolds this shape, with more wiring around it. `build_app` is in `src/lib.rs`. Tests can then boot the same application against an in-memory database.

## The request lifecycle

1. A request arrives at the axum router.
2. The `browser_pipeline` middleware (or `api_pipeline` for JSON routes) runs. It does these tasks:
   - It verifies and loads the signed session cookie.
   - For unsafe methods (POST/PUT/PATCH/DELETE), it checks the CSRF token.
   - It logs the request when the request completes.
3. The router dispatches to a controller action (or a plain handler).
4. The action receives one `Conn`. The `Conn` gives access to `conn.state()`/`conn.repo()`, `conn.session()`, `conn.params()`, the path segments (`conn.id_for::<R>()?`) and any uploaded files.
5. The action calls `conn.repo().create::<Post>(conn.params())` (or `list`, `fetch`, `update`, `destroy`, or the `query` builder).
   - The `Repo` runs the changeset of the resource (cast, then validate).
   - If validation fails, the `Repo` returns `Err(Error::Validation(errors))`. Match this error to render the form again.
   - If validation passes, the `Repo` returns the record.
6. The action returns `Ok(Response)`.
7. The pipeline does these tasks:
   - It writes back the session cookie (if the cookie changed).
   - It renders any error in the format that the request asked for (an HTML page or a JSON envelope, by the `Accept` header).
   - It returns the response.

## One `Result`, one `Error`

onrush has a single `Result`. `Result<T>` is `Result<T, onrush::Error>`, and `Error` implements `IntoResponse`. Therefore:

- Handlers and controller actions return `Result<Response>`.
- `main` and setup code return `onrush::Result<()>`.
- The error type of the repo **is** the error type of the handler. `?`, `Err(other)` and matching `Err(Error::Validation(errors))` all work, with no conversion.

```rust
use onrush::prelude::*;

async fn create(conn: Conn) -> Result<Response> {
    let post: Post = conn.repo().create::<Post>(conn.params()).await?;
    Ok(conn.flash(Flash::Success, "Created!").redirect(&format!("/posts/{}", post.id)))
}

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(required)] body: String,
#     published: bool,
# }
# let _ = create; // proves the signature/body type-check; never called (no live server here)
```

The `Display` text of an `Error::Validation` names each field and its messages, for example `validation failed: name: can't be blank`. It is bounded in length and holds messages only, never input values. So `?` in a seed, `unwrap_err()` and a log line show which field failed.

The request decides how an error *renders*, not the handler. Inside the pipelines, an error becomes the styled HTML error page or a JSON envelope. The `Accept` header of the request decides which one. The format of the pipeline is the default. The envelope is `{"code": "not_found", "error": …}` or `{"code": "validation", "errors": {…}}`. `code` is the machine-readable kind (see `ErrorKind::as_str`). onrush logs internal error messages. In production it never sends them to clients.

### Adding context with `.context()`

Sometimes you call something that returns a *foreign* error: an IO call, a driver or a third-party crate. Turn the error into an `onrush::Error` with a message. Use the `Context` trait (in the prelude). It has the same shape as in `anyhow`:

```rust
use onrush::prelude::*;

fn load_key(path: &str) -> Result<Vec<u8>> {
    // `.context` / `.with_context` wrap any error as `Error::Internal` (→ 500),
    // keeping the original as the error's `source` so the full chain is logged.
    let bytes = std::fs::read(path).with_context(|| format!("reading signing key {path}"))?;
    Ok(bytes)
}

// A missing file becomes an `Error::Internal` whose message and `source` both
// name what was being attempted — not a bare `std::io::Error`.
let err = load_key("/no/such/signing-key").unwrap_err();
assert!(err.to_string().contains("reading signing key"));
```

This replaces the older idiom `foo().map_err(|e| Error::internal(format!("reading X: {e}")))?`. It is shorter. It also keeps the underlying cause. The older idiom flattens the cause into a string. `Error::Internal` carries an [`anyhow::Error`]. A helper that already returns `anyhow::Result<T>` also flows through `?`. Use `.context()` on foreign errors. A `Result` that already carries an `onrush::Error` keeps its status without it.

`ApiError` remains for endpoints that must answer JSON regardless of `Accept`.

## AppState

`AppState` is the shared application state. onrush clones it cheaply into every handler. Use `state.repo()` for the database handle and `state.pubsub()` for the broadcast hub.

Build it one time through the app:

```rust
use onrush::prelude::*;

# async fn _example(config: Config, repo: Repo) {
let app = Onrush::new(config, repo);
// app.state() returns &AppState
# let _ = app;
# }
```

In a test of an app, go through `build_app`. Build the state by hand only to test one helper in isolation:

```rust
use onrush::prelude::*;

# fn _example(repo: Repo) {
let state = AppState::new(&Config::for_test(), repo, PubSub::new());
# let _ = state;
# }
```

### App-owned state

Your own shared services use the same `AppState`. Examples are a live registry, a storage backend, an HTTP
client and a cache handle. Attach each one at boot
with `manage`. `manage` keys the value by its **type**, and you can chain it. Read the value back anywhere the
state travels, controllers included:

```rust
use onrush::prelude::*;
use std::sync::Arc;

# async fn _example(config: Config, repo: Repo) {
let app = Onrush::new(config, repo)
    .manage(Arc::new(LiveRegistry::new()))          // an Arc<LiveRegistry>
    .manage::<SharedStorage>(Arc::new(MemoryStorage::new()));

// …in any handler (`state.get::<T>()`) or, in a Controller action, through the
// conn: `conn.service::<Arc<LiveRegistry>>()` / `conn.expect_service::<…>()`.
let state = app.state();
let registry = state.get::<Arc<LiveRegistry>>().expect("managed in main");
# let _ = registry;
# }
```

There is one value for each type. If you have two values of the same underlying type, wrap them in newtypes.
`manage` must run at boot, before onrush clones the state into a router. Otherwise it panics.
This is by design. The state is immutable after it starts to travel.
This is what makes `get` lock-free. Do not use `OnceLock` statics. Do not use `Extension` layers, because
`Controller` actions cannot extract them.

## Schema-derived database

onrush has **no hand-written migration files** for development. It derives the database schema from your registered Toasty models:

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(required)] body: String,
#     published: bool,
# }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
let repo = Repo::builder()
    .register::<Post>()         // one per model…
    .connect("sqlite::memory:")
    .await?;
repo.sync_schema().await?;      // creates tables if they don't exist + self-checks
# Ok(())
# })
# }
```

`Repo::builder().register_all()` registers every `#[derive(Resource)]` model in the binary in one call. The model declaration stays the single source of truth.

`sync_schema` also checks the schema. If a table is missing, or a model gained a column or index that the table does not have, boot fails with an actionable message. onrush creates missing tables on the next boot, so a newly registered resource works at once. In development, after you change the model of an *existing* table, delete the `*.db` file. onrush then creates the schema again. For production deployments, you control when schema sync runs. To change existing tables, use reviewed migrations: `rush db diff` derives them and `rush db migrate` applies them.

## Querying

The typed query builder sits between `list` (everything) and `find_by` (one unique column):

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(required)] body: String,
#     published: bool,
# }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let state = AppState::new(&Config::for_test(), repo, PubSub::new());
let recent = state.repo()
    .query::<Post>()
    .filter(Post::PUBLISHED.eq(true))
    .order_by(Post::ID, SortDir::Desc)
    .limit(20)
    .all()
    .await?;
# let _: Vec<Post> = recent;
# Ok(())
# })
# }
```

`Post::PUBLISHED` and similar names are field handles that the derive generates. A mistyped column or a comparison with the wrong type is a **compile** error. See [Resources & the ORM](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md).

## Hardening

`Onrush::new(config, repo).serve(router)` automatically applies these items:

- A catch-panic layer. It turns handler panics into `500 Internal Server Error`. In development the dev error page shows the panic message. In production the message never leaks to clients.
- A body-size limit. It rejects oversized requests with `413 Payload Too Large`.
- Security headers: `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: strict-origin-when-cross-origin`.

You can apply these items to a raw router with `Onrush::harden(router, body_limit_bytes)`.
