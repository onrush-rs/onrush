//! Application wiring for the onrush marketing site — split out of `main.rs`
//! (mirroring `rush new`'s `lib.rs`/`main.rs` split, see `docs/src/getting-started.md`)
//! so `tests/` can drive the exact same router in-memory, the way `examples/blog`'s
//! own test suite drives `build_router`.
//!
//! The site's own route table, declared once: this generates the `routes()` used in
//! `build_router` below, plus a `path!` macro whose arms are exactly these patterns. It
//! sits at the crate root because `routes!` exports `path!` there — see the "Verified
//! paths" section of the Controllers & Routing chapter.
//!
//! The site's own links ARE verified: `landing.html`/`features.html` (and the shared
//! `templates/layout.html` + `templates/partials/*.html`) call `{{ path(...) }}` for
//! every internal link, so `tests/verified_paths.rs`'s
//! `assert_templates_link_to_known_paths` and `rush routes --check-templates` both
//! lint them against exactly this table.
onrush::routes! {
    get "/" => landing;
    get "/features" => features;
}

use onrush::prelude::*;

// ---------------------------------------------------------------------------
// Code sample strings — Rust source shown to the reader inside a page, not markup.
// Passed into the template context pre-escaped and marked safe with the exact
// framework helpers `escape_html` and `SafeHtml::from_trusted` the "hand-built fragment" doc paragraph
// describes, rather than interpolated as `{{ code }}` and left to minijinja's
// default HTML auto-escaping: that escaper also encodes `'` and `/` (see
// `onrush_view::templating`'s `path_global_is_registered_and_callable_from_a_template`
// test), which would mangle Rust source riddled with both. `escape_html` — the same
// function this file used to call by hand before the markup moved to templates/ —
// escapes only `& < > "`, so the samples render identically either way.
// ---------------------------------------------------------------------------

/// The `Post` resource definition, shown on both pages as "what a complete,
/// production-quality resource looks like."
const CODE_RESOURCE: &str = r#"// One attribute is the single source of truth:
// permitted fields, validating changeset, typed
// field handles (Post::TITLE), AND the HTML, JSON
// and MCP surfaces — all generated from this. Debug
// and Serialize come from it too (they redact
// #[rush(private)] fields). The key is inserted
// for you when you leave it out.
#[onrush::resource]
struct Post {
    #[key]
    #[auto]
    id: Uuid,

    #[rush(required, min_length = 3, max_length = 140)]
    title: String,

    #[rush(required, min_length = 1)]
    body: String,

    // Hidden from JSON API / MCP — safe by default
    #[rush(private)]
    author_token: Option<String>,

    // Server-only: no form or API client can set it;
    // only the `publish` action below does.
    #[rush(readonly)]
    published: bool,

    // The owner column: the server stamps it, so the
    // data layer can scope every read and write.
    #[rush(actor)]
    author_id: Uuid,

    // Declare BOTH sides of a relation. The `has_many`
    // makes `purge` (and a bulk `purge_all`) delete the
    // comments with the post, in one transaction. A
    // one-sided `belongs_to` would orphan them.
    #[has_many]
    comments: HasMany<Comment>,
}"#;

/// The derived-pages sample — paired with `CODE_RESOURCE` on the landing page.
const CODE_CONTROLLER: &str = r#"// The route table, declared once. `derived` mounts
// the seven RESTful routes with the framework's own
// pages (forms, validation re-render, flash): no
// controller, no templates of your own.
onrush::routes! {
    resources "/posts" => derived Post {
        // POST /posts/{id}/publish, POST /posts/draft
        actions publish, collection draft;
        // /posts/{post_id}/comments[/new|/{id}[/edit]]
        resources "/comments" => derived Comment;
    }
}

#[onrush::actions]
impl Post {
    /// Publish a draft (one row).
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::PUBLISHED, true))
    }

    /// Start a draft (no receiver: creates one row).
    #[action]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new()
            .put(Post::TITLE, "Untitled")
            .put(Post::BODY, "Write here."))
    }

    /// Readers see published posts. Authors also see
    /// their drafts. The rule holds for HTML, JSON,
    /// MCP, jobs and seeds, because it lives in the
    /// data layer.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Post> {
        Filter::owned_by(actor).or(Post::PUBLISHED.eq(true))
    }
}
// Need to own a page or a flow? Override one method
// (`derived Post with PostPages`) or write a
// `Controller` — the rules below stay the same."#;

