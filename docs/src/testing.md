# Testing

onrush has a request-testing harness, **`onrush-test`**. It is the answer of the framework to Phoenix `ConnTest`.
If you test an HTML app with raw `tower::ServiceExt::oneshot`, you must do three jobs that a browser does for you:

- carry cookies between requests
- get the CSRF token from the rendered HTML
- url-encode form bodies

`TestClient` does all three jobs, so a test reads like the user story that it covers.

Apps that `rush new` creates have this set up: `onrush-test` in `[dev-dependencies]` and a passing `tests/web.rs`. `cargo test` works on day one.
Each `rush gen resource` also writes a `tests/<table>_crud.rs` on the same harness. It contains:

- an index render
- the new and edit forms (derived pages)
- a submission that fails validation
- a create → show → update → delete → 404 round trip through the real router

Use it as a model for your own request tests.

## Query budgets

```rust,ignore
use onrush_test::{assert_queries, count_queries};

let (response, count) = count_queries(client.get("/invoices")).await;
response.assert_status(200);
println!("Invoice list used {count} statements");
let rows = assert_queries(2, db.order_by_count(Invoice::LINES, SortDir::Desc)
    .limit(10).all()).await?;
```

Set up the user, fixtures and CSRF token before measuring. The budget is an
upper bound. A smaller count passes. Both helpers count Toasty query spans,
including writes and raw SQL submitted while polling that future. A driver
may split one statement into several operations. Separately spawned tasks and
inner counters are outside the measurement. The scoped tracing subscriber
replaces the usual one during the measurement and needs debug-level tracing
compiled in. Neither SQL nor parameters are recorded by the counter.

## Alert delivery and reports

