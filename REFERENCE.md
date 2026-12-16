# Onrush reference

[Quick start](README.md) · [Getting started](docs/src/getting-started.md) · [Beta status](README.md#beta-status)

Naming, in one line: the framework and its crates are **onrush** (`onrush`, `onrush-orm`, …) and the app type is `Onrush`. The short name `rush` stays in the CLI binary (`rush new`), the derive attribute (`#[rush(...)]`), the client attributes (`rush-click`, `data-rush-*`) and the env vars (`RUSH_ENV`, `RUSH_HOST`).

onrush is not on crates.io yet. Depend on it from git, pinned to a release tag:

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0" }
tokio = { version = "1", features = ["full"] }

[dev-dependencies]
onrush-test = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0" }
```

```rust
use onrush::prelude::*;

// One attribute wires the model into the form-driven CRUD of onrush. The `#[rush(...)]`
// constraints are the single source of truth. They generate the validating changeset,
// the introspectable schema (an API or UI sees the same rules that the server enforces)
// and the typed field handles (`Post::TITLE`) for the query builder. The derive also
// provides `Debug` + `Serialize` (with `#[rush(private)]` fields redacted), so do not
// derive those. `#[onrush::resource]` is short for `#[derive(Clone, toasty::Model, Resource)]`.
// The key is written out here, so the model reads like its table. If you omit the key (a
// shortcut), the macro inserts exactly this `#[key] #[auto] id: Uuid` as the first field.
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
async fn main() -> Result<()> {
    let config = Config::from_env()?;
    // `register_all()` registers every `#[derive(Resource)]` model in the binary.
    let repo = Repo::builder().register_all().connect(&config.database_url).await?;
    repo.sync_schema().await?;   // tables from the models; verified for each table at boot

    let app = Onrush::new(config, repo);
    let router = Router::new().route("/", get(|| async { "Hello from onrush!" }));
    app.serve(router).await      // one Result: `?` works in handlers and in main
}
```

## Why onrush

- **Declarative resources (Ash-flavored).** Describe an entity once. You get the actions `create`, `fetch`, `list`, `update` and `destroy`. They flow through a **changeset** (cast, validate, persist). Forms can render the per-field errors inline.
  - The compiler **checks constraints**. These are compile errors with a fix in the message: `#[rush(min = 3)]` on a `String`, `min_length` on an integer, `required` on a bare `bool`, and `skip` on a non-nullable column.
- **One `Result`, one `Error`.** The prelude's `Result<T>` is `Result<T, onrush_core::Error>`, and `Error: IntoResponse`. Handlers return `Result<Response>`. `main` returns `Result<()>`. `?` works in both. Errors render as a styled HTML page or a JSON envelope. onrush negotiates the format for each request.
- **A typed data layer.** The derive emits field handles (`Post::TITLE`, `Post::PUBLISHED`). `repo.query::<Post>()` builds filtered, ordered and paginated queries from them. onrush pushes the queries down to SQL. The compiler enforces that operations fit the type (`Post::VIEWS.like("x%")` does not compile).
- **Verified paths.** `routes!` declares your route table once, for example `get "/posts/{id}" => show;` and `resources "/posts" => PostsController;`.
  - It expands into a `path!` macro with one arm for each declared pattern. So `path!("/post/{id}", id)` is a **compile error** ("did you mean `/posts/{id}`?"), not a link to a 404.
  - The same table backs a `path()` template global. It also backs an offline linter (`rush routes --check-templates`). They catch the same mistake in `templates/**`.
  - Phoenix has `~p"/orders/#{id}"`. This is the same feature for an imperative router.
- **Safe by default.**
  - Templates autoescape every interpolated value, so HTML is escaped by default.
  - Sessions are signed (HMAC-SHA256) and tamper-evident.
  - CSRF protection is a single middleware. HTML forms reach `PUT`, `PATCH` and `DELETE` through a `_method` field that `RouterExt::resources` dispatches.
  - Mass-assignment uses an allowlist.
  - The redaction of `#[rush(private)]` is *structural*. The derive owns `Serialize` (it omits private fields) and `Debug` (it prints `[redacted]`). So a secret cannot leak through a JSON response or a log line.
  - Internal errors never leak to clients.
- **Reactivity without JavaScript.** `onrush-live` is a layer in the style of Phoenix LiveView. It gives stateful, server-rendered views over a WebSocket.
  - The views have an async `mount` that carries params, tamper-proof mount params, and a server-rendered first paint.
  - The client reconnects with backoff and keeps idle proxies alive. It **morphs** the DOM, so focus and cursor survive a re-render. [htmx] is wired in for request-shaped cases.
  - Views follow the database too. Every committed write publishes a row-free **change notice** (after the outermost commit). A view re-reads through the scope of its actor.
  - Derived pages opt in with `derived Post { live; }` and refresh themselves for each viewer.
  - A busy view gets one merged notice for each burst, not one for each write.
- **Relations that clean up.** Declare both sides of a relation (`belongs_to` and `has_many`). Then `destroy` and `purge` cascade to the children in one transaction. The bulk deletes (`destroy_all`, `purge_all`) cascade too. A soft delete does not cascade.
- **[Many-to-many relationships](docs/src/relationships.md#many-to-many).** Use `#[many_to_many(through = PostTag)]` to load and filter tags. Use `repo.sync(&post, Post::TAGS, ids)` to replace the links in one transaction. Run `cargo run -p blog --example post_tags` for an example with extra data on each link.
- **[Relationship forms](docs/src/relationships.md#save-a-form-together).** Save an invoice and its lines with `create_nested` or `update_nested`. Edit links with `update_linked`. Use `preload_many` to load collections and `group_related` for counts, sums and averages. Rank parents with `order_by_count` or `order_by_sum`. Run `cargo run -p blog --example invoice_form` for a working example.
- **A writable admin.** `admin_resource::<R>("/admin/x")` mounts the derived engine with forms for create, edit and typed actions. It is dev-gated by default. Every read and write runs as an explicit actor, never `System`. A CSRF `POST` to `/_actor` switches the actor with a picker. See [Admin](docs/src/admin.md).
- **Testing is first-class.** The `TestClient` of `onrush-test` drives your real router in memory, as a browser does. It has a cookie jar, automatic CSRF tokens, `_method` form submissions and chainable assertions. The assertions fail with the actual response. `visible_text()` reads the words of a page, `created_id()` reads the id that a request made, and a clone of the client is the same browser.
- **Jobs in your time zone.** `Schedule::cron("0 2 * * *")` is 02:00 on the wall clock of `RUSH_TIME_ZONE`, in winter and in summer. `Schedule::cron_utc(..)` reads UTC. A test moves the clock of the app with `client.set_time(..)`.
- **Made for the inner loop.**
  - onrush writes a request log line for each request.
  - A dev error page shows the real error in development (never in production).
  - Boot diagnostics are loud. Schema drift fails at boot with a named error. `sqlite://app.db` (the spelling that silently loses data) is normalized with a warning.
  - An unregistered model tells you the exact `.register::<…>()` line. A route outside the session pipeline warns with the exact `PolicyRouter` line to add.
- **Built for agents and humans.** The schema comes from your models. The migrations come from the models too: `rush db diff` writes reviewed SQL. `migrate` holds a lock, so several replicas can run it at boot. The `db` commands connect like the app and need no cookie secret.
  - `rush new` scaffolds a tested, agent-ready app (`AGENTS.md`, `.mcp.json`, a dev-mounted introspection MCP).
  - `rush gen resource` emits a compiling model and CRUD tests. It mounts the built-in pages (`resources "/posts" => derived Post;`, with no controller to write). It also wires the import and the `routes!` entry. It prints them only when an anchor is missing.
  - The conventions are in [`AGENTS.md`](AGENTS.md). Point your coding agent at it.

## The crates

| Crate        | Role                                                    | Inspiration      |
|--------------|---------------------------------------------------------|------------------|
| `onrush-core`  | errors, config, environment, logging                    | —                |
| `onrush-orm`   | resources, changesets, repo, query builder (on Toasty)  | Ash / Ecto       |
| `onrush-macros`| `#[derive(Resource)]`, `#[memoize]` — validations, typed fields, compile-time checks | Ash / Spark |
| `onrush-view`  | escaped HTML, layouts, forms, htmx helpers              | Phoenix.HTML     |
| `onrush-web`   | router, controllers, sessions, CSRF, flash, authz, per-request memoization | Phoenix |
| `onrush-live`  | server-rendered reactive views over WebSockets          | Phoenix LiveView |
| `onrush-pubsub`| in-process topic broadcast hub                          | Phoenix.PubSub   |
| `onrush-test`  | browser-grade request testing (cookies, CSRF, assertions) | Phoenix.ConnTest |
| `onrush-cli`   | the `rush` command: `new`, `gen resource/auth`, `db diff/migrate`, `routes` | mix / phx.gen |
| `onrush`       | umbrella crate re-exporting everything                  | —                |
| `onrush-json`  | *extension*: JSON CRUD, typed and collection actions, nested mounts and OpenAPI, generated from a resource | AshJsonApi |
| `onrush-mcp`   | *extension*: MCP servers — `Mcp::resource::<R>()` turns a resource into tools; hand-written tools, resources, prompts, OAuth | AshAi |
| `onrush-auth`  | *extension*: password auth router (open, closed or invite-only registration) + 2FA/passkey routes (`auth::routes`, `mfa_routes`) + `rush gen auth`| AshAuthentication|
| `onrush-mailer`| *extension*: email builder + pluggable transport adapters | Swoosh           |
| `onrush-jobs`  | *extension*: database-backed background jobs (queues, retries) | Oban        |
| `onrush-introspect`| *extension*: framework-introspection MCP (schemas, routes, logs, metrics, read-only SQL) | Tidewave |
| `onrush-admin` | *extension*: writable, dev-gated HTML admin of a resource; acts as an explicit actor, with an actor picker | Ash Admin   |
| `onrush-i18n`  | *extension*: Fluent translations, locale negotiation    | —                |
| `onrush-channels` | JSON-over-WebSocket channels on pub/sub (always included, `onrush::channels`) | Phoenix.Channel |
| `onrush-presence` | distributed "who is online" tracking (always included, `onrush::presence`) | Phoenix.Presence |
| `onrush-cluster` | *experimental extension*: multi-node pub/sub over iroh              | Phoenix.PubSub (clustered) |
| `onrush-storage-cloud` | *experimental extension*: S3 / GCS / Azure adapters for `Storage` | —              |
| `onrush-webmcp` | *experimental extension*: server-side WebMCP (browser-exposed tools) | —                |

## Try three generated apps

Run `just try-apps` from this checkout to test a draft queue, a monitoring
dashboard and room bookings on SQLite. The [examples](examples/starter-apps)
show the code each app adds and how to keep a copy. For a database rule like
one booking per room and slot, `room:string 'slot:int{required,unique(scope=room)}'`
generates `#[unique(room, slot)]`.

## Internal models and custom forms

A workflow can write a table without exposing it through CRUD pages. Generate the model and a separate form for the input you need.

```sh
rush gen resource AuditEntry --model-only 'staff_id:int?{readonly}' event:string
rush gen form PeriodForm month:month 'scores:int[]'
```

The first command registers a model with a nullable integer. The second generates a form with a `BusinessMonth` and repeated scores. Use `Params::from_pairs` to build the same inputs in a test. See the [editor tutorial](docs/src/tutorial/editor-review.md).

## Derived pages, nested resources, actions

Most resources need no controller. `routes!` mounts the seven RESTful routes with default pages from the framework. The pages have forms, validation re-render, flash and `can` controls that follow the actor.
A resource can mark its foreign key `#[rush(parent)]`. Then it nests under its parent, and the id of the parent is never a form field:

```rust
onrush::routes! {
    resources "/posts" => derived Post {
        actions publish, collection draft;       // POST /posts/{id}/publish, POST /posts/draft
        resources "/comments" => derived Comment;  // /posts/{post_id}/comments[/new|/{id}[/edit]]
    };
}
// The show page of a post prints a table of its comments (the first rows of their index, read as
// the viewer). On an `#[rush(audited)]` resource it also prints a History for an editor.

#[onrush::resource]
struct Comment {
    #[key] #[auto] id: Uuid,
    #[rush(required, max_length = 500)] body: String,
    #[rush(parent)] #[index] post_id: Uuid,     // stamped from the URL; implies `readonly`
    #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
}

#[onrush::actions]
impl Post {
    /// Publish a draft (a member action: it runs on one row).
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> { Ok(Changeset::new().put(Post::PUBLISHED, true)) }

    /// Start a draft (a collection action: no receiver, it creates one row).
    #[action]
    fn draft() -> Result<Changeset<Self>> {
        // `title` and `body` are `required`: the row of a collection action must be valid when onrush creates it.
        Ok(Changeset::new().put(Post::TITLE, "Untitled").put(Post::BODY, "Write here."))
    }
}
```

The same `#[action]` fns are served on all three edges:
- Derived HTML buttons.
- JSON: `POST /api/posts/{id}/publish`, and `POST /api/posts/draft` that answers `201` with a `Location`.
- MCP tools: `post_publish` takes an `id`, and `post_draft` takes none.

Declare `#[action(edges(none))]` for an action that only Rust code runs: no edge projects it. Declare `#[action(prepare = f)]` to run slow work, such as a password hash, before the transaction opens.

Mark a member action `#[action(many)]`. Then it also runs over selected ids, all or nothing (`repo.as_actor(a).run_many(Post::ACTION_PUBLISH, &ids)`, at most 100). The `many` edges are:
- checkboxes on the derived index (list the action as `actions many publish` in `routes!`);
- `POST /api/posts/publish` with `{"ids": [..]}`;
- an MCP tool `post_publish_many`.

onrush authorizes each id as if it ran alone.

The data layer enforces the parent rule, not each edge. An actor reaches a `#[rush(parent)]` child only through `repo.as_actor(actor).under::<Post>(post_id).await?`.
- onrush reads the parent under the actor's own scope. A hidden parent is a `404`.
- Every read and every by-key write on the handle carries the key of the parent.
- So the HTML pages, `JsonApi::resource::<Comment>("/api/posts/{post_id}/comments")`, `Mcp::resource::<Comment>()` and a hand-written controller (`conn.under::<Post>()`) cannot disagree.
- A call that skips `under` fails loudly. It does not read unscoped.

`rush gen resource Comment body:text post:references --nested` writes the `Comment` half: the model, its nested `routes!` line and the tests. You write the actions.
See [Relationships](docs/src/relationships.md#parent-scoped-resources-rushparent).

## A RESTful controller

To own the handlers (an upload route, a bespoke flow), write a `Controller`:

```rust
struct PostsController;

impl Controller for PostsController {
    fn base_path() -> &'static str { "/posts" }

    // Every action takes one `Conn`. It holds the unpacked request (state, session,
    // path segments, params, uploads) and the response helpers.
    async fn index(conn: Conn) -> Result<Response> {
        let posts = conn.repo().list::<Post>().await?;
        // Pages are HTML files under `templates/`. `posts_index.html` loops over the rows.
        let rows: Vec<_> = posts.iter().map(|p| context! { title => p.title }).collect();
        Ok(conn.render("posts_index.html", context! { posts => rows }))
    }

    async fn create(conn: Conn) -> Result<Response> {
        match conn.repo().create::<Post>(conn.input()).await {
            Ok(post) => Ok(conn
                .flash(Flash::Success, "Post created!")
                .redirect(&path!("/posts/{id}", post.id))),
            // A validation failure re-renders the form. `form_for::<Post>` derives the
            // fields from the writable columns. It adds the CSRF token of this request.
            // `.errors(&errors)` keeps the input of the user and shows the errors of each
            // field inline. The form is escaped HTML (`SafeHtml`): print it in the
            // template with plain `{{ form }}`.
            Err(Error::Validation(errors)) => {
                let form = conn.form_for::<Post>("/posts").errors(&errors);
                // `render_invalid` is `render` with a 422, so htmx swaps the errors in.
                Ok(conn.render_invalid("posts_form.html", context! { title => "New post", form => form }))
            }
            // One Result everywhere: any other error bubbles out unchanged.
            Err(other) => Err(other),
        }
    }

    async fn destroy(conn: Conn) -> Result<Response> {
        conn.repo().destroy::<Post>(conn.id_for::<Post>()?).await?;
        Ok(conn.flash(Flash::Success, "Post deleted.").redirect("/posts"))
    }
}

// The route table of the app is declared once, near the top of the crate. It feeds the
// router, the compile-checked `path!` macro, the `path()` template global and the
// linter, all from this one line:
onrush::routes! {
    resources "/posts" => PostsController;
}

// Mount all seven RESTful routes inside the browser pipeline (sessions + CSRF).
// `PolicyRouter::browser` installs the pipeline and certifies the route group for
// strict mode (`RUSH_STRICT_PIPELINE=1`):
let router = PolicyRouter::browser(routes(), app.state().clone());
```

Use `resources "/posts" => PostsController;`. It delegates to `RouterExt::resources`, which maps the conventional verbs: `GET/POST /posts`, `GET /posts/{id}`, `GET /posts/{id}/edit` and `PUT/PATCH/DELETE /posts/{id}` (the `{id}` syntax of axum 0.8).
HTML forms reach `PUT`, `PATCH` and `DELETE` through a `_method` field.
See [Verified paths](crates/onrush-web/docs/controllers-routing.md#verified-paths) for the full `routes!`/`path!`/`path()` story.

## Queries: typed fields, pushed to SQL

`#[derive(Resource)]` emits a typed handle for each column. The handles feed the query builder, `find_by`, the `Changeset` methods and `errors.get`. Use them wherever a stringly-typed name went before:

```rust
let recent: Vec<Post> = state.repo()
    .query::<Post>()
    .filter(Post::PUBLISHED.eq(true))      // eq/ne on every scalar field
    .filter(Post::TITLE.like("Rust%"))     // like on text; gt/ge/lt/le on numbers
    .order_by(Post::ID, SortDir::Desc)
    .limit(20)
    .all()
    .await?;

let user = repo.find_by(User::EMAIL, &email).await?;  // unique columns
```

Filters combine with AND by default. Toasty compiles them to SQL. There is deliberately no in-memory fallback, so nothing silently degrades into a table scan.
These operations are in the op set, and onrush pushes them to SQL:
- `OR` (`Filter::or` / `any_of` / `all_of`);
- `IN` / `NOT IN` (`Post::VIEWS.is_in([..])` / `.is_not_in([..])`);
- `IS NULL` (`is_null` / `is_not_null`);
- relation predicates (`Post::COMMENTS.any(..)` / `.none(..)`);
- aggregates (`count` / `sum` / `avg` / `min` / `max`, and `group_count` / `group_sum` / `group_avg` / `group_min` / `group_max` by one column).

These are out: arbitrary joins, free-form `NOT`, and subqueries beyond relation predicates. For those, `repo.db()` gives you the full typed query API of Toasty.

**Pagination** is one call on the same builder. It runs a `COUNT` plus a windowed `SELECT`:

```rust
let page = state.repo().query::<Post>()
    .filter(Post::PUBLISHED.eq(true))
    .order_by(Post::ID, SortDir::Desc)
    .paginate(1, 20)            // page (1-based), per_page
    .await?;
// page.items, page.total, page.total_pages(), page.has_next(), page.next_page() …
// serializes as { "items": [...], "meta": { page, per_page, total, total_pages, … } }
```

## Lifecycle columns: timestamps and soft deletes

Mark a column and the derive manages it. The server stamps it, you cannot mass-assign it, and you can still query it:

```rust
#[onrush::resource]
struct Post {
    #[key] #[auto] id: Uuid,
    #[rush(required)] title: String,
    #[rush(created_at)] created_at: i64,   // stamped once, on create
    #[rush(updated_at)] updated_at: i64,   // stamped on every write
    #[rush(soft_delete)] deleted_at: Option<i64>,  // destroy hides instead of deleting
}
```

With `#[rush(soft_delete)]`, `repo.destroy::<Post>(id)` stamps `deleted_at`.
- Every default read skips hidden rows: `fetch`, `list`, `count`, `find_by`, `query`, aggregates and actor-scoped reads.
- `repo.restore::<Post>(id)` brings one row back.
- `repo.purge::<Post>(id)` hard-deletes.
- `query().with_trashed()` includes the hidden rows again. `with_trashed()` on a `Repo`, a transaction or an actor handle also fetches and writes one on purpose (`update_with`; the row stays hidden).
- A soft `destroy` skips the "still used by" `409`. Only `purge` keeps it.

## A live view

```rust
#[derive(Default)]
struct Counter { count: i64 }

#[async_trait]
impl LiveView for Counter {
    // `mount` is async and receives the mount params of this instance. It is the
    // sanctioned place to load initial state and to subscribe to pub/sub topics.
    async fn mount(&mut self, params: &Value, _socket: &mut Socket) {
        self.count = params.get("start").and_then(Value::as_i64).unwrap_or(0);
    }

    async fn handle_event(&mut self, event: &str, _payload: &Value, _socket: &mut Socket) -> EventResult {
        match event {
            "inc" => self.count += 1,
            "dec" => self.count -= 1,
            _ => return EventResult::Unhandled, // typos surface: onrush logs them and shows a dev error badge
        }
        EventResult::Handled
    }

    // `render` returns a `String` of HTML. Render an autoescaping template.
    // `counter.html` holds the two buttons and `{{ count }}`.
    fn render(&self) -> String {
        self.render_template("counter.html", context! { count => self.count })
    }
}
```

Register it and mount the routes:

```rust
let live = LiveRegistry::new().register::<Counter>("counter");
let router = PolicyRouter::browser(
    Router::new().merge(onrush::live::server::routes(live)),
    app.state().clone(),
);
```

Then call `live_container(&session, "counter", &json!({"start": 10}))` from a handler, and print the result in a template.
Or use `live_render(&registry, &session, "counter", &params).await?`. It also runs the async `mount` of the view on the server. So the HTTP response carries the real initial HTML, with no blank first paint.
onrush **grants the mount params to the signed session** when it renders them. So a client cannot tamper a `{"post_id": 42}` widget into someone else's `{"post_id": 7}`.

`render` returns a `String`. onrush pushes the HTML of a live view to every subscribed client. So you must escape interpolated user data. Render through an autoescaping template (`render_template`). If you use `format!`, pass each value through `escape_html`.
The client script in the default layout does these things:
- It reconnects with backoff after any drop.
- It keeps the connection alive through idle proxies.
- It morphs renders into the DOM (focus and cursor survive).

In templates, these attributes control events:
- `rush-click`, `rush-input` and `rush-submit` send events.
- `rush-debounce="300"` batches keystrokes.
- `rush-value-*` attributes ride along in the event payload (`rush-value-id="42"` gives `payload["id"]`).

Views can call `socket.redirect("/done")`. Unknown events show up in the browser console in dev.

A view can also follow the data. `socket.subscribe_changes::<Post>()` delivers a notice after any committed write to `Post`. The notice has ids, kind and changed columns. It never has row data or the actor.
The view re-reads through `socket.actor_repo()`. So what it renders is exactly what its user may read. Bulk writes and cascade deletes name their rows.
`socket.subscribe_child_changes::<Comment>(post_id)` follows the children of a parent. On a cluster, a commit is one envelope. Delivery is at most once. See "Live data" in the guide.

See `examples/blog` for a real one: per-post reaction counters that every viewer shares over PubSub.

## Testing

`onrush-test` drives the real router entirely in memory, with pipelines, sessions and CSRF:

```rust
use onrush_test::TestClient;

#[tokio::test]
async fn full_post_lifecycle() {
    let repo = Repo::builder().register_all().connect("sqlite::memory:").await.unwrap();
    repo.sync_schema().await.unwrap();
    // This is the same `Onrush` builder that `main` uses. `startup()` applies the
    // boot-time wiring (assets, templates dir, env hooks, `.boot(...)` steps) and runs
    // the preflights. So the test boots exactly like the served app. Real apps call
    // their own `build_app` here instead (it returns `(Onrush, PolicyRouter)`).
    let app = Onrush::new(Config::for_test(), repo).templates("templates").startup().await.unwrap();
    let state = app.state().clone();
    // `final_router` adds the CSP, the body limit and the error stack that `serve`
    // applies. `from_final` takes that finished router.
    let router = app.final_router(PolicyRouter::browser(routes(), state.clone())).await.unwrap();
    let client = TestClient::from_final(router, state);

    // The client establishes the session, scrapes the CSRF token and encodes the form.
    let resp = client.post_form("/posts", &[("title", "Hello"), ("body", "world")]).await;
    resp.assert_status(303);

    client.follow_redirect(&resp).await
        .assert_ok()
        .assert_text_contains("Hello");

    // `submit` uses the `_method` override convention, like the rendered delete form.
    client.submit("delete", resp.redirect_target().unwrap(), &[]).await
        .assert_redirect("/posts");
}
```

Assertions are chainable. They panic with the method, the path, the status and an excerpt of the body. So a failing test tells you what the server said.
`resp.visible_text()` is the text that a reader sees (no tags, no `<script>`, entities decoded). `resp.created_id::<Uuid>()` is the id that a JSON body or a redirect names. `client.clone()` is the same browser (one cookie jar), so `tokio::spawn` can share it. `client.new_browser()` is a second person.
`post_json` covers `api_pipeline` endpoints. It sends `X-CSRF-Token` only when a session cookie is present, as the pipeline does.
`rush new` scaffolds `tests/web.rs` on this harness from day one.

## Templating

Pages are **HTML files** under `templates/`. [minijinja](https://docs.rs/minijinja) (runtime Jinja2) renders them. Every interpolated value is autoescaped. The `| safe` filter is the one explicit opt-out. Templates hot-reload in dev:

```jinja
{% extends "onrush:layout" %}
{% block content %}
<h1>Hello, {{ name }}!</h1>
{% endblock %}
```

```rust
async fn greet(session: Session) -> Result<Response> {
    Ok(page_template(&session, "greeting.html", context! { name => "onrush" }))
}
```

`page_template` wraps the page in the layout of onrush (with the flash and the CSRF token of the session). `layout_template` does the same without a session, for static pages. `render_template` renders a bare template with no layout.
The [expense form example](examples/blog/examples/expense_rows.rs) adds a row after a gap with `next_row_index`. On a validation error, `conn.invalid_fragment` updates the message and leaves the user's inputs in place. Run it with `cargo run -p blog --example expense_rows`.

The form and htmx helpers return `SafeHtml`. Print it with a plain `{{ form }}` (no `| safe`). `LiveView::render` returns a `String`. There is one engine, end to end.
See `examples/blog` for a complete, runnable app.

## Extensions (capability from a resource)

As in Elixir's Ash, an onrush `Resource` is **introspectable**. It exposes a `ResourceSchema`: its writable attributes with types and **constraints**, and its **actions**. So *extension crates* can generate behavior from it generically.
The `#[rush(...)]` constraints feed both the changeset and the schema. So an API or UI sees exactly the rules that the server enforces. Add a dependency and you get a capability:

```rust
use onrush::prelude::*;
use onrush::web::axum::Extension;
use onrush::web::authz;
use onrush::json::{JsonApi, JsonResources};   // the onrush-json extension crate

let api: Router<AppState> = Router::new()
    .merge(JsonApi::new().resource::<Post>("/api/posts").into_router()) // full JSON CRUD + GET /api/posts/schema
    .json_schema_index("/api/_schema")      // discovery: every registered resource
    .layer(Extension(authz::shared(AllowAll))); // REQUIRED for a resource that is not actor-aware
// Mount the group inside the API pipeline (session, JSON errors, CSRF when a cookie is present):
let router = PolicyRouter::api(api, app.state().clone());
```

Both generated APIs (JSON and MCP) are **secure by default**. The data endpoints deny every request unless you install a `onrush_web::authz::Policy` as an `Extension`. Use `authz::AllowAll` for a public API. Or implement `Policy` to gate by session, user or row.

For the common case where users own their rows, prefer **actor authorization** to a hand-written `Policy`. Mark the owner column with `#[rush(actor)]` (for example `#[rush(actor)] author_id: Uuid`). The data layer does the rest:
- `repo.as_actor(actor)` stamps the owner on create.
- It scopes `list` and `fetch` to the actor's own rows.
- It lets only the owner update or destroy.

An actor-aware resource gates its own **CRUD** end-to-end. The JSON and MCP edges resolve the [`Actor`] from the session and skip the edge `Policy` for it. So these endpoints are the one case that needs no `Policy`. This is a per-resource exception to the deny-by-default rule above.
Typed actions (`#[onrush::actions]`) are covered too, member and collection alike.
The principal is an `Actor`: `Anonymous`, `User(id)`, or the trusted `System` (which bypasses policies for jobs and seeds, but not an `#[invariant]`, the data rule that binds every writer, also over sibling rows). This is the onrush version of the *actor* and the resource-owned policies of Ash. See [the authorization guide](docs/src/authorization-actors.md).

[`Actor`]: docs/src/authorization-actors.md

That one `JsonApi::resource` mount yields these endpoints:
- `GET/POST /api/posts`.
- `GET/PUT/PATCH/DELETE /api/posts/{id}`.
- One `POST` for each typed action (`/api/posts/{id}/publish`). An action can take a struct input (`#[derive(ActionInput)]`), and a `Secret` field is write-only. A collection action is `POST /api/posts/draft` and answers `201`. An `#[action(many)]` action also takes `{"ids": [..]}` at `POST /api/posts/publish`.
- A `/schema` endpoint.
- An OpenAPI document, when you add `.openapi("/api/openapi.json")` to the builder.

All of this is generic over the `Resource` trait. JSON writes flow through the **same changeset and validation** pipeline as HTML forms. A malformed or non-object body is a `400`. A validation failure is a `422`.
Resources also **self-register** for discovery, so `/api/_schema` lists every resource in the binary.
This is pure trait-driven generics, not codegen. Future extensions (an OpenAPI document, an admin UI) read the same introspection: fields, constraints, relationships, identities and actions. You declare them with `#[derive(Resource)]`. onrush reads direct relationships and identities from Toasty. A many-to-many field declares the path through the join resource.

Actions are also *executable*:
- `repo.as_actor(actor).run(Post::ACTION_PUBLISH, id)` runs a member action.
- `.run_collection(Post::ACTION_DRAFT)` runs a collection action.
- Every action, CRUD included, dispatches by name through `Actions::run_as` (the JSON and MCP edges call it).

The design and roadmap are in [ADR 0001](docs/design/0001-resource-schema-and-actions.md). See [`crates/onrush-json`](crates/onrush-json). `examples/blog` declares the actions `publish` (with `many`) and `draft`, and a `#[policy(read)]`, on `Post`.

**`Mcp::resource`** (in `onrush-mcp`) stands on that executable spec. It turns each resource action into an [MCP](https://modelcontextprotocol.io) tool that an LLM or agent can call.

```rust
use onrush::mcp::Mcp;

let mcp = Router::new()
    .merge(Mcp::new("app").resource::<Post>().routes("/mcp"))
    .layer(Extension(authz::shared(AllowAll))); // same Policy gate as the JSON API
// MCP has its own authentication, so it stays outside the browser pipeline (CSRF would
// reject every call). Certify the group:
let router = PolicyRouter::independently_authenticated(mcp);
```

One line gives an MCP endpoint (`server/discover`/`tools/list`/`tools/call`). It speaks MCP protocol revision `2026-07-28`, which is stateless: there is no `initialize` handshake, and every request declares its own protocol version in `params._meta`.
Each Post action is a tool:
- The input schema comes from the field constraints.
- A read-only hint comes from `mutating`.
- A call runs through the same changeset. A bad call is an MCP tool error, not a crash.

Add `.oauth(..)` to the same builder. Then the token user of a client is the actor on actor-aware resources, and a write tool needs the scope `mcp:write`. With the built-in Authorization Server and a `SessionRevocationVerifier` installed, `revoke_sessions` ends the tokens of that user too.
Typed actions are tools as well. A collection action is a tool without an `id`. `/mcp` in `examples/blog` serves `post_publish`, `post_publish_many` and `post_draft` (a tool without an `id`). The blog action `archive` takes a struct input (`#[derive(ActionInput)]`, a `reason`). It is on the HTML and JSON edges only.

## Introspection & observability

`Mcp::resource` exposes your *data*. **`onrush-introspect`** exposes the *application*. It is a [Tidewave](https://tidewave.ai)-style **framework-introspection MCP server**. An AI agent (or you, from an MCP client) can ask the running app what it looks like and what it does.
The tools are:
- `list_resources` and `describe_resource`;
- `list_routes`;
- `list_tables` (backend-aware: SQLite and Postgres);
- **read-only** `execute_sql` against the app's own database (rows come back as labeled `{column: value}` objects when the projection is explicit);
- `get_logs`, `get_metrics` and `app_info`.

```rust
use onrush::introspect::IntrospectServer;

let router = Router::new()
    .merge(IntrospectServer::new().routes("/_introspect/mcp")) // dev-gated by default
    .observability();                                          // GET /health + /metrics
```

It is **dev-gated**. `tools/call` refuses to run outside development, unless you opt in with `.allow_in_production()` (then protect the endpoint yourself). `execute_sql` rejects anything that is not a single read-only statement.
Booting any onrush app also turns on **observability for free**:
- Every response carries an `x-request-id`.
- onrush times requests into a Prometheus registry that it serves at `/metrics`.
- `/health` is a JSON liveness probe.
- An in-memory ring buffer keeps recent logs. The MCP can read it.

See `examples/blog`.

Both MCP endpoints are plain Streamable-HTTP servers. They speak protocol revision `2026-07-28`. By default they also answer the older `initialize` handshake (revision 2025-11-25 and earlier).
So a modern or a legacy MCP client can use them. This repo ships a project-scoped [`.mcp.json`](.mcp.json) that wires both (and `rush new` ships one in every scaffolded app). Or register them by hand:

```sh
claude mcp add --transport http onrush-introspect http://localhost:4321/_introspect/mcp
claude mcp add --transport http app                http://localhost:4321/mcp
```

**Honesty check for `.mcp.json` and `claude mcp add`:** they only name a transport and a URL. Nothing in that config format claims that a handshake happens.
Whether a connection works depends on the client, not on the config.
- onrush is dual-era by default. A client that does the old `initialize` handshake is served under the revision that it negotiates. A modern client works without a handshake.
- `modern_only()` turns off the legacy path. Then a client that does the old `initialize` handshake gets a clean `UnsupportedProtocolVersionError` that names the versions the server speaks. A client with no fall-forward mechanism can still show this diagnostic.

Ask your client *"what resources does this app define?"* or *"count published posts"*. It calls these tools directly. You can also drive the endpoint with `curl` (see [`docs/src/mcp.md`](docs/src/mcp.md)) or with a client library that speaks one of these protocol eras.
See [the docs](docs/src/introspection-observability.md#connect-from-an-mcp-client-claude-code) for scopes and auth headers.

The baseline is dependency-light (Prometheus scrape and `tracing` logs). For **OpenTelemetry** (OTLP span export and W3C distributed-trace propagation), turn on the opt-in `otel` feature:

```toml
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["otel"] }
```

Then set `OTEL_EXPORTER_OTLP_ENDPOINT` (and optionally `OTEL_SERVICE_NAME`). `tracing` spans then export over OTLP. The request middleware joins any inbound `traceparent` trace. With the feature off (the default), onrush compiles none of the OpenTelemetry crates.

## Alerts and datasets

Use [application alerts](docs/src/introspection-observability.md#notify-people-and-agents)
for CPU, memory growth, HTTP errors, slow requests or your own gauges.
Set a threshold or use a [rolling baseline](docs/src/introspection-observability.md#detect-changes-from-a-baseline).
Send a webhook on a sustained breach and on recovery. The development MCP
tool `get_metrics` shows active incidents and recent changes. Enable
`alert-history` and configure a [history file](docs/src/introspection-observability.md#keep-history-across-restarts)
to keep readings and incidents across restarts.

For [typed application events](docs/src/live-views-pubsub.md#typed-application-events),
register a callback with `app.subscribe(Notifier::new(...))`. Publish after
commit with `conn.pubsub().emit(event)`. Local events and alerts share bounded
retries. Use jobs for durable delivery.

Use one [dataset](docs/src/reports.md) for HTML, CSV, JSON, a read-only MCP
tool or an [operator dashboard](docs/src/reports.md#add-an-operator-view).
[Define the columns, filters and order once](docs/src/reports.md#share-a-filtered-query).
Use `Selection::page` for a browser and `Selection::load` for a bounded export.
Signed-in viewers can have their own dashboard. Only the role-gated view
includes service health and active incidents.
[Scheduled deliveries](docs/src/reports.md#schedule-a-delivery) use the job
queue with a webhook or a custom callback.

Try these synthetic examples from this checkout.

| Run with `cargo run --locked -p blog --example` | What it checks |
|---|---|
| `monitor` | Host status, latency and missing readings |
| `publishing` | Per-author drafts and a scheduled delivery to a local inbox |
| `purchasing` | A grouped query shared by the page, CSV, JSON and MCP |

Add `--features duckdb` for [embedded SQL](docs/src/reports.md#query-a-dataset-with-duckdb)
over the same columns. Use `duckdb-linked` with a precompiled library to skip
the C++ build.

## Authentication

**`onrush-auth`** adds password auth on top of the signed session. So a logged-in `user_id` is tamper-evident and not forgeable:

```rust
use onrush::auth::{authenticate, hash_password, RequireUser, SessionAuth};
// `RequireUser<K>` defaults to `K = i64`. Uuid users (the default key) need `RequireUser<Uuid>`.

let hash = hash_password(&password)?;                       // Argon2id, on sign-up
if let Some(user) = authenticate::<User>(repo, &email, &password).await? {
    session.log_in(user.id);                                // remember in the session
}

async fn dashboard(RequireUser(uid): RequireUser<Uuid>) -> Result<Response> { … } // 401 if not logged in
```

It is a small set of primitives that the app composes: hashing, login state and a `RequireUser` guard.
- Implement `AuthUser` on your `User` with only a `password_hash()` getter.
- The email lookup goes through `repo.find_by` on the `#[unique]` identity field of the model (`IDENTITY_FIELD`, `"email"` by default). So you write no query in the app.
- Keep the hash in a `#[rush(private)] password_hash` field. It is not mass-assignable, and onrush structurally redacts it from output. Set it on the server with `Changeset::put` and `create_with`.

See [`crates/onrush-auth`](crates/onrush-auth).

## Mailers

**`onrush-mailer`** is email in the shape of Swoosh from Phoenix. Build a message, then give it to a **pluggable adapter** that sends it. The adapter is the seam: pick the transport for each environment, and the call sites never change:

```rust
use onrush::mailer::{Email, Mailer, LoggerAdapter};

// At boot, choose a transport. LoggerAdapter only logs (good for dev).
// MemoryAdapter captures mail for tests. SendmailAdapter pipes to a local MTA.
let mailer = Mailer::new(LoggerAdapter::new())
    .with_default_from(("My App", "no-reply@example.com"));

// Use it anywhere you hold the (cheaply cloned) Mailer: a handler, a job or a live view:
mailer.deliver(
    Email::new()
        .to("ada@example.com")
        .subject("Welcome!")
        .text("Thanks for signing up.")
        .html("<p>Thanks for signing up.</p>"),
).await?;
```

For production, enable the **`smtp` feature**. It gives the first-party `SmtpAdapter`, a `lettre` transport over rustls with no OpenSSL:

```rust
// onrush-mailer = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["smtp"] }
let smtp = SmtpAdapter::builder("smtp.example.com")
    .starttls()
    .credentials("apikey", "s3cret")
    .build()?;
let mailer = Mailer::new(smtp).with_default_from("no-reply@example.com");
```

The default build pulls in no network or TLS stack. Hosted providers (SendGrid, SES, Postmark, …) work in two ways:
- Use their SMTP endpoints with the same adapter.
- Use their HTTP APIs: implement the one-method `MailerAdapter` trait.

See [`crates/onrush-mailer`](crates/onrush-mailer).

## The CLI

```sh
cargo install --locked --git https://github.com/onrush-rs/onrush --tag v0.63.0 onrush-cli   # installs `rush`

rush new my_blog
cd my_blog
rush gen resource Post title:string body:text published:bool
rush gen form ReviewForm headline:string due:date fee:decimal --locale pl-PL
cargo test --test review_form
rush dev                        # rebuild Rust and reload templates on change
```

`rush new` scaffolds an app with a split between wiring and serving. This split makes testing possible from day one.
- `src/lib.rs` exposes `build_app(config)` (repo, state and router).
- `src/main.rs` serves it.
- `tests/web.rs` drives the same router in memory through `onrush-test`.

Run `rush gen secret` to print a fresh value for `SECRET_KEY_BASE`.

The scaffold also has a working live `Counter` view, an app-level `AGENTS.md`, and a `.mcp.json` that points at the dev-mounted introspection MCP. So you and your coding agent can see inside the running app immediately.

`rush gen resource` emits a `#[onrush::resource]` model with `#[rush(...)]` constraints and end-to-end CRUD tests (`tests/posts_crud.rs`).
It mounts the framework's own pages for the resource (no controller, no template to maintain): `resources "/posts" => derived crate::resources::post::Post;`.
- Everything compiles as generated.
- In a scaffolded app, the module root is registered automatically. The `.register_all()` of the repo builder picks up the new model with no edit.
- The CLI inserts the route line itself, inside the `onrush::routes! { ... }` block of the app, at the `// rush:routes` anchor. An app without the anchor gets the line printed, to paste instead.
- So every `path!`/`path()` link to `/posts` is verified at compile time (see "Verified paths" above).

`rush eject Post` copies the page templates in, for you to edit. `--controller` writes a controller instead (an `attachment` field, an `{actor}` reference or `--id i64` gets one on its own).

## Typed forms and private documents

[`rush gen form Invoice --editor`](docs/src/tutorial/relationships.md#try-the-generated-editor) builds a signed-in editor with dynamic lines, dependent selects and htmx validation. Run `cargo test --test invoice_editor` to check permissions, rollback and concurrent edits. If you already have an owner-scoped invoice and a parent-scoped line, use `rush gen form Invoice --editor --lines Line`. It leaves both models intact. The editor searches long option lists, previews totals while you type and merges independent edits to versioned records. Overlapping changes go to review.

Use [query budgets](docs/src/testing.md#query-budgets) to catch extra database calls in tests. Run `cargo build --locked -p onrush-cli` and `python3 scripts/bench-invoice.py target/debug/rush` to [measure a freshly generated invoice app](docs/src/testing.md#invoice-benchmark).

Use `rush gen form` for a request that does more than edit one resource. It creates a Rust type, an HTML form with a CSRF field and a parser test. You choose the route and permissions. Call `conn.input().parse_form::<ReviewForm>()?` in your handler. Validation errors name each control, including fields such as `items[3][price]`.

For a select or radio button, derive `FormValue` on a fieldless enum. The [form guide](docs/src/cli.md#typed-forms-and-saved-drafts) shows how to share choices with an action and validate a correction reason before preview.

A resource can store a checked form in `#[rush(private)] draft: JsonDoc<ReviewForm>`. Use `put_json` to write the document. For a history of corrections, add `#[rush(history = draft)]` to the resource. **Opting in retains full private copies in the audit table, including after deletion.** Authorize access before reading revisions. For a history page, [`trusted_history`](docs/src/audit-trail.md#keeping-document-versions) reads each event and its optional revision together. Only the event follows the viewer’s field rules.

Try the [editor review tutorial](docs/src/tutorial/editor-review.md) or run the [complete example](examples/blog/examples/editor_review.rs) in memory. It checks a negative fee, corrects the review and counts reviews across the editor's publications in SQL.

```sh
cargo run --locked -p blog --example editor_review
```

## Running the example

```sh
cargo run -p blog               # then open http://localhost:4321
```

The [`examples/blog`](examples/blog) app is a complete blog. It has posts with validation, typed actions and a read policy, sessions, CSRF, flash, a JSON API, MCP endpoints, and a live reactions counter that every viewer shares. It has data rules that bind every writer (`#[invariant]`, also over sibling rows: a post holds at most a set number of comments), a JSON API that honours `Idempotency-Key`, a derived index that sorts with `?sort=`, a trash that renames a hidden post with `with_trashed()`, and end-to-end tests on `onrush-test`.

## Static pages (ISR)

Some pages are *defined* dynamically but render to effectively static HTML. onrush can render such a page **once, on the first visit**. It stores the page and serves the cached copy on every later hit. This is Incremental Static Regeneration, for a server-rendered Rust app.
To use it, opt a response in with `StaticPage` and apply the `static_cache` middleware. Watch the `x-rush-cache: HIT|MISS` header:

```rust
// Render anonymously (no Session), so onrush caches nothing per-user.
async fn about() -> Result<Response> {
    Ok(StaticPage::new(layout_template("about.html", context! { title => "About" }))
        .ttl_secs(3600)
        .into_response())
}

let cache = StaticCache::with_dir("public"); // also writes public/about.html for a CDN
let router = Router::new()
    .route("/about", get(about))
    .layer(from_fn_with_state(cache.clone(), static_cache));

// Invalidate by TTL, by hand (`cache.purge("/about")` / `purge_prefix` / `purge_all`),
// or reactively from a PubSub topic: `cache.watch_purges(&pubsub, "cache:purge")`.
```

Caching is **opt-in and populated only from anonymous requests**. onrush stores a page only when all of these are true:
- The response is `200` with the `StaticPage` marker.
- The response has **no** `Set-Cookie`.
- The *request* carried no `Cookie` or `Authorization` header.

So a handler cannot put per-user content into a shared cache entry. (Per-user content is content that the handler renders from request or session state without setting a cookie.)
Existing entries are still served to anyone. Cache only public pages that do not depend on the session. onrush never promotes forms and live views.
The disk output of `with_dir` is a build artifact. A purge invalidates it. A CDN in front does not see the TTL of onrush.

## Per-request memoization

Annotate a function, and onrush computes its result **at most once for each request**, no matter how many places call it. This is the per-request equivalent of `cache()` in React.
Concurrent callers with the same arguments share one in-flight computation. They do not each start their own:

```rust
use std::sync::Arc;

#[memoize]
async fn current_user(cache: &MemoCache, state: &AppState, user_id: Uuid) -> Option<User> {
    state.repo().fetch::<User>(user_id).await.ok().flatten()
}

async fn dashboard(state: State<AppState>, cache: MemoCache, session: Session) -> Result<Response> {
    let user_id: Option<Uuid> = session.user_any_id().and_then(|id| Uuid::try_from(id).ok());
    let user = match user_id {
        Some(id) => current_user(&cache, &state, id).await, // queries the database once,
        // even if a template global and a live view on this same page also call
        // `current_user`. They hit the cache that the pipeline shares across the request.
        None => Arc::new(None),
    };
    Ok(page_template(&session, "dashboard.html", context! { signed_in => user.is_some() }))
}
```

Note the key: it is `user_id`, not `session`. onrush rebuilds a session for each request, and a session is not `Hash + Eq`. So it cannot be a cache key directly. Pull the id out of it first, as above.
`state: &AppState` *is* a valid key. The clones of `AppState` share one `Arc`, so they compare equal by identity, not by hashing the contents.

`MemoCache` is a per-request handle that the pipeline installs, like `Session`. It is explicitly **not** a cross-request cache.
See [the caching guide](docs/src/caching.md#memoize-per-request-memoization) for the full story. It covers borrowed-argument keys that do not clone on a hit, how to reach the cache from a live view or a template global, and the compile-time bounds.

## Styling

By default onrush ships a tiny stylesheet with no dependencies. It also ships htmx, vendored and self-hosted from `/static/vendor/htmx.min.js`, not from the CDN. So `cargo run` looks intentional, and there is no third-party trust to configure away. (`rush new` scaffolds the checksum-pinned file itself.)
You can configure the stylesheet and the htmx runtime with [`assets`](crates/onrush-view/src/assets.rs). Set them once at boot:

```rust
use onrush::prelude::*;

let app = Onrush::new(config, repo)
    // Dev: Tailwind through the Play CDN (+ DaisyUI), no build.
    .assets(Assets::default().tailwind_play_daisyui())
    // Production: a pre-built Tailwind stylesheet that you serve yourself:
    //   .assets(Assets::default().stylesheet_href("/static/app.css"))
    .templates("templates");
let router = Router::new()/* … */.static_files("/static", "public");
```

For production Tailwind **without Node**, use `rush gen tailwind`. It scaffolds a CSS-first Tailwind **v4** input (`assets/tailwind.css`, with no `tailwind.config.js`) for the [standalone Tailwind CLI](https://tailwindcss.com/blog/standalone-cli). The CLI scans your `.rs` files for class names and emits a purged stylesheet.
New apps use `{{ asset('/static/app.css') }}` for versioned URLs. The generated Dockerfile runs the asset digest at build time. For a manual deployment run `rush assets digest` and ship the whole `static/` directory. The [CLI guide](docs/src/cli.md) covers compression, caching and removal of old versions.

Use [`rush gen resource Book --from-db books --dry-run`](docs/src/cli.md#import-an-existing-table) to preview a private model. Import referenced tables first so the generator can match foreign keys. Review the inferred indexes and unique constraints. Run `rush doctor --database` to check registered models against the live schema.
Run `rush doctor` for offline app checks and `rush assets check` to verify a production digest. Use `rush gen deployment --dry-run` to preview deployment and backup scripts. Before an upgrade, `rush upgrade --out ../review` writes a clean scaffold for comparison. If you saved the previous clean scaffold, [preview a patch](docs/src/cli.md#review-a-scaffold-patch) with `rush upgrade --patch-from ../previous`. After review, `rush upgrade --apply-pins` updates the Onrush Git revisions in `Cargo.toml`. Run `cargo check` and `cargo test --locked`. The [lending tutorial](docs/src/tutorial/going-further.md#try-another-domain) shows the commands together.

To translate pages, run `rush gen i18n pl en` and write `{{ t("report-title", "Raport") }}` in a template. Run `rush i18n extract` to update Fluent files without overwriting existing translations. Fill in the English copy and run `rush i18n check`. See the [localization guide](docs/src/i18n.md) for plural forms, flash messages and language selection.

For any other third-party file (a font, a small library), use `rush assets vendor`. It downloads the file into your static directory once, with a checksum check.
Declare the file in `rush-assets.json`. Then self-host it (`Assets::default().stylesheet_href("/static/vendor/…")`) like any other asset. This is the same recipe that gives htmx its default.
To trust a CDN, you must opt in explicitly: use `Assets::default().htmx_cdn()`, or use `assets::hosted_at(mount, base_url)` to point a whole mount at one.
See ["Vendoring remote assets"](docs/src/views-templating.md#vendoring-remote-assets-checksum-pinned-no-cdn-trust-at-request-time) in the docs.

## Status

**MSRV (minimum supported Rust version): 1.95**, edition 2024. `rust-toolchain.toml` pins it exactly. The floor is a requirement of Toasty 0.12, not only the 1.85 minimum of the edition itself.
CI tests against that pin on every change. It also has an advisory (non-blocking) lane against current stable. This lane is an early warning before the next bump. See `.github/workflows/ci.yml`.
A `cargo-deny` lane checks every dependency update against known security advisories, license terms and un-vetted sources (policy and rationale in `deny.toml`).
The workspace is extensively tested (unit tests, integration tests and doctests across every crate, clippy-clean). But onrush is **in beta and distributed through Git**. Depend on it through git (pin a rev or tag for reproducible builds).
Toasty itself is young. Track its releases when you plan production use.

## License

MIT. See [LICENSE](LICENSE).

[htmx]: https://htmx.org