/// The `main.rs` sample rendered inside the landing page's hero "terminal" window.
const CODE_MAIN: &str = r#"#[tokio::main]
async fn main() -> onrush::Result<()> {
    let config = Config::from_env()?;
    let repo = Repo::builder()
        .register_all()
        .connect(&config.database_url)
        .await?;
    repo.sync_schema().await?;

    // One builder holds the whole boot: Tailwind +
    // DaisyUI via the Play CDN, the templates dir,
    // and any shared state. serve() applies them in
    // one fixed order and preflights the schema and
    // every template before it binds.
    let app = Onrush::new(config, repo)
        .assets(Assets::default().tailwind_play_daisyui())
        .templates("templates");

    // `routes!` (declared at the crate root, above)
    // generates `routes()` AND the `path!` macro, so a
    // path literal that doesn't match a declared
    // route is a compile error:
    //
    //     onrush::routes! {
    //         get "/" => home;
    //         // GET /posts, /posts/new, /posts/{id},
    //         // /posts/{id}/edit, POST/PUT/DELETE,
    //         // with the built-in pages
    //         resources "/posts" => derived Post;
    //     }
    //
    // Each route group gets the pipeline it needs.
    // Post is actor-aware (`#[rush(actor)]`), so JSON
    // and MCP need no edge `Policy`: the data layer
    // decides who sees and changes which row.
    let state = app.state().clone();
    let api = JsonApi::new()
        .resource::<Post>("/api/posts")
        .into_router();
    let mcp = Mcp::new("blog")
        .resource::<Post>()
        .routes("/mcp");
    let router =
        // HTML: sessions + CSRF
        PolicyRouter::browser(routes(), state.clone())
            // JSON: session, JSON errors, CSRF with a cookie
            .merge(PolicyRouter::api(api, state))
            // MCP: its own auth, no CSRF (`.oauth(..)`
            // makes a token's user the actor)
            .merge(PolicyRouter::independently_authenticated(mcp));

    app.serve(router).await
}"#;

/// The LiveView counter sample on the features page's "LiveView-Style Reactivity"
/// section.
const CODE_LIVEVIEW: &str = r#"#[derive(Default)]
struct Counter { count: i64 }

#[async_trait]
impl LiveView for Counter {
    // async, so loading initial state from the
    // DB belongs here. `params` are this
    // instance's mount params from live_container.
    async fn mount(
        &mut self,
        params: &Value,
        _socket: &mut Socket,
    ) {
        self.count = params.get("start")
            .and_then(Value::as_i64)
            .unwrap_or(0);
    }

    async fn handle_event(
        &mut self,
        event: &str,
        _payload: &Value,
        _socket: &mut Socket,
    ) -> EventResult {
        match event {
            "increment" => {
                self.count += 1;
                EventResult::Handled
            }
            // Typos surface instead of vanishing
            _ => EventResult::Unhandled,
        }
    }

    // Render an autoescaping template. counter.html:
    //   <div><p>Count: <strong>{{ count }}</strong></p>
    //   <button rush-click="increment">+1</button></div>
    fn render(&self) -> String {
        self.render_template(
            "counter.html",
            context! { count => self.count },
        )
    }
}"#;

/// The router-setup sample on the features page's "JSON API & MCP Extensions"
/// section.
const CODE_JSON_MCP: &str = r#"// The route table, declared once: it generates
// the router below and a `path!` macro whose arms are
// exactly these patterns, so `path!("/postz")` fails
// to compile.
onrush::routes! {
    resources "/posts" => derived Post;
}

// JSON CRUD API (onrush-json): CRUD, typed actions
// (POST /api/posts/{id}/publish), collection actions
// (POST /api/posts/draft -> 201), OpenAPI
let api = JsonApi::new()
    .resource::<Post>("/api/posts")
    .resource::<Comment>("/api/posts/{post_id}/comments")
    .into_router()
    .json_schema_index("/api/_schema");

// MCP tools for every Post action: post_list,
// post_publish (takes an id), post_draft (none)
let mcp = Mcp::new("blog")
    .resource::<Post>()
    .resource::<Comment>()
    .routes("/mcp");

// Post and Comment are actor-aware, so no edge
// Policy is needed. Each group has its own pipeline:
let router = PolicyRouter::browser(routes(), state.clone())
    .merge(PolicyRouter::api(api, state))
    .merge(PolicyRouter::independently_authenticated(mcp));"#;

/// The actor-authorization sample on the features page's "Actor Authorization"
/// section.
const CODE_ACTOR: &str = r#"#[onrush::resource]
struct Comment {
    #[key] #[auto] id: Uuid,
    body: String,
    // All actor-scoped repo operations filter on
    // this column automatically — no Policy needed.
    #[rush(actor)]
    user_id: Uuid,
    // A comment only exists under its post: stamped
    // from the URL, never from a form or a JSON body.
    #[rush(parent)] #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
}