`final_router` does not start background services. Use `start_services()`
and `serve_on` to test [notifications](introspection-observability.md#notify-people-and-agents)
with a loopback receiver. The [alert tests](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/src/alerts/tests.rs)
check the firing and recovery events, a retry with the same ID and shutdown.

Run `cargo run --locked -p blog --example publishing` to check that two
authors cannot see each other's drafts. Test the count and sort order on
each [page](reports.md#share-a-filtered-query) and confirm that a hidden
column cannot be probed using a filter. Test a refused field on an empty
table too. The `monitor` example checks that a missing reading stays null.

The [purchasing example](reports.md) uses `assert_queries(1, ...)` for its
grouped query. Loading the role for a page adds a second statement. The
example checks CSV and MCP results, denies access to non-operators and
revokes dashboard access after a role change. Add `--features duckdb` to
check the running totals from the same authorized groups. With a matching
precompiled library use `--features duckdb-linked` instead.

The [alert history example](tutorial/going-further.md#check-a-buyers-monthly-spend)
uses a disposable database for two runs. Keep the file guard until both
servers and their state handles have dropped. A restored incident keeps
its start time. A pending streak resets.

For a [scheduled delivery](reports.md#schedule-a-delivery), register the
runner with `.state(app.state().handle())` and use `jobs::testing::drain`.
Test a retry across midnight and verify both attempts have the same ID
and local day. Use synthetic data with a loopback receiver.

## Invoice benchmark

Run these commands from the framework checkout.

```sh
cargo build --locked -p onrush-cli
python3 scripts/bench-invoice.py target/debug/rush
```

The scaffold CI job runs this too. It creates a temporary SQLite app, runs
the generated editor tests and exercises a two-line invoice and a five-row
report over 25 invoices. The budgets are four statements to create, three to
open the editor and two to rank and load a page. An unexpected extra
statement fails the benchmark.

The JSON report counts Rust and HTML in the generated form module and page
templates. It checks for changes to those files after generation. The app
shell, route registration, test fixture and local dependency wiring are
excluded. Build time covers `cargo test --no-run`. The next timing covers
the warm test invocation. Compare timings on the same machine and cache
state. Only the statement budgets and unmodified editor are enforced.

## Setup

```toml
[dev-dependencies]
onrush-test = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0" }
```

Tests run against an in-memory SQLite database.
`Config::for_test()` sets the test environment and `sqlite::memory:`.
Each test that builds its own app gets a new, separate database.
Tests are safe to run in parallel, and you need no sandbox tools.

To run the same tests on PostgreSQL, see [A database for each test](#a-database-for-each-test).
`onrush-test` has a default feature `mcp` (the OAuth helpers of [MCP with OAuth](#mcp-with-oauth)).
It adds the small `onrush-mcp` crate to the test build. Use `default-features = false` to leave it out.

## Booting the app under test

The lib/main split of the scaffold exists for this purpose. `build_app` returns the app and a `PolicyRouter`, so tests use the *same* wiring that `main` serves.

```rust
# mod tokio { pub use ::tokio::*; pub use ::tokio::main as test; }
# mod my_app {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required, max_length = 140)] pub title: String,
#         pub body: String,
#         #[has_many] pub comments: HasMany<Comment>,
#     }
#     #[onrush::resource]
#     pub struct Comment {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required)] pub body: String,
#         #[index] pub post_id: Uuid,
#         #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<Post>,
#     }
#     async fn home(_conn: Conn) -> Result<Response> {
#         Ok(Html("<h1>It works</h1>".to_string()).into_response())
#     }
#     onrush::routes! {
#         get "/" => home;
#         resources "/posts" => derived Post;
#     }
#     pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
#         let repo = Repo::builder().register::<Post>().register::<Comment>().connect(&config.database_url).await?;
#         repo.sync_schema().await?;
#         let app = Onrush::new(config, repo).startup().await?;
#         let state = app.state().clone();
#         let api = onrush::json::JsonApi::new()
#             .resource::<Post>("/api/posts")
#             .into_router()
#             .layer(Extension(onrush::web::authz::shared(onrush::web::authz::AllowAll)));
#         let router = PolicyRouter::browser(routes(), state.clone()).merge(PolicyRouter::api(api, state));
#         Ok((app, router))
#     }
# }
// tests/web.rs
use onrush::prelude::*;
use onrush_test::TestClient;

/// Boot the real application (the same `build_app` that `main` serves) in-memory.
async fn client() -> TestClient {
    let (app, router) = my_app::build_app(Config::for_test())
        .await
        .expect("the app should build against sqlite::memory:");
    let state = app.state().clone();
    let router = app.final_router(router).await.expect("final router boots");
    TestClient::from_final(router, state)
}

#[tokio::test]
async fn home_page_renders() {
    let client = client().await;
    let resp = client.get("/").await;
    resp.assert_ok();
    assert!(resp.text().contains("It works"));
}
# fn main() {
# home_page_renders();
# }
```

The scaffold keeps this function in one file, `tests/common/mod.rs`, with `test_config()`, `pooled_test_config()`, `app()`, `client()` and `signed_in_client()`. Each test file declares `mod common;`. `client()` signs nobody in. The tests that `rush gen` writes for a resource call `signed_in_client()`, so a change that affects every resource test happens in one place. By default `signed_in_client()` is `client()`. `rush gen auth` replaces that default with a sign-in as a user that the test makes in code. To put your resources behind a login of your own, sign in inside `common::signed_in_client()`:

```rust,ignore
// `ignore`: a fragment of the app's own tests/common/mod.rs.
pub async fn signed_in_client() -> onrush_test::TestClient {
    let client = client().await;
    client.log_in(1i64); // every generated resource test now starts as this user
    client
}
```

A resource with an owner column (`#[rush(actor)]`) signs in inside its own generated test, because the test needs a second owner. A test of the anonymous case (the login page, a 401) calls `client()`.

`rush gen` adds a helper that the file lacks and never rewrites one that exists. `test_config()` is the only place that names the database. A PostgreSQL app creates one database for each test there. A test of concurrent requests calls `pooled_test_config()`: in-memory SQLite is one connection, so that helper opens a database file instead. Nothing in a generated test names SQLite or PostgreSQL, so switching the database means editing one file.

`app.final_router(router)` builds the same middleware stack that `serve` runs (CSP, body limits, error pages).
It **consumes** the `Onrush` value. Read what you need from the app first: `app.state().clone()`, and `job_runner(&app)` for a test that drains jobs. After the call the app is gone.
`TestClient::from_final(router, state)` drives that finished router, so tests see what production sees.
Use `TestClient::new(router, state)` for a plain `Router<S>` *before* `.with_state()`, for example a hand-built router in a unit test.
It applies the state internally but skips the final stack.

Use a real `build_app`. Do not write your own bootstrap.
The `Onrush` builder declares the boot-time wiring, and `Onrush::startup()` applies it. `build_app` calls `startup()`.
The wiring includes:

- the assets choice
- the templates directory and its env hooks
- extension installers registered with `.boot(...)`

A test that builds an `AppState` by hand gets *none* of this wiring. The two then differ without any warning.
If you must build it by hand:

```rust
# mod my_app {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required, max_length = 140)] pub title: String,
#         pub body: String,
#         #[has_many] pub comments: HasMany<Comment>,
#     }
#     #[onrush::resource]
#     pub struct Comment {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required)] pub body: String,
#         #[index] pub post_id: Uuid,
#         #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<Post>,
#     }
#     async fn home(_conn: Conn) -> Result<Response> {
#         Ok(Html("<h1>It works</h1>".to_string()).into_response())
#     }
#     onrush::routes! {
#         get "/" => home;
#         resources "/posts" => derived Post;
#     }
#     pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
#         let repo = Repo::builder().register::<Post>().register::<Comment>().connect(&config.database_url).await?;
#         repo.sync_schema().await?;
#         let app = Onrush::new(config, repo).startup().await?;
#         let state = app.state().clone();
#         let api = onrush::json::JsonApi::new()
#             .resource::<Post>("/api/posts")
#             .into_router()
#             .layer(Extension(onrush::web::authz::shared(onrush::web::authz::AllowAll)));
#         let router = PolicyRouter::browser(routes(), state.clone()).merge(PolicyRouter::api(api, state));
#         Ok((app, router))
#     }
# }
# use onrush::prelude::*;
use onrush_test::TestClient;
# use my_app::{Post, routes};
# async fn by_hand() {
let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await.unwrap();
repo.sync_schema().await.unwrap();
let app = Onrush::new(Config::for_test(), repo)
    .templates("templates")
    .startup()
    .await
    .unwrap();
let state = app.state().clone();
let router = app
    .final_router(PolicyRouter::browser(routes(), state.clone()))
    .await
    .unwrap();
let client = TestClient::from_final(router, state);
# }
# fn main() {}
```

## Replace a managed value in a test

A test often needs a double for a service: a mailer that keeps its mail, a clock, a feed of data.
Do not add a test branch to `build_app` for this. Call `Config::manage_override(value)` on the test config:

```rust
use onrush::prelude::*;

#[derive(Clone)]
struct FixedClock(i64);

# async fn demo() -> Result<()> {
// What `build_app` manages in production.
let config = Config::for_test().manage_override(FixedClock(1_700_000_000));
let app = Onrush::stateless(config)
    .await?
    .manage(FixedClock(0))
    .startup()
    .await?;
// The override wins, whatever the order in `build_app`.
assert_eq!(app.state().get::<FixedClock>().map(|c| c.0), Some(1_700_000_000));
# Ok(())
# }
# fn main() {}
```

`startup()` applies each override after the `.manage(..)` calls of the app and before its `.boot(..)` steps. So a boot step, a handler and a job that read `state.get::<T>()` all see the double. A type that the app does not manage is added.

- The value must be `Clone`. Each build takes a copy, so keep your own clone to look at what the app did with it (a `MemoryAdapter` shares its mailbox between clones).
- Only a value that the app reads from the state **after** `startup()` is replaced. A value that `build_app` copies into a router or a job runner before then keeps the production value.
- `Config::validate` refuses an override in production.
- The generated auth tests use it: `Config::for_test().manage_override(mailer)` makes the mailbox the `Mailer` of handlers and of jobs.

### Keep the configuration of the app

`manage_override(value)` replaces the managed value as a whole. If `build_app` configured that value, the double does not have the configuration. The classic trap is a `Mailer`. `build_app` sets `default_from` on its own mailer. A `Mailer::new(memory)` double has none. A job that sends a message with no `from` then fails with `email has no sender`.

There are two ways to avoid the trap. Give the double the same configuration (`Mailer::new(memory).with_default_from(..)`). Or build the double from the value of the app with `Config::manage_override_with`. Its closure gets `Option<&T>`: the value that the app manages, or `None` if it manages none. Swap the part that you need and keep the rest:

```rust
use onrush::prelude::*;

// The app's value has a sender that the double must keep.
#[derive(Clone)]
struct Outbox {
    transport: &'static str,
    from: &'static str,
}

# async fn demo() -> Result<()> {
let config = Config::for_test().manage_override_with(|app: Option<&Outbox>| Outbox {
    transport: "memory",
    from: app.map_or("test@example.com", |app| app.from),
});
let app = Onrush::stateless(config)
    .await?
    .manage(Outbox { transport: "smtp", from: "no-reply@example.com" })
    .startup()
    .await?;
let outbox = app.state().get::<Outbox>().unwrap();
assert_eq!((outbox.transport, outbox.from), ("memory", "no-reply@example.com"));
# Ok(())
# }
# fn main() {}
```

For a mailer, write `app.with_adapter(memory.clone())` in the closure. It returns a copy of the app's `Mailer` that delivers through `memory` and keeps its `default_from`. See [Mailers](mailers.md#test-the-mail-that-the-app-sends).

A double that is not a managed value (for example a test client in an OAuth config) needs a seam in `build_app`. Read a managed value there instead of the environment: `state.get::<TestClients>()` gives `None` in production. The test then overrides `TestClients`.

## What `TestClient` does for you

- **Cookie jar.** `TestClient` parses and stores each `Set-Cookie`, and sends it again on later requests (it honors deletions).
  Signed sessions, flash messages, and login state work across a test with many steps.
- **CSRF auto-injection.** `post_form` and `submit` inject a valid `_csrf_token` field.
  If the client has no token yet, it first sends a `GET` to the submit target, then to `{target}/new`, then to `/`.
  It reads the token from the response.
  It understands the layout `<meta name="csrf-token">`, a live mount `data-rush-csrf="…"`, and the hidden `_csrf_token` input of the form builder, in any attribute order.
  The client caches the token for each session. A response that rewrites the session cookie (a flash, a redirect, `request()`) keeps the token: the client reads it again from the signed cookie. It gets a new token only when the server cycles the session (for example after a login).
- **Host.** Every request carries `Host: localhost`, as on a developer machine. A tool that only answers loopback hosts (the admin) works. A request that sets its own `host` header keeps it. `client.with_host("dev.example")` changes the default.
- **Form conventions.** `submit("delete", path, fields)` uses the `_method` override that the rendered forms use.
  `post_multipart` encodes upload forms. `post_json` covers the `api_pipeline`.
- **Session priming.** `client.log_in(user_id)` makes the next request arrive as that logged-in user.
  It uses the same session key that `onrush-auth` writes. The id is an `i64` or a `Uuid`.
  The codec is the same as for `session.log_in`, so `CurrentUser`, `RequireUser<Uuid>` and `current_user` also see a uuid login.

  `client.prime_session(|s| s.put("k", "v"))` sets any session state.
  Both calls sign a real cookie into the jar. You do not replay a register or login form in each test, and you do not forge cookies by hand.

### Request methods

| Method | What it does |
|---|---|
| `client.get(path)` | `GET`, with the cookie jar |
| `client.post_form(path, &[("title", "x")])` | `POST` a url-encoded form; CSRF token injected |
| `client.post_fields(path, fields)` | `post_form` for owned pairs: a `Vec<(String, String)>`, `[(&str, String)]`, a map. No `&[(&str, &str)]` shim needed |
| `client.submit(method, path, fields)` | Form submission with the `_method` override: `"post"`, `"put"`, `"patch"`, or `"delete"` |
| `client.post_multipart(path, fields, files)` | `POST` a `multipart/form-data` upload form; CSRF token injected as a text part |
| `client.post_json(path, &json!({…}))` | `POST` JSON. Sends `X-CSRF-Token` only when the client has a session cookie |
| `client.post_json_with_headers(path, &json!({…}), &[("idempotency-key", "k-1")])` | `post_json` with more headers (an `Idempotency-Key`, a bearer). The CSRF token is still injected for a client with a session |
| `client.request(method, path, headers, body)` | The escape hatch: any verb, headers and body. Cookies still apply. **Nothing is injected** |
| `client.follow_redirect(&resp)` | `GET` the `Location` of a redirect, like a browser |
| `client.cookie(name)` / `client.csrf_token()` | Read the jar / the cached token (for hand-built `request`s) |

To override the injection, pass an explicit `("_csrf_token", "…")` pair to `post_form`, `submit` or `post_multipart`. Use this to test the 403 path.

### Testing file uploads

`post_multipart` submits an upload form like a browser.
It takes text fields and files as `(field, filename, content_type, bytes)` tuples.
It encodes them as multipart and injects the CSRF token as a hidden text part (see [File Uploads](uploads.md)):

```rust
# mod tokio { pub use ::tokio::*; pub use ::tokio::main as test; }
# mod my_app {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required, max_length = 140)] pub title: String,
#         pub body: String,
#         #[has_many] pub comments: HasMany<Comment>,
#     }
#     #[onrush::resource]
#     pub struct Comment {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required)] pub body: String,
#         #[index] pub post_id: Uuid,
#         #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<Post>,
#     }
#     async fn home(_conn: Conn) -> Result<Response> {
#         Ok(Html("<h1>It works</h1>".to_string()).into_response())
#     }
#     onrush::routes! {
#         get "/" => home;
#         resources "/posts" => derived Post;
#     }
#     pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
#         let repo = Repo::builder().register::<Post>().register::<Comment>().connect(&config.database_url).await?;
#         repo.sync_schema().await?;
#         let app = Onrush::new(config, repo).startup().await?;
#         let state = app.state().clone();
#         let api = onrush::json::JsonApi::new()
#             .resource::<Post>("/api/posts")
#             .into_router()
#             .layer(Extension(onrush::web::authz::shared(onrush::web::authz::AllowAll)));
#         let router = PolicyRouter::browser(routes(), state.clone()).merge(PolicyRouter::api(api, state));
#         Ok((app, router))
#     }
# }
# use onrush::prelude::*;
# use onrush_test::TestClient;
# async fn client() -> TestClient {
#     let (app, router) = my_app::build_app(Config::for_test()).await.unwrap();
#     let state = app.state().clone();
#     let router = app.final_router(router).await.unwrap();
#     TestClient::from_final(router, state)
# }
#[tokio::test]
async fn avatar_upload_works() {
    let client = client().await;
#     let png_bytes = vec![0x89u8, 0x50, 0x4e, 0x47];
    let resp = client
        .post_multipart(
            "/posts",
            &[("title", "Hello")],
            &[("avatar", "cat.png", "image/png", &png_bytes)],
        )
        .await;
    // The id of the new post is a uuid. Assert the shape, not a row number.
    assert!(resp.redirect_target().is_some_and(|to| to.starts_with("/posts/")));
}
# fn main() {
# avatar_upload_works();
# }
```

A `("_method", "PUT")` text field drives a multipart *edit* form. It uses the same route-level override dispatch as the rendered forms.

### Assertions

Each request returns a `TestResponse`. You can chain the assertions.
A failed assertion panics with the method, the path, the actual status, and an excerpt of the body. A failing test shows *what the server said*:

```rust
# use onrush_test::TestResponse;
# async fn check(resp: TestResponse) {
resp.assert_ok();                       // 2xx
resp.assert_status(404);                // exact code
resp.assert_redirect("/posts");         // 3xx + exact Location
resp.assert_text_contains("Hello");     // body substring

resp.status();             // StatusCode
resp.text();               // String body (owned: `let t = client.get("/").await.text();` compiles)
resp.plain_text();         // the body without the Fluent bidi isolation marks (U+2066-U+2069)
resp.visible_text();       // what a person reads: no tags, entities decoded, white space collapsed
let id: String = resp.created_id(); // the id of a 201 JSON body, or of a 303 to a member page (any `FromStr` type: `Uuid`, `i64`)
resp.json();               // serde_json::Value (panics with context if not JSON)
resp.header("x-rush-cache");
resp.redirect_target();    // Option<&str>
# }
# fn main() {}
```

Fluent wraps each interpolated `{ $arg }` of a translated message in invisible bidi isolation marks.
`assert_text_contains` ignores them. A plain `resp.text().contains("at least 0")` does not, and it fails on a page that shows `at least ⁨0⁩`.
Use `resp.plain_text()` to compare text yourself.
`resp.visible_text()` goes further. It removes the tags (and the content of `<script>`, `<style>` and comments), decodes the entities (the five of the escaper, every valid numeric one such as `&#39;` and `&#x1F600;`, and common named ones such as `&rarr;`, `&hellip;` and `&mdash;`), removes the bidi marks and collapses each run of white space to one space. A block tag (`<p>`, `<li>`, `<td>`, `<br>`) separates words. An inline tag (`<b>`, `<a>`, `<span>`) does not. Use it to assert on the words of a page: `assert!(page.visible_text().contains("Total: 12.50"))`. The markup does not get in the way.

`resp.created_id::<K>()` reads the id of the record that a request created. It takes the `id` of a JSON body (a `201` from the JSON API: a string or a number). Else it takes the last segment of the `Location` of a redirect (a `303` to `/orders/{id}`, with a query or `/edit` ignored), or of the `HX-Redirect` of an htmx request. A nested member page (`/orders/7/lines/9`) gives the id of the child (`9`). `K` is any type that implements `FromStr`: `Uuid`, `i64`, `String`. It panics, with the request and the body, when there is no id.

To remove the marks at the source, load the catalogue with `I18n::builder(dir, locale).use_isolating(false)`, in `build_app` or in a test config.
Do this only when the app ships no right-to-left locale (see [Internationalization](i18n.md#bidi-isolation-marks)).

## Testing the admin

The admin is open in an app that boots from `Config::for_test()` (also `onrush_test::test_config()`), as it is in development. It needs a loopback `Host`, and `TestClient` sends one. `RUSH_ENV=test` with `Config::from_env()` does not open it, and production still answers `404`, unless the app calls `allow_in_production()`. A request with a foreign Host gets a `403` with a short reason in the body.

In such a test the admin acts like development: a visitor can pick any user, and, while the app installs no edge `Policy`, a read (or a write on an actor-aware resource) needs none. When the app installs an edge `Policy` on the router group of the admin, the admin asks it, as in production. So a test can sign in as a user whom the `Policy` refuses and assert a `403`: this is how you test "only admins open the back office". To follow every production rule (a `Policy` for each operation, no impersonation without `AdminImpersonation`), set `config.test_harness = false` and install `allow_in_production()`.

This recipe signs in as user 1, opens the admin, acts as user 2, submits an admin form and reads the real operator from the audit trail of the resource (`#[rush(audited)]`):

```rust,ignore
// ignore: needs an app with an audited, actor-aware `Chore` and `admin_resource::<Chore>("/admin/chores")`
let (client, repo) = boot().await;            // build_app + final_router + TestClient::from_final
client.log_in(1);                             // you are user 1
client.get("/admin/chores").await.assert_ok().assert_text_contains("Acting as");

// Act as user 2. The reply is a redirect. The next post still has its CSRF token.
client
    .post_form("/admin/chores/_actor", &[("mode", "user"), ("user_id", "2"), ("return", "/admin/chores")])
    .await
    .assert_status(303);

// Submit an admin form. Owned pairs work.
let fields = vec![("title".to_string(), format!("Chore {}", 1))];
client.post_fields("/admin/chores", fields).await.assert_status(303);

let chore = repo.list::<Chore>().await?.remove(0);
assert_eq!(chore.owner_id, 2);                // the row belongs to the acting user
let log = repo.audit_log::<Chore>(chore.id).await?;
assert_eq!(log[0].actor.user_id(), Some("2"));
assert_eq!(log[0].impersonator.as_deref(), Some("1"));
```

The compiled version of this test is `crates/onrush-admin/tests/admin_test_env.rs`.

## A full CRUD flow

```rust
# mod tokio { pub use ::tokio::*; pub use ::tokio::main as test; }
# mod my_app {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required, max_length = 140)] pub title: String,
#         pub body: String,
#         #[has_many] pub comments: HasMany<Comment>,
#     }
#     #[onrush::resource]
#     pub struct Comment {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required)] pub body: String,
#         #[index] pub post_id: Uuid,
#         #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<Post>,
#     }
#     async fn home(_conn: Conn) -> Result<Response> {
#         Ok(Html("<h1>It works</h1>".to_string()).into_response())
#     }
#     onrush::routes! {
#         get "/" => home;
#         resources "/posts" => derived Post;
#     }
#     pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
#         let repo = Repo::builder().register::<Post>().register::<Comment>().connect(&config.database_url).await?;
#         repo.sync_schema().await?;
#         let app = Onrush::new(config, repo).startup().await?;
#         let state = app.state().clone();
#         let api = onrush::json::JsonApi::new()
#             .resource::<Post>("/api/posts")
#             .into_router()
#             .layer(Extension(onrush::web::authz::shared(onrush::web::authz::AllowAll)));
#         let router = PolicyRouter::browser(routes(), state.clone()).merge(PolicyRouter::api(api, state));
#         Ok((app, router))
#     }
# }
# use onrush::prelude::*;
# use onrush_test::TestClient;
# async fn client() -> TestClient {
#     let (app, router) = my_app::build_app(Config::for_test()).await.unwrap();
#     let state = app.state().clone();
#     let router = app.final_router(router).await.unwrap();
#     TestClient::from_final(router, state)
# }
#[tokio::test]
async fn posts_crud_works() {
    let client = client().await;

    // Create: the session starts, the CSRF token is read and injected, the form is encoded.
    // Ids are uuids, so the path of the record comes from the redirect, not "row 1".
    let created = client
        .post_form("/posts", &[("title", "Hello"), ("body", "world")])
        .await;
    let post = created.redirect_target().expect("create redirects to the post").to_string();
    assert!(post.starts_with("/posts/"));

    // Read.
    let resp = client.get(&post).await;
    resp.assert_ok();
    assert!(resp.text().contains("Hello"));

    // Update, via the _method override the edit form renders.
    client
        .submit("put", &post, &[("title", "Hi"), ("body", "world")])
        .await
        .assert_redirect(&post);

    // Delete.
    client
        .submit("delete", &post, &[])
        .await
        .assert_redirect("/posts");
}
# fn main() {
# posts_crud_works();
# }
```

## Testing validation re-renders

A failed validation does not redirect. It shows the form again with status `422`, the errors for each field, and the input of the user. Assert these results:

```rust
# mod tokio { pub use ::tokio::*; pub use ::tokio::main as test; }
# mod my_app {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required, max_length = 140)] pub title: String,
#         pub body: String,
#         #[has_many] pub comments: HasMany<Comment>,
#     }
#     #[onrush::resource]
#     pub struct Comment {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required)] pub body: String,
#         #[index] pub post_id: Uuid,
#         #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<Post>,
#     }
#     async fn home(_conn: Conn) -> Result<Response> {
#         Ok(Html("<h1>It works</h1>".to_string()).into_response())
#     }
#     onrush::routes! {
#         get "/" => home;
#         resources "/posts" => derived Post;
#     }
#     pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
#         let repo = Repo::builder().register::<Post>().register::<Comment>().connect(&config.database_url).await?;
#         repo.sync_schema().await?;
#         let app = Onrush::new(config, repo).startup().await?;
#         let state = app.state().clone();
#         let api = onrush::json::JsonApi::new()
#             .resource::<Post>("/api/posts")
#             .into_router()
#             .layer(Extension(onrush::web::authz::shared(onrush::web::authz::AllowAll)));
#         let router = PolicyRouter::browser(routes(), state.clone()).merge(PolicyRouter::api(api, state));
#         Ok((app, router))
#     }
# }
# use onrush::prelude::*;
# use onrush_test::TestClient;
# async fn client() -> TestClient {
#     let (app, router) = my_app::build_app(Config::for_test()).await.unwrap();
#     let state = app.state().clone();
#     let router = app.final_router(router).await.unwrap();
#     TestClient::from_final(router, state)
# }
#[tokio::test]
async fn blank_title_rerenders_with_errors() {
    let client = client().await;
    let resp = client
        .post_form("/posts", &[("title", ""), ("body", "kept text")])
        .await;
    resp.assert_status(422)                   // 422: the form again, not a redirect
        .assert_text_contains("be blank")     // the inline field error ("can't be blank")
        .assert_text_contains("kept text");   // the submitted input survived
}
# fn main() {
# blank_title_rerenders_with_errors();
# }
```

## Testing the rejection paths

The convenience methods make requests *succeed* on purpose. To test the defenses, use overrides or `request()`:

```rust
# mod my_app {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required, max_length = 140)] pub title: String,
#         pub body: String,
#         #[has_many] pub comments: HasMany<Comment>,
#     }
#     #[onrush::resource]
#     pub struct Comment {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required)] pub body: String,
#         #[index] pub post_id: Uuid,
#         #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<Post>,
#     }
#     async fn home(_conn: Conn) -> Result<Response> {
#         Ok(Html("<h1>It works</h1>".to_string()).into_response())
#     }
#     onrush::routes! {
#         get "/" => home;
#         resources "/posts" => derived Post;
#     }
#     pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
#         let repo = Repo::builder().register::<Post>().register::<Comment>().connect(&config.database_url).await?;
#         repo.sync_schema().await?;
#         let app = Onrush::new(config, repo).startup().await?;
#         let state = app.state().clone();
#         let api = onrush::json::JsonApi::new()
#             .resource::<Post>("/api/posts")
#             .into_router()
#             .layer(Extension(onrush::web::authz::shared(onrush::web::authz::AllowAll)));
#         let router = PolicyRouter::browser(routes(), state.clone()).merge(PolicyRouter::api(api, state));
#         Ok((app, router))
#     }
# }
# use onrush::prelude::*;
# use onrush_test::TestClient;
# async fn client() -> TestClient {
#     let (app, router) = my_app::build_app(Config::for_test()).await.unwrap();
#     let state = app.state().clone();
#     let router = app.final_router(router).await.unwrap();
#     TestClient::from_final(router, state)
# }
# #[::tokio::main]
# async fn main() {
# let client = client().await;
// Wrong CSRF token → 403 from the browser pipeline.
client
    .post_form("/posts", &[("title", "x"), ("_csrf_token", "forged")])
    .await
    .assert_status(403);

// No token at all (raw request, nothing injected).
client
    .request("POST", "/posts", &[("content-type", "application/x-www-form-urlencoded")], "title=x")
    .await
    .assert_status(403);
# }
```

## Testing JSON endpoints (`api_pipeline`)

The API pipeline requires a CSRF token only for requests that have a session cookie (ambient cookie auth, the case that CSRF protects).
`post_json` does the same:

- A client with no cookie sends plain JSON.
- A client with a session sends the cached token in the `X-CSRF-Token` header automatically.

To send more headers, such as an `Idempotency-Key`, use `post_json_with_headers(path, &body, &[("idempotency-key", "k-1")])`.
It keeps the content type and the token.
A header that you pass replaces a header of the same name.

```rust
# mod tokio { pub use ::tokio::*; pub use ::tokio::main as test; }
# mod my_app {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required, max_length = 140)] pub title: String,
#         pub body: String,
#         #[has_many] pub comments: HasMany<Comment>,
#     }
#     #[onrush::resource]
#     pub struct Comment {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required)] pub body: String,
#         #[index] pub post_id: Uuid,
#         #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<Post>,
#     }
#     async fn home(_conn: Conn) -> Result<Response> {
#         Ok(Html("<h1>It works</h1>".to_string()).into_response())
#     }
#     onrush::routes! {
#         get "/" => home;
#         resources "/posts" => derived Post;
#     }
#     pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
#         let repo = Repo::builder().register::<Post>().register::<Comment>().connect(&config.database_url).await?;
#         repo.sync_schema().await?;
#         let app = Onrush::new(config, repo).startup().await?;
#         let state = app.state().clone();
#         let api = onrush::json::JsonApi::new()
#             .resource::<Post>("/api/posts")
#             .into_router()
#             .layer(Extension(onrush::web::authz::shared(onrush::web::authz::AllowAll)));
#         let router = PolicyRouter::browser(routes(), state.clone()).merge(PolicyRouter::api(api, state));
#         Ok((app, router))
#     }
# }
# use onrush::prelude::*;
# use onrush_test::TestClient;
# async fn client() -> TestClient {
#     let (app, router) = my_app::build_app(Config::for_test()).await.unwrap();
#     let state = app.state().clone();
#     let router = app.final_router(router).await.unwrap();
#     TestClient::from_final(router, state)
# }
#[tokio::test]
async fn api_create_works() {
    let client = client().await;
    let resp = client
        .post_json("/api/posts", &onrush::serde_json::json!({ "title": "Hi", "body": "there" }))
        .await;
    resp.assert_status(201);
    assert_eq!(resp.json()["title"], "Hi");
}
# fn main() {
# api_create_works();
# }
```

For hand-built API requests, `client.csrf_token()` gives the cached token. Put it in your own headers with `request()`.
The prelude has the `json!` macro, so you need no `serde_json` dependency to build bodies.

## Testing live views with `LiveSession`

Live views are plain state machines. `LiveSession` (in the prelude) drives one directly, with no WebSocket and no browser.
It connects a view to a `PubSub` and a `Session`, and runs it one callback at a time:

```rust
# mod tokio { pub use ::tokio::*; pub use ::tokio::main as test; }
# #[derive(Default)]
# struct Counter { count: i64 }
# #[async_trait]
# impl LiveView for Counter {
#     async fn mount(&mut self, params: &Value, _socket: &mut Socket) {
#         self.count = params.get("start").and_then(Value::as_i64).unwrap_or(0);
#     }
#     async fn handle_event(&mut self, event: &str, _payload: &Value, _socket: &mut Socket) -> EventResult {
#         match event {
#             "inc" => self.count += 1,
#             _ => return EventResult::Unhandled,
#         }
#         EventResult::Handled
#     }
#     fn render(&self) -> String { format!("<span>{}</span>", self.count) }
# }
use onrush::prelude::*;

#[tokio::test]
async fn counter_counts() {
    let mut session = LiveSession::new(
        Box::new(Counter::default()),
        PubSub::new(),
        Session::empty(),
    );

    // mount(params) runs the async mount and returns the first render (a `String`).
    let html = session.mount(&onrush::serde_json::json!({ "start": 41 })).await;
    assert!(html.contains("41"));

    // handle_event returns whether the view knew the event, and the new render.
    let (result, html) = session.handle_event("inc", &Value::Null).await;
    assert_eq!(result, EventResult::Handled);
    assert!(html.contains("42"));

    // A typo is visible. The view does not ignore it.
    let (result, _) = session.handle_event("nonsense", &Value::Null).await;
    assert_eq!(result, EventResult::Unhandled);
}
# fn main() {
# counter_counts();
# }
```

The harness surface:

| Method | Purpose |
|---|---|
| `LiveSession::new(view, pubsub, session)` | Wrap a boxed view. Share the `PubSub` to test behavior across connections |
| `.mount(&params).await` | Run `mount` with instance params. Returns the first render |
| `.handle_event(event, &payload).await` | Apply a browser event. Returns `(EventResult, String)` |
| `.next_info_within(duration).await` | **The pub/sub synchronizer**: wait for the next delivery until a deadline, apply it, and return the new render (`None` on timeout) |
| `.next_info().await` / `.try_next_info().await` | The variant with no deadline and the variant that does not block |
| `.take_redirect()` | A redirect that the view requested with `socket.redirect(…)`, if any |
| `.render()` | The current render, with no step |
| `.socket()` | Check subscriptions: `is_subscribed(topic)`, `subscription_count()` |

Each `next_info*` call applies the first message **and every message that already waits behind it**. The change notices merge for each resource, as in the real socket loop. The view gets one `handle_info` for each merged message and then **one render**. So a test that sends three writes can see one render, not three.

Live views exist for behavior across connections. To test it, give several sessions the *same* `PubSub`:

```rust
# mod tokio { pub use ::tokio::*; pub use ::tokio::main as test; }
# use onrush::prelude::*;
# #[derive(Default)]
# struct Reactions { post_id: i64, hearts: u64 }
# #[async_trait]
# impl LiveView for Reactions {
#     async fn mount(&mut self, params: &Value, socket: &mut Socket) {
#         self.post_id = params.get("post_id").and_then(Value::as_i64).unwrap_or_default();
#         socket.subscribe(&format!("post:{}:reactions", self.post_id));
#     }
#     async fn handle_event(&mut self, event: &str, _payload: &Value, socket: &mut Socket) -> EventResult {
#         match event {
#             "react" => {
#                 self.hearts += 1;
#                 socket.broadcast(&format!("post:{}:reactions", self.post_id), self.hearts.to_string().into_bytes());
#                 EventResult::Handled
#             }
#             _ => EventResult::Unhandled,
#         }
#     }
#     async fn handle_info(&mut self, _topic: &str, message: &[u8], _socket: &mut Socket) {
#         if let Ok(hearts) = String::from_utf8_lossy(message).parse() { self.hearts = hearts; }
#     }
#     fn render(&self) -> String {
#         let noun = if self.hearts == 1 { "reaction" } else { "reactions" };
#         format!("<strong>{} {}</strong>", self.hearts, noun)
#     }
# }
# fn build_reactions() -> Box<dyn LiveView> { Box::new(Reactions::default()) }
#[tokio::test]
async fn reactions_are_shared_across_viewers() {
    let pubsub = PubSub::new();
    let mut a = LiveSession::new(build_reactions(), pubsub.clone(), Session::empty());
    let mut b = LiveSession::new(build_reactions(), pubsub.clone(), Session::empty());
    a.mount(&onrush::serde_json::json!({ "post_id": 1 })).await;
    b.mount(&onrush::serde_json::json!({ "post_id": 1 })).await;
    assert!(a.socket().is_subscribed("post:1:reactions"));

    // `a` reacts. The broadcast reaches `b`, which renders again. `next_info_within`
    // waits for the delivery in a deterministic way. There is no guessed sleep that
    // fails under load, and a missed broadcast fails inside the deadline, not hangs.
    a.handle_event("react", &Value::Null).await;
    let render_b = b
        .next_info_within(std::time::Duration::from_secs(2))
        .await
        .expect("b receives the broadcast");
    assert!(render_b.contains("1 reaction"));
}
# fn main() {
# reactions_are_shared_across_viewers();
# }
```

`next_info` is the variant with no deadline. `try_next_info` is the variant that does not block.
To assert that a message must **not** arrive, a short `next_info_within` that returns `None` is the clearest.

For full protocol-level coverage, copy the integration suite of the framework at `crates/onrush-live/tests/ws.rs`.
It drives a real WebSocket against `server::routes` and tests:

- the upgrade
- the session cookie
- multiplexed joins that route by instance ref
- join CSRF and params validation
- error frames for each ref

The *page* side of a live view is plain HTML (the server-rendered `conn.live` container and the params grants). `TestClient` covers it:

```rust
# mod my_app {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required, max_length = 140)] pub title: String,
#         pub body: String,
#         #[has_many] pub comments: HasMany<Comment>,
#     }
#     #[onrush::resource]
#     pub struct Comment {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required)] pub body: String,
#         #[index] pub post_id: Uuid,
#         #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<Post>,
#     }
#     async fn home(_conn: Conn) -> Result<Response> {
#         Ok(Html("<h1>It works</h1>".to_string()).into_response())
#     }
#     onrush::routes! {
#         get "/" => home;
#         resources "/posts" => derived Post;
#     }
#     pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
#         let repo = Repo::builder().register::<Post>().register::<Comment>().connect(&config.database_url).await?;
#         repo.sync_schema().await?;
#         let app = Onrush::new(config, repo).startup().await?;
#         let state = app.state().clone();
#         let api = onrush::json::JsonApi::new()
#             .resource::<Post>("/api/posts")
#             .into_router()
#             .layer(Extension(onrush::web::authz::shared(onrush::web::authz::AllowAll)));
#         let router = PolicyRouter::browser(routes(), state.clone()).merge(PolicyRouter::api(api, state));
#         Ok((app, router))
#     }
# }
# use onrush::prelude::*;
# use onrush_test::TestClient;
# async fn client() -> TestClient {
#     let (app, router) = my_app::build_app(Config::for_test()).await.unwrap();
#     let state = app.state().clone();
#     let router = app.final_router(router).await.unwrap();
#     TestClient::from_final(router, state)
# }
# async fn page(client: TestClient) {
# let post_path = String::from("/posts/1");
let resp = client.get(&post_path).await; // the post's path, from its create redirect
resp.assert_ok()
    .assert_text_contains("data-rush-live=\"reactions\"")
    .assert_text_contains("post_id"); // the granted mount params
# }
# fn main() {}
```

### Asserting change notices with `ChangeLog`

A committed write emits a row-free [change notice](live-views-pubsub.md). `onrush_test::ChangeLog` records them, so a test can check that a request emitted the right notice. It needs no subscriber and no `PubSub`. It sees only committed writes.

```rust
# mod my_app {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required, max_length = 140)] pub title: String,
#         pub body: String,
#         #[has_many] pub comments: HasMany<Comment>,
#     }
#     #[onrush::resource]
#     pub struct Comment {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required)] pub body: String,
#         #[index] pub post_id: Uuid,
#         #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<Post>,
#     }
#     async fn home(_conn: Conn) -> Result<Response> {
#         Ok(Html("<h1>It works</h1>".to_string()).into_response())
#     }
#     onrush::routes! {
#         get "/" => home;
#         resources "/posts" => derived Post;
#     }
#     pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
#         let repo = Repo::builder().register::<Post>().register::<Comment>().connect(&config.database_url).await?;
#         repo.sync_schema().await?;
#         let app = Onrush::new(config, repo).startup().await?;
#         let state = app.state().clone();
#         let api = onrush::json::JsonApi::new()
#             .resource::<Post>("/api/posts")
#             .into_router()
#             .layer(Extension(onrush::web::authz::shared(onrush::web::authz::AllowAll)));
#         let router = PolicyRouter::browser(routes(), state.clone()).merge(PolicyRouter::api(api, state));
#         Ok((app, router))
#     }
# }
# use onrush::prelude::*;
# use onrush_test::TestClient;
# use my_app::{Comment, Post};
# #[::tokio::main]
# async fn main() -> Result<()> {
# let (app, router) = my_app::build_app(Config::for_test()).await?;
# let state = app.state().clone();
# let router = app.final_router(router).await?;
# let client = TestClient::from_final(router, state.clone());
use onrush_test::ChangeLog;

let changes = ChangeLog::attach(&state);          // or `ChangeLog::attach_repo(&repo)`
client.post_form("/posts", &[("title", "Hi"), ("body", "x")]).await.assert_status(303);

changes.assert_emitted::<Post>(ChangeKind::Created).assert_count(1);
changes.assert_none_for::<Comment>();             // no notice for this resource
changes.clear();                                  // forget what was recorded

// A failed `run_many` rolls back, so it emits nothing at all:
changes.assert_nothing();
# Ok(())
# }
```

- `assert_emitted::<R>(kind)` needs at least one notice of that kind. It returns the matched notices. Chain `assert_count`, `assert_ids`, `assert_field` and `assert_action` on it.
- `assert_none_for::<R>()` fails if any notice of `R` exists.
- `assert_nothing()` fails if the log holds any notice.
- `notices()` and `for_resource::<R>()` return the raw notices.

## Fixtures for tests below the router

Use `TestClient` for anything that goes through a router.
Two smaller fixtures cover the layers below it.
A test that needs only an `AppState` (a middleware, an MCP tool, an extractor) does not need to repeat the boot sequence by hand.

`app_state()` builds a state with a **new private `sqlite::memory:` database**.
It registers the models that you name and runs `sync_schema()`:

```rust
# mod my_app {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required, max_length = 140)] pub title: String,
#         pub body: String,
#         #[has_many] pub comments: HasMany<Comment>,
#     }
#     #[onrush::resource]
#     pub struct Comment {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required)] pub body: String,
#         #[index] pub post_id: Uuid,
#         #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<Post>,
#     }
#     async fn home(_conn: Conn) -> Result<Response> {
#         Ok(Html("<h1>It works</h1>".to_string()).into_response())
#     }
#     onrush::routes! {
#         get "/" => home;
#         resources "/posts" => derived Post;
#     }
#     pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
#         let repo = Repo::builder().register::<Post>().register::<Comment>().connect(&config.database_url).await?;
#         repo.sync_schema().await?;
#         let app = Onrush::new(config, repo).startup().await?;
#         let state = app.state().clone();
#         let api = onrush::json::JsonApi::new()
#             .resource::<Post>("/api/posts")
#             .into_router()
#             .layer(Extension(onrush::web::authz::shared(onrush::web::authz::AllowAll)));
#         let router = PolicyRouter::browser(routes(), state.clone()).merge(PolicyRouter::api(api, state));
#         Ok((app, router))
#     }
# }
# use onrush::prelude::*;
# use my_app::{Comment, Post};
# #[::tokio::main]
# async fn main() {
let state = onrush_test::app_state()
    .register::<Post>()
    .register::<Comment>()
    .build()
    .await;
# let _ = state;
# }
```

`.config(|c| …)` changes the `Config::for_test()` defaults when a test must leave them.
For example, use it to check that production refuses the dev secret:

```rust
# mod my_app {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required, max_length = 140)] pub title: String,
#         pub body: String,
#         #[has_many] pub comments: HasMany<Comment>,
#     }
#     #[onrush::resource]
#     pub struct Comment {
#         #[key] #[auto] pub id: Uuid,
#         #[rush(required)] pub body: String,
#         #[index] pub post_id: Uuid,
#         #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<Post>,
#     }
#     async fn home(_conn: Conn) -> Result<Response> {
#         Ok(Html("<h1>It works</h1>".to_string()).into_response())
#     }
#     onrush::routes! {
#         get "/" => home;
#         resources "/posts" => derived Post;
#     }
#     pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
#         let repo = Repo::builder().register::<Post>().register::<Comment>().connect(&config.database_url).await?;
#         repo.sync_schema().await?;
#         let app = Onrush::new(config, repo).startup().await?;
#         let state = app.state().clone();
#         let api = onrush::json::JsonApi::new()
#             .resource::<Post>("/api/posts")
#             .into_router()
#             .layer(Extension(onrush::web::authz::shared(onrush::web::authz::AllowAll)));
#         let router = PolicyRouter::browser(routes(), state.clone()).merge(PolicyRouter::api(api, state));
#         Ok((app, router))
#     }
# }
# use onrush::prelude::*;
# #[::tokio::main]
# async fn main() {
let state = onrush_test::app_state()
    .config(|c| c.environment = Environment::Production)
    .build()
    .await;
# let _ = state;
# }
```

`unique_temp_dir(tag)` returns a path that is unique for each *call*, not only for each process.
Two tests in the same binary, or two runs of the same test, never use the same storage or templates directory.
It does not create the directory, so a test that asserts on a missing path still works:

```rust
# fn main() {
let dir = onrush_test::unique_temp_dir("uploads");
std::fs::create_dir_all(&dir).unwrap();
# std::fs::remove_dir_all(&dir).unwrap();
# }
```

`unique_temp_dir` leaves the directory behind. When the test fails before its cleanup line, the directory stays in `/tmp`. Use `ScratchDir` for a path that must go away. It names the path like `unique_temp_dir`. It removes the path when it drops, also when the test panics. It removes a directory with its files, or a file and the `-wal`, `-shm` and `-journal` files of SQLite:

```rust
# fn main() {
// A directory: created now, removed at the end of the test.
let dir = onrush_test::ScratchDir::create("uploads").unwrap();
std::fs::write(dir.join("a.txt"), "x").unwrap();

// A database file: nothing is created. SQLite creates the file.
let db = onrush_test::ScratchDir::file("orm-test", "sqlite");
let url = format!("sqlite:{}", db.display());
# let _ = url;
# }
```

Keep the guard alive while the test uses the path. A `static` never drops its value. For a fixture that a `OnceLock` holds for the whole process, call `remove_at_exit()`. It returns the path and removes it when the test process exits. Each process gets its own path, so `cargo nextest` (one process for each test) leaves nothing behind either:

```rust
# fn main() {
use std::path::PathBuf;
use std::sync::OnceLock;

fn templates() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = onrush_test::ScratchDir::create("my-templates").unwrap().remove_at_exit();
        std::fs::write(dir.join("page.html"), "<p>{{ body }}</p>").unwrap();
        dir
    })
}
# assert!(templates().join("page.html").exists());
# }
```

## Parallel requests

`TestClient` is `Clone`, and a request takes `&self`. A clone is the **same browser**: it shares the cookie jar and the CSRF token. A login in one handle shows in all of them. Use clones to send requests from several tasks at once, for example to test a race between two writers:

```rust,ignore
let a = client.clone();
let b = client.clone();
let (first, second) = tokio::join!(
    async move { a.post_form("/orders/pay", &[("order", &id)]).await },
    async move { b.post_form("/orders/pay", &[("order", &id)]).await },
);
```

Parallel clones of a fresh client make one session: the first form submission fetches the CSRF token, and the others wait for it. A response that replaces the session (a login) replaces it for every clone. So log in before the tasks start.

The database is the same for every clone, and SQLite serializes the writers, so race-test a lock on PostgreSQL. For a second person, with a session of their own, use `new_browser()` (below): it has an empty jar.

## Several people, and roles

`client.new_browser()` is a second browser on the same app. It has the same router and database and an **empty cookie jar**. It is not a copy of `client`: it has no session and no login, so it is anonymous until you sign it in. (Before 0.34 it was called `fork`.)
`client.log_in_new(changeset)` creates a user row and signs the client in as that row. It returns the row.
The row is created as the system, so the changeset can `put` a `readonly` or `private` column such as the role or the password hash.
The login is primed. No password is checked.

```rust,ignore
// The app: `Repo::builder().claims_from::<User>(|u| Claims::roles(u.role.split_whitespace()))`.
let client = TestClient::from_final(router, state);
let manager = client.new_browser();
let cashier = client.new_browser();
manager.log_in_new(Changeset::<User>::new().put(User::EMAIL, "m@x.test").put(User::ROLE, "manager")).await;
let till = cashier.log_in_new(Changeset::<User>::new().put(User::EMAIL, "c@x.test").put(User::ROLE, "cashier")).await;

manager.get("/products/new").await.assert_ok();
cashier.get("/products/new").await.assert_status(403);

// Repo-level code needs an actor with its roles resolved: `Actor::user(id)` has none.
let actor = client.actor_of(till.id).await;
let order: Order = state.repo().as_actor(actor).run_collection(Order::ACTION_OPEN).await?;
```

Every request resolves the roles and the typed claims itself, so `log_in_new` needs no role argument.
A claim that the user row holds (a `shop_id` column that `claims_from` turns into `Claims::none().with(SHOP, id)`) is set the same way: `put` the column.
Use `client.actor_of(id)` only for code that runs below the router. It resolves the claims as well: `client.actor_of(id).await.claims_of(SHOP)`.
To test the real sign-up page, post the form and then `put` the role with `repo.update_with`.

## MCP with OAuth

An MCP endpoint behind `OAuth::builtin()` needs a bearer token.
The default `OAuth::builtin()` allows no dynamic client registration. The app enrolls its clients with `OAuth::client("pos-agent", [redirect])`, and the helper uses one of them:

```rust,ignore
let token = client
    .mcp_oauth(user.id)
    .client("pos-agent", "http://localhost:9999/callback")
    .scopes(["mcp:read", "mcp:write"])
    .token()
    .await;
```

`token()` runs the real flow of the built-in OAuth server against the in-memory router:

1. It sends `/authorize` with PKCE as a separate browser that is signed in as the user.
2. It approves the consent page, when the client needs one (a client that the app enrolls needs none).
3. It exchanges the code at `/token`.

`client.mcp_token(user_id, scopes)` is the short form for an app that allows dynamic registration. It reads the metadata of the server and registers a client, then runs the same steps. With the default `OAuth::builtin()` it panics, and the message names `mcp_oauth(..).client(..)`.

The helper mints nothing itself. The scopes, the audience, the redirect check and the PKCE check are the ones of production.
Your own client keeps its session.

```rust,ignore
let open = client.mcp_call(&token, "order_open", json!({})).await;
open.assert_ok();
let order = open.mcp_content(); // `structuredContent`, or the JSON in the first text block

client.mcp_rpc("/mcp", None, "tools/list", json!({})).await.assert_status(401);
```

`mcp_call` and `mcp_rpc` add the `_meta` and the standard headers of the protocol.
`mcp_rpc(path, token, method, params)` takes the mount path. `mcp_call` uses `/mcp`.
When a step of the flow fails, the helper panics with the response of that step.

## A database for each test

`onrush_test::test_config().await` is `Config::for_test()` for SQLite.
When `TEST_DATABASE_URL` is a `postgres://` URL, it makes a new database `onrush_test_<uuid>` on that server instead.
The role of the URL needs the right to `CREATE DATABASE`. Each test has its own database, so the tests run in parallel.
The config keeps a `TestDatabase` guard, so onrush drops the database when the app of the test drops.
A killed test run leaves its databases. The first test of each test process drops the `onrush_test_<32 hex>` databases that are more than ten minutes old. It does not touch a database with another name.
A test that runs for more than ten minutes can lose its database when another test process starts on the same server.

```sh
TEST_DATABASE_URL=postgres://postgres:password@localhost:5432/postgres cargo test --features postgres
```

`rush new --database postgres` writes `tests/common/mod.rs` with `onrush_test::postgres_test_config()`. That call fails with directions when the variable is unset.
`TestDatabase::create(url)` gives you the guard directly (`db.config()`, `db.url()`), for a test that has no app.

## The clock of the app

The framework reads one clock, `Config::clock()` (also `state.clock()`, `conn.clock()`, `repo.clock()`, `ctx.clock()` in a job, an action, a live view or an MCP tool). Each of these has `now()` (Unix seconds), `clock()`, `time_zone()` and `today()` with the same types (a repo has no `today()`) (see [The time of the app on every edge](deployment-configuration.md#the-time-of-the-app-on-every-edge)). These read it:

- the managed columns: `created_at`, `updated_at` and the `soft_delete` marker, also in bulk writes;
- the `at` of every audit row;
- `state.today()`, `conn.today()`, `ctx.today()` (a job, an action or an MCP tool) and `socket.today()`;
- the job schedule: `enqueue` and `enqueue_in` (also in a transaction), retry back-off, promotion, claims and `JobRunner::periodic_schedules()`.

`Config::for_test()` has a clock that tests can set. It follows the system clock until you move it. Then it stays where you put it.

```rust,ignore
let (app, router) = my_app::build_app(Config::for_test()).await?;
let state = app.state().clone();
let client = TestClient::from_final(app.final_router(router).await?, state);

client.set_time(yesterday_noon);           // freeze the clock of the app
client.post_form("/sales", &[("total", "10.00")]).await.assert_status(303);
client.advance(86_400);                    // move it one day on
let yesterday = client.state().today().previous()?.range();
// ... a report over `yesterday` now finds the sale
```

`client.state()` gives the `AppState` of the client. `client.clock()`, `client.set_time(epoch_secs)` and `client.advance(secs)` act on the clock of the app. Set the clock before the first write that you want to back-date. A `Config` that you build yourself can carry a clone: `Config::for_test().with_clock(clock.clone())`.

Two more things follow the clock of the app. A cron schedule reads it, so `client.set_time(..)` moves the next tick (the zone of a `Schedule::cron` is the zone of the app: see [The zone of a cron expression](jobs.md#the-zone-of-a-cron-expression)). An invitation is a row, so its `expires_at`, `accepted_at` and `revoked_at` read it too: A `client.advance(..)` past `auth::INVITE_TTL` (7 days) expires an invitation that you sent. The signed link of the invitation keeps the system clock, like every signed token.

These keep the **system clock** on purpose, because a test clock that moves back must not make an expired credential valid: sessions, signed tokens (password reset, email confirmation, API and MCP tokens), upload grants, rate limits and idempotency keys. To test an expired token, sign one with a past `exp`.

A production config refuses a clock that tests can set: `Config::validate` fails. `Config::from_env` always uses the system clock. `Clock::set` and `Clock::advance` panic on the system clock.

`testing::drain` ignores `scheduled_at`. To test a delay, check `recent_active` after you set the clock.

## Periodic jobs

`testing::drain` ignores periodic schedules, and `periodic_schedules()` lists only runners that are running.
To assert that the app schedules a job, ask the runner. It does not need to start.

```rust,ignore
let schedules = my_app::job_runner(&app).periodic_schedules();
assert!(schedules.iter().any(|s| s.job == "inventory_sync" && s.schedule == "every 900s"));
```

## Other layers

- **Mailers.** `MemoryAdapter` of `onrush-mailer` records sent mail for assertions. See [Mailers](mailers.md).
- **Configuration.** `Config::for_test()` is the one switch: test environment, in-memory database, dev secret. `app_state()` above applies it for you.
- **Worked example.** The test module of `examples/blog/src/lib.rs` uses this harness (`build_app`, `final_router`, `TestClient::from_final`).
  It tests pages, CRUD with CSRF round trips, `_method` delete, static caching, the JSON API, MCP tools, live views driven by `LiveSession`, and one cloned `TestClient` that shares a login across parallel tasks. Its assertions read `visible_text()` and `created_id()`.

## Testing in a browser

A generated app includes an optional Chromium test. It starts the same router and
isolated test database as the other web tests. With Node installed, run

```sh
npm install --save-dev playwright
npx playwright install chromium
cargo test --test web browser_home -- --ignored
```

Edit `tests/browser.mjs` as the home page changes. The test visits the app,
checks the response and visible heading, and fails on uncaught page errors.
Set `CHROMIUM_EXECUTABLE` to use an existing compatible Chromium binary.
Regular `cargo test` skips this check and requires no browser or Node installation.

Existing apps can use the same helper with their own browser runner.

```rust,ignore
let server = onrush_test::BrowserServer::start(common::test_config().await, my_app::build_app).await?;
let mut command = tokio::process::Command::new("node");
command.arg("tests/browser.mjs");
let result = server.run(command, std::time::Duration::from_secs(60)).await;
server.shutdown().await?;
result?;
```

The runner reads `ONRUSH_TEST_URL` from its own environment. Each server binds a
different loopback port before building the app. The configured host matches the
browser origin for WebSockets. For an existing router, `client.serve_browser().await?`
shares the client's router and app state but cannot change its origin. The browser
has a fresh cookie jar, so sign in through the page. A helper using
`TestClient::from_final` exercises the final router without starting background
services. Use `server.url()` for an in-process driver. Dropping the server signals
shutdown, and `shutdown().await` also waits for open connections to drain.

## Several sessions in one scenario

Create `let mut scene = onrush_test::Scenario::new(client);` and call
`let [owner, tablet] = scene.browsers(["owner", "tablet"]);`.
Each new name starts with an empty cookie jar on the same app.
`scene.browser("owner")` reopens the owner's existing session.
Use `owner.page("/reports").await` to read a 200 response or
`owner.submit_redirect("/reports", &fields).await` to submit a form and get the 303 location.
Use the regular response methods for expected failures.