// In your handler: who is asking, from the session…
let actor = actor_from_session_checked(&session, &state).await;
// …then scope the repo to them. A comment lives
// under its post, so the handle is narrowed to the
// post first: the post is read under the actor's
// own scope (a hidden post is a 404), then every
// read and write below carries post_id in the SQL.
let comments = state.repo()
    .as_actor(actor)
    .under::<Post>(post_id)
    .await?;
let mine = comments.list::<Comment>().await?;
// Only this post's comments whose user_id is the
// logged-in user's id. Creates stamp both columns,
// and other users' rows stay hidden — not a 403
// leak. Skipping `under` is an error, never an
// unscoped read."#;

// ---------------------------------------------------------------------------
// Landing page  /
// ---------------------------------------------------------------------------

/// Marketing pages are pure, anonymous HTML, so render through the session-less
/// `layout_template` (no CSRF/flash to accidentally bake into a shared cache entry —
/// the same reasoning `examples/blog`'s `/about` page documents) and serve the rest
/// from the static cache (ISR). Watch the `x-rush-cache` response header: MISS on the
/// first hit, then HIT.
async fn landing() -> Result<Response> {
    let body = layout_template(
        "landing.html",
        context! {
            title => "onrush — Rust web framework",
            code_main => SafeHtml::from_trusted(escape_html(CODE_MAIN)),
            code_resource => SafeHtml::from_trusted(escape_html(CODE_RESOURCE)),
            code_controller => SafeHtml::from_trusted(escape_html(CODE_CONTROLLER)),
        },
    );
    Ok(StaticPage::new(body).into_response())
}

// ---------------------------------------------------------------------------
// Features page  /features
// ---------------------------------------------------------------------------

/// Static, like the landing page — served from the cache after the first render.
async fn features() -> Result<Response> {
    let body = layout_template(
        "features.html",
        context! {
            title => "Features — onrush",
            code_resource => SafeHtml::from_trusted(escape_html(CODE_RESOURCE)),
            code_controller => SafeHtml::from_trusted(escape_html(CODE_CONTROLLER)),
            code_liveview => SafeHtml::from_trusted(escape_html(CODE_LIVEVIEW)),
            code_json_mcp => SafeHtml::from_trusted(escape_html(CODE_JSON_MCP)),
            code_actor => SafeHtml::from_trusted(escape_html(CODE_ACTOR)),
        },
    );
    Ok(StaticPage::new(body).into_response())
}

// ---------------------------------------------------------------------------
// Router & app wiring
// ---------------------------------------------------------------------------

/// Build the application router. Factored out so `tests/` can drive it directly
/// against an in-memory request, the same way `examples/blog`'s `build_router` does.
///
/// `PolicyRouter::browser` puts the group in the browser pipeline and certifies it for
/// strict mode. The pages are anonymous, so the static cache sits inside the pipeline.
pub fn build_router(state: &AppState) -> PolicyRouter {
    let cache = StaticCache::in_memory();
    let html = routes()
        .layer(from_fn_with_state(cache, static_cache))
        .static_files("/static", crate_dir!("static"));
    PolicyRouter::browser(html, state.clone())
}

/// Assemble the application: no database (every page here is a static string
/// rendered through a template, not a model or a query — see
/// [`Onrush::stateless`]'s own doc), templates wired up, router built. Returns the
/// booted [`Onrush`] app (it owns the shared state and serves the router) and the
/// router group itself, so `main` and `tests/` share exactly the same wiring.
pub async fn build_app(config: Config) -> onrush::Result<(Onrush, PolicyRouter)> {
    let app = Onrush::stateless(config)
        .await?
        // This marketing page writes no `hx-*` attributes and mounts no live view (the
        // counter on the features page is a code sample, not a running view) — skip the
        // htmx `<script>` entirely rather than either trusting the CDN or shipping a
        // vendored file it doesn't need.
        .assets(Assets::default().htmx(HtmxChoice::None))
        // `crate_dir!` pins the path to *this crate's* source tree, because a bare
        // relative dir resolves against the process working directory and
        // `cargo run -p site` is normally invoked from the workspace root — see
        // `Onrush::templates`'s doc and `examples/blog`'s identical `crate_dir!`
        // use for why a plain `.templates("templates")` would be wrong here.
        .templates(crate_dir!("templates"))
        .startup()
        .await?;
    let router = build_router(app.state());
    Ok((app, router))
}
