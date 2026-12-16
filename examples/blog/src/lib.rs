//! # blog — the rush showcase
//!
//! For a smaller exercise, run `cargo run -p blog --example editor_review`.
//! It saves a private editorial review and checks a correction using SQLite in memory.
//!
//! A complete, working blog. `src/lib.rs` (this file) is the app: [`build_app`] returns the
//! [`Onrush`] app and its certified [`PolicyRouter`]. `src/main.rs` serves it, and the tests
//! at the bottom of this file drive the same value in memory. It exercises every layer of rush:
//!
//! - **ORM** — a `Post` Toasty model made a rush [`Resource`] with validations, and
//!   a `Comment` related to it (`#[belongs_to]` on the comment, `#[has_many]` on the
//!   post). The comment is `#[rush(parent)]`: the data layer reaches it only through its post
//!   (`conn.under::<Post>()`). Comments are counted on the index via `.preload(...)` (one
//!   query, no N+1), and **cascade-deleted** with their post on a *hard* delete (`purge`, and
//!   the bulk `purge_all` of "empty the trash"). The post also shows off more ORM features:
//!     - **Auto timestamps** — `#[rush(created_at)]`/`#[rush(updated_at)]` columns the
//!       server stamps from the clock (un-forgeable), displayed on the show page.
//!     - **Pagination** — the index pages through posts with `.paginate(page, per_page)`
//!       and renders prev/next + "page X of Y" from the [`Page`] helpers.
//!     - **Soft delete** — `#[rush(soft_delete)]` makes `destroy` *hide* a post; a
//!       login-gated "trash" view (`GET /posts/trash`) lists the hidden posts of the signed-in
//!       author, and offers restore, purge and "empty the trash". It also renames a trashed
//!       post before the restore: `rename_trashed` writes the hidden row on purpose with
//!       `as_actor().with_trashed().update_with(..)`. A default write of it is the plain 404.
//!     - **A data rule** — `#[invariant(create)]` on `Comment` (`post_is_live`, with the locked
//!       parent) refuses a comment on a trashed post. A `#[policy]` skips `Actor::System`. An
//!       invariant does not, so a job and a seed meet the rule too. An aggregate rule,
//!       `#[invariant(aggregate, touched_by(Comment))]` on `Post` (`thread_has_room`), counts the
//!       comments of the post before the commit: a post holds at most `COMMENT_LIMIT`, whoever
//!       writes the comment, also in a race.
//! - **Typed actions and a policy** — `#[onrush::actions] impl Post` declares `publish` (a
//!   member action, with `many` for a bulk publish), `archive` (a member action with a struct
//!   input, `ArchiveInput`, that it logs) and `draft` (a collection action), and a
//!   `#[policy(read)]`: readers see published posts, authors also see their own drafts.
//!   `published` is `#[rush(readonly)]`, so only the action sets it. One declaration reaches
//!   the HTML pages, the JSON API, MCP and the admin.
//! - **Web** — the posts are a *derived* mount (`resources "/posts" => derived Post with
//!   PostPages`): the framework supplies the new, edit, delete and action pages, and
//!   `PostPages` replaces the index and show pages. Forms, flash, sessions and CSRF come
//!   with it.
//! - **Uploads & storage** — a post can carry a cover image: a dedicated cover form on
//!   the post page uses a `Field::file` (which flips it to `multipart/form-data`), the
//!   `POST /posts/{id}/cover` handler reads the upload from the [`Conn`] and `store_in`s a
//!   process-wide [`Storage`] backend (a `MemoryStorage` here, swap for `LocalStorage`/S3
//!   in prod), and `GET /uploads/{*key}` serves the bytes back. `cover` is `readonly`, so
//!   only that handler writes it.
//! - **JSON API** — generated CRUD, the typed actions and an **OpenAPI 3.1** document at
//!   `/api/openapi.json`, fronted by **CORS** and a **rate limit** (the right shape for a
//!   token API).
//! - **MCP** — the same resource as tools at `/mcp` (`post_list`, `post_publish`,
//!   `post_publish_many`, `post_draft`, ...), next to a hand-written `#[mcp_tool]`. It is its
//!   own route group, outside the browser and API pipelines.
//! - **View** — escaped HTML, the form builder, the default layout.
//! - **Live** — per-post "reactions" counters pushed over a WebSocket: every
//!   viewer of a post shares one count, updated live via PubSub. Each post's show
//!   page also carries a live-paginated, streamed comments widget (`PostComments`):
//!   Prev/Next re-queries and streams the new items (`rush-stream`) and patches the
//!   `comments_page` of the URL (`push_patch`). A comment that anyone adds appears with no
//!   reload (`subscribe_child_changes`). The home page lists your own posts live
//!   (`MyPosts`), and the derived notes pages refresh themselves (`derived Note { live; }`).
//! - **Auth & ownership** — a `User` resource (`#[unique]` email + `#[rush(private)]`
//!   Argon2id password hash) with register/login/logout handlers (onrush-auth), login
//!   state in the signed session. Posts are author-owned: `Post` carries
//!   `#[rush(actor)] author_id`, so every edge reads and writes through the actor. The owner
//!   is stamped on create. A write of a non-owner is refused (a 403 when the actor can read
//!   the post, a 404 when it cannot: hide, don't leak). The JSON API, MCP and the HTML pages
//!   show the same rows to the same viewer.
//! - **Content-Security-Policy** — a real, nonce-gated CSP (`onrush_web::csp::CspPolicy`,
//!   `build_app`'s `.manage(...)` chain) that doesn't have to `'unsafe-inline'` the live
//!   client's own inline `<script>`, plus an allow-listed `https://unpkg.com` for htmx —
//!   this app explicitly opts into `Assets::default().htmx_cdn()` (not the framework
//!   default, which is vendored + self-hosted) specifically to demonstrate that CDN
//!   case. `style-src` stays looser (`'unsafe-inline'`, no nonce) since the
//!   built-in stylesheet's inline `<style>` tag isn't nonce-aware yet — see the comment
//!   at the `.manage(CspPolicy::new(...))` call for why.
//! - **Admin** — a writable admin at `/admin/posts` and `/admin/notes` (onrush-admin,
//!   dev-gated by default), one line each: `.admin_resource::<Post>("/admin/posts")`.
//!   It acts as an explicit actor, never as `System`, and the typed actions of `Post` come
//!   with it as forms. `AdminActorChoices` makes the actor picker offer the users of the
//!   blog. Both resources are actor-aware, so in development the data layer decides and no
//!   edge `Policy` is needed. Outside development (`allow_in_production()`), every admin
//!   operation also needs an edge `Policy` that grants it, and with none the admin refuses
//!   all of them. (`Comment` is `#[rush(parent)]`: only `admin_resource_nested` can mount it.)
//! - **Strict pipelines** — every route group is a `PolicyRouter` (`browser`, `api` or
//!   `independently_authenticated`), so the app boots with `RUSH_STRICT_PIPELINE=1`.
//! - **i18n** — onrush-web's *own* built-in error/CSRF/404 page copy renders in the
//!   visitor's negotiated language (`locales/`, `Onrush::error_pages` with
//!   `onrush::i18n::error_pages_locale`); try `GET /posts/{unknown id}?locale=pl`. This does
//!   *not* cover the blog's own pages.
//! - **Mail providers** — `LoggerAdapter` by default; build with `--features sendgrid`
//!   and set `SENDGRID_API_KEY` to send through SendGrid's HTTPS API instead (one
//!   representative swap — Resend/Postmark/SES follow the identical `builder(...)` shape).
//! - **htmx extensions** — deleting your own comment (`_comment_item.html`'s Delete
//!   button, `delete_comment`) is genuine `hx-delete`, the first real htmx-driven
//!   interaction in this example (everything else interactive runs over onrush-live's
//!   WebSocket instead). `blog_posts_show.html`'s `scripts` block (rendered after the
//!   layout's own htmx `<script>` — see `onrush_view::layout`'s doc comment) loads the
//!   bundled `hx-compat` (from the same CDN package as htmx itself), configured to opt
//!   back into 1.x/2.x's "leave the target alone on an error response" instead of v4's
//!   new swap-non-2xx-by-default — so a 404 (a stale double-click, or a forged id)
//!   can't dump a styled error page into the comment's own slot.
//!
//!   The CSRF token needs nothing here: onrush's layout puts `hx-headers` on `<body>`,
//!   so every htmx request carries `X-CSRF-Token` — including the delete button, which
//!   isn't a `<form>` and so has no hidden field.
//!
//!   (Two v4 wrinkles worth knowing: `hx-ext` doesn't scope which extensions apply to
//!   a subtree anymore — once registered, an extension's hooks fire globally; and
//!   `hx-compat` turns implicit attribute inheritance back on unless you set
//!   `useExplicitInheritace: true`, which is why this app does. See the comments in
//!   `blog_posts_show.html`.)
//!
//! Run it with `cargo run -p blog`, then open <http://localhost:4321>.

use onrush::admin::{AdminActorChoices, AdminResources}; // opt-in extension: writable admin pages with an actor picker
use onrush::auth::{
    AuthUser, SessionAuth, authenticate, current_user, hash_password_async, login_redirect,
};
use onrush::json::{IdempotencyConfig, JsonApi, JsonResources}; // opt-in extension: JSON CRUD from the Resource
use onrush::mcp::{Mcp, McpCtx, mcp_tool}; // opt-in extension: the MCP framework
use onrush::prelude::*;
use onrush::web::crud::{self, ResourcePages};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Verified paths: the route table, declared once, right up top.
// ---------------------------------------------------------------------------
//
// `onrush::routes!` generates three things from this one declaration: the
// `path!` macro that every handler below uses to build a link, `ROUTE_PATTERNS`
// (the tests below check it with `assert_paths_reachable`), and the
// `html_routes()` function that `build_app` merges the rest of the app onto.
// It must sit above every use of `path!` in this file: `path!` follows the
// textual scope of `macro_rules!`. A module that comes later (and `mod tests`,
// through `use super::*;`) can use it. A module that comes earlier cannot.
//
// The posts are a *derived* mount: there is no controller and no page template
// for the forms. `PostPages` replaces two pages (the index and the show page,
// because the blog shows more than the built-in ones do). The new, edit and
// delete pages and the two actions come from the framework, and every one of
// them reads and writes through the actor. `actions publish` mounts
// `POST /posts/{id}/publish`. It is also `#[action(many)]`, so
// `POST /posts/publish` publishes the rows that the index has checked, all or
// nothing. `actions collection draft` mounts `POST /posts/draft`.
//
// `actions many publish` also declares the bulk route `/posts/publish`. The compiler
// checks the `many` marker against `#[action(many)]`.
//
// The routes below the posts are the blog's own pages. `declare` lists a pattern
// that this table does not wire itself, so `path!` and the template `path()` function
// can still verify it. `build_app` mounts most of them in another route group.
onrush::routes! {
    fn html_routes;
    get "/hello"                                    => hello;
    get "/"                                         => home;
    get "/posts/trash"                              => trash;
    post "/posts/trash/empty"                       => empty_trash;
    resources "/posts"                              => derived Post with PostPages { actions many publish, archive, collection draft; };
    // Derived pages that refresh themselves. A note that you write in another tab appears here
    // with no reload. The page reads again under the scope of the viewer. `live;` is opt-in.
    resources "/notes"                              => derived Note { live; };
    post "/posts/{post_id}/comments"                => create_comment;
    delete "/posts/{post_id}/comments/{id}"         => delete_comment;
    post "/posts/{id}/restore"                      => restore_post;
    post "/posts/{id}/rename"                       => rename_trashed;
    post "/posts/{id}/purge"                        => purge_post;
    post "/posts/{id}/cover"                        => upload_cover;
    get "/memos/{id}"                               => memo_page;
    get "/uploads/{*key}"                           => serve_upload;
    declare "/about", "/register", "/login", "/logout";
}

// ---------------------------------------------------------------------------
// The resource: a Toasty model, made a rush Resource with validations.
// ---------------------------------------------------------------------------

// One declaration is the single source of truth: `#[onrush::resource]` reads the
// fields and their `#[rush(...)]` constraints to generate the permitted allowlist, the
// validating changeset, *and* the introspectable schema (so `/api/posts/schema` reports
// the same rules the server enforces). The key field is excluded from the writable set.
// The macro provides `Debug` + `Serialize` (it redacts any `#[rush(private)]` field), so
// the model does not derive them.
#[onrush::resource]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required, min_length = 1)]
    body: String,
    // Server-only. A client cannot set it in a form, in JSON or over MCP. Only the
    // `publish` action (below) writes it.
    #[rush(readonly)]
    published: bool,
    // The owner. `#[rush(actor)]` makes `Post` *actor-aware*: the owner column is stamped
    // from the actor on create (never mass-assignable, so a client can't forge it), and
    // reads and writes through `repo.as_actor(...)` follow the rules in the `impl` below.
    // Unlike `#[rush(private)]`, ownership is not a secret: the column serializes.
    #[rush(actor)]
    author_id: Uuid,
    // An optional cover image. Only `upload_cover` sets it: it stores the bytes in a
    // `Storage` backend and writes the key here with `put`. A client cannot name a key.
    #[rush(readonly)]
    cover: Option<String>,
    // Framework-managed timestamps: the server stamps these from the clock, never from
    // client input (a `created_at`/`updated_at` in the params is dropped by `cast`), so
    // they are *un-forgeable*. `created_at` is set once on create; `updated_at` on every
    // create and update — both Unix epoch seconds, so a fresh post has them equal. They
    // stay off the writable/mass-assignable surface but are kept in serialized output and
    // queryable through `Post::CREATED_AT` / `Post::UPDATED_AT`.
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
    // Soft delete: `destroy` stamps this marker instead of issuing a `DELETE`, and every
    // default read (`fetch`/`list`/`query`/…) hides stamped rows. The post is recoverable
    // (`repo.restore`) until it's `purge`d (a real hard delete). A *soft* destroy does NOT
    // cascade to comments (the row still exists, just hidden), so the children survive
    // until the purge.
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
    // The inverse side of Comment's `#[belongs_to]`. Declaring it gives three things:
    // the typed `Post::COMMENTS` handle for `.preload(...)` (eager loading, no N+1),
    // Toasty's relation accessors, and — because the comment's FK is non-nullable —
    // the cascade: a *hard* delete (`purge`, `purge_all`) of a post deletes its comments.
    // `HasMany` (an alias of `toasty::Deferred<Vec<_>>`) keeps the collection lazy:
    // ordinary queries don't pay for it.
    #[has_many]
    comments: HasMany<Comment>,
}

/// A line of the archive log: who took which post down, and why. The action `archive` writes it.
// A plain resource with no mount, so it is in no API document. The reason is a maintainer
// record, not a column of `Post`: an input is a value that the body reads.
#[onrush::resource]
struct ArchiveLog {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    post_id: Uuid,
    #[rush(required, max_length = 200)]
    reason: String,
}

/// The input of `archive`. The action logs it and never stores it on the post.
// `#[derive(ActionInput)]` gives the form field, the JSON property and the rules. The `///` text
// above is public schema metadata, so this maintainer note stays out of it.
#[derive(ActionInput)]
struct ArchiveInput {
    /// Why the post is taken down. The log keeps it.
    #[rush(max_length = 200)]
    reason: String,
}

// The typed actions and the policy of `Post`. One declaration feeds every edge: the
// derived HTML pages, the JSON API (`POST /api/posts/{id}/publish`), MCP (the tools
// `post_publish`, `post_publish_many` and `post_draft`) and the admin forms.
#[onrush::actions]
impl Post {
    /// Publish a draft, so every reader can see it.
    // `many` adds the bulk form: JSON `POST /api/posts/publish` with `{"ids": [..]}`, the MCP
    // tool `post_publish_many` and the checkboxes of the index. The author runs it; the
    // `update` rule (the owner) decides each row.
    #[action(many)]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::PUBLISHED, true))
    }

    /// Take a post down from the readers, and log the reason.
    // An input action: `input` is cast and checked before the body runs (a missing or long
    // reason is a 422 on the page and in JSON). The body writes the log row in the same
    // transaction as the update, so both commit or neither does. `unscoped_tx` is trusted:
    // the log has no owner, and the `update` rule already decided who may archive the post.
    // MCP is not an edge of this action, as the model of the tools has no use for it here.
    #[action(edges(html, json))]
    async fn archive(&self, input: &ArchiveInput, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.unscoped_tx().await;
        tx.create_with::<ArchiveLog>(
            Changeset::new()
                .put(ArchiveLog::POST_ID, self.id)
                .put(ArchiveLog::REASON, input.reason.clone()),
        )
        .await?;
        Ok(Changeset::new().put(Post::PUBLISHED, false))
    }

    /// Start a draft with a title and a placeholder body.
    // A collection action has no `&self`. It creates one row through the create path, so
    // the owner stamp, the field rules and the hooks all apply to it.
    #[action(args(Post::TITLE))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::BODY, "Write something here."))
    }

    /// A reader sees the published posts. An author also sees their own drafts.
    // This replaces the default owner rule for reads. It is one SQL filter, so every edge
    // applies it to a list, a count, a lookup and the row that a write loads. A row that
    // the filter hides is a 404. Writes keep the owner rule: a reader of a published post
    // cannot edit, delete, publish or restore it.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Post> {
        Filter::owned_by(actor).or(Post::PUBLISHED.eq(true))
    }

    /// A thread holds at most `COMMENT_LIMIT` comments.
    // An aggregate invariant reads rows that the write does not hold: it counts the comments.
    // The engine runs it once for each post that a transaction touched (the post itself, or a
    // comment of it), before the commit. It locks the post row before the write of a comment,
    // so two requests that add the last comment cannot both pass. It binds every writer, as
    // `post_is_live` does: a `#[policy]` would skip a job and a seed.
    #[invariant(aggregate, touched_by(Comment))]
    async fn thread_has_room(post: &Post, ctx: &mut InvariantCtx<'_>) -> Result<()> {
        let comments = ctx
            .query::<Comment>()
            .filter(Comment::POST_ID.eq(post.id))
            .count()
            .await?;
        if comments > COMMENT_LIMIT {
            Err(Error::invalid(
                "This thread is full. It takes no more comments.",
            ))
        } else {
            Ok(())
        }
    }
}

/// How many comments a post holds.
const COMMENT_LIMIT: u64 = 20;

/// A reader's comment on a post.
//
// Maintainer notes (plain `//`, so they never reach the public schema). The relationship is
// declared once, to Toasty: the scalar `post_id` FK column (indexed — required for the
// `#[has_many]` side to register) plus the `#[belongs_to]` relation field. `#[rush(parent)]`
// makes `Comment` parent-scoped *in the data layer*: an actor reaches a comment only
// through `repo.as_actor(actor).under::<Post>(post_id)` (`conn.under::<Post>()`). That call
// reads the post under the scope of the actor (a post that the actor cannot see is a 404),
// matches `post_id` in every query and write, and stamps it on create. The form can neither
// set nor change the FK, and a comment of another post is a 404.
#[onrush::resource]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min_length = 1, max_length = 500)]
    body: String,
    #[rush(parent)]
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
}

// The data rules of `Comment`. A `#[policy]` answers "who may", and `Actor::System` skips it.
// An `#[invariant]` answers "what must never happen", and it binds every writer: a reader, a
// job, a seed and the trusted `Repo`. This rule takes the parent. The engine locks the post row
// before the write, so a comment cannot land while another request trashes the post.
#[onrush::actions]
impl Comment {
    /// A trashed post takes no new comment.
    #[invariant(create)]
    fn post_is_live(_comment: &Comment, post: &Post) -> Result<()> {
        if post.deleted_at.is_some() {
            Err(Error::invalid(
                "This post is in the trash. It takes no comment.",
            ))
        } else {
            Ok(())
        }
    }
}

/// A private note. `#[rush(actor)]` makes the resource owner-scoped. Each viewer sees only their
/// own notes. The derived pages have `live;` (see `routes!` above). A write by another user
/// changes nothing for the viewer and causes no frame.
#[onrush::resource]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 140)]
    text: String,
    #[rush(actor)]
    author_id: Uuid,
}

/// A memo with an internal cost note.
// `read_if` hides the column from every viewer that the rule refuses, on every edge. The rule
// is `fn(&Actor) -> bool`. A plain `Serialize` of the model ignores it, so a hand-written page
// must put `conn.view(&memo).await` in its template context, never the model (see
// `memo_page` below and ADR 0061).
#[onrush::resource]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 140)]
    text: String,
    /// What the memo cost. Signed-in viewers read it.
    #[rush(read_if = sees_costs)]
    cost_note: Option<String>,
}

fn sees_costs(actor: &Actor) -> bool {
    actor.is_authenticated()
}

/// A hand-written page for one memo. `conn.view` is the safe way to hand a row to a template:
/// the column that `read_if` hides is absent for an anonymous viewer, so the template cannot
/// print it. `context! { memo => memo }` would print it to everyone.
async fn memo_page(conn: Conn) -> Result<Response> {
    let memo: Memo = conn.record().await?;
    Ok(conn.render(
        "memo.html",
        context! { title => "Memo", memo => conn.view(&memo).await },
    ))
}

// ---------------------------------------------------------------------------
// Authentication: a `User` resource + register/login/logout handlers.
// ---------------------------------------------------------------------------

/// The sign-in identity.
//
// Maintainer notes (plain `//`, so they never reach the public schema). `#[unique]` email
// backs both the login lookup and the race-free duplicate check; the password is stored
// only as an Argon2id hash, marked `#[rush(private)]` so it is never mass-assignable from
// request params (it's set server-side with `Changeset::put`) and never serialized into a
// response. This is the minimal shape onrush-auth needs — one `AuthUser` impl, no app-side
// query. (A fuller flow with password-reset and email confirmation is what `rush gen auth`
// emits.)
// `label_with` names a user on the derived pages: the owner column of a note (and of a post in
// the admin) prints this text, not the raw key. It prints the part of the address before the
// `@`, so the owner column shows no full address. `connect_repo` names the model with
// `actor_model::<User>()`.
#[onrush::resource]
#[rush(label_with = user_label)]
pub struct User {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
    email: String,
    #[rush(private)]
    password_hash: String,
}

/// The text that names a user on a page: the address without its domain.
fn user_label(user: &User) -> String {
    user.email
        .split('@')
        .next()
        .unwrap_or(&user.email)
        .to_string()
}

impl AuthUser for User {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    // Defaults: `IDENTITY_FIELD = "email"` and `LOGIN_PATH = "/login"`.
}

/// Password length bounds enforced at registration (12+ mirrors `rush gen auth`; the upper
/// bound keeps Argon2 from chewing on megabyte "passwords").
const PASSWORD_MIN_LEN: usize = 12;
const PASSWORD_MAX_LEN: usize = 72;

/// The non-RESTful auth surface: a plain struct with handler functions and a
/// [`routes`](AuthController::routes) bundle, mounted *inside* the browser pipeline
/// (the forms rely on its session + CSRF).
struct AuthController;

impl AuthController {
    /// The register/login/logout routes, ready to `.merge(...)` into the HTML router.
    fn routes() -> Router<AppState> {
        Router::new()
            .route("/register", get(Self::register_form).post(Self::register))
            .route("/login", get(Self::login_form).post(Self::login))
            // Forms can't send DELETE natively, so the logout button posts; the real verb
            // is also accepted for API-style clients.
            .route("/logout", post(Self::logout).delete(Self::logout))
    }

    /// The shared sign-up form: pre-fills the email and shows per-field errors. The
    /// password is never echoed back (`Field::password` ignores `value_from`).
    fn registration_form(
        session: &Session,
        values: &BTreeMap<String, String>,
        errors: &ValidationErrors,
    ) -> SafeHtml {
        Form::new(path!("/register"))
            .csrf(session.csrf_token())
            .field(
                Field::email("email")
                    .label("Email")
                    .value_from(values)
                    .errors(errors.get("email")),
            )
            .field(
                Field::password("password")
                    .label("Password")
                    .errors(errors.get("password")),
            )
            .field(
                Field::password("password_confirmation")
                    .label("Confirm password")
                    .errors(errors.get("password_confirmation")),
            )
            .actions(|row| {
                row.submit("Create account")
                    .link(path!("/login"), "Already registered? Log in")
            })
    }

    /// The shared log-in form. On failure it shows one **generic** banner — never a
    /// per-field hint that would reveal whether the email exists (no enumeration).
    fn login_form_markup(
        session: &Session,
        values: &BTreeMap<String, String>,
        error: Option<&str>,
    ) -> SafeHtml {
        let banner = match error {
            Some(message) => format!(
                "<p class=\"field--error\">{}</p>",
                onrush::view::escape_html(message)
            ),
            None => String::new(),
        };
        Form::new(path!("/login"))
            .csrf(session.csrf_token())
            .html(SafeHtml::from_trusted(banner))
            .field(Field::email("email").label("Email").value_from(values))
            .field(Field::password("password").label("Password"))
            .actions(|row| {
                row.submit("Log in")
                    .link(path!("/register"), "Need an account? Register")
            })
    }

    /// `GET /register` — the sign-up form.
    async fn register_form(session: Session) -> Result<Response> {
        let form = Self::registration_form(&session, &BTreeMap::new(), &ValidationErrors::new());
        Ok(page_template(
            &session,
            "form_page.html",
            context! { title => "Register", form => form },
        ))
    }

    /// `POST /register` — validate the email + password, hash it, create the user (the
    /// hash set server-side with `put`, never `cast`), log in, redirect.
    async fn register(
        State(state): State<AppState>,
        session: Session,
        Params(params): Params,
    ) -> Result<Response> {
        let password = params.get("password").cloned().unwrap_or_default();
        let confirmation = params
            .get("password_confirmation")
            .cloned()
            .unwrap_or_default();
        // Validate first; only spend Argon2 work when the input is otherwise valid.
        let mut changeset = Changeset::new()
            .cast(&params, User::EMAIL) // only the email is mass-assignable
            .validate_required(User::EMAIL)
            .validate_email(User::EMAIL);
        if password.chars().count() < PASSWORD_MIN_LEN {
            changeset = changeset.add_form_error(
                "password",
                format!("must be at least {PASSWORD_MIN_LEN} characters"),
            );
        } else if password.chars().count() > PASSWORD_MAX_LEN {
            changeset = changeset.add_form_error(
                "password",
                format!("must be at most {PASSWORD_MAX_LEN} characters"),
            );
        } else if password != confirmation {
            changeset =
                changeset.add_form_error("password_confirmation", "doesn't match the password");
        }
        if changeset.is_valid() {
            changeset = changeset.put(User::PASSWORD_HASH, hash_password_async(&password).await?);
        }
        match state.repo().create_with::<User>(changeset).await {
            Ok(user) => {
                // Log the new account in (cycles the session against fixation).
                session.log_in(user.id);
                // Welcome email (M-48): rendered from templates/mail/welcome.mjml and
                // enqueued for background delivery — never blocks the redirect. The
                // mailer is app state that `build_app` manages. The blog runs no jobs
                // worker, so the queued row just sits in `onrush::jobs` demonstrating
                // the enqueue.
                if let Some(mailer) = state.get::<onrush::mailer::Mailer>()
                    && let Err(e) = mailer
                        .deliver_later(
                            state.repo(),
                            onrush::mailer::Email::new()
                                .to(user.email.as_str())
                                .subject("Welcome to the blog")
                                .template(
                                    "welcome",
                                    context! { name => user.email.as_str(), url => "/" },
                                )
                                .map_err(|e| Error::internal(e.to_string()))?,
                        )
                        .await
                {
                    // Sign-up itself already succeeded (the user row is committed) —
                    // don't fail the request over a best-effort welcome email; just
                    // surface the enqueue failure so it isn't silently lost.
                    tracing::warn!(error = %e, "failed to enqueue welcome email");
                }
                Ok(redirect_with_flash(
                    &session,
                    &path!("/posts"),
                    Flash::Success,
                    "Welcome! Your account is ready.",
                ))
            }
            // A duplicate email is a validation error too. One single-column `#[unique]` makes
            // the data layer report it as `taken` on `email`, so this arm re-renders it.
            // The constraint, not a pre-check, is the guarantee: two racing sign-ups cannot
            // both win.
            Err(Error::Validation(errors)) => {
                let form = Self::registration_form(&session, &params, &errors);
                Ok(page_template_status(
                    &session,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "form_page.html",
                    context! { title => "Register", form => form },
                ))
            }
            Err(other) => Err(other),
        }
    }

    /// `GET /login` — the log-in form.
    async fn login_form(session: Session) -> Result<Response> {
        let form = Self::login_form_markup(&session, &BTreeMap::new(), None);
        Ok(page_template(
            &session,
            "form_page.html",
            context! { title => "Log in", form => form },
        ))
    }

    /// `POST /login` — authenticate and remember the user in the signed session. A bad
    /// email and a bad password share one generic message (`authenticate` also makes them
    /// timing-indistinguishable) — no user enumeration.
    async fn login(
        State(state): State<AppState>,
        session: Session,
        Params(params): Params,
    ) -> Result<Response> {
        let email = params.get("email").cloned().unwrap_or_default();
        let password = params.get("password").cloned().unwrap_or_default();
        match authenticate::<User>(state.repo(), &email, &password).await? {
            Some(user) => {
                session.log_in(user.id);
                Ok(redirect_with_flash(
                    &session,
                    &path!("/posts"),
                    Flash::Success,
                    "Welcome back!",
                ))
            }
            None => {
                let form =
                    Self::login_form_markup(&session, &params, Some("Invalid email or password."));
                Ok(page_template(
                    &session,
                    "form_page.html",
                    context! { title => "Log in", form => form },
                ))
            }
        }
    }

    /// `POST|DELETE /logout` — forget the user, back to the home page.
    async fn logout(session: Session) -> Result<Response> {
        session.log_out();
        Ok(redirect_with_flash(
            &session,
            &path!("/"),
            Flash::Success,
            "Logged out. See you soon!",
        ))
    }
}

/// The auth links for the layout/nav: "Log in / Register" when anonymous, "Log out
/// (email)" when signed in. A failed `current_user` lookup degrades to the anonymous
/// links rather than erroring a page that only wants to show a nav.
async fn auth_nav(state: &AppState, session: &Session) -> SafeHtml {
    let user = current_user::<User>(state.repo(), session)
        .await
        .ok()
        .flatten();
    let inner = match user {
        Some(user) => format!(
            "<span>Signed in as <strong>{}</strong></span>{}",
            onrush::view::escape_html(&user.email),
            Form::new(path!("/logout"))
                .method("delete")
                .csrf(session.csrf_token())
                .submit("Log out"),
        ),
        None => format!(
            r#"<a href="{}">Log in</a><a href="{}">Register</a>"#,
            path!("/login"),
            path!("/register"),
        ),
    };
    SafeHtml::from_trusted(format!(
        r#"<nav class="auth-nav" style="display:flex; gap:1rem; align-items:center; margin-bottom:1rem;">{inner}</nav>"#
    ))
}

// ---------------------------------------------------------------------------
// The post pages: derived, with two pages replaced.
// ---------------------------------------------------------------------------

/// The pages of the posts (`resources "/posts" => derived Post with PostPages`).
///
/// Every method that this type does not write comes from [`ResourcePages`]: the
/// update and destroy pages, the two actions and the bulk action. They read and
/// write through the actor, so they follow the owner rule and the read policy of
/// `Post`. The blog writes five methods:
///
/// - `index` and `show`, because they show more than the built-in pages (cards with a
///   comment count, the "recent posts" aside, the reactions, the live comments, the cover).
///   They read through `conn.as_actor()` and `conn.record`, so the read policy still applies;
/// - `new`, `create` and `edit`, which send a visitor who has not signed in to the login
///   page and then call the derived `crud::new`, `crud::create` and `crud::edit`.
struct PostPages;

/// How many posts to show on one index page.
const PER_PAGE: usize = 5;

/// A visitor who has not signed in goes to the login page. An author's page needs a login.
fn sign_in_first(conn: &Conn) -> Option<Response> {
    (!conn.session().is_logged_in()).then(|| login_redirect::<User>(conn.session()))
}

impl ResourcePages<Post> for PostPages {
    /// `GET /posts` — the paginated index. The page number rides in the query string
    /// (`/posts?page=2`). A missing or malformed value gives page 1.
    ///
    /// The posts come from `conn.as_actor()`. So the read policy of `Post` decides the rows:
    /// a visitor sees the published posts, and an author also sees their own drafts. The JSON
    /// API and MCP show the same rows.
    ///
    /// `.paginate(page, per_page)` runs two pushed-down queries, a `COUNT` and a windowed
    /// `SELECT`, and returns a [`Page`] with the rows and the total. So the nav ("page X of Y",
    /// prev/next) needs no second trip. The preload gives the comment counts in one more query,
    /// and soft-deleted posts stay hidden.
    async fn index(conn: Conn) -> Result<Response> {
        let requested = conn.input_or("page", 1usize).max(1);
        let actor = conn.actor().await;
        let posts = conn
            .as_actor()
            .await
            .query::<Post>()?
            .preload(Post::COMMENTS)
            .order_by(Post::ID, SortDir::Desc)
            .paginate(requested, PER_PAGE)
            .await?;
        let nav = auth_nav(conn.state(), conn.session()).await;
        // The "Recent posts" aside (M-50): a typed, TTL'd cache in front of the query. One
        // cache entry serves every visitor, so the query reads **published posts only**. It
        // runs on the plain repo on purpose, with that filter written out. The cache is purged
        // (with the rendered fragment below) when any `Post` changes: see `build_app`.
        let cache = conn
            .state()
            .get::<onrush::web::Cache>()
            .expect("cache managed at boot");
        let recent = cache
            .fetch(
                "recent-posts:data",
                std::time::Duration::from_secs(60),
                || async {
                    let page = conn
                        .repo()
                        .query::<Post>()
                        .filter(Post::PUBLISHED.eq(true))
                        .order_by(Post::ID, SortDir::Desc)
                        .paginate(1, 5)
                        .await?;
                    Ok(page
                        .items
                        .iter()
                        .map(|p| (p.id, p.title.clone()))
                        .collect::<Vec<_>>())
                },
            )
            .await?;
        let recent_ctx: Vec<minijinja::Value> = recent
            .iter()
            .map(|(id, title)| context! { id => id, title => title })
            .collect();
        // Shape each row for the template; pagination comes straight from `Page`'s
        // helpers (no arithmetic here). `mine` only decides which rows get a checkbox:
        // the bulk action decides again for each row.
        let me = actor.user_id_as::<Uuid>();
        let items: Vec<minijinja::Value> = posts
            .items
            .iter()
            .map(|post| {
                context! {
                    id => post.id,
                    title => post.title,
                    excerpt => truncate(&post.body, 140),
                    published => post.published,
                    comment_count => post.comments.get().len(),
                    can_publish => !post.published && me == Some(post.author_id),
                }
            })
            .collect();
        Ok(conn.render(
            "blog_posts_index.html",
            context! {
                title => "Posts",
                nav => nav,
                posts => items,
                is_empty => posts.items.is_empty() && posts.page == 1,
                page => posts.page,
                total_pages => posts.total_pages(),
                prev_page => posts.prev_page(),
                next_page => posts.next_page(),
                recent => recent_ctx,
                signed_in => me.is_some(),
                publish_url => path!("/posts/publish"),
                draft_url => path!("/posts/draft"),
            },
        ))
    }

    /// `GET /posts/new` — the derived form, for a signed-in author.
    async fn new(conn: Conn) -> Result<Response> {
        match sign_in_first(&conn) {
            Some(login) => Ok(login),
            None => crud::new::<Post>(conn).await,
        }
    }

    /// `POST /posts` — the derived create (owner stamp, field rules, a 422 form on error).
    async fn create(conn: Conn) -> Result<Response> {
        match sign_in_first(&conn) {
            Some(login) => Ok(login),
            None => crud::create::<Post>(conn).await,
        }
    }

    /// `GET /posts/{id}/edit` — the derived form. A post that the actor cannot read is a 404,
    /// and one that the actor cannot update is a 403.
    async fn edit(conn: Conn) -> Result<Response> {
        match sign_in_first(&conn) {
            Some(login) => Ok(login),
            None => crud::edit::<Post>(conn).await,
        }
    }

    /// `GET /posts/{id}` — one post with its byline, cover, live reactions and live comments.
    async fn show(conn: Conn) -> Result<Response> {
        // Through the actor, with the read policy: a draft of another author is a 404.
        let post = conn.record::<Post>().await?;
        // Whether the *viewer* owns this post. The owner-only controls render only for the
        // author. The session's user id is tamper-evident, and the server stamped the
        // author column on create.
        let is_owner = conn.session().current_user_id_as::<Uuid>() == Some(post.author_id);
        // The author's email, for the "by …" byline. The author of a post that the viewer
        // may read is public. A missing author degrades gracefully.
        let author = conn.repo().fetch::<User>(post.author_id).await?;
        // The comments list is a live widget (paginated + streamed, M-26): the page
        // number comes from the same params that `push_patch` writes back into the URL, so
        // a refresh or a shared link lands on the page of the viewer.
        let comments_page = conn.input_or("comments_page", 1usize);
        let comments_widget = live_render_with_repo(
            live_registry(conn.state()),
            conn.session(),
            conn.repo(),
            "post_comments",
            // `is_owner` is the same server-computed boolean that the Edit/Delete controls
            // below use — never client input. It travels inside the signed grant of
            // `live_container`, so a client cannot change it by joining the socket again.
            &serde_json::json!({ "post_id": post.id, "page": comments_page, "is_owner": is_owner }),
        )
        .await?;
        // The live reactions widget for *this* post: `live_render` runs the async `mount`
        // of the view on the server, so the HTTP response already holds the current count
        // (no blank first paint); the WebSocket then morphs over it. The `post_id` param is
        // granted to the session, so a client cannot change it.
        // `conn.live` also hands the view the locale of this request: the widget words its
        // count in the language of the page (`socket.locale()`, see `Reactions::mount`).
        let reactions = conn
            .live("reactions", &serde_json::json!({ "post_id": post.id }))
            .await?;
        // The owner-only controls render only for the author. Every write route checks the
        // actor anyway, so hiding the controls is a courtesy, not the guard.
        let owner_controls = is_owner.then(|| {
            let publish = (!post.published)
                .then(|| conn.action_button(&path!("/posts/{id}/publish", post.id), "Publish"));
            let delete = conn
                .form(&path!("/posts/{id}", post.id))
                .method("delete")
                .submit("Delete");
            // A `Field::file` needs the form to be multipart, set explicitly.
            let cover = conn
                .form(&path!("/posts/{id}/cover", post.id))
                .multipart(true)
                .field(Field::file("cover").label("Cover image").accept("image/*"))
                .submit("Upload cover");
            context! { publish => publish, delete => delete, cover => cover }
        });
        let comment_form = conn
            .form(&path!("/posts/{post_id}/comments", post.id))
            .field(Field::textarea("body").label("Add a comment"))
            .submit("Comment");
        let updated = (post.updated_at != post.created_at).then(|| format_epoch(post.updated_at));
        let body_lines: Vec<&str> = post.body.lines().collect();
        Ok(conn.render(
            "blog_posts_show.html",
            context! {
                title => post.title,
                published => post.published,
                author_email => author.as_ref().map(|a| a.email.as_str()),
                posted => format_epoch(post.created_at),
                updated => updated,
                cover => post.cover.as_deref(),
                body_lines => body_lines,
                reactions => reactions,
                owner => owner_controls,
                edit_href => path!("/posts/{id}/edit", post.id),
                comments_widget => comments_widget,
                comment_form => comment_form,
            },
        ))
    }
}

/// `GET /posts/trash` — the signed-in author's view of *their own* soft-deleted posts.
/// `with_trashed()` opts the query back into seeing stamped rows (the default read
/// hides them), and the `DELETED_AT.is_not_null()` filter narrows it to *only* the trashed
/// ones. The read policy of `Post` also shows the published posts of other authors, so the
/// query adds the owner rule: `Filter::owned_by(&actor)`. It is not a public page: each
/// row has CSRF-tokened restore and purge controls, so a visitor goes to the login page.
async fn trash(conn: Conn) -> Result<Response> {
    if let Some(login) = sign_in_first(&conn) {
        return Ok(login);
    }
    let actor = conn.actor().await;
    let trashed = conn
        .as_actor()
        .await
        .query::<Post>()?
        .with_trashed()
        .filter(Filter::owned_by(&actor))
        .filter(Post::DELETED_AT.is_not_null())
        .order_by(Post::ID, SortDir::Desc)
        .all()
        .await?;
    // Each row carries its two action forms, rendered to `SafeHtml`.
    let items: Vec<minijinja::Value> = trashed
        .iter()
        .map(|post| {
            let restore = conn
                .form(&path!("/posts/{id}/restore", post.id))
                .submit("Restore");
            let purge = conn
                .form(&path!("/posts/{id}/purge", post.id))
                .submit("Delete forever");
            // The rename form is a single text field with the current title.
            let rename = conn
                .form(&path!("/posts/{id}/rename", post.id))
                .field(
                    Field::text("title")
                        .label("Title")
                        .value(post.title.clone()),
                )
                .submit("Rename");
            context! {
                title => post.title,
                restore_form => restore,
                purge_form => purge,
                rename_form => rename,
            }
        })
        .collect();
    let empty_form = (!trashed.is_empty()).then(|| {
        conn.form(&path!("/posts/trash/empty"))
            .submit("Empty the trash")
    });
    Ok(conn.render(
        "trash.html",
        context! {
            title => "Trash",
            posts => items,
            is_empty => trashed.is_empty(),
            empty_form => empty_form,
        },
    ))
}

/// `POST /posts/trash/empty` — hard-delete every trashed post of the author at once.
///
/// This is one bulk statement: `purge_all` on the owner-scoped query. It cascades to the
/// comments of the deleted posts in one transaction (the post declares `#[has_many]
/// comments`). It re-checks no policy on a comment: the filter on the posts is the check.
async fn empty_trash(conn: Conn) -> Result<Response> {
    if let Some(login) = sign_in_first(&conn) {
        return Ok(login);
    }
    let actor = conn.actor().await;
    let purged = conn
        .as_actor()
        .await
        .query::<Post>()?
        .with_trashed()
        .filter(Filter::owned_by(&actor))
        .filter(Post::DELETED_AT.is_not_null())
        .purge_all()
        .await?;
    Ok(conn
        .flash(
            Flash::Success,
            &format!(
                "Trash emptied: {purged} post{} deleted for good.",
                if purged == 1 { "" } else { "s" }
            ),
        )
        .redirect(&path!("/posts/trash")))
}

/// `POST /posts/{id}/restore` — un-delete a soft-deleted post (clears `deleted_at`),
/// bringing it (and its still-present comments) back into the default reads.
///
/// Un-hiding the post of someone else is a mutation, so it is owner-only like `update` and
/// `destroy`. `ActorRepo::restore` looks among the trashed rows and applies the rule
/// itself (a scoped `fetch` cannot: a trashed row is invisible to every default read).
async fn restore_post(conn: Conn) -> Result<Response> {
    let id = conn.id_for::<Post>()?;
    let scoped = conn.as_actor().await;
    // `restore` is `false` for a hidden row that it did not restore. It is also `false`
    // for a post that is already live (as `Repo::restore` is). If the caller can still
    // see the post, it is simply already restored, and the idempotent redirect below
    // is the right answer.
    if !scoped.restore::<Post>(id).await? && scoped.fetch::<Post>(id).await?.is_none() {
        return Err(Error::not_found("no such post"));
    }
    Ok(conn
        .flash(Flash::Success, "Post restored.")
        .redirect(&path!("/posts/{id}", id)))
}

/// `POST /posts/{id}/rename` — fix the title of a trashed post before you restore it.
///
/// A default write never reaches a hidden row: `update_with` of a trashed post is the plain
/// 404. `with_trashed()` on the scoped handle asks for the row on purpose. The rules of a live
/// write still apply: the owner rule decides (a stranger gets 404 or 403), the field rules judge
/// the title, and the post stays in the trash. Only `restore` brings it back.
async fn rename_trashed(conn: Conn) -> Result<Response> {
    let id = conn.id_for::<Post>()?;
    let changeset = Changeset::new().cast(conn.params(), Post::TITLE);
    match conn
        .as_actor()
        .await
        .with_trashed()
        .update_with::<Post>(id, changeset)
        .await
    {
        Ok(_) => Ok(conn
            .flash(
                Flash::Success,
                "Title changed. The post is still in the trash.",
            )
            .redirect(&path!("/posts/trash"))),
        // Flash the reason that the data layer gives, not a fixed text. A blank, a short and a
        // long title each have their own message. A form with no title is a form-wide
        // (`_base`) error. Every other error (404, 403, 500) goes to the error pages.
        Err(Error::Validation(errors)) => {
            let reason = match errors.get("title") {
                Some(messages) => format!("Title {}.", messages.join(", ")),
                None => errors
                    .iter()
                    .flat_map(|(_, messages)| messages)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" "),
            };
            Ok(conn
                .flash(Flash::Error, &reason)
                .redirect(&path!("/posts/trash")))
        }
        Err(other) => Err(other),
    }
}

/// `POST /posts/{id}/purge` — a real hard delete (`DELETE`), bypassing the soft-delete
/// marker. *This* is what cascades to the comments of the post through the non-nullable FK.
async fn purge_post(conn: Conn) -> Result<Response> {
    // Owner-scoped, like every other write path on a post. `ActorRepo::purge` looks the row
    // up among the trashed ones too. A post that the actor cannot read (a missing post, or a
    // draft of someone else) is a 404. A published post of someone else is a 403, the
    // answer that `destroy` gives.
    if !conn
        .as_actor()
        .await
        .purge::<Post>(conn.id_for::<Post>()?)
        .await?
    {
        return Err(Error::not_found("no such post"));
    }
    Ok(conn
        .flash(Flash::Success, "Post permanently deleted.")
        .redirect(&path!("/posts/trash")))
}

/// `POST /posts/{id}/cover` — attach a cover image to a post. This is the multipart
/// route: `Conn` parses the `multipart/form-data` body of the cover
/// form, [`store_cover`] persists the bytes through the `Storage` backend under an
/// id-derived key (it sniffs the content, so a disguised non-image is rejected), and
/// the returned key is written to the post with `put`. The client never names the
/// storage object. `GET /uploads/{key}` serves the bytes back.
async fn upload_cover(conn: Conn) -> Result<Response> {
    // A cover is a mutation, so only the author may set one. Check the update rule BEFORE
    // the bytes go to storage: the storage write is outside the database transaction, and
    // the key is derived from the post id. If the check came only at `update_with`, a
    // reader of a published post could overwrite its stored cover and then get a 403.
    // `record_updatable` gives a 404 for a post that the actor cannot read and a 403 for one
    // that the actor can read but not update. The owner column never changes, so the answer
    // holds until the `update_with` below, which checks again.
    let post = conn.record_updatable::<Post>().await?;
    let repo = conn.as_actor().await;
    match store_cover(&conn, post.id).await? {
        Some(key) => {
            // `cover` is `readonly`, so a form cannot set it. `put` can. An update is partial:
            // the changeset has only this field, and the `required` fields keep their value.
            repo.update_with::<Post>(post.id, Changeset::new().put(Post::COVER, key))
                .await?;
            Ok(conn
                .flash(Flash::Success, "Cover uploaded!")
                .redirect(&path!("/posts/{id}", post.id)))
        }
        None => Ok(conn
            .flash(Flash::Error, "Please choose an image file.")
            .redirect(&path!("/posts/{id}", post.id))),
    }
}

/// `POST /posts/{post_id}/comments` — create a comment on one post. A nested route (the
/// usual shape for "a child of this post"): the post id comes from the path, and
/// `conn.under::<Post>()` reads the post under the scope of the actor. A post that the
/// actor cannot see (a draft of someone else) or that does not exist is a 404. The comment
/// is created on that handle, so `post_id` is stamped in the data layer. The form cannot
/// name it.
async fn create_comment(conn: Conn) -> Result<Response> {
    let comments = conn.under::<Post>().await?;
    let post_id = conn.route_param::<Uuid>("post_id")?;
    match comments.create::<Comment>(conn.params()).await {
        Ok(_) => Ok(conn
            .flash(Flash::Success, "Comment added!")
            .redirect(&path!("/posts/{id}", post_id))),
        // Keep the example simple: a validation failure flashes and returns to the
        // post (the form is one field; a full re-render-with-errors flow is the
        // derived create page). A rule of the whole write (`Error::invalid`, such as a full
        // thread) is a `_base` error: its reason is the flash.
        Err(Error::Validation(errors)) => {
            let why = errors
                .get("_base")
                .and_then(|reasons| reasons.first().cloned())
                .unwrap_or_else(|| "Comment can't be blank.".to_string());
            Ok(conn
                .flash(Flash::Error, &why)
                .redirect(&path!("/posts/{id}", post_id)))
        }
        Err(other) => Err(other),
    }
}

/// `DELETE /posts/{post_id}/comments/{id}` — the author of the post moderates a comment on
/// it. htmx drives it (see `_comment_item.html` and the `hx-compat` wiring in
/// `blog_posts_show.html`): a plain `DELETE` with no redirect, so an `hx-swap="outerHTML"`
/// against the empty success body just removes the row.
///
/// `Comment` has no owner column (comments are anonymous: no login is needed to write one),
/// so "the owner" means the author of the *post*. `conn.under::<Post>()` makes the comment
/// reachable only through its post. The check `may(Action::Update, &post)` asks the update
/// rule of the post (the owner), because a reader of a published post must not moderate it.
/// A reader, a stranger and a forged id pair all get the same 404 that `destroy` gives.
async fn delete_comment(conn: Conn) -> Result<Response> {
    let comments = conn.under::<Post>().await?;
    let post: Post = conn.parent().await?;
    if !conn.as_actor().await.may(Action::Update, &post).await? {
        return Err(Error::not_found("no such comment"));
    }
    if !comments
        .destroy::<Comment>(conn.id_for::<Comment>()?)
        .await?
    {
        return Err(Error::not_found("no such comment"));
    }
    Ok(().into_response())
}

// ---------------------------------------------------------------------------
// A live view: per-post reaction counters that update without a page reload —
// for *every* viewer of the post, not just the one who clicked.
// ---------------------------------------------------------------------------

/// Reaction counts per post id, shared by every connection (and by the
/// disconnected `live_render`s). In-memory on purpose: what the example
/// demonstrates is correctness *across connections* — swap in a table when you
/// need persistence across restarts.
type ReactionCounts = Arc<Mutex<HashMap<Uuid, u64>>>;

/// The PubSub topic all viewers of one post share.
fn reactions_topic(post_id: Uuid) -> String {
    format!("post:{post_id}:reactions")
}

struct Reactions {
    counts: ReactionCounts,
    post_id: Uuid,
    hearts: u64,
    /// The word for one reaction and for several, in the locale of the page.
    nouns: (String, String),
}

#[async_trait]
impl LiveView for Reactions {
    async fn mount(&mut self, params: &Value, socket: &mut Socket) {
        // Which post is this widget for? From `live_render`'s params — rendered into
        // the page as a signed grant, so a client can't remount it for another post.
        self.post_id = params
            .get("post_id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse().ok())
            .unwrap_or_default();
        self.hearts = *self.counts.lock().unwrap().get(&self.post_id).unwrap_or(&0);
        // The words come from the app catalogue (`locales/<lang>/main.ftl`), in the locale of the
        // request that rendered the page. A socket with no catalogue keeps the English words.
        let word = |id: &str, english: &str| {
            socket
                .locale()
                .message(id, &[])
                .unwrap_or_else(|| english.to_string())
        };
        self.nouns = (
            word("blog-reaction-one", "reaction"),
            word("blog-reaction-other", "reactions"),
        );
        // Every viewer of this post subscribes to the same topic…
        socket.subscribe(&reactions_topic(self.post_id));
    }

    async fn handle_event(
        &mut self,
        event: &str,
        _payload: &Value,
        socket: &mut Socket,
    ) -> EventResult {
        match event {
            "react" => {
                let hearts = {
                    let mut counts = self.counts.lock().unwrap();
                    let count = counts.entry(self.post_id).or_insert(0);
                    *count += 1;
                    *count
                };
                self.hearts = hearts;
                // …and a reaction broadcasts the new count to all of them, so every
                // open tab on this post updates at once.
                socket.broadcast(
                    &reactions_topic(self.post_id),
                    hearts.to_string().into_bytes(),
                );
                EventResult::Handled
            }
            _ => EventResult::Unhandled,
        }
    }

    async fn handle_info(&mut self, _topic: &str, message: &[u8], _socket: &mut Socket) {
        // Another viewer reacted: the broadcast carries the new count. (This view
        // subscribes to a single topic; the `topic` argument is how a multi-topic
        // view would dispatch.)
        if let Ok(hearts) = String::from_utf8_lossy(message).parse() {
            self.hearts = hearts;
        }
    }

    fn render(&self) -> String {
        // Template-first: the fragment lives in templates/reactions.html and renders
        // through the same auto-escaping engine as every page — no hand escaping.
        let noun = if self.hearts == 1 {
            &self.nouns.0
        } else {
            &self.nouns.1
        };
        self.render_template(
            "reactions.html",
            context! { hearts => self.hearts, noun => noun },
        )
    }
}

/// One row of a paginated, streamed comment list — see [`PostComments`].
#[derive(Clone)]
struct CommentRow {
    id: Uuid,
    body: String,
}

/// The posts of the viewer, kept live.
///
/// - The view subscribes to `Post` change notices.
/// - After a notice, it reads again through `socket.actor_repo()`. The owner scope of the data
///   layer decides what the viewer sees.
/// - A notice about a post of another user gives the same records. The render does not change, so
///   the view sends no frame.
/// - A notice has ids and column names only. It is a hint. Never render data from a notice.
#[derive(Default)]
struct MyPosts {
    titles: Vec<String>,
}

impl MyPosts {
    async fn reload(&mut self, socket: &Socket) {
        let Some(repo) = socket.actor_repo() else {
            return;
        };
        // The read policy of `Post` also lets the viewer read the published posts of other
        // authors, so this list adds the owner rule. An anonymous actor owns nothing, and
        // the list is empty. It never shows the posts of another user.
        let actor = socket.actor();
        self.titles = match repo.query::<Post>() {
            Ok(query) => query
                .filter(Filter::owned_by(&actor))
                .order_by(Post::CREATED_AT, SortDir::Desc)
                .limit(10)
                .all()
                .await
                .map(|rows| rows.into_iter().map(|p| p.title).collect())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
    }
}

#[async_trait]
impl LiveView for MyPosts {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        self.reload(socket).await;
        // `mount` runs two times: for the first paint on the server, and for the join of the
        // socket. Only the connected socket can receive notices.
        if socket.connected() {
            socket.subscribe_changes::<Post>();
        }
    }

    async fn handle_info(&mut self, topic: &str, message: &[u8], socket: &mut Socket) {
        if Changed::<Post>::from_info(topic, message).is_some() {
            self.reload(socket).await;
        }
    }

    fn render(&self) -> String {
        self.render_template("my_posts.html", context! { titles => self.titles.clone() })
    }
}

/// A paginated comment list for one post, kept live.
///
/// - Prev/Next re-queries and streams the new items (`rush-stream`, M-24). It patches the
///   `comments_page` of the URL (M-26), so the page survives a refresh and a reconnect.
///   `push_patch`'s target must be independently GET-able, and it is: `PostPages::show`
///   reads the same query param.
/// - The view reads through `socket.actor_repo().under::<Post>(post_id)`. So it sees the
///   comments of a post that the viewer can read, and nothing for a post that the viewer
///   cannot read.
/// - The view subscribes to the comments of its post with `subscribe_child_changes`. A
///   comment that anyone adds, or that the author deletes, makes the view read the page
///   again and stream it. The viewer sees it with no reload. A notice has ids only. It is a
///   hint: the view never renders data from it.
struct PostComments {
    post_id: Uuid,
    // Whether the mounting session owns this post — computed server-side in
    // `PostPages::show` (from the signed session, not client input) and passed in as a
    // mount param, the same tamper-evident path `post_id` itself already takes: a
    // mount param travels inside the signed grant of `live_container`, so a client can't
    // spoof ownership by re-joining the socket with a hand-edited `is_owner`. Gates the
    // per-comment delete button `_comment_item.html` renders — the write route
    // (`delete_comment`) checks the actor regardless, so this is a courtesy, not the
    // guard, mirroring `is_owner`'s existing role for the Edit/Delete controls of the post.
    is_owner: bool,
    page: usize,
    total: u64,
    total_pages: usize,
    items: Vec<CommentRow>,
}

impl Default for PostComments {
    fn default() -> Self {
        Self {
            post_id: Uuid::nil(),
            is_owner: false,
            page: 1,
            total: 0,
            total_pages: 1,
            items: Vec::new(),
        }
    }
}

impl PostComments {
    const PER_PAGE: usize = 2;

    /// Query one page of comments and apply it to `self`'s totals/items.
    /// Returns whether the query succeeded (an error leaves the previous good
    /// state in place rather than blanking the widget — a transient DB hiccup
    /// shouldn't turn a working page into an empty one).
    async fn load_page(&mut self, page_no: usize, socket: &Socket) -> bool {
        let Some(repo) = socket.actor_repo() else {
            return false;
        };
        // `under` reads the post with the scope of the viewer. A post that the viewer cannot
        // read is an error here, and the widget keeps what it has.
        let Ok(comments) = repo.under::<Post>(self.post_id).await else {
            return false;
        };
        let Ok(query) = comments.query::<Comment>() else {
            return false;
        };
        let Ok(page) = query
            .order_by(Comment::ID, SortDir::Asc)
            .paginate(page_no, Self::PER_PAGE)
            .await
        else {
            return false;
        };
        self.total = page.total;
        self.total_pages = page.total_pages();
        self.items = page
            .items
            .iter()
            .map(|c| CommentRow {
                id: c.id,
                body: c.body.clone(),
            })
            .collect();
        true
    }

    async fn reload(&mut self, socket: &Socket) {
        if !self.load_page(self.page, socket).await {
            return;
        }
        // `self.page` can be stale relative to the data: a URL edited to a page
        // number past the end (or the last comment on this page having been
        // deleted since) means the query above just returned an empty `items`
        // for an out-of-range page. Clamp into `[1, total_pages]` and re-query
        // so `items`/`total` always match whatever `page` ends up claiming to
        // show — never an empty page while `page` looks in-range.
        if self.page > self.total_pages {
            self.page = self.total_pages;
            self.load_page(self.page, socket).await;
        }
    }

    /// Replace the streamed list with the current page: O(1) per item on the wire (M-24)
    /// instead of sending the whole list again.
    fn stream_items(&self, socket: &mut Socket) {
        socket.stream_reset("comments");
        for row in &self.items {
            let html = self.item_html(row);
            socket.stream_append("comments", &row.id.to_string(), html);
        }
    }

    fn item_html(&self, row: &CommentRow) -> String {
        self.render_template(
            "_comment_item.html",
            context! { item => context! {
                id => row.id,
                body => row.body.clone(),
                post_id => self.post_id,
                is_owner => self.is_owner,
            } },
        )
    }
}

#[async_trait]
impl LiveView for PostComments {
    async fn mount(&mut self, params: &Value, socket: &mut Socket) {
        self.post_id = params
            .get("post_id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse().ok())
            .unwrap_or_default();
        self.is_owner = params
            .get("is_owner")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.page = params
            .get("page")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1) as usize;
        self.reload(socket).await;
        // `mount` runs two times: for the first paint on the server, and for the join of the
        // socket. Only the connected socket can receive notices.
        if socket.connected() {
            socket.subscribe_child_changes::<Comment>(self.post_id);
        }
    }

    async fn handle_event(
        &mut self,
        event: &str,
        _payload: &Value,
        socket: &mut Socket,
    ) -> EventResult {
        let new_page = match event {
            "next_page" if self.page < self.total_pages => self.page + 1,
            "prev_page" if self.page > 1 => self.page - 1,
            "next_page" | "prev_page" => return EventResult::Handled, // no-op at a boundary
            _ => return EventResult::Unhandled,
        };
        self.page = new_page;
        self.reload(socket).await;
        self.stream_items(socket);
        // The address bar reflects the new page, and — since the connection
        // survives — every other widget on the page (e.g. Reactions) keeps working.
        socket.push_patch(path!("/posts/{id}", self.post_id, ?comments_page = self.page));
        EventResult::Handled
    }

    async fn handle_info(&mut self, topic: &str, message: &[u8], socket: &mut Socket) {
        // A comment of this post changed (or a bulk write that might include it). Read the
        // page again through the scope of the viewer, and stream it.
        if let Some(change) = Changed::<Comment>::from_info(topic, message)
            && change.may_affect_parent(self.post_id)
        {
            self.reload(socket).await;
            self.stream_items(socket);
        }
    }

    fn render(&self) -> String {
        let items: Vec<minijinja::Value> = self
            .items
            .iter()
            .map(|c| {
                context! {
                    id => c.id,
                    body => c.body.clone(),
                    post_id => self.post_id,
                    is_owner => self.is_owner,
                }
            })
            .collect();
        self.render_template(
            "post_comments.html",
            context! {
                total => self.total,
                items => items,
                page => self.page,
                total_pages => self.total_pages,
                has_prev => self.page > 1,
                has_next => self.page < self.total_pages,
            },
        )
    }
}

/// Build the live registry, shared between the WebSocket route and the
/// `live_render` calls in handlers. Attached to the [`AppState`] with
/// `.manage(…)` at boot (see `build_app`, which `main` and the tests share); anything holding
/// the state reads it back with `state.get::<Arc<LiveRegistry>>()` — no
/// process-global statics.
fn build_live_registry() -> Arc<LiveRegistry> {
    let counts: ReactionCounts = Arc::new(Mutex::new(HashMap::new()));
    Arc::new(
        LiveRegistry::new()
            // `onrush:`-prefixed topics are server-internal, so clients may never
            // *broadcast* there — otherwise a client could flush the cache in a
            // loop via `onrush:cache` (see the Caching guide). Subscribing is
            // denied only for the cache keyspace: other reserved topics, like
            // presence's `onrush:presence:diff:*`, must stay subscribable for
            // live features to reach clients.
            .topic_policy(
                |_actor: &onrush::live::Actor, topic: &str, action: onrush::live::TopicAction| {
                    match action {
                        onrush::live::TopicAction::Broadcast => !topic.starts_with("onrush:"),
                        onrush::live::TopicAction::Subscribe => !topic.starts_with("onrush:cache"),
                    }
                },
            )
            .register::<MyPosts>("my_posts")
            .register_with("reactions", move || {
                Box::new(Reactions {
                    counts: counts.clone(),
                    post_id: Uuid::nil(),
                    hearts: 0,
                    nouns: ("reaction".to_string(), "reactions".to_string()),
                })
            })
            .register::<PostComments>("post_comments"),
    )
}

/// Fetch the managed live registry back out of the state (managed at boot, so
/// the `expect` documents a wiring bug, not a runtime condition).
fn live_registry(state: &AppState) -> &Arc<LiveRegistry> {
    state
        .get::<Arc<LiveRegistry>>()
        .expect("live registry is managed on the AppState in build_app")
}

/// The app's file-storage backend, also carried by the state via `.manage(…)`.
/// A `MemoryStorage` keeps the example self-contained (uploads live only as long
/// as the process); swap the managed value for `LocalStorage::from_env()` in dev
/// or an `Arc<dyn Storage>` over S3/GCS in production *without touching a call
/// site* — the handlers only ever see the `Storage` trait.
fn storage(state: &AppState) -> &SharedStorage {
    state
        .get::<SharedStorage>()
        .expect("storage backend is managed on the AppState in build_app")
}

/// `GET /uploads/{key}` — stream a stored object back to the browser. Loads the bytes
/// from whatever `Storage` backend is wired (memory here), sniffs the image format from
/// the content so the right `Content-Type` is sent (never trusting a client-asserted
/// one — the bytes are the truth), and 404s for an unknown key.
async fn serve_upload(State(state): State<AppState>, Path(key): Path<String>) -> Result<Response> {
    let Some(bytes) = storage(&state).load(&key).await? else {
        return Err(Error::not_found("no such upload"));
    };
    // Content-type from a tiny magic-byte sniff (the four formats UploadedFile knows).
    let content_type = match bytes.as_ref() {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xFF, 0xD8, 0xFF, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "image/gif",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => "image/webp",
        _ => "application/octet-stream",
    };
    Ok((
        [(onrush::web::axum::http::header::CONTENT_TYPE, content_type)],
        bytes,
    )
        .into_response())
}

/// Persist an uploaded cover image (if the form carried one) and return its storage key.
/// We accept only real images — sniffed from the *content*, not the `Content-Type` of
/// the client — and key the object by post id, so a new upload overwrites the old one
/// instead of leaving orphans.
async fn store_cover(conn: &Conn, post_id: Uuid) -> Result<Option<String>> {
    let Some(file) = conn.file("cover") else {
        return Ok(None);
    };
    let Some(ext) = file.image_format() else {
        // A non-image upload is dropped rather than stored — the cover stays unset.
        return Ok(None);
    };
    let key = file
        .store_in(&**storage(conn.state()), format!("covers/{post_id}.{ext}"))
        .await?;
    Ok(Some(key))
}

// ---------------------------------------------------------------------------
// Helpers.
// ---------------------------------------------------------------------------

/// Render a Unix-epoch-seconds timestamp (what `#[rush(created_at)]`/`#[rush(updated_at)]`
/// store) as a plain UTC `YYYY-MM-DD HH:MM:SSZ` string. A tiny, dependency-free
/// calendar conversion — enough to *show* a server-stamped time on the page; a real app
/// would localize/relativize it, but the point here is only that the value is present
/// and was set by the server, never the client.
fn format_epoch(secs: i64) -> String {
    // Days since the Unix epoch, and the seconds within the final day.
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    // Civil-from-days (Howard Hinnant's algorithm): turn a day count into Y/M/D without
    // a date library, correct across leap years.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02} {hh:02}:{mm:02}:{ss:02}Z")
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

async fn home(State(state): State<AppState>, session: Session) -> Result<Response> {
    // The nav is a dynamic fragment (login/logout depend on the session). It is a
    // `SafeHtml` value, so the template prints it with a plain `{{ nav }}`.
    let nav = auth_nav(&state, &session).await;
    // The viewer's own posts, a live view: `live_render_with_repo` runs its mount server-side
    // (through the page's actor), so the first paint is already current.
    let my_posts = live_render_with_repo(
        live_registry(&state),
        &session,
        state.repo(),
        "my_posts",
        &Value::Null,
    )
    .await?;
    Ok(page_template(
        &session,
        "home.html",
        context! {
            title => "Welcome to blog",
            nav => nav,
            my_posts => my_posts,
        },
    ))
}

// ---------------------------------------------------------------------------
// A page that is its own whole document (templates/hello.html), rendered with
// `render_template` — no layout, no session, no chrome. The context is built with
// `context!` (re-exported via the prelude). Contrast `home` above, which extends
// `onrush:layout` and so goes through `page_template`.
// ---------------------------------------------------------------------------

async fn hello() -> Result<Response> {
    Ok(render_template(
        "hello.html",
        context! {
            title => "Hello from a template",
            name => "rush",
        },
    ))
}

/// A static, anonymous page — rendered once on first visit, then served from the
/// in-flight static cache (ISR). It takes no `Session` and renders the layout with
/// `flash = None`, so there's no way to accidentally bake per-user content into a
/// shared cache entry. `build_app` mounts it in its own public route group, with the cache.
async fn about() -> Result<Response> {
    // No session: `layout_template` injects the shell with no CSRF/flash, so the
    // rendered page is safe to cache across sessions.
    let body = layout_template("about.html", context! { title => "About" });
    Ok(StaticPage::new(body).ttl_secs(3600).into_response())
}

// A custom MCP tool, authored with `#[mcp_tool]`: the typed parameters become its
// JSON-Schema input and `Vec<Post>` its structured result — no boilerplate, and `Post`'s
// `#[rush(private)]` fields are stripped from the output automatically. The query runs on
// the plain repo, so it has the `PUBLISHED` filter written out: it returns what every reader
// may see, whoever calls it. The CRUD tools of `Post` (`post_list`, ...) use the actor instead.
//
// Note this is a `//` comment, not a `///` one. The doc comment *is* the tool's
// description — the only thing a model reads to decide whether to call this — so it
// describes the tool and nothing else. Commentary for whoever is reading the example
// goes here instead, where it can't end up in front of an LLM.
/// Search published posts by title, most recent first.
#[mcp_tool(read_only, read)]
async fn search_posts(ctx: McpCtx, query: String, limit: Option<u32>) -> Result<Vec<Post>> {
    let limit = limit.unwrap_or(10).min(50) as usize;
    let posts = ctx
        .repo()
        .query::<Post>()
        .filter(Post::TITLE.like(format!("%{query}%")))
        .filter(Post::PUBLISHED.eq(true))
        .order_by(Post::ID, SortDir::Desc)
        .limit(limit)
        .all()
        .await?;
    Ok(posts)
}

/// Connect the repo of the app. `build_app` and the `db` commands of `main` (`blog db migrate`)
/// both connect through here, so they see the same models and the same pool limits
/// (`DATABASE_POOL_SIZE`, `DATABASE_POOL_TIMEOUT`).
pub async fn connect_repo(database_url: &str) -> onrush::Result<Repo> {
    Repo::builder()
        // Every `#[onrush::resource]` model linked into this binary registers itself,
        // so adding a resource needs no edit here — the same wiring `rush new` scaffolds.
        .register_all()
        // The user model. The derived note pages print `Author: ada`, the label of the owner
        // (`#[rush(actor)] author_id`), read as the viewer: a user whom the viewer may not read
        // prints `(hidden)`. The admin pages and the admin banner use it too.
        .actor_model::<User>()
        .pool(PoolOptions::from_env()?)
        .connect(database_url)
        .await
}

/// The blog, as one value: the wiring that `main` serves and the tests drive.
///
/// This is the shape that `rush new` scaffolds. It connects the database, applies every
/// boot-time choice with `startup()` (in the one fixed order of the framework: assets,
/// templates, template hooks, managed values, boot steps), and returns the [`Onrush`] app
/// with its router. Every route group carries a pipeline that the type system certifies, so
/// the app also boots with `RUSH_STRICT_PIPELINE=1`.
pub async fn build_app(config: Config) -> onrush::Result<(Onrush, PolicyRouter)> {
    config.validate()?;
    config.require_persistent_database()?;
    // The database is chosen entirely by `DATABASE_URL`. The dev default is
    // `sqlite:rush.db` — a real file, so posts survive a restart. To run this exact app
    // on Postgres, change nothing here: build with `--features postgres` and set
    // `DATABASE_URL=postgres://user:pass@localhost/blog`. Toasty picks the driver from the
    // URL scheme, so swapping the database is just swapping the connection string.
    let repo = connect_repo(&config.database_url).await?;
    // Idempotent: creates the tables on first run, and is a safe no-op on later boots
    // against the now-persistent database.
    repo.sync_schema().await?;
    // Background delivery (M-48): onrush-jobs owns one table (`onrush::jobs`), synced
    // the same idempotent way. The blog never runs a job worker, so `deliver_later`
    // only enqueues — nothing drains the queue — but the table still has to exist for
    // the enqueueing `INSERT` to succeed.
    onrush::jobs::sync_schema(&repo).await?;

    // The data/fragment cache (M-50): one handle, `manage`d for handlers, captured by
    // the template hook, purged over PubSub when a post changes.
    let cache = onrush::web::Cache::new();
    // The catalog of the localized copy of the framework's own pages (docs/src/i18n.md):
    // e.g. `GET /posts/{id}?locale=pl` for a post that does not exist. Only a handful of
    // `onrush-<key>` ids are translated (`locales/pl/main.ftl`); the resolver falls back
    // to the English default of the framework for the rest, so a partial catalog is never a
    // broken page, just an untranslated string. This is the copy of the *framework*: the
    // blog's own form pages are not translated.
    let i18n = onrush::i18n::I18n::from_dir(crate_dir!("locales"), onrush::i18n::langid!("en-US"))?
        .shared();

    let app = Onrush::new(config, repo)
        // `Assets::default()` is vendored + self-hosted htmx (see the
        // `onrush_view::assets` module docs) — this app instead demonstrates the CDN
        // path on purpose, since the CSP policy below allow-lists `https://unpkg.com`
        // specifically to show how that interacts with a nonce-gated `script-src`.
        // A real app choosing the CDN deliberately would make the same explicit call.
        .assets(Assets::default().htmx_cdn())
        // `crate_dir!` pins the path to *this crate's* source tree, because a bare
        // relative dir resolves against the process working directory and
        // `cargo run -p blog` is normally invoked from the workspace root. `rush new`
        // scaffolds the plain `.templates("templates")`, which is the right call for a
        // real app: `CARGO_MANIFEST_DIR` is a build-time path, so a deployed binary
        // would point at a directory that exists only on the build machine.
        .templates(crate_dir!("templates"))
        // The template-side half of the cache: `{{ cached_include(...) }}`.
        .template_env({
            let cache = cache.clone();
            move |env| onrush::web::add_cached_include(env, cache.clone())
        })
        // App-owned shared state rides on the AppState (no process-global statics):
        // the live registry, the storage backend, the cache and the mailer are `manage`d
        // once at boot and read back anywhere with `state.get::<T>()` — handlers included.
        .manage(build_live_registry())
        .manage::<SharedStorage>(Arc::new(MemoryStorage::new()))
        .manage(cache.clone())
        .manage(build_mailer()?)
        // The admin's actor picker offers the users of the blog in a select list instead of
        // a text box for an id. The list is a convenience. The server still checks who may
        // act as whom.
        .manage(AdminActorChoices::new(|state| async move {
            state
                .repo()
                .list::<User>()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|user| (AnyId::from(user.id), user.email))
                .collect()
        }))
        // The localized copy of the framework's own error pages. `ErrorPages` is per app, so
        // each app that boots in this process (every test boots one) has its own. This app renders no error page of its own
        // (`from_fn(|_, _| None)`), so the framework's pages show, in the language of the visitor.
        .error_pages(
            onrush::web::error_pages::from_fn(|_, _| None)
                .locale(onrush::i18n::error_pages_locale(i18n)),
        )
        // A real Content-Security-Policy, nonce-gated on `script-src` so it doesn't
        // have to `'unsafe-inline'` the live client's own inline `<script>`
        // (`Onrush::serve` mints the nonce every request either way; this is what
        // turns it into a sent header — see docs/src/sessions-csrf-security.md's
        // "Content-Security-Policy" section). `https://unpkg.com` is allow-listed
        // too, because of the `.htmx_cdn()` choice above — the layout pulls htmx from
        // unpkg's CDN, so the nonce (which only covers the framework's own *inline*
        // script, not that separate `<script src=...>`) isn't enough on its own. Drop
        // the CDN entry if you self-host htmx instead (the framework default, as of
        // the vendored-htmx change — see `onrush_view::assets`). If *your own*
        // templates add an inline `<script>`, tag it with this same request's nonce —
        // `Session::csp_nonce()` — or the browser will silently refuse to run it.
        //
        // `style-src` stays `'unsafe-inline'` (no nonce), on purpose: onrush's
        // built-in stylesheet renders as a plain inline `<style>` tag that doesn't
        // carry a nonce today (only the live client's own CSS does) — nonce-gating
        // `style-src` here would silently strip this app's styling. A `style-src`
        // as strict as `script-src`'s would need either a self-hosted stylesheet
        // (`Assets::stylesheet(Stylesheet::Href(...))`, checked once at CSP-policy
        // build time rather than per request) or a pre-computed `'sha256-...'` hash
        // of `DEFAULT_CSS`'s exact bytes.
        .manage(CspPolicy::new(|nonce| {
            format!(
                "default-src 'self'; script-src 'self' https://unpkg.com 'nonce-{nonce}'; \
                 style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'self'"
            )
        }))
        // Compile mail templates under templates/mail/*.mjml (M-48). This *must* run
        // after the templates dir and the `template_env` hooks are installed, so the
        // mail env resolves `mail/` under the app's dir and inherits the app's hooks
        // — which is exactly what registering it as a boot step guarantees, instead
        // of a comment asking `main` to keep two calls in the right order.
        .boot(|_state| onrush::mailer::configure_mail_templates().map(|_| ()))
        .startup()
        .await?;
    let state = app.state().clone();

    // Cluster-wide (when clustering is on) or single-node purge delivery: a broadcast on
    // this topic invalidates cached entries by key or prefix.
    cache.watch_purges(app.pubsub(), "onrush:cache");
    // Any change of a `Post` purges the recent-posts entries: a create, an update, a
    // publish, a trash, a purge and a bulk write, from the HTML pages, the JSON API, MCP
    // and the admin alike. The change notice that every write path sends is the signal. It
    // carries ids only, and the purge needs no more.
    {
        let pubsub = app.pubsub().clone();
        let mut changes = pubsub.subscribe(onrush::orm::changes::resource_topic::<Post>());
        tokio::spawn(async move {
            use onrush::pubsub::RecvError;
            // A lagged receiver still means "something changed", so purge on it too.
            while let Ok(_) | Err(RecvError::Lagged(_)) = changes.recv().await {
                pubsub.broadcast("onrush:cache", b"recent-posts:*".to_vec());
            }
        });
    }

    // The HTML surface: the browser pipeline (signed sessions, flash and CSRF).
    // `html_routes()` — generated by the `onrush::routes!` declaration up top — wires
    // every page of the blog and seeds the declared-route table that `path!`, the template
    // `path()` function and the linter resolve against. The groups below are the rest:
    //
    // - a writable admin at `/admin/posts` and `/admin/notes` (onrush-admin). It is
    //   dev-gated by default. The admin acts as an explicit actor, never `System`. Both
    //   resources are actor-aware, so in development the data layer decides: the owner
    //   rule, the read policy and the typed actions (`publish`, `draft`) come with it.
    //   In development, anyone who can open the admin can act as any user. To serve it in
    //   production, `.manage(onrush::admin::allow_in_production())` and install an edge
    //   `Policy` that grants each operation (gate on `ctx.impersonator.unwrap_or(ctx.actor)`).
    //   Without a policy, the admin refuses every operation outside development. A
    //   `#[rush(parent)]` resource such as `Comment` mounts only under its parent, with
    //   `admin_resource_nested`;
    // - the non-RESTful auth surface (register/login/logout — its own small router, which
    //   relies on the signed session and CSRF that the browser pipeline provides);
    // - the live WebSocket endpoint.
    let admin = Router::new()
        .admin_resource::<Post>("/admin/posts")
        .admin_resource::<Note>("/admin/notes");
    let html = html_routes()
        .merge(admin)
        .merge(AuthController::routes())
        .merge(onrush::live::server::routes(live_registry(&state).clone()));

    // The JSON API (generated by the onrush-json extension) runs the *api* pipeline:
    // session + request logging, CSRF only when a session cookie is present, JSON errors
    // — the right shape for token-authed clients. One builder gives full CRUD, the typed
    // actions of `Post` (`POST /api/posts/{id}/publish`, `POST /api/posts/draft`, the bulk
    // `POST /api/posts/publish`), a `/schema` endpoint and an OpenAPI 3.1 document at
    // `/api/openapi.json`: a client generator or API explorer reads it for free.
    //
    // `Post` is *actor-aware* (`#[rush(actor)] author_id`), so the generated routes run
    // through `as_actor(actor_from_request(...))` and the data layer alone decides, with no
    // edge `Policy`: a reader sees the published posts and an author also sees their own
    // drafts (the read policy), and only the author writes. The same rules hold on every
    // edge. A call with a session cookie needs `X-CSRF-Token`, and a pure Bearer client
    // does not.
    //
    // A client that retries a write sends one `Idempotency-Key` for each logical write. The
    // first request runs. A retry with the same body gets the stored answer, and the post
    // exists once. `repo.sync_schema()` above created the table of the keys.
    let json = JsonApi::new()
        .idempotency(IdempotencyConfig::default())
        .resource::<Post>("/api/posts")
        .openapi("/api/openapi.json")
        .into_router()
        // Discovery: the schema of every registered resource. `JsonApi` has no builder
        // method for it yet, so this is the one use of the `JsonResources` extension trait.
        .json_schema_index("/api/_schema")
        // A token API is exactly where cross-origin access and a request throttle
        // belong: browsers on other origins (a SPA, an API explorer) need CORS to read
        // responses, and a public token endpoint wants a ceiling on abuse. CORS reads
        // its allow-list from `RUSH_CORS_ALLOWED_ORIGINS` (unset → allow none, the safe
        // default); the rate limit allows 120 requests/minute per client IP, answering
        // `429` with a `Retry-After` past that. Both are plain layers on the raw group,
        // before the pipeline wraps it.
        .layer(from_fn_with_state(
            RateLimit::new(120, std::time::Duration::from_secs(60)),
            onrush::web::ratelimit::rate_limit_layer,
        ))
        .layer(Cors::from_env().layer());

    // MCP: expose this service over the Model Context Protocol (onrush-mcp). One builder
    // mixes a custom `#[mcp_tool]` (`search_posts`) with the CRUD and the typed actions of
    // `Post` as tools (`post_list`, `post_publish`, `post_publish_many`, `post_draft`, ...),
    // so an LLM or agent finds and calls all of them at `/mcp`.
    //
    // MCP authenticates its own callers, so it is its own group, outside the browser and API
    // pipelines (as `rush gen mcp` mounts it). A pipeline would ask a call that carries the
    // session cookie for a CSRF token, and MCP clients never send one. The call resolves its
    // actor from the session cookie here. To require OAuth, add e.g. `.oauth(OAuth::builtin()
    // .require_scope("mcp:read").client("my-client", ["https://client.example/callback"]))`:
    // onrush then serves discovery, /authorize and /token, the endpoint checks tokens that are
    // bound to its audience, and the user of the token is the actor. A write tool (create,
    // update, destroy, every action) then needs the scope `mcp:write`. It stays open here so
    // that local Claude Code works with no token.
    let mcp = Mcp::new("blog")
        .version(env!("CARGO_PKG_VERSION"))
        .tool(search_posts)
        .resource::<Post>()
        .routes("/mcp");

    // Public groups that carry their own protocol, or none: the static page, with the ISR
    // cache in front of it. `/about` takes no session, so the cache is safe to share.
    let about_page = Router::new()
        .route("/about", get(about))
        .layer(from_fn_with_state(StaticCache::in_memory(), static_cache));
    // Observability: `GET /health` (JSON probe) and `GET /metrics` (Prometheus), and the
    // framework-introspection MCP (onrush-introspect): an agent can list resources, inspect
    // the schema, read recent logs and metrics, and run read-only SQL. It is dev-gated, so it
    // is a no-op in production unless you opt in.
    let public = Router::new()
        .observability()
        .merge(onrush::introspect::IntrospectServer::new().routes("/_introspect/mcp"));

    let mut router = PolicyRouter::browser(html, state.clone())
        .merge(PolicyRouter::api(json, state))
        .merge(PolicyRouter::independently_authenticated(mcp))
        .merge(PolicyRouter::independently_authenticated(about_page))
        .merge(PolicyRouter::independently_authenticated(public));

    if app.state().is_dev() {
        // The other half of that story: the in-page dev agent. The chat panel is already
        // in every dev page (the layout injects it, like dev-reload.js); this mounts the
        // server half it talks to — without it the overlay probes, 404s, and removes
        // itself. The agent is the local `claude` CLI, spawned once per message and
        // authenticated by your Claude Code login, so there is no key to set; absent
        // Claude Code, the panel says so.
        //
        // Mounted inside `if state.is_dev()` — the same shape `rush new` scaffolds — and
        // that placement is the point rather than belt-and-braces. The endpoint's handlers
        // are dev-gated too, but that is layer 3; this is layer 2, and it exists so that a
        // bug in layer 3 is not fatal. In production the paths are absent from the route
        // table entirely, which is a stronger statement than "present and refusing".
        router = router.merge(PolicyRouter::independently_authenticated(
            onrush::introspect::AgentServer::new().routes("/__rush/dev/agent"),
        ));
    }
    Ok((app, router))
}

/// The mailer that delivers the welcome email. `LoggerAdapter` just logs.
/// Build with `--features sendgrid` and set `SENDGRID_API_KEY` to send real mail
/// instead — one representative provider swap, not all five (`SmtpAdapter`/
/// `ResendAdapter`/`PostmarkAdapter`/`SesAdapter` follow the identical
/// `builder(...).build()?` shape; see docs/src/mailers.md for each). Falls back to
/// `LoggerAdapter` when the feature's compiled in but no key is set, so this still
/// runs with zero config either way.
///
/// The app manages the value, and the sign-up handler reads it from the state. The blog runs
/// no jobs worker. A worker in another process would manage its own `Mailer` too, and read it
/// with `ctx.get::<Mailer>()` (see docs/src/mailers.md).
fn build_mailer() -> onrush::Result<onrush::mailer::Mailer> {
    #[cfg(feature = "sendgrid")]
    let mailer = match std::env::var("SENDGRID_API_KEY") {
        Ok(api_key) => onrush::mailer::Mailer::new(onrush::mailer::SendGridAdapter::new(api_key)?),
        Err(_) => onrush::mailer::Mailer::new(onrush::mailer::LoggerAdapter::new()),
    };
    #[cfg(not(feature = "sendgrid"))]
    let mailer = onrush::mailer::Mailer::new(onrush::mailer::LoggerAdapter::new());
    Ok(mailer.with_default_from(("Blog", "no-reply@example.com")))
}

// ---------------------------------------------------------------------------
// Tests: drive the whole app in-memory, end to end, through onrush-test's
// browser-like TestClient (cookie jar + CSRF auto-injection + form encoding).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use onrush::pubsub::PubSub;
    use onrush_test::TestClient;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    /// One line of bootstrap: an in-memory app behind a browser-like client.
    async fn client() -> TestClient {
        client_with_repo().await.0
    }

    /// Layer 2 of the dev agent's production-safety story: the routes are **absent**, not
    /// present-and-refusing.
    ///
    /// This is asserted through the route registry rather than over HTTP, and it has to be:
    /// `AgentServer`'s handlers 404 outside development anyway (that is layer 3), so an HTTP
    /// probe cannot tell a mounted-but-gated endpoint from an unmounted one. `routes::register`
    /// runs inside `AgentServer::routes`, so a `dev-agent` entry existing at all means
    /// `build_app` called it — which is exactly the regression: the merge was briefly
    /// outside the `if state.is_dev()` block, in the app developers copy from and the only
    /// in-repo consumer that exercises the mount.
    ///
    /// Deterministic despite the registry being process-global: every test in this binary boots
    /// through `Config::for_test()`, i.e. `Environment::Test`, which is not development — so no
    /// other test can register these routes underneath this one.
    #[tokio::test]
    async fn the_dev_agent_is_not_mounted_outside_development() {
        let (_client, _repo, _state) = client_with_state().await;
        let dev_agent: Vec<String> = onrush::web::routes::all()
            .into_iter()
            .filter(|r| r.source == "dev-agent")
            .map(|r| format!("{} {}", r.method, r.path))
            .collect();
        assert!(
            dev_agent.is_empty(),
            "the dev agent must be mounted inside `if state.is_dev()`, so a non-development \
             process has no such routes at all: {dev_agent:?}"
        );
    }

    /// The same bootstrap, keeping a repo handle so tests can assert on data the
    /// HTTP surface doesn't show (e.g. cascade-deleted comments).
    async fn client_with_repo() -> (TestClient, Repo) {
        let (client, repo, _app) = client_with_state().await;
        (client, repo)
    }

    /// A booted blog: the final router that `serve` would run, and its state.
    #[derive(Clone)]
    struct App {
        router: onrush::web::axum::Router,
        state: AppState,
    }

    impl std::ops::Deref for App {
        type Target = AppState;
        fn deref(&self) -> &AppState {
            &self.state
        }
    }

    impl App {
        /// A browser against this app: a fresh cookie jar over the same router and state, so
        /// the same database but a different session.
        fn browser(&self) -> TestClient {
            TestClient::from_final(self.router.clone(), self.state.clone())
        }
    }

    /// Boot `build_app` with `config`, through `final_router`: the same CSP, body limit and
    /// error stack as `serve`. The tests drive exactly what production serves.
    async fn boot(config: Config) -> App {
        let (app, router) = build_app(config)
            .await
            .expect("the app should boot against sqlite::memory:");
        let state = app.state().clone();
        let router = app
            .final_router(router)
            .await
            .expect("the final router should build");
        App { router, state }
    }

    /// The full bootstrap, also returning the app so a test can start a *second* browser
    /// against it (a separate cookie jar = a separate user) — the ownership tests need two
    /// users who share one database.
    ///
    /// The *same* `build_app` that `main` serves: assets, templates dir, cache hook, managed
    /// state, CSP, mail templates, i18n error pages, the mailer — applied in the fixed order
    /// of the framework by `startup()`. Nothing about the boot sequence is re-implemented
    /// here, so it can't drift from production.
    ///
    /// One test-only caveat of the process-global bits it installs: the template engine is
    /// built ONCE per process, so only the first-booted app's `template_env` hook (and
    /// therefore its `Cache`) serves template-side `cached_include` fragments for the whole
    /// binary — the *managed* data cache (`state.get::<Cache>()`) IS per-test, so assert
    /// through that, not through fragment HTML. Production is unaffected: one app per process.
    async fn client_with_state() -> (TestClient, Repo, App) {
        let app = boot(Config::for_test()).await;
        (app.browser(), app.repo().clone(), app)
    }

    /// A second browser against the same app: a fresh cookie jar over the same router +
    /// state (so the same database, a different session).
    fn second_client(app: &App) -> TestClient {
        app.browser()
    }

    /// Create a post on the *already logged-in* client (no `ensure_author`) and return its
    /// member path — for the ownership tests, which control exactly who the author is.
    async fn create_post_titled(client: &TestClient, title: &str) -> String {
        let resp = client
            .post_form("/posts", &[("title", title), ("body", "body text")])
            .await;
        resp.assert_status(303);
        resp.redirect_target().unwrap().to_string()
    }

    /// The default password used by the auth test helpers (long enough to clear the
    /// 12-char minimum the register handler enforces).
    const TEST_PASSWORD: &str = "correct horse battery";

    /// Register a fresh account for `email` and land logged-in (registration logs the
    /// new user in and redirects to `/posts`). Keeps the auth tests one line each; any
    /// test that creates a post must be logged in first, since `Post` is actor-aware.
    async fn register_and_login(client: &TestClient, email: &str) {
        client
            .post_form(
                "/register",
                &[
                    ("email", email),
                    ("password", TEST_PASSWORD),
                    ("password_confirmation", TEST_PASSWORD),
                ],
            )
            .await
            .assert_status(303)
            .assert_redirect("/posts");
    }

    #[tokio::test]
    async fn template_page_renders() {
        client()
            .await
            .get("/hello")
            .await
            .assert_ok()
            .assert_text_contains("Hello from a template") // from the .html template
            .assert_text_contains("Hello, rush!");
    }

    #[tokio::test]
    async fn home_page_renders() {
        client()
            .await
            .get("/")
            .await
            .assert_ok()
            .assert_text_contains("A rush blog");
    }

    /// This app explicitly opts into `.htmx_cdn()` (see `build_app`'s comment) so its
    /// CSP policy's `https://unpkg.com` allow-list has something to allow — pin
    /// that the rendered page actually loads htmx from there, not from the
    /// framework's own default (vendored + self-hosted, which this example ships
    /// no file for), so the two can't silently drift apart.
    #[tokio::test]
    async fn htmx_loads_from_the_cdn_the_csp_policy_allow_lists() {
        let resp = client().await.get("/").await;
        resp.assert_ok();
        assert!(
            resp.text().contains("src=\"https://unpkg.com/htmx.org@"),
            "expected the CDN-sourced htmx script tag: {}",
            resp.text()
        );
        assert!(
            !resp.text().contains("/static/vendor/htmx.min.js"),
            "must not silently fall back to the framework's vendored default: {}",
            resp.text()
        );
    }

    /// `conn.view` hands a template the row as the viewer may read it. The `read_if` column
    /// never prints for an anonymous viewer, and prints for a signed-in one. A plain
    /// `Serialize` of the model carries the column (the trap that `conn.view` avoids).
    #[tokio::test]
    async fn a_hand_written_page_prints_no_read_if_column_to_a_viewer_who_may_not_read_it() {
        let (client, repo) = client_with_repo().await;
        let memo = repo
            .create_with::<Memo>(
                Changeset::new()
                    .put(Memo::TEXT, "Paper")
                    .put(Memo::COST_NOTE, Some("COST-4711".to_string())),
            )
            .await
            .unwrap();
        // The trap: the model itself serializes the column.
        assert!(serde_json::to_string(&memo).unwrap().contains("COST-4711"));
        let url = path!("/memos/{id}", memo.id);
        let anonymous = client.get(&url).await;
        anonymous.assert_ok().assert_text_contains("Paper");
        assert!(
            !anonymous.text().contains("COST-4711"),
            "{}",
            anonymous.text()
        );
        assert!(!anonymous.text().contains("Cost:"));
        client.log_in(Uuid::new_v4());
        client
            .get(&url)
            .await
            .assert_ok()
            .assert_text_contains("Cost: COST-4711");
    }

    #[tokio::test]
    async fn about_page_is_statically_cached() {
        let client = client().await;
        // First visit: rendered and stored.
        let resp = client.get("/about").await;
        assert_eq!(resp.header("x-rush-cache"), Some("MISS"));
        resp.assert_text_contains("About this app");
        // Second visit: served from the static cache.
        assert_eq!(
            client.get("/about").await.header("x-rush-cache"),
            Some("HIT")
        );
    }

    #[tokio::test]
    async fn about_page_bypasses_shared_cache_with_a_session_cookie() {
        // Session non-access does not prove arbitrary cookies cannot affect output.
        let client = client().await;
        client.get("/register").await.assert_ok();
        for _ in 0..2 {
            let response = client.get("/about").await;
            response.assert_ok().assert_text_contains("About this app");
            assert_eq!(response.header("x-rush-cache"), None);
        }
    }

    #[tokio::test]
    async fn empty_index_invites_first_post() {
        client()
            .await
            .get("/posts")
            .await
            .assert_text_contains("No posts yet");
    }

    /// A fresh post is unpublished by default, so the index's first row always
    /// renders the draft indicator — the `.badge` pill the built-in layout
    /// stylesheet styles, the same one `posts_show.html` uses.
    #[tokio::test]
    async fn draft_posts_show_a_badge_on_the_index() {
        let client = client().await;
        create_post(&client, "Unpublished draft").await;

        client
            .get("/posts")
            .await
            .assert_ok()
            .assert_text_contains(r#"<span class="badge">Draft</span>"#);
    }

    #[tokio::test]
    async fn create_validates_required_fields() {
        // Logged in (Post is actor-aware, so create needs a session actor); then a title
        // that's too short → validation error re-renders the form (200, not a redirect).
        let client = client().await;
        ensure_author(&client).await;
        client
            .post_form("/posts", &[("title", "hi"), ("body", "")])
            .await
            .assert_status(422)
            .assert_text_contains("field--error");
    }

    #[tokio::test]
    async fn full_post_lifecycle() {
        let client = client().await;
        ensure_author(&client).await;

        // Create — the client harvests the session cookie + CSRF token itself.
        let resp = client
            .post_form(
                "/posts",
                &[
                    ("title", "Hello rush"),
                    ("body", "First post body"),
                    // Dropped: `published` is `readonly`, only the `publish` action sets it.
                    ("published", "true"),
                ],
            )
            .await;
        resp.assert_status(303);
        let location = resp.redirect_target().unwrap().to_string();
        // `created_id` reads the id of the new record from the `Location` of the redirect.
        let id: Uuid = resp.created_id();
        assert_eq!(location, format!("/posts/{id}"));

        // Show. The form could not publish it.
        let show = client.follow_redirect(&resp).await;
        show.assert_ok();
        show.assert_text_contains(r#"<span class="badge">draft</span>"#);
        // `visible_text` is what a reader sees: no tags, no entities.
        assert!(show.visible_text().contains("Hello rush"));

        // Index now lists it.
        client
            .get("/posts")
            .await
            .assert_text_contains("Hello rush");

        // Delete via _method override on the member path.
        client
            .submit("delete", &location, &[])
            .await
            .assert_status(303)
            .assert_redirect("/posts");
    }

    /// The recent-posts data cache (M-50), proven end-to-end through *this test's own*
    /// managed `Cache` — not through the rendered page, whose main post list would show
    /// the same titles even with the cache deleted. `render_index` fills
    /// `recent-posts:data` via `cache.fetch`; a create broadcasts `recent-posts:*` on
    /// `onrush:cache`; the `watch_purges` watcher (wired to this test's PubSub in
    /// `client_with_state`) applies it asynchronously — so the purge is polled, then
    /// the next render must repopulate with the new post.
    #[tokio::test]
    async fn recent_posts_data_cache_fills_and_purges_end_to_end() {
        let (client, _repo, state) = client_with_state().await;
        ensure_author(&client).await;
        let cache = state
            .get::<onrush::web::Cache>()
            .expect("cache managed in the test bootstrap")
            .clone();

        /// Render the index until the data cache is populated, and hand back what it
        /// holds. Polling on *content* rather than reading once is what makes this
        /// test deterministic: every create broadcasts a purge that `watch_purges`
        /// applies asynchronously, so one that was in flight can land just after a
        /// render refilled the cache — which is fine (the render after it refills
        /// again) but would fail a single read.
        async fn render_until_cached(
            client: &TestClient,
            cache: &onrush::web::Cache,
        ) -> std::sync::Arc<Vec<(Uuid, String)>> {
            for _ in 0..100 {
                client.get("/posts").await.assert_ok();
                if let Some(cached) = cache.get::<Vec<(Uuid, String)>>("recent-posts:data") {
                    return cached;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("render_index never left `recent-posts:data` populated");
        }

        // The aside lists published posts only: it is one entry for every visitor.
        let first = create_post_titled(&client, "First").await;
        publish(&client, &first).await;
        // The index render fills the data cache through `cache.fetch`.
        let filled = render_until_cached(&client, &cache).await;
        assert!(filled.iter().any(|(_, title)| title == "First"));

        // A change notice of `Post` makes the purge; the watcher processes it
        // asynchronously — poll the cache directly (no GETs in between, which would refill it).
        let second = create_post_titled(&client, "Second").await;
        publish(&client, &second).await;
        let mut purged = false;
        for _ in 0..100 {
            if cache
                .get::<Vec<(Uuid, String)>>("recent-posts:data")
                .is_none()
            {
                purged = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(purged, "recent-posts:data was not purged after a change");

        // The next render re-fetches: the repopulated value carries the new post.
        let mut refilled = render_until_cached(&client, &cache).await;
        for _ in 0..100 {
            if refilled.iter().any(|(_, title)| title == "Second") {
                break;
            }
            // A purge from the publish can land after a render refilled the cache.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            cache.purge_all();
            refilled = render_until_cached(&client, &cache).await;
        }
        assert!(refilled.iter().any(|(_, title)| title == "Second"));
        // A draft never reaches the aside.
        let draft = create_post_titled(&client, "Secret draft").await;
        cache.purge_all();
        let after = render_until_cached(&client, &cache).await;
        assert!(
            !after.iter().any(|(_, title)| title == "Secret draft"),
            "{draft}"
        );
    }

    /// The fragment contract (M-50), pinned against a *private* engine and cache — the
    /// process-global engine binds `cached_include` to one arbitrary test's cache (see
    /// `client_with_state`), so the contract is only testable deterministically off the
    /// global. Loads the real partial source: first render caches, a second render with
    /// different kwargs but the same key still serves the cached HTML, and a purge
    /// makes the next render re-render.
    #[test]
    fn cached_include_serves_cached_fragment_until_purged() {
        let cache = onrush::web::Cache::new();
        // `base_environment()`, not a bare `minijinja::Environment::new()`: the
        // partial now calls `path(...)` (verified paths, Deliverable 4), which
        // only a real onrush template environment registers.
        let mut env = onrush::view::templating::base_environment();
        env.add_template(
            "_recent_posts.html",
            include_str!("../templates/_recent_posts.html"),
        )
        .unwrap();
        env.add_template(
            "page.html",
            "{{ cached_include('_recent_posts.html', 'recent-posts:html', 60, posts=posts) }}",
        )
        .unwrap();
        onrush::web::add_cached_include(&mut env, cache.clone());

        let render = |posts: minijinja::Value| {
            env.get_template("page.html")
                .unwrap()
                .render(context! { posts => posts })
                .unwrap()
        };

        // Miss: renders the partial with the kwargs and caches the HTML under the key.
        let out = render(minijinja::Value::from(vec![
            context! { id => 1, title => "Alpha" },
        ]));
        assert!(out.contains("Alpha"));

        // Hit: same key, different kwargs — the cached HTML wins (kwargs are only
        // consulted on a miss; vary the data → vary the key).
        let beta = minijinja::Value::from(vec![context! { id => 2, title => "Beta" }]);
        let out = render(beta.clone());
        assert!(out.contains("Alpha"));
        assert!(!out.contains("Beta"));

        // Purge: the next render re-renders with the current kwargs.
        cache.purge_all();
        let out = render(beta);
        assert!(out.contains("Beta"));
    }

    /// A well-formed post id no test ever creates (a malformed one is a 404 too, for a
    /// different reason: the path segment does not parse as a `Uuid`).
    const ABSENT_POST: &str = "0190aaaa-0000-7000-8000-000000000999";

    #[tokio::test]
    async fn unknown_post_is_404() {
        client()
            .await
            .get(&format!("/posts/{ABSENT_POST}"))
            .await
            .assert_status(404);
    }

    // ----- auth & author ownership ---------------------------------------------------

    #[tokio::test]
    async fn register_creates_an_account_and_logs_in() {
        let client = client().await;
        // Registration redirects to /posts; the cycled session cookie carries the login.
        register_and_login(&client, "ada@example.com").await;
        // The nav now greets the signed-in user (proves `current_user` resolves).
        client
            .get("/")
            .await
            .assert_ok()
            .assert_text_contains("Signed in as")
            .assert_text_contains("ada@example.com");
    }

    #[tokio::test]
    async fn register_validates_email_and_password() {
        let client = client().await;
        // A bad email + too-short password re-renders the form (422), keeping the email.
        let resp = client
            .post_form(
                "/register",
                &[
                    ("email", "not-an-email"),
                    ("password", "short"),
                    ("password_confirmation", "short"),
                ],
            )
            .await;
        resp.assert_status(422);
        resp.assert_text_contains("field--error");
        resp.assert_text_contains("not-an-email");
        // Nobody was logged in.
        client.get("/").await.assert_text_contains("Log in");
    }

    #[tokio::test]
    async fn register_rejects_a_password_confirmation_mismatch() {
        let client = client().await;
        let resp = client
            .post_form(
                "/register",
                &[
                    ("email", "mismatch@example.com"),
                    ("password", "correct horse battery"),
                    ("password_confirmation", "different horse battery"),
                ],
            )
            .await;
        resp.assert_status(422);
        resp.assert_text_contains("doesn't match the password");
    }

    #[tokio::test]
    async fn login_with_good_then_bad_credentials() {
        let client = client().await;
        register_and_login(&client, "grace@example.com").await;
        // Log out, then back in with the right password → redirect to /posts.
        client
            .submit("delete", "/logout", &[])
            .await
            .assert_status(303)
            .assert_redirect("/");
        client
            .post_form(
                "/login",
                &[("email", "grace@example.com"), ("password", TEST_PASSWORD)],
            )
            .await
            .assert_status(303)
            .assert_redirect("/posts");

        // A wrong password and an unknown email share one generic message — no
        // enumeration — and log nobody in.
        client.submit("delete", "/logout", &[]).await;
        let wrong = client
            .post_form(
                "/login",
                &[
                    ("email", "grace@example.com"),
                    ("password", "nope nope nope"),
                ],
            )
            .await;
        wrong.assert_ok();
        wrong.assert_text_contains("Invalid email or password.");
        let unknown = client
            .post_form(
                "/login",
                &[("email", "nobody@example.com"), ("password", TEST_PASSWORD)],
            )
            .await;
        unknown.assert_ok();
        unknown.assert_text_contains("Invalid email or password.");
    }

    #[tokio::test]
    async fn logout_clears_the_session() {
        let client = client().await;
        register_and_login(&client, "logout@example.com").await;
        client.get("/").await.assert_text_contains("Signed in as");
        client
            .submit("delete", "/logout", &[])
            .await
            .assert_redirect("/");
        client.get("/").await.assert_text_contains("Log in");
    }

    #[tokio::test]
    async fn anonymous_visitor_is_redirected_from_new_post() {
        // `GET /posts/new` requires a logged-in author → 303 to the login page.
        let resp = client().await.get("/posts/new").await;
        resp.assert_status(303);
        assert_eq!(resp.header("location"), Some("/login"));
    }

    #[tokio::test]
    async fn creating_a_post_stamps_the_author() {
        let (client, repo) = client_with_repo().await;
        register_and_login(&client, "writer@example.com").await;
        let post_path = create_post_titled(&client, "Owned post").await;
        let id = id_of(&post_path);
        // The author column was stamped from the session actor: the signed-in user, looked up by email.
        let post = repo.fetch::<Post>(id).await.unwrap().unwrap();
        let user = repo
            .find_by(User::EMAIL, "writer@example.com")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(post.author_id, user.id);
        // The show page renders the author byline.
        client
            .get(&post_path)
            .await
            .assert_ok()
            .assert_text_contains("by writer@example.com");
    }

    /// `connect_repo` names the user model, and `User` has a `label_with`. The owner column of a
    /// note prints the title "Author" and the label of the user, not "Author id" and the key.
    /// The label has no domain, so the page shows no email address.
    #[tokio::test]
    async fn the_derived_notes_index_prints_the_owner_as_a_label() {
        let (client, repo, _state) = client_with_state().await;
        register_and_login(&client, "owner@example.com").await;
        let owner = repo
            .find_by(User::EMAIL, "owner@example.com")
            .await
            .unwrap()
            .unwrap();
        repo.create_with::<Note>(
            Changeset::new()
                .put(Note::TEXT, "A note")
                .put(Note::AUTHOR_ID, owner.id),
        )
        .await
        .unwrap();
        let html = client.get("/notes").await.assert_ok().text().to_string();
        assert!(html.contains("Author"), "{html}");
        assert!(!html.contains("Author id"), "{html}");
        assert!(
            html.contains("owner</a>") || html.contains(">owner<"),
            "{html}"
        );
        // The nav prints the signed-in address, so look at the table only.
        let table = &html[html.find("<table").unwrap()..html.find("</table>").unwrap()];
        assert!(!table.contains("owner@example.com"), "{table}");
        assert!(!table.contains(&owner.id.to_string()), "{table}");
    }

    #[tokio::test]
    async fn show_page_shows_edit_only_to_the_owner() {
        let (client, _repo, state) = client_with_state().await;
        register_and_login(&client, "owner@example.com").await;
        let post_path = create_post_titled(&client, "Mine").await;
        publish(&client, &post_path).await;

        // The owner sees the Edit control.
        client
            .get(&post_path)
            .await
            .assert_ok()
            .assert_text_contains("Edit");

        // A different logged-in user views the same (published) post: byline yes, Edit no.
        let other = second_client(&state);
        register_and_login(&other, "intruder@example.com").await;
        let html = other.get(&post_path).await.assert_ok().text().to_string();
        assert!(html.contains("by owner@example.com"), "{html}");
        assert!(
            !html.contains(">Edit<"),
            "non-owner must not see Edit: {html}"
        );
    }

    #[tokio::test]
    async fn a_non_owner_cannot_edit_or_delete_another_users_post() {
        let (client, _repo, state) = client_with_state().await;
        register_and_login(&client, "first@example.com").await;
        let post_path = create_post_titled(&client, "First's post").await;

        // A second user (fresh cookie jar against the same app) is owner-scoped out:
        // edit 404s, update 404s, and delete 404s (hide-don't-leak).
        let intruder = second_client(&state);
        register_and_login(&intruder, "second@example.com").await;
        intruder
            .get(&format!("{post_path}/edit"))
            .await
            .assert_status(404);
        intruder
            .submit("put", &post_path, &[("title", "hijacked"), ("body", "x")])
            .await
            .assert_status(404);
        intruder
            .submit("delete", &post_path, &[])
            .await
            .assert_status(404);

        // The post is untouched and still owned by the first user.
        client
            .get(&post_path)
            .await
            .assert_ok()
            .assert_text_contains("First's post");

        // Once the post is published the stranger can READ it (the read policy), but
        // still cannot write it: the owner rule stays on every write.
        publish(&client, &post_path).await;
        intruder.get(&post_path).await.assert_ok();
        intruder
            .get(&format!("{post_path}/edit"))
            .await
            .assert_status(403);
        intruder
            .submit("put", &post_path, &[("title", "hijacked"), ("body", "x")])
            .await
            .assert_status(403);
        intruder
            .submit("delete", &post_path, &[])
            .await
            .assert_status(403);
        intruder
            .post_form(&format!("{post_path}/publish"), &[])
            .await
            .assert_status(403);
        client
            .get(&post_path)
            .await
            .assert_ok()
            .assert_text_contains("First's post");
    }

    // ----- comments: the relationships showcase ------------------------------------

    /// Ensure the client is logged in as a default author. `Post` is actor-aware now, so
    /// every create needs a session actor. Registering the fixed author the first time
    /// logs the client in (303 → /posts); a later call re-renders the "email taken" form
    /// (200) but the original login still rides in the cookie jar, so the client stays
    /// authenticated either way.
    async fn ensure_author(client: &TestClient) {
        client
            .post_form(
                "/register",
                &[
                    ("email", "author@example.com"),
                    ("password", TEST_PASSWORD),
                    ("password_confirmation", TEST_PASSWORD),
                ],
            )
            .await;
    }

    /// Publish the post at `post_path` through the typed action, as the logged-in author.
    async fn publish(client: &TestClient, post_path: &str) {
        client
            .post_form(&format!("{post_path}/publish"), &[])
            .await
            .assert_status(303)
            .assert_redirect(post_path);
    }

    /// The post id in a member path.
    fn id_of(post_path: &str) -> Uuid {
        post_path.trim_start_matches("/posts/").parse().unwrap()
    }

    /// Create a post (as the default author) and return its member path (`/posts/{id}`).
    async fn create_post(client: &TestClient, title: &str) -> String {
        ensure_author(client).await;
        let resp = client
            .post_form("/posts", &[("title", title), ("body", "body text")])
            .await;
        resp.assert_status(303);
        resp.redirect_target().unwrap().to_string()
    }

    #[tokio::test]
    async fn comments_are_created_and_listed_on_the_post_page() {
        let client = client().await;
        let post_path = create_post(&client, "Post with comments").await;

        // The fresh post shows an empty comment section with the form.
        client
            .get(&post_path)
            .await
            .assert_ok()
            .assert_text_contains("0 comments")
            .assert_text_contains("Add a comment");

        // Comments post to the nested member path and land back on the post.
        client
            .post_form(&format!("{post_path}/comments"), &[("body", "first!")])
            .await
            .assert_status(303)
            .assert_redirect(&post_path);
        client
            .post_form(&format!("{post_path}/comments"), &[("body", "second")])
            .await
            .assert_status(303);

        // The show page lists them in creation order, with the count.
        let html = client.get(&post_path).await.assert_ok().text().to_string();
        assert!(html.contains("2 comments"), "{html}");
        let (first, second) = (
            html.find("first!").expect("first comment shown"),
            html.find("second").expect("second comment shown"),
        );
        assert!(first < second, "comments are ordered by id");
    }

    #[tokio::test]
    async fn index_counts_comments_via_preload() {
        let client = client().await;
        let with = create_post(&client, "Commented post").await;
        create_post(&client, "Quiet post").await;
        client
            .post_form(&format!("{with}/comments"), &[("body", "hi")])
            .await
            .assert_status(303);

        // The index preloads every post's comments in one query and shows counts.
        let html = client.get("/posts").await.assert_ok().text().to_string();
        assert!(html.contains("1 comment"), "{html}");
        assert!(html.contains("0 comments"), "{html}");
    }

    /// Next JSON frame from a real WS connection (bounded wait), skipping any
    /// non-text transport frame.
    async fn recv_ws_json(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> serde_json::Value {
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
                .await
                .expect("frame within timeout")
                .expect("stream open")
                .expect("no transport error")
            {
                Message::Text(t) => return serde_json::from_str(&t).unwrap(),
                _ => continue,
            }
        }
    }

    type Ws = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// Join the `post_comments` live view of `post_id` over a real WebSocket, as an anonymous
    /// visitor, and return the socket with the first render frame. `TestClient` never performs
    /// a WebSocket upgrade, so the router of the app is bound to a real listener.
    async fn join_comments(app: &App, post_id: Uuid) -> (Ws, serde_json::Value) {
        let router = app.router.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            onrush::web::axum::serve(listener, router).await.unwrap();
        });

        // Grant the mount params into a fresh session exactly as `PostPages::show` does
        // via `live_render`, then sign that session into the cookie of the connection
        // — mirrors `live_container_with`'s own contract (a Join needs a matching grant).
        let session = Session::empty();
        let params = serde_json::json!({ "post_id": post_id, "page": 1 });
        onrush::live::live_container_with(&session, "post_comments", &params, SafeHtml::default());
        let csrf = session.csrf_token();
        let params_json = serde_json::to_string(&params).unwrap();

        let mut request = format!("ws://{addr}/live/websocket")
            .into_client_request()
            .unwrap();
        let cookie = format!(
            "{}={}",
            onrush::web::session::COOKIE_NAME,
            session.sign(app.secret())
        );
        request
            .headers_mut()
            .insert("Cookie", cookie.parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(request)
            .await
            .expect("ws upgrade");
        ws.send(Message::Text(
            serde_json::json!({
                "t": "join", "ref": "r1", "view": "post_comments",
                "csrf": csrf, "params": params_json,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let render = recv_ws_json(&mut ws).await;
        (ws, render)
    }

    /// A comment that someone adds appears in an open page with no reload. The view
    /// subscribes to the comments of its post (`subscribe_child_changes`) and reads again
    /// through `socket.actor_repo()`. A comment on another post sends nothing.
    #[tokio::test]
    async fn a_new_comment_appears_live_in_an_open_page() {
        let (client, _repo, app) = client_with_state().await;
        register_and_login(&client, "live@example.com").await;
        let post_path = create_post_titled(&client, "Live comments").await;
        publish(&client, &post_path).await;
        let other_path = create_post_titled(&client, "Other post").await;
        publish(&client, &other_path).await;
        let (mut ws, first) = join_comments(&app, id_of(&post_path)).await;
        assert!(first["html"].as_str().unwrap().contains("0 comments"));

        // A comment on another post: no frame.
        client
            .post_form(&format!("{other_path}/comments"), &[("body", "elsewhere")])
            .await
            .assert_status(303);
        let nothing = tokio::time::timeout(std::time::Duration::from_millis(300), ws.next()).await;
        assert!(nothing.is_err(), "a comment of another post sends nothing");

        // A comment on this post: the view sends the page again and streams the item.
        client
            .post_form(&format!("{post_path}/comments"), &[("body", "hello live")])
            .await
            .assert_status(303);
        let (mut saw_render, mut saw_stream) = (false, false);
        for _ in 0..2 {
            let frame = recv_ws_json(&mut ws).await;
            match frame["t"].as_str().unwrap() {
                "render" => {
                    saw_render = true;
                    assert!(frame["html"].as_str().unwrap().contains("1 comment"));
                }
                "stream" => {
                    saw_stream = true;
                    assert!(frame["ops"].as_array().unwrap().iter().any(|op| {
                        op["html"]
                            .as_str()
                            .is_some_and(|h| h.contains("hello live"))
                    }));
                }
                other => panic!("unexpected frame type {other}"),
            }
        }
        assert!(saw_render && saw_stream);
    }

    #[tokio::test]
    async fn comments_paginate_via_patch_without_a_socket_teardown() {
        let (client, _repo, state) = client_with_state().await;
        register_and_login(&client, "author@example.com").await;
        let post_path = create_post_titled(&client, "Paginated comments").await;
        // The socket below belongs to an anonymous session. It reads the comments of a post
        // that an anonymous reader may read, so the post is published.
        publish(&client, &post_path).await;
        let post_id = id_of(&post_path);

        // Three comments, two per page (PostComments::PER_PAGE) -> two pages.
        // `create_comment` always redirects on success (see the other comment
        // tests above), so this asserts the same 303 they do, not a 2xx.
        for body in ["first", "second", "third"] {
            client
                .post_form(&format!("{post_path}/comments"), &[("body", body)])
                .await
                .assert_status(303);
        }

        // Page 1 renders via the disconnected live_render, no JS needed.
        client
            .get(&post_path)
            .await
            .assert_ok()
            .assert_text_contains("first")
            .assert_text_contains("second");

        // `TestClient` never performs a real WS upgrade — bind the SAME router and
        // state (same in-memory DB, same live registry `client` already exercised)
        // to a real listener for the one assertion that needs it.
        let (mut ws, render) = join_comments(&state, post_id).await;
        assert_eq!(render["t"], "render");
        let html = render["html"].as_str().unwrap();
        assert!(html.contains("first") && html.contains("second") && !html.contains("third"));

        ws.send(Message::Text(
            serde_json::json!({"t": "event", "ref": "r1", "event": "next_page", "payload": {}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();

        // handle_event queues stream_reset + one stream_append, then push_patch —
        // both frames arrive from the same callback; order between them isn't
        // asserted (push_render sends Render, then Stream, then Patch, but this
        // view's re-render is byte-different so a Render frame precedes both too —
        // read the first three frames and sort by tag).
        let mut saw_stream = false;
        let mut saw_patch = false;
        for _ in 0..3 {
            let frame = recv_ws_json(&mut ws).await;
            match frame["t"].as_str().unwrap() {
                "render" => {
                    let html = frame["html"].as_str().unwrap();
                    assert!(html.contains("third"));
                }
                "stream" => {
                    saw_stream = true;
                    let ops = frame["ops"].as_array().unwrap();
                    assert_eq!(ops[0]["op"], "reset");
                    assert!(ops[1..].iter().any(|op| {
                        op["op"] == "insert" && op["html"].as_str().unwrap().contains("third")
                    }));
                }
                "patch" => {
                    saw_patch = true;
                    assert_eq!(frame["to"], format!("/posts/{post_id}?comments_page=2"));
                    assert_eq!(frame["replace"], false);
                }
                other => panic!("unexpected frame type {other}"),
            }
        }
        assert!(saw_stream && saw_patch);

        // prev_page: back to page 1 — the mirror image of the next_page round
        // trip above (Fix C: prev_page was previously untested).
        ws.send(Message::Text(
            serde_json::json!({"t": "event", "ref": "r1", "event": "prev_page", "payload": {}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();

        let mut saw_stream = false;
        let mut saw_patch = false;
        for _ in 0..3 {
            let frame = recv_ws_json(&mut ws).await;
            match frame["t"].as_str().unwrap() {
                "render" => {
                    let html = frame["html"].as_str().unwrap();
                    assert!(html.contains("first") && html.contains("second"));
                }
                "stream" => {
                    saw_stream = true;
                    let ops = frame["ops"].as_array().unwrap();
                    assert_eq!(ops[0]["op"], "reset");
                    assert!(ops[1..].iter().any(|op| {
                        op["op"] == "insert" && op["html"].as_str().unwrap().contains("first")
                    }));
                    assert!(ops[1..].iter().any(|op| {
                        op["op"] == "insert" && op["html"].as_str().unwrap().contains("second")
                    }));
                }
                "patch" => {
                    saw_patch = true;
                    assert_eq!(frame["to"], format!("/posts/{post_id}?comments_page=1"));
                    assert_eq!(frame["replace"], false);
                }
                other => panic!("unexpected frame type {other}"),
            }
        }
        assert!(saw_stream && saw_patch);

        // Boundary no-op: prev_page while already at page 1. `handle_event`'s
        // guard falls through to `EventResult::Handled` with no state change,
        // so `push_render`'s Render frame is byte-identical and skipped, and no
        // `stream_reset`/`push_patch` was ever queued — nothing should arrive
        // on the wire at all. A short bounded wait for ANY frame must time out.
        ws.send(Message::Text(
            serde_json::json!({"t": "event", "ref": "r1", "event": "prev_page", "payload": {}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let nothing_arrived =
            tokio::time::timeout(std::time::Duration::from_millis(300), ws.next()).await;
        assert!(
            nothing_arrived.is_err(),
            "boundary no-op must not emit a render/stream/patch frame, got {nothing_arrived:?}"
        );

        // The connection survived (no teardown) through all of the above: a
        // further ping still round-trips.
        ws.send(Message::Text(r#"{"t":"ping"}"#.to_string().into()))
            .await
            .unwrap();
        assert_eq!(recv_ws_json(&mut ws).await["t"], "pong");
    }

    /// Fix B regression: mounting `PostComments` with a `comments_page` past the
    /// real last page must clamp `self.page` down and re-query, not strand the
    /// widget on a page whose `items` is empty forever (a stuck "Page 50 of 2"
    /// with a Prev button that only decrements one page per click). Exercised
    /// through `live_render` — the same disconnected-mount path `Posts::show`
    /// uses — so this doesn't need a real WS round trip.
    #[tokio::test]
    async fn comments_page_out_of_range_clamps_to_the_last_real_page() {
        let (client, repo) = client_with_repo().await;
        register_and_login(&client, "author@example.com").await;
        let post_path = create_post_titled(&client, "Out of range page").await;
        publish(&client, &post_path).await;
        let post_id = id_of(&post_path);

        // Three comments, two per page (PostComments::PER_PAGE) -> two real pages.
        for body in ["first", "second", "third"] {
            client
                .post_form(&format!("{post_path}/comments"), &[("body", body)])
                .await
                .assert_status(303);
        }

        let registry = build_live_registry();
        let session = Session::empty();
        let params = serde_json::json!({ "post_id": post_id, "page": 50 });
        let html = live_render_with_repo(&registry, &session, &repo, "post_comments", &params)
            .await
            .expect("post_comments mounts");

        // Clamped to the last real page (2), showing its real content ("third",
        // the only comment on page 2) — never an empty "page 50".
        assert!(html.contains("Page 2 of 2"), "{html}");
        assert!(html.contains("third"), "{html}");
        assert!(!html.contains("Page 50"), "{html}");
    }

    #[tokio::test]
    async fn blank_comment_is_rejected_with_a_flash() {
        let client = client().await;
        let post_path = create_post(&client, "Strict post").await;
        // The comment changeset enforces the declared `required` on body; the
        // example keeps the failure handling simple (flash + redirect back).
        client
            .post_form(&format!("{post_path}/comments"), &[("body", "")])
            .await
            .assert_status(303)
            .assert_redirect(&post_path);
        client
            .get(&post_path)
            .await
            .assert_text_contains("Comment can't be blank.")
            .assert_text_contains("0 comments");
    }

    #[tokio::test]
    async fn commenting_on_a_missing_post_is_404() {
        client()
            .await
            .post_form(
                &format!("/posts/{ABSENT_POST}/comments"),
                &[("body", "ghost")],
            )
            .await
            .assert_status(404);
    }

    /// The htmx-driven delete button (`_comment_item.html`, `delete_comment`): the
    /// post's own author can remove a comment on their post. `delete_comment` is a
    /// plain native `DELETE` route (no `_method` override — that convention is
    /// dispatched at the route level by `RouterExt::resources`, which this
    /// hand-registered nested route doesn't go through), so the test drives it with
    /// a real `DELETE` via `request()` and the `X-CSRF-Token` header — exactly what
    /// the delete button's own `hx-delete` sends in the browser (the layout puts it in
    /// `hx-headers`), not the form-field CSRF `submit()` injects for resource routes.
    #[tokio::test]
    async fn comment_delete_by_the_post_owner_succeeds() {
        let (client, repo) = client_with_repo().await;
        let post_path = create_post(&client, "Moderated post").await;
        client
            .post_form(&format!("{post_path}/comments"), &[("body", "spam")])
            .await
            .assert_status(303);
        let comment_id = repo.query::<Comment>().first().await.unwrap().unwrap().id;
        assert_eq!(repo.count::<Comment>().await.unwrap(), 1);

        // `post_form`'s own auto-injected token is consumed on use (single-use, by
        // design — see onrush-test's docs); re-scrape a fresh one from the show
        // page's `<meta name="csrf-token">`, the same tag that the layout's `hx-headers` reads.
        client.get(&post_path).await.assert_ok();
        let token = client
            .csrf_token()
            .expect("show page embeds a csrf-token meta");
        client
            .request(
                "DELETE",
                &format!("{post_path}/comments/{comment_id}"),
                &[("X-CSRF-Token", &token)],
                Vec::new(),
            )
            .await
            .assert_status(200);
        assert_eq!(repo.count::<Comment>().await.unwrap(), 0);
    }

    /// The same hide-don't-leak 404 that `destroy` gives a non-owner:
    /// `Comment` carries no actor column of its own, so `delete_comment` authorizes
    /// by asking the update rule of the *post*. A different logged-in user (not just
    /// anonymous) must be refused, and the comment must survive untouched. The post is
    /// first a draft (hidden: the `under` read is a 404) and then published (readable:
    /// only the `may(Update)` check refuses the reader).
    #[tokio::test]
    async fn comment_delete_by_a_non_owner_is_404() {
        let (author, repo, app) = client_with_state().await;
        let post_path = create_post(&author, "Someone else's post").await;
        author
            .post_form(&format!("{post_path}/comments"), &[("body", "keep me")])
            .await
            .assert_status(303);
        let comment_id = repo.query::<Comment>().first().await.unwrap().unwrap().id;
        let delete_path = format!("{post_path}/comments/{comment_id}");

        // A second, unrelated account, in its own browser.
        let stranger = second_client(&app);
        register_and_login(&stranger, "not-the-author@example.com").await;
        let delete_as_stranger = || async {
            // A fresh token under the session of the stranger: scrape it from any page that
            // renders one (the register redirect's own response carries no csrf-token meta).
            stranger.get("/posts").await.assert_ok();
            let token = stranger
                .csrf_token()
                .expect("the page embeds a csrf-token meta");
            stranger
                .request(
                    "DELETE",
                    &delete_path,
                    &[("X-CSRF-Token", &token)],
                    Vec::new(),
                )
                .await
                .assert_status(404);
            assert_eq!(repo.count::<Comment>().await.unwrap(), 1);
        };
        // The post is a draft: the stranger cannot read it, so `under` is a 404.
        delete_as_stranger().await;
        // The author publishes it: the stranger reads the post, and only the
        // `may(Action::Update, &post)` check still refuses.
        publish(&author, &post_path).await;
        stranger.get(&post_path).await.assert_ok();
        delete_as_stranger().await;
    }

    /// Soft delete first, then a hard purge — and the cascade fires only on the purge.
    ///
    /// `destroy` now *soft*-deletes (Post carries `#[rush(soft_delete)] deleted_at`): the
    /// post row stays in the table (hidden from default reads) and its comments come
    /// along for the ride, un-cascaded. Only `purge` issues a real `DELETE`, and *that*
    /// is when Toasty's engine cascades through the non-nullable FK and removes the
    /// comments. This replaces the old hard-delete cascade assertion — the cascade is
    /// real, it just waits for the purge.
    #[tokio::test]
    async fn destroying_soft_deletes_and_purge_cascades_to_comments() {
        let (client, repo) = client_with_repo().await;
        let post_path = create_post(&client, "Doomed post").await;
        let id = id_of(&post_path);
        client
            .post_form(&format!("{post_path}/comments"), &[("body", "soon gone")])
            .await
            .assert_status(303);
        assert_eq!(repo.count::<Comment>().await.unwrap(), 1);

        // A soft destroy hides the post from default reads…
        client
            .submit("delete", &post_path, &[])
            .await
            .assert_status(303)
            .assert_redirect("/posts");
        // …so the default count sees zero, but the row (and its comments) still exist:
        // soft delete does NOT cascade.
        assert_eq!(repo.count::<Post>().await.unwrap(), 0);
        assert_eq!(
            repo.query::<Post>().with_trashed().count().await.unwrap(),
            1
        );
        assert_eq!(repo.count::<Comment>().await.unwrap(), 1);

        // Purge is the real DELETE: the post is gone for good and the cascade through
        // the non-nullable FK finally removes its comments.
        assert!(repo.purge::<Post>(id).await.unwrap());
        assert_eq!(
            repo.query::<Post>().with_trashed().count().await.unwrap(),
            0
        );
        assert_eq!(repo.count::<Comment>().await.unwrap(), 0);
    }

    /// "Empty the trash" is one bulk `purge_all` on the owner-scoped query. It cascades to the
    /// comments of the deleted posts, and it touches nothing else: not a live post of the
    /// author, and not a trashed post of another author (even a published one, which the
    /// read policy lets the author read).
    #[tokio::test]
    async fn emptying_the_trash_purges_the_authors_trashed_posts_and_their_comments() {
        let (client, repo, app) = client_with_state().await;
        register_and_login(&client, "cleaner@example.com").await;
        let live = create_post_titled(&client, "Still live").await;
        let doomed_a = create_post_titled(&client, "Doomed A").await;
        let doomed_b = create_post_titled(&client, "Doomed B").await;
        for path in [&live, &doomed_a, &doomed_b] {
            client
                .post_form(&format!("{path}/comments"), &[("body", "a comment")])
                .await
                .assert_status(303);
        }
        // Another author trashes a published post.
        let other = second_client(&app);
        register_and_login(&other, "bystander@example.com").await;
        let theirs = create_post_titled(&other, "Theirs, published").await;
        publish(&other, &theirs).await;
        other
            .post_form(&format!("{theirs}/comments"), &[("body", "theirs")])
            .await
            .assert_status(303);
        other
            .submit("delete", &theirs, &[])
            .await
            .assert_status(303);
        for path in [&doomed_a, &doomed_b] {
            client.submit("delete", path, &[]).await.assert_status(303);
        }
        assert_eq!(repo.count::<Comment>().await.unwrap(), 4);

        // The trash page lists the two own posts, and no post of another author.
        client
            .get("/posts/trash")
            .await
            .assert_ok()
            .assert_text_contains("Doomed A")
            .assert_text_contains("Empty the trash");

        client
            .post_form("/posts/trash/empty", &[])
            .await
            .assert_status(303)
            .assert_redirect("/posts/trash");
        let all = |repo: &Repo| {
            let repo = repo.clone();
            async move { repo.query::<Post>().with_trashed().count().await.unwrap() }
        };
        // Two posts purged (and their comments, by cascade). The live post and the post of
        // the other author remain, with their comments.
        assert_eq!(all(&repo).await, 2);
        assert_eq!(repo.count::<Comment>().await.unwrap(), 2);
        assert!(repo.fetch::<Post>(id_of(&live)).await.unwrap().is_some());
        let theirs_trashed = repo
            .query::<Post>()
            .with_trashed()
            .filter(Post::ID.eq(id_of(&theirs)))
            .count()
            .await
            .unwrap();
        assert_eq!(theirs_trashed, 1);
    }

    /// The read policy shows a published post to every author, trashed or not, so the trash
    /// page adds the owner rule. A trashed post of another author is not in your trash, and you
    /// cannot restore or purge it.
    #[tokio::test]
    async fn another_authors_trashed_published_post_is_not_in_my_trash() {
        let (client, _repo, app) = client_with_state().await;
        register_and_login(&client, "mine@example.com").await;
        let post_path = create_post_titled(&client, "Published then trashed").await;
        publish(&client, &post_path).await;
        client
            .submit("delete", &post_path, &[])
            .await
            .assert_status(303);

        let other = second_client(&app);
        register_and_login(&other, "other@example.com").await;
        let html = other
            .get("/posts/trash")
            .await
            .assert_ok()
            .text()
            .to_string();
        assert!(!html.contains("Published then trashed"), "{html}");
        // The post is readable (published), so the refusal is a 403, not a 404.
        other
            .post_form(&format!("{post_path}/restore"), &[])
            .await
            .assert_status(403);
        other
            .post_form(&format!("{post_path}/purge"), &[])
            .await
            .assert_status(403);
        client
            .get("/posts/trash")
            .await
            .assert_ok()
            .assert_text_contains("Published then trashed");
    }

    // ----- auto timestamps -----------------------------------------------------------

    #[tokio::test]
    async fn show_page_displays_the_server_stamped_created_at() {
        let client = client().await;
        let post_path = create_post(&client, "Timestamped post").await;
        // The post page shows a "Posted <epoch>" line from the server-stamped
        // `created_at`. A fresh post hasn't been edited, so updated == created and only
        // the "Posted" half renders.
        client
            .get(&post_path)
            .await
            .assert_ok()
            .assert_text_contains("Posted ");
    }

    #[test]
    fn format_epoch_renders_a_known_instant() {
        // 2021-01-01T00:00:00Z is 1_609_459_200 epoch seconds.
        assert_eq!(format_epoch(1_609_459_200), "2021-01-01 00:00:00Z");
        assert_eq!(format_epoch(0), "1970-01-01 00:00:00Z");
    }

    // ----- pagination -----------------------------------------------------------------

    /// The index page with the "Recent posts" sidebar cut off the front. That aside is
    /// a *cached fragment* keyed process-wide (`recent-posts:html`) listing the five
    /// newest titles, so it is both page-independent and — in this test binary —
    /// served from whichever app booted first (see `client_with_state`). Assertions
    /// about what a given page of the paginated list shows have to look past it.
    fn post_list(html: &str) -> &str {
        html.split_once("</aside>").map_or(html, |(_, rest)| rest)
    }

    #[tokio::test]
    async fn index_pages_through_posts_with_prev_next_nav() {
        let client = client().await;
        // Seven posts → two pages at 5/page. Titles encode their order so we can assert
        // which window each page shows.
        for n in 1..=7 {
            create_post(&client, &format!("Paged post {n:02}")).await;
        }

        // Page 1 (`GET /posts`, no ?page= → 1): the 5 newest (07..03, desc by id), a
        // "Page 1 of 2", and a Next link but no working Prev.
        let page1 = client.get("/posts").await.assert_ok().text().to_string();
        assert!(page1.contains("Page 1 of 2"), "{page1}");
        assert!(page1.contains("Paged post 07"), "{page1}");
        assert!(page1.contains("Paged post 03"), "{page1}");
        assert!(!post_list(&page1).contains("Paged post 02"), "{page1}");
        assert!(page1.contains("/posts?page=2"), "{page1}");

        // Page 2 (`?page=2`, straight through `index`'s params): the remaining 2
        // (02, 01), "Page 2 of 2", a Prev link back to page 1.
        let page2 = client
            .get("/posts?page=2")
            .await
            .assert_ok()
            .text()
            .to_string();
        assert!(page2.contains("Page 2 of 2"), "{page2}");
        assert!(page2.contains("Paged post 02"), "{page2}");
        assert!(page2.contains("Paged post 01"), "{page2}");
        // Against the *list* only: the "Recent posts" aside above it lists the five
        // newest titles on every page, post 03 included, so a whole-page `!contains`
        // here would be asserting about the sidebar rather than about pagination.
        assert!(!post_list(&page2).contains("Paged post 03"), "{page2}");
        assert!(page2.contains("/posts?page=1"), "{page2}");

        // A malformed ?page= falls back to page 1 rather than erroring.
        let fallback = client
            .get("/posts?page=banana")
            .await
            .assert_ok()
            .text()
            .to_string();
        assert!(fallback.contains("Page 1 of 2"), "{fallback}");
    }

    // ----- soft delete: trash / restore / purge --------------------------------------

    #[tokio::test]
    async fn trash_lists_soft_deleted_posts_and_hides_them_from_the_index() {
        let client = client().await;
        let post_path = create_post(&client, "To be trashed").await;

        // Soft-delete via the normal delete button.
        client
            .submit("delete", &post_path, &[])
            .await
            .assert_status(303);

        // The index no longer shows it…
        let index = client.get("/posts").await.assert_ok().text().to_string();
        assert!(!index.contains("To be trashed"), "{index}");
        // …but the trash view does, with restore/purge controls.
        client
            .get("/posts/trash")
            .await
            .assert_ok()
            .assert_text_contains("To be trashed")
            .assert_text_contains("Restore")
            .assert_text_contains("Delete forever");
    }

    /// The trash is private: it lists rows every default read hides *and* hands out
    /// restore/purge controls, so it needs a login and shows only the viewer's own posts.
    #[tokio::test]
    async fn trash_requires_a_login_and_lists_only_the_viewers_own_posts() {
        let (client, _repo, state) = client_with_state().await;
        register_and_login(&client, "trash-owner@example.com").await;
        let post_path = create_post_titled(&client, "Trashed by owner").await;
        client
            .submit("delete", &post_path, &[])
            .await
            .assert_status(303);

        // An anonymous visitor gets no listing at all — just the login redirect.
        let anon = second_client(&state);
        let resp = anon.get("/posts/trash").await;
        resp.assert_status(303);
        assert_eq!(resp.header("location"), Some("/login"));

        // A different logged-in user sees an empty trash, not the owner's post (and so
        // no restore/purge form for it either).
        let other = second_client(&state);
        register_and_login(&other, "trash-intruder@example.com").await;
        let html = other
            .get("/posts/trash")
            .await
            .assert_ok()
            .text()
            .to_string();
        assert!(!html.contains("Trashed by owner"), "{html}");
        assert!(!html.contains("Delete forever"), "{html}");
        assert!(html.contains("Trash is empty"), "{html}");

        // The owner still sees their own trashed post.
        client
            .get("/posts/trash")
            .await
            .assert_ok()
            .assert_text_contains("Trashed by owner");
    }

    #[tokio::test]
    async fn restore_brings_a_trashed_post_back() {
        let client = client().await;
        let post_path = create_post(&client, "Resurrected").await;
        client
            .submit("delete", &post_path, &[])
            .await
            .assert_status(303);

        // Restore via the trash route, then the post is visible again on the index.
        client
            .post_form(&format!("{post_path}/restore"), &[])
            .await
            .assert_status(303)
            .assert_redirect(&post_path);
        client
            .get("/posts")
            .await
            .assert_ok()
            .assert_text_contains("Resurrected");
    }

    #[tokio::test]
    async fn restoring_an_already_live_own_post_is_an_idempotent_redirect() {
        let (client, _repo, state) = client_with_state().await;
        register_and_login(&client, "owner@example.com").await;
        let post_path = create_post_titled(&client, "Still live").await;
        // Never trashed: restore is a no-op for the owner (as it was before D8) ...
        client
            .post_form(&format!("{post_path}/restore"), &[])
            .await
            .assert_status(303)
            .assert_redirect(&post_path);
        // ... but another user's live post is still a 404 for a stranger.
        let intruder = second_client(&state);
        register_and_login(&intruder, "intruder@example.com").await;
        intruder
            .post_form(&format!("{post_path}/restore"), &[])
            .await
            .assert_status(404);
    }

    #[tokio::test]
    async fn a_non_owner_cannot_restore_another_users_trashed_post() {
        let (client, _repo, state) = client_with_state().await;
        register_and_login(&client, "owner@example.com").await;
        let post_path = create_post_titled(&client, "Owner's trash").await;
        client
            .submit("delete", &post_path, &[])
            .await
            .assert_status(303);

        // A second user (fresh cookie jar, so a valid CSRF token of their own) is
        // owner-scoped out: restore 404s and the post stays hidden.
        let intruder = second_client(&state);
        register_and_login(&intruder, "intruder@example.com").await;
        intruder
            .post_form(&format!("{post_path}/restore"), &[])
            .await
            .assert_status(404);
        let index = client.get("/posts").await.assert_ok().text().to_string();
        assert!(!index.contains("Owner's trash"), "{index}");

        // The owner still can.
        client
            .post_form(&format!("{post_path}/restore"), &[])
            .await
            .assert_status(303);
        client
            .get("/posts")
            .await
            .assert_ok()
            .assert_text_contains("Owner's trash");
    }

    /// `#[invariant(create)]` on `Comment` binds every writer. The page answers a comment on a
    /// trashed post with a 404, because the post is hidden. The trusted `Repo` and
    /// `Actor::System` skip every `#[policy]`, so the invariant refuses them with its `422`.
    #[tokio::test]
    async fn a_trashed_post_takes_no_comment_from_any_writer() {
        let (client, repo) = client_with_repo().await;
        let post_path = create_post(&client, "Closing time").await;
        let id = id_of(&post_path);
        client
            .submit("delete", &post_path, &[])
            .await
            .assert_status(303);
        let comment = |body: &str| {
            Changeset::<Comment>::new()
                .put(Comment::BODY, body)
                .put(Comment::POST_ID, id)
        };

        // A reader: the post is hidden, so `under::<Post>()` is the plain 404.
        client
            .post_form(&format!("{post_path}/comments"), &[("body", "too late")])
            .await
            .assert_status(404);
        // The trusted repo and `System`: no policy, so the invariant is the only gate.
        let refused = repo
            .create_with::<Comment>(comment("from a seed"))
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, Error::Validation(_))
                && format!("{refused:?}").contains("in the trash"),
            "{refused:?}"
        );
        let refused = repo
            .as_actor(Actor::System)
            .create_with::<Comment>(comment("from a job"))
            .await
            .unwrap_err();
        assert!(matches!(refused, Error::Validation(_)), "{refused:?}");
        assert_eq!(repo.count::<Comment>().await.unwrap(), 0);

        // The rule judges the state of the post, not its history: after a restore it passes.
        client
            .post_form(&format!("{post_path}/restore"), &[])
            .await
            .assert_status(303);
        repo.create_with::<Comment>(comment("welcome back"))
            .await
            .unwrap();
        assert_eq!(repo.count::<Comment>().await.unwrap(), 1);
    }

    /// `#[invariant(aggregate, touched_by(Comment))]` on `Post` counts the comments of the post
    /// before the commit. The page, the trusted `Repo` and `Actor::System` all meet it, and a
    /// write that removes a comment makes room again.
    #[tokio::test]
    async fn a_full_thread_takes_no_comment_from_any_writer() {
        let (client, repo) = client_with_repo().await;
        let post_path = create_post(&client, "Busy thread").await;
        let id = id_of(&post_path);
        let comment = |body: String| {
            Changeset::<Comment>::new()
                .put(Comment::BODY, body)
                .put(Comment::POST_ID, id)
        };
        for n in 0..COMMENT_LIMIT {
            repo.create_with::<Comment>(comment(format!("comment {n}")))
                .await
                .unwrap();
        }
        // The page: a reader may comment, and the rule says the thread is full.
        let full = client
            .post_form(&format!("{post_path}/comments"), &[("body", "one more")])
            .await;
        full.assert_status(303);
        client
            .follow_redirect(&full)
            .await
            .assert_ok()
            .assert_text_contains("This thread is full.");
        assert_eq!(repo.count::<Comment>().await.unwrap(), COMMENT_LIMIT);
        // A job and the trusted repo meet the same rule.
        let refused = repo
            .create_with::<Comment>(comment("from a seed".to_string()))
            .await
            .unwrap_err();
        assert!(matches!(&refused, Error::Validation(_)), "{refused:?}");
        let refused = repo
            .as_actor(Actor::System)
            .create_with::<Comment>(comment("from a job".to_string()))
            .await
            .unwrap_err();
        assert!(matches!(refused, Error::Validation(_)), "{refused:?}");
        assert_eq!(repo.count::<Comment>().await.unwrap(), COMMENT_LIMIT);

        // Taking one away makes room for one.
        let first = repo.query::<Comment>().first().await.unwrap().unwrap();
        assert!(repo.destroy::<Comment>(first.id).await.unwrap());
        repo.create_with::<Comment>(comment("room again".to_string()))
            .await
            .unwrap();
        assert_eq!(repo.count::<Comment>().await.unwrap(), COMMENT_LIMIT);
    }

    /// A default write of a trashed post is the plain 404. `with_trashed()` on the scoped
    /// handle (the rename form of the trash page) writes it on purpose, under the rules of a live
    /// write: the post stays in the trash, and a stranger still cannot touch it.
    #[tokio::test]
    async fn a_trashed_post_is_renamed_with_trashed_before_restore() {
        let (client, repo, app) = client_with_state().await;
        register_and_login(&client, "owner@example.com").await;
        let post_path = create_post_titled(&client, "Teh draft").await;
        let id = id_of(&post_path);
        client
            .submit("delete", &post_path, &[])
            .await
            .assert_status(303);

        // The default scoped write: the row is hidden, so it is the plain 404.
        let owner = repo
            .find_by(User::EMAIL, "owner@example.com")
            .await
            .unwrap()
            .unwrap();
        let scoped = repo.as_actor(Actor::user(owner.id));
        let hidden = scoped
            .update_with::<Post>(id, Changeset::new().put(Post::TITLE, "Not reached"))
            .await
            .unwrap_err();
        assert_eq!(hidden.status_code(), 404, "{hidden:?}");

        // The trash page offers the rename form. The form writes through `with_trashed()`.
        let trash = client.get("/posts/trash").await.assert_ok().text();
        assert!(trash.contains(&format!("{post_path}/rename")), "{trash}");
        client
            .post_form(&format!("{post_path}/rename"), &[("title", "The draft")])
            .await
            .assert_status(303)
            .assert_redirect("/posts/trash");
        let trash = client.get("/posts/trash").await.assert_ok().visible_text();
        assert!(trash.contains("Title changed."), "{trash}");
        let stored = repo.with_trashed().fetch_or_404::<Post>(id).await.unwrap();
        assert_eq!(stored.title, "The draft");
        assert!(stored.deleted_at.is_some(), "the post stays in the trash");

        // The field rules still judge the title, and the flash names the reason.
        client
            .post_form(&format!("{post_path}/rename"), &[("title", "no")])
            .await
            .assert_status(303);
        let trash = client.get("/posts/trash").await.assert_ok().visible_text();
        assert!(trash.contains("Title should be at least 3"), "{trash}");
        let stored = repo.with_trashed().fetch_or_404::<Post>(id).await.unwrap();
        assert_eq!(stored.title, "The draft");

        // A stranger does not reach the draft of another author: 404, not a rename.
        let intruder = second_client(&app);
        register_and_login(&intruder, "intruder@example.com").await;
        intruder
            .post_form(&format!("{post_path}/rename"), &[("title", "Hijacked")])
            .await
            .assert_status(404);

        // Restore brings the fixed title back to the index.
        client
            .post_form(&format!("{post_path}/restore"), &[])
            .await
            .assert_status(303);
        let index = client.get("/posts").await.assert_ok().visible_text();
        assert!(index.contains("The draft"), "{index}");
    }

    /// A cloned `TestClient` is the same browser (one cookie jar), so parallel tasks can share
    /// a login. Ten comments land at once, and each one runs the invariant on the locked post.
    #[tokio::test]
    async fn parallel_comments_from_one_browser_all_land() {
        let (client, repo) = client_with_repo().await;
        let post_path = create_post(&client, "Busy post").await;
        let tasks: Vec<_> = (0..10)
            .map(|n| {
                let browser = client.clone();
                let path = format!("{post_path}/comments");
                tokio::spawn(async move {
                    browser
                        .post_form(&path, &[("body", &format!("comment {n}"))])
                        .await
                        .assert_status(303);
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(repo.count::<Comment>().await.unwrap(), 10);
        let page = client.get(&post_path).await.assert_ok().visible_text();
        assert!(page.contains("10 comments"), "{page}");
    }

    #[tokio::test]
    async fn purge_permanently_removes_a_trashed_post() {
        let (client, repo) = client_with_repo().await;
        let post_path = create_post(&client, "Gone for good").await;
        let id = id_of(&post_path);
        client
            .submit("delete", &post_path, &[])
            .await
            .assert_status(303);

        // Purge: a real hard delete, redirecting back to the (now-empty) trash.
        client
            .post_form(&format!("{post_path}/purge"), &[])
            .await
            .assert_status(303)
            .assert_redirect("/posts/trash");
        // The row is gone even when looking through `with_trashed`.
        assert_eq!(
            repo.query::<Post>()
                .with_trashed()
                .filter(Post::ID.eq(id))
                .count()
                .await
                .unwrap(),
            0
        );
    }

    /// Purge is an irreversible member write, so it is owner-scoped like edit/delete: a
    /// second user posting to another author's purge route gets the same hide-don't-leak
    /// 404, and the trashed row survives for its owner to purge (or restore).
    #[tokio::test]
    async fn a_non_owner_cannot_purge_another_users_trashed_post() {
        let (client, repo, state) = client_with_state().await;
        register_and_login(&client, "keeper@example.com").await;
        let post_path = create_post_titled(&client, "Not yours to burn").await;
        let id = id_of(&post_path);
        client
            .submit("delete", &post_path, &[])
            .await
            .assert_status(303);

        let intruder = second_client(&state);
        register_and_login(&intruder, "arsonist@example.com").await;
        intruder
            .post_form(&format!("{post_path}/purge"), &[])
            .await
            .assert_status(404);

        // The trashed row is untouched…
        assert_eq!(
            repo.query::<Post>()
                .with_trashed()
                .filter(Post::ID.eq(id))
                .count()
                .await
                .unwrap(),
            1
        );
        // …and its owner can still purge it.
        client
            .post_form(&format!("{post_path}/purge"), &[])
            .await
            .assert_status(303)
            .assert_redirect("/posts/trash");
    }

    // ----- file storage + uploads -----------------------------------------------------

    /// The smallest possible PNG byte prefix is enough for the content sniff to accept
    /// it as an image (the route only needs the magic bytes).
    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, b'r', b'e', b's', b't',
    ];

    #[tokio::test]
    async fn cover_upload_round_trips_through_storage_and_shows_on_the_post() {
        let client = client().await;
        let post_path = create_post(&client, "Post with a cover").await;

        // Upload a cover via the multipart route (text fields + one file part).
        client
            .post_multipart(
                &format!("{post_path}/cover"),
                &[],
                &[("cover", "cat.png", "image/png", TINY_PNG)],
            )
            .await
            .assert_status(303)
            .assert_redirect(&post_path);

        // The post page now references the stored image…
        let html = client.get(&post_path).await.assert_ok().text().to_string();
        let key = "covers/".to_string() + post_path.trim_start_matches("/posts/") + ".png";
        assert!(html.contains(&format!("/uploads/{key}")), "{html}");

        // …and `GET /uploads/{key}` serves the stored bytes back, sniffed as a PNG (the
        // ASCII tail of the payload survives the response's lossy-UTF-8 text view).
        let served = client.get(&format!("/uploads/{key}")).await;
        served.assert_ok();
        assert_eq!(served.header("content-type"), Some("image/png"));
        assert!(served.text().contains("rest"), "served the stored bytes");
    }

    /// `cover` and `published` are `readonly`: no form, JSON body or MCP call can set them.
    #[tokio::test]
    async fn readonly_columns_are_not_mass_assignable() {
        let (client, repo) = client_with_repo().await;
        let post_path = create_post(&client, "Readonly check").await;
        client
            .submit(
                "put",
                &post_path,
                &[
                    ("title", "Readonly check, edited"),
                    ("cover", "covers/forged.png"),
                    ("published", "true"),
                ],
            )
            .await
            .assert_status(303);
        let post = repo
            .fetch::<Post>(id_of(&post_path))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(post.cover, None);
        assert!(!post.published);
        let created = client
            .post_json(
                "/api/posts",
                &serde_json::json!({"title":"Via JSON","body":"x","published":true,"cover":"x"}),
            )
            .await;
        created.assert_status(201);
        assert_eq!(created.json()["published"], false);
        assert!(created.json()["cover"].is_null());
    }

    /// Only the author may upload a cover. A visitor and another user can read a published
    /// post, but their upload is refused before the bytes reach storage. The stored cover
    /// keeps the bytes of the author.
    #[tokio::test]
    async fn a_non_owner_cannot_replace_the_cover_of_a_published_post() {
        const OTHER_PNG: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, b'e', b'v', b'i', b'l',
        ];
        let (client, _repo, app) = client_with_state().await;
        register_and_login(&client, "owner@example.com").await;
        let post_path = create_post_titled(&client, "A post with a cover").await;
        publish(&client, &post_path).await;
        client
            .post_multipart(
                &format!("{post_path}/cover"),
                &[],
                &[("cover", "cat.png", "image/png", TINY_PNG)],
            )
            .await
            .assert_status(303);
        let key = "/uploads/covers/".to_string() + post_path.trim_start_matches("/posts/") + ".png";

        let visitor = second_client(&app);
        let stranger = second_client(&app);
        register_and_login(&stranger, "stranger@example.com").await;
        for other in [&visitor, &stranger] {
            other
                .post_multipart(
                    &format!("{post_path}/cover"),
                    &[],
                    &[("cover", "evil.png", "image/png", OTHER_PNG)],
                )
                .await
                .assert_status(403);
        }
        let served = client.get(&key).await;
        served.assert_ok();
        assert!(served.text().contains("rest"), "the author's bytes stay");
        assert!(
            !served.text().contains("evil"),
            "a non-owner replaced the cover"
        );
    }

    #[tokio::test]
    async fn a_non_image_upload_is_rejected_and_leaves_no_cover() {
        let client = client().await;
        let post_path = create_post(&client, "No cover for you").await;
        // A "file" whose content isn't an image: the sniff fails, the cover stays unset.
        client
            .post_multipart(
                &format!("{post_path}/cover"),
                &[],
                &[("cover", "evil.png", "image/png", b"#!/bin/sh\nrm -rf /")],
            )
            .await
            .assert_status(303);
        let html = client.get(&post_path).await.assert_ok().text().to_string();
        assert!(!html.contains("/uploads/"), "{html}");
    }

    #[tokio::test]
    async fn unknown_upload_key_is_404() {
        client()
            .await
            .get("/uploads/covers/does-not-exist.png")
            .await
            .assert_status(404);
    }

    // ----- onrush-json extension: a JSON CRUD API generated from the Post resource --

    #[tokio::test]
    async fn json_schema_describes_writable_fields() {
        let resp = client().await.get("/api/posts/schema").await;
        let schema = resp.assert_ok().json();
        assert_eq!(schema["name"], "Post");
        // Introspection the extension reads: writable fields with their types.
        let fields = schema["fields"].as_array().unwrap();
        assert!(
            fields
                .iter()
                .any(|f| f["name"] == "title" && f["type"] == "text")
        );
        // `published` and `cover` are `readonly`: the schema offers no field to write them.
        for name in ["published", "cover"] {
            assert!(
                !fields.iter().any(|f| f["name"] == name),
                "{name} is not writable"
            );
        }
    }

    #[tokio::test]
    async fn json_schema_reports_declared_constraints() {
        // The `#[rush(...)]` constraints on `Post` show up in the schema — the same
        // rules the changeset enforces (single source of truth).
        let schema = client().await.get("/api/posts/schema").await.json();
        let title = schema["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "title")
            .unwrap();
        let cons = title["constraints"].as_array().unwrap();
        assert!(cons.iter().any(|c| c == "required"));
        assert!(cons.iter().any(|c| c["max_len"] == 140));
        assert!(cons.iter().any(|c| c["min_len"] == 3));
    }

    #[tokio::test]
    async fn json_create_then_list_and_show() {
        let client = client().await;
        // `Post` is actor-aware: the JSON CRUD routes through `as_actor(session)` (no edge
        // policy installed), so a caller must be logged in. The TestClient shares one
        // cookie jar, so logging in via the HTML form leaves the session cookie on the
        // later JSON calls — which then create/scope to that user.
        register_and_login(&client, "json@example.com").await;

        // POST a new post as JSON. The author is stamped from the session actor (never
        // mass-assignable), so the body carries only the writable fields.
        let resp = client
            .post_json(
                "/api/posts",
                &serde_json::json!({"title":"Via JSON","body":"hi","published":true}),
            )
            .await;
        resp.assert_status(201);
        let created = resp.json();
        assert_eq!(created["title"], "Via JSON");
        let id = created["id"].as_str().unwrap();

        // It comes back through the JSON list and show endpoints — the list is now
        // owner-scoped, so it contains exactly this user's post.
        client
            .get("/api/posts")
            .await
            .assert_text_contains("Via JSON");
        client.get(&format!("/api/posts/{id}")).await.assert_ok();
    }

    /// A retried write with the same `Idempotency-Key` creates one post. The retry gets the
    /// stored answer, marked `Idempotent-Replayed`. A new body under the same key is a 422.
    #[tokio::test]
    async fn a_retried_json_create_with_the_same_key_creates_one_post() {
        let client = client().await;
        register_and_login(&client, "idem@example.com").await;
        let body = serde_json::json!({"title":"Once","body":"x"});
        let key = [("idempotency-key", "create-once-1")];

        let first = client
            .post_json_with_headers("/api/posts", &body, &key)
            .await;
        first.assert_status(201);
        let retry = client
            .post_json_with_headers("/api/posts", &body, &key)
            .await;
        retry.assert_status(201);
        assert_eq!(retry.header("idempotent-replayed"), Some("true"));
        assert_eq!(retry.json()["id"], first.json()["id"]);

        let list = client.get("/api/posts").await.json();
        assert_eq!(list["items"].as_array().map_or(0, Vec::len), 1);

        let other = serde_json::json!({"title":"Twice","body":"x"});
        client
            .post_json_with_headers("/api/posts", &other, &key)
            .await
            .assert_status(422);
    }

    #[tokio::test]
    async fn json_create_runs_the_same_validations_as_forms() {
        let client = client().await;
        register_and_login(&client, "json-validate@example.com").await;
        // Empty title → the changeset's validate_required fires, as 422 JSON.
        let resp = client
            .post_json("/api/posts", &serde_json::json!({"title":"","body":""}))
            .await;
        resp.assert_status(422);
        assert!(resp.json()["errors"]["title"].is_array());
    }

    #[tokio::test]
    async fn json_create_rejects_a_non_object_body_with_400() {
        let client = client().await;
        register_and_login(&client, "json-body@example.com").await;
        // A JSON array (not an object) is a client error, not a silent empty create.
        client
            .post_json("/api/posts", &serde_json::json!(["nope"]))
            .await
            .assert_status(400);
    }

    #[tokio::test]
    async fn json_api_lets_a_visitor_read_published_posts_and_requires_a_login_to_write() {
        // The read policy gives an anonymous caller the published posts (none yet here),
        // like the HTML index. A write needs an owner to stamp, so create is 401.
        let client = client().await;
        let list = client.get("/api/posts").await.assert_ok().json();
        assert_eq!(list["items"].as_array().unwrap().len(), 0);
        client
            .post_json(
                "/api/posts",
                &serde_json::json!({"title":"nope","body":"x"}),
            )
            .await
            .assert_status(401);
    }

    #[tokio::test]
    async fn json_schema_includes_actions() {
        // The per-resource schema now describes the resource's actions.
        let schema = client().await.get("/api/posts/schema").await.json();
        let actions = schema["actions"].as_array().unwrap();
        assert!(
            actions
                .iter()
                .any(|a| a["name"] == "create" && a["mutating"] == true)
        );
        assert!(
            actions
                .iter()
                .any(|a| a["name"] == "list" && a["mutating"] == false)
        );
    }

    #[tokio::test]
    async fn json_schema_index_discovers_resources() {
        // The discovery endpoint lists every registered resource's schema.
        let resp = client().await.get("/api/_schema").await;
        let all = resp.assert_ok().json();
        assert!(all.as_array().unwrap().iter().any(|s| s["name"] == "Post"));
    }

    #[tokio::test]
    async fn openapi_document_describes_the_api() {
        // The OpenAPI endpoint serves a 3.1 document with a component schema for Post.
        let doc = client()
            .await
            .get("/api/openapi.json")
            .await
            .assert_ok()
            .json();
        assert!(
            doc["openapi"].as_str().unwrap().starts_with("3."),
            "an OpenAPI 3.x document: {doc}"
        );
        assert!(
            doc["components"]["schemas"]["PostCreate"].is_object()
                && doc["components"]["schemas"]["PostUpdate"].is_object()
                && doc["components"]["schemas"]["PostOutput"].is_object(),
            "a Post component schema: {doc}"
        );
    }

    #[tokio::test]
    async fn api_allows_a_normal_request_under_the_rate_limit() {
        // The CORS + rate-limit layers sit in front of the API; a single normal request
        // is well under the 120/min ceiling and flows straight through. (Logged in, since
        // the actor-aware list now needs a session to scope to.)
        let client = client().await;
        register_and_login(&client, "ratelimit@example.com").await;
        client.get("/api/posts").await.assert_ok();
    }

    // ----- onrush-mcp: a custom #[mcp_tool] alongside Post's CRUD as MCP tools -------

    async fn mcp(client: &TestClient, body: serde_json::Value) -> serde_json::Value {
        // `/mcp` is its own route group, outside `api_pipeline` (as `rush gen mcp` mounts it), so
        // a caller with the session cookie needs no CSRF token: MCP clients never send one.
        // The 2026-07-28 Streamable HTTP transport requires its own request-metadata headers on
        // every POST, which `post_json` does not know about, so build the request by hand
        // with `onrush::mcp::standard_headers`.
        let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
        headers.extend(
            onrush::mcp::standard_headers(&body)
                .into_iter()
                .map(|(k, v)| (k.to_string(), v)),
        );
        let header_refs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        client
            .request("POST", "/mcp", &header_refs, body.to_string())
            .await
            .json()
    }

    /// Call one MCP tool and return the `result` object.
    async fn mcp_call(
        client: &TestClient,
        name: &str,
        arguments: serde_json::Value,
    ) -> serde_json::Value {
        let reply = mcp(
            client,
            serde_json::json!({
                "jsonrpc":"2.0","id":9,"method":"tools/call",
                "params": with_meta(serde_json::json!({"name": name, "arguments": arguments}))
            }),
        )
        .await;
        reply["result"].clone()
    }

    /// Merge the required per-request `_meta` into `params` — every request needs this now
    /// that MCP has no `initialize` handshake (2026-07-28 statelessness).
    fn with_meta(mut params: serde_json::Value) -> serde_json::Value {
        params["_meta"] = onrush::mcp::request_meta();
        params
    }

    #[tokio::test]
    async fn mcp_lists_and_invokes_resource_tools() {
        let client = client().await;
        // `Post` is actor-aware, so its CRUD MCP tools run as the session actor — log in
        // first (same cookie jar) so `post_create` has an owner to stamp and `post_list`
        // an owner to scope to.
        register_and_login(&client, "mcp@example.com").await;

        // server/discover → server info.
        let init = mcp(
            &client,
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"server/discover",
                "params": with_meta(serde_json::json!({}))}),
        )
        .await;
        assert_eq!(
            init["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "blog"
        );

        // tools/list → a tool per Post action.
        let list = mcp(
            &client,
            serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list",
                "params": with_meta(serde_json::json!({}))}),
        )
        .await;
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "post_create"));
        assert!(tools.iter().any(|t| t["name"] == "post_list"));
        // `list` is read-only.
        let post_list = tools.iter().find(|t| t["name"] == "post_list").unwrap();
        assert_eq!(post_list["annotations"]["readOnlyHint"], true);
        // The custom `#[mcp_tool]` is exposed alongside the generated CRUD tools.
        assert!(tools.iter().any(|t| t["name"] == "search_posts"));
        // The typed actions of `Post` are tools too: a member action, its bulk form (the
        // action has `many`) and a collection action, which has no `id`.
        for name in ["post_publish", "post_publish_many", "post_draft"] {
            assert!(tools.iter().any(|t| t["name"] == name), "{name} is a tool");
        }
        let draft = tools.iter().find(|t| t["name"] == "post_draft").unwrap();
        assert!(
            draft["inputSchema"]["properties"]["id"].is_null(),
            "{draft}"
        );

        // tools/call post_create → runs through the changeset and returns the record.
        let created = mcp(
            &client,
            serde_json::json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call",
                "params": with_meta(serde_json::json!({"name":"post_create",
                           "arguments":{"title":"Via MCP","body":"hi","published":true}}))
            }),
        )
        .await;
        assert_eq!(created["result"]["isError"], false);
        assert_eq!(created["result"]["structuredContent"]["title"], "Via MCP");
        // `published` is `readonly`: the create ignored it. The `publish` tool sets it.
        assert_eq!(created["result"]["structuredContent"]["published"], false);
        let id = created["result"]["structuredContent"]["id"]
            .as_str()
            .unwrap();
        let published = mcp_call(&client, "post_publish", serde_json::json!({"id": id})).await;
        assert_eq!(published["isError"], false, "{published}");
        assert_eq!(published["structuredContent"]["published"], true);

        // tools/call search_posts (the custom #[mcp_tool]) → finds the published post.
        let found = mcp(
            &client,
            serde_json::json!({
                "jsonrpc":"2.0","id":6,"method":"tools/call",
                "params": with_meta(serde_json::json!({"name":"search_posts","arguments":{"query":"Via"}}))
            }),
        )
        .await;
        assert_eq!(found["result"]["isError"], false);
        assert!(
            found["result"]["structuredContent"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["title"] == "Via MCP")
        );

        // tools/call post_list → the new post is there.
        let listed = mcp(
            &client,
            serde_json::json!({
                "jsonrpc":"2.0","id":4,"method":"tools/call",
                "params": with_meta(serde_json::json!({"name":"post_list","arguments":{}}))
            }),
        )
        .await;
        assert!(
            listed["result"]["structuredContent"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["title"] == "Via MCP")
        );
        assert_eq!(listed["result"]["structuredContent"]["meta"]["page"], 1);
        assert_eq!(
            listed["result"]["structuredContent"]["meta"]["per_page"],
            50
        );

        // A failing tool call is an MCP tool error (isError), not a protocol crash.
        let bad = mcp(
            &client,
            serde_json::json!({
                "jsonrpc":"2.0","id":5,"method":"tools/call",
                "params": with_meta(serde_json::json!({"name":"post_create","arguments":{"title":""}}))
            }),
        )
        .await;
        assert_eq!(bad["result"]["isError"], true);
    }

    /// The reactions view is per-post and shared across viewers: state lives in the
    /// process (not the connection), and updates broadcast over PubSub so *other*
    /// connections re-render. (A registry built fresh for this test: the counts map
    /// lives inside it, so no cross-test interference.)
    #[tokio::test]
    async fn reactions_are_shared_per_post_across_viewers() {
        // This test drives the live view without booting the app, so it points the
        // engine at this crate's templates dir through the free function
        // `Onrush::templates` wraps — the same `crate_dir!` path `build_app` passes,
        // and idempotent (first call wins process-wide), so running first or last
        // makes no difference.
        onrush::view::templating::configure_dir(crate_dir!("templates"));
        let pubsub = PubSub::new();
        let registry = build_live_registry();
        let view_for = || {
            let view = registry.build("reactions").expect("registered");
            LiveSession::new(view, pubsub.clone(), Session::empty())
        };

        // Two viewers of post 9901, one viewer of post 9902 (as distinct uuids).
        let post_a = Uuid::from_u128(9901).to_string();
        let post_b = Uuid::from_u128(9902).to_string();
        let mut a = view_for();
        let mut b = view_for();
        let mut other = view_for();
        a.mount(&serde_json::json!({"post_id": post_a})).await;
        b.mount(&serde_json::json!({"post_id": post_a})).await;
        other.mount(&serde_json::json!({"post_id": post_b})).await;

        // `a` reacts: its own render updates…
        let (result, html) = a.handle_event("react", &Value::Null).await;
        assert_eq!(result, EventResult::Handled);
        assert!(html.contains("1 reaction"));

        // …and `b` hears it over PubSub (topic post:9901:reactions) and re-renders.
        // `next_info_within` awaits the delivery deterministically — no guessed
        // sleep to flake under load.
        let render_b = b
            .next_info_within(std::time::Duration::from_secs(2))
            .await
            .expect("b receives the broadcast");
        assert!(render_b.contains("1 reaction"));

        // The other post's widget is untouched.
        assert!(other.render().contains("0 "));

        // A *later* viewer mounts fresh and sees the count — state outlives the
        // connection instead of resetting per socket.
        let mut late = view_for();
        let html = late.mount(&serde_json::json!({"post_id": post_a})).await;
        assert!(html.contains("1 reaction"));
    }

    /// The post show page server-renders the live widget with the real count inside
    /// (the disconnected-render path) and grants the post's params to the session.
    #[tokio::test]
    async fn post_page_carries_the_reactions_widget_server_rendered() {
        let client = client().await;
        ensure_author(&client).await;
        let resp = client
            .post_form(
                "/posts",
                &[("title", "Live post"), ("body", "tons of reactions")],
            )
            .await;
        resp.assert_status(303);

        let resp = client.follow_redirect(&resp).await;
        let html = resp.assert_ok().text();
        // The mount container is parameterized for this post…
        assert!(html.contains("data-rush-live=\"reactions\""));
        assert!(html.contains("data-rush-params"));
        assert!(html.contains("post_id"));
        // …and the initial render is already inside it (no blank first paint).
        assert!(html.contains("React"));
        assert!(html.contains("reactions"));
    }

    /// The live widget words its count in the language of the page: `conn.live` signs the
    /// locale of the request into the container, and the view reads `socket.locale()`.
    #[tokio::test]
    async fn the_reactions_widget_follows_the_locale_of_the_page() {
        let client = client().await;
        ensure_author(&client).await;
        let resp = client
            .post_form("/posts", &[("title", "Live post"), ("body", "text")])
            .await;
        let show = resp.redirect_target().expect("a redirect to the post");
        let en = client.get(show).await.text().to_string();
        assert!(en.contains("0 reactions"), "{en}");
        assert!(en.contains("data-rush-locale="), "{en}");
        let pl = client.get(&format!("{show}?locale=pl")).await;
        let pl = pl.text().to_string();
        assert!(pl.contains("0 reakcji"), "{pl}");
        assert!(pl.contains(r#"data-rush-locale="pl""#), "{pl}");
    }

    // ----- verified paths (Deliverable 4): the blog's own acceptance test --------------
    //
    // Two checks, both reading the exact declared-route table
    // `onrush::routes!` populated up top — the acceptance test for the whole
    // feature, per the spec: every route it declares must actually be wired
    // into `build_app`'s merged whole, and every template must actually
    // link only to what's declared.

    /// Drives the *real* router — built the same way `main`/every other test
    /// in this file does — against every pattern in `ROUTE_PATTERNS`
    /// (`html_routes!`'s generated const). This is the check `routes!`'s own
    /// compile-time `resources`/`Controller::base_path` assertion can't fully
    /// replace (see that macro's doc): it also catches a route declared here
    /// but never actually wired into `build_app`.
    #[tokio::test]
    async fn declared_routes_are_actually_wired() {
        let (_client, _repo, app) = client_with_state().await;
        // `assert_paths_reachable` substitutes a fixed placeholder for every
        // `{id}`-style slot and drives an anonymous, cookie-less request. A handler's
        // own 404 (`GET /posts/1` on an empty DB, `GET /uploads/x` for a key nothing
        // stored) still counts as reachable: only a routing 404 fails, so no data
        // needs seeding.
        onrush_test::assert_paths_reachable(app.router.clone(), ROUTE_PATTERNS).await;
    }

    /// Lints `templates/**` against the same declared-route table: every
    /// `href`/`action`/`hx-*`/`path(...)` candidate must resolve. The
    /// assertion form of `rush routes --check-templates`, wired into `cargo
    /// test` so a broken link fails the suite instead of an easy-to-forget
    /// separate CLI invocation.
    #[test]
    fn templates_link_only_to_declared_routes() {
        // Re-seed the declared-route table ourselves rather than relying on
        // some other test in this binary having already called
        // `build_app`/`html_routes()` first: `cargo test` gives no
        // ordering guarantee, and an empty table makes
        // `assert_templates_link_to_known_paths` a silent no-op (see its own
        // doc — "unknown, don't verify", for an app with no `routes!` at
        // all), which would be exactly the false pass this call rules out.
        // `html_routes()` is a pure, synchronous router build (no DB, no
        // async), so calling it again here — on top of whatever every other
        // test's own `build_app` call already did — is cheap and race-free
        // (every caller in this binary sets the table to the same content).
        let _ = html_routes();
        onrush_test::assert_templates_link_to_known_paths(crate_dir!("templates"));
    }
    // ---- change notices: live data (`derived Note { live; }` and the `MyPosts` live view) ----

    /// Read an `EventSource` response until it sends `needle`, or until two seconds pass.
    async fn stream_until(
        body: &mut onrush::web::axum::body::BodyDataStream,
        seen: &mut String,
        needle: &str,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !seen.contains(needle) {
            match tokio::time::timeout_at(deadline, body.next()).await {
                Ok(Some(Ok(chunk))) => seen.push_str(&String::from_utf8_lossy(&chunk)),
                _ => return false,
            }
        }
        true
    }

    /// The notes pages have `live;`. The page has the live region. The change stream of a viewer
    /// sends no frame for a note of another user. It sends `refresh` for a note of the viewer.
    #[tokio::test]
    async fn the_notes_pages_refresh_live_and_stay_private() {
        use tower::ServiceExt;
        let (client, repo, state) = client_with_state().await;
        let (me, bob) = (Uuid::now_v7(), Uuid::now_v7());
        client.log_in(me);
        client
            .get("/notes")
            .await
            .assert_ok()
            .assert_text_contains("id=\"rush-live-region\"")
            .assert_text_contains("/notes/live?page=1");

        let cookie = format!("_rush_session={}", client.cookie("_rush_session").unwrap());
        let response = state
            .router
            .clone()
            .oneshot(
                onrush::web::axum::http::Request::get("/notes/live?page=1")
                    .header("cookie", cookie)
                    .body(onrush::web::axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let mut body = response.into_body().into_data_stream();
        let mut seen = String::new();
        assert!(
            stream_until(&mut body, &mut seen, "retry").await,
            "opened: {seen}"
        );

        // A private note of Bob: no frame for me.
        repo.as_actor(Actor::user(bob))
            .create::<Note>(&[("text".to_string(), "bobs".to_string())].into())
            .await
            .unwrap();
        assert!(
            !stream_until(&mut body, &mut seen, "event: refresh").await,
            "another user's note must send no frame: {seen}"
        );
        // My note: the stream sends `refresh`. The new page shows my note and no other note.
        repo.as_actor(Actor::user(me))
            .create::<Note>(&[("text".to_string(), "mine".to_string())].into())
            .await
            .unwrap();
        assert!(
            stream_until(&mut body, &mut seen, "event: refresh").await,
            "{seen}"
        );
        let page = client.get("/notes").await;
        page.assert_ok().assert_text_contains("mine");
        assert!(!page.text().contains("bobs"));
    }

    /// The derived index sorts: `?sort=text` and `?sort=-text` order the viewer's own notes, with
    /// the allow-list of the JSON list. The pager and the live stream keep the order, and a
    /// column that does not exist is a 400.
    #[tokio::test]
    async fn the_notes_index_sorts_with_the_json_allow_list() {
        let (client, repo, _state) = client_with_state().await;
        let me = Uuid::now_v7();
        client.log_in(me);
        for text in ["pear", "apple", "mango"] {
            repo.as_actor(Actor::user(me))
                .create::<Note>(&[("text".to_string(), text.to_string())].into())
                .await
                .unwrap();
        }
        let up = client.get("/notes?sort=text").await.assert_ok().text();
        let (a, m, p) = (
            up.find(">apple</a>").unwrap(),
            up.find(">mango</a>").unwrap(),
            up.find(">pear</a>").unwrap(),
        );
        assert!(a < m && m < p, "ascending: {up}");
        let down = client.get("/notes?sort=-text").await.assert_ok().text();
        let (a, m, p) = (
            down.find(">apple</a>").unwrap(),
            down.find(">mango</a>").unwrap(),
            down.find(">pear</a>").unwrap(),
        );
        assert!(p < m && m < a, "descending: {down}");
        assert!(
            down.contains("/notes/live?page=1&amp;sort=-text")
                || down.contains("/notes/live?page=1&sort=-text"),
            "{down}"
        );
        client.get("/notes?sort=nope").await.assert_status(400);
    }

    /// `MyPosts` reads again through `socket.actor_repo()` when a `Post` commits. The owner sees
    /// the new post. A write by another user changes nothing for the viewer.
    #[tokio::test]
    async fn my_posts_live_view_re_reads_through_the_actors_scope() {
        let (_client, repo, state) = client_with_state().await;
        let (me, bob) = (Uuid::now_v7(), Uuid::now_v7());
        let session = Session::empty();
        session.put_user_id(me);
        let mut view = LiveSession::new(
            Box::new(MyPosts::default()),
            state.pubsub().clone(),
            session,
        )
        .with_repo(repo.clone());
        assert!(
            view.mount(&Value::Null)
                .await
                .contains("Nothing of yours yet")
        );

        let params = |title: &str| -> BTreeMap<String, String> {
            [
                ("title".to_string(), title.to_string()),
                ("body".to_string(), "x".to_string()),
            ]
            .into()
        };
        // Bob writes. The notice arrives. The scoped read gives the same result.
        let bobs = repo
            .as_actor(Actor::user(bob))
            .create::<Post>(&params("bobs post"))
            .await
            .unwrap();
        let after_bob = view
            .next_info_within(std::time::Duration::from_secs(1))
            .await
            .expect("the notice is delivered");
        assert!(!after_bob.contains("bobs post"), "{after_bob}");
        assert!(after_bob.contains("Nothing of yours yet"), "{after_bob}");

        // Bob publishes his post. Now the read policy lets me read it, but the view lists
        // only my own posts, so it still shows nothing of his.
        repo.as_actor(Actor::user(bob))
            .run(Post::ACTION_PUBLISH, bobs.id)
            .await
            .unwrap();
        let after_publish = view
            .next_info_within(std::time::Duration::from_secs(1))
            .await
            .expect("the notice is delivered");
        assert!(!after_publish.contains("bobs post"), "{after_publish}");

        repo.as_actor(Actor::user(me))
            .create::<Post>(&params("my post"))
            .await
            .unwrap();
        let after_me = view
            .next_info_within(std::time::Duration::from_secs(1))
            .await
            .expect("the notice is delivered");
        assert!(
            after_me.contains("my post") && !after_me.contains("bobs post"),
            "{after_me}"
        );
    }

    // ----- the edges agree: HTML, JSON and MCP show the same rows -----------------------

    /// The titles that the HTML index, the JSON list and the MCP list return for `client`.
    async fn titles_on_every_edge(client: &TestClient) -> [Vec<String>; 3] {
        let html = client.get("/posts").await.assert_ok().text().to_string();
        let json = client.get("/api/posts").await.assert_ok().json();
        let mcp_list = mcp_call(client, "post_list", serde_json::json!({})).await;
        let pick = |items: &serde_json::Value| -> Vec<String> {
            let mut titles: Vec<String> = items
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["title"].as_str().unwrap().to_string())
                .collect();
            titles.sort();
            titles
        };
        let mut from_html: Vec<String> = [
            "Draft of ada",
            "Public of ada",
            "Draft of bob",
            "Public of bob",
        ]
        .into_iter()
        .filter(|t| post_list(&html).contains(t))
        .map(String::from)
        .collect();
        from_html.sort();
        [
            from_html,
            pick(&json["items"]),
            pick(&mcp_list["structuredContent"]["items"]),
        ]
    }

    /// One read policy decides every edge: a reader sees the published posts, an author also
    /// sees their own drafts, and the HTML index, the JSON list and the MCP list return the same
    /// rows. (The HTML pages used to read through the plain repo and listed every draft.)
    #[tokio::test]
    async fn html_json_and_mcp_show_the_same_posts_to_each_viewer() {
        let (ada, _repo, app) = client_with_state().await;
        register_and_login(&ada, "ada@example.com").await;
        create_post_titled(&ada, "Draft of ada").await;
        let public = create_post_titled(&ada, "Public of ada").await;
        publish(&ada, &public).await;
        let bob = second_client(&app);
        register_and_login(&bob, "bob@example.com").await;
        create_post_titled(&bob, "Draft of bob").await;
        let public = create_post_titled(&bob, "Public of bob").await;
        publish(&bob, &public).await;

        let ada_sees = vec!["Draft of ada", "Public of ada", "Public of bob"];
        for (edge, titles) in ["html", "json", "mcp"]
            .iter()
            .zip(titles_on_every_edge(&ada).await)
        {
            assert_eq!(titles, ada_sees, "ada on {edge}");
        }
        let bob_sees = vec!["Draft of bob", "Public of ada", "Public of bob"];
        for (edge, titles) in ["html", "json", "mcp"]
            .iter()
            .zip(titles_on_every_edge(&bob).await)
        {
            assert_eq!(titles, bob_sees, "bob on {edge}");
        }
        // A visitor with no login sees the two published posts on the HTML index and over
        // JSON. A draft page is a 404 for a visitor (and for another author).
        let visitor = app.browser();
        let html = visitor.get("/posts").await.assert_ok().text().to_string();
        assert!(post_list(&html).contains("Public of ada"), "{html}");
        assert!(!post_list(&html).contains("Draft of"), "{html}");
        let json = visitor.get("/api/posts").await.assert_ok().json();
        assert_eq!(json["items"].as_array().unwrap().len(), 2, "{json}");
        let draft = ada.get("/api/posts").await.json()["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["title"] == "Draft of ada")
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        visitor
            .get(&format!("/posts/{draft}"))
            .await
            .assert_status(404);
        bob.get(&format!("/posts/{draft}")).await.assert_status(404);
        bob.get(&format!("/api/posts/{draft}"))
            .await
            .assert_status(404);
        ada.get(&format!("/posts/{draft}")).await.assert_ok();
    }

    // ----- typed actions on every edge ---------------------------------------------------

    #[tokio::test]
    async fn publish_runs_from_html_json_and_mcp() {
        let (client, repo, _app) = client_with_state().await;
        register_and_login(&client, "pub@example.com").await;
        let published = |path: &str| {
            let (repo, id) = (repo.clone(), id_of(path));
            async move { repo.fetch::<Post>(id).await.unwrap().unwrap().published }
        };
        // HTML: the button of the show page posts to `/posts/{id}/publish`.
        let one = create_post_titled(&client, "Publish by HTML").await;
        client
            .get(&one)
            .await
            .assert_ok()
            .assert_text_contains(&format!("{one}/publish"));
        publish(&client, &one).await;
        assert!(published(&one).await);
        // JSON: `POST /api/posts/{id}/publish` returns the updated row.
        let two = create_post_titled(&client, "Publish by JSON").await;
        let resp = client
            .post_json(&format!("/api{two}/publish"), &serde_json::json!({}))
            .await;
        resp.assert_ok();
        assert_eq!(resp.json()["published"], true);
        assert!(published(&two).await);
        // MCP: the tool `post_publish`.
        let three = create_post_titled(&client, "Publish by MCP").await;
        let result = mcp_call(
            &client,
            "post_publish",
            serde_json::json!({"id": id_of(&three)}),
        )
        .await;
        assert_eq!(result["isError"], false, "{result}");
        assert!(published(&three).await);
    }

    /// `archive` takes a struct input (`ArchiveInput`). It is cast and checked on the HTML and JSON
    /// edges, the body logs the reason in the same transaction, and MCP does not list it.
    #[tokio::test]
    async fn archive_takes_a_reason_on_html_and_json() {
        let (client, repo, _app) = client_with_state().await;
        register_and_login(&client, "arch@example.com").await;
        let logged = |path: &str| {
            let (repo, id) = (repo.clone(), id_of(path));
            async move {
                repo.query::<ArchiveLog>()
                    .filter(ArchiveLog::POST_ID.eq(id))
                    .all()
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|l| l.reason)
                    .collect::<Vec<_>>()
            }
        };
        let published = |path: &str| {
            let (repo, id) = (repo.clone(), id_of(path));
            async move { repo.fetch::<Post>(id).await.unwrap().unwrap().published }
        };
        // HTML: a missing or long reason is a 422 and writes nothing.
        let one = create_post_titled(&client, "Archive by HTML").await;
        publish(&client, &one).await;
        client
            .post_form(&format!("{one}/archive"), &[("reason", "")])
            .await
            .assert_status(422);
        let long = "x".repeat(201);
        client
            .post_form(&format!("{one}/archive"), &[("reason", long.as_str())])
            .await
            .assert_status(422);
        assert!(logged(&one).await.is_empty());
        assert!(published(&one).await);
        client
            .post_form(&format!("{one}/archive"), &[("reason", "Out of date")])
            .await
            .assert_status(303);
        assert_eq!(logged(&one).await, ["Out of date"]);
        assert!(!published(&one).await);
        // JSON: `POST /api/posts/{id}/archive` with the input in the body.
        let two = create_post_titled(&client, "Archive by JSON").await;
        publish(&client, &two).await;
        let bad = client
            .post_json(&format!("/api{two}/archive"), &serde_json::json!({}))
            .await;
        bad.assert_status(422);
        assert!(bad.text().contains("reason"), "{}", bad.text());
        let resp = client
            .post_json(
                &format!("/api{two}/archive"),
                &serde_json::json!({"reason": "Wrong topic"}),
            )
            .await;
        resp.assert_ok();
        assert_eq!(resp.json()["published"], false);
        assert_eq!(logged(&two).await, ["Wrong topic"]);
        // The reason is an input, never a column of the post.
        assert!(resp.json().get("reason").is_none());
        // MCP does not list it: the contract snapshot of `tools/list` pins that.
    }

    /// A stranger cannot archive: a draft is hidden (404), and a published post is readable but
    /// refused (403) by the owner rule of `update`. The refusal comes before the body, so no log
    /// row is written and the post stays published.
    #[tokio::test]
    async fn archive_is_refused_to_a_stranger_on_html_and_json() {
        let (client, repo, app) = client_with_state().await;
        register_and_login(&client, "arch-owner@example.com").await;
        let path = create_post_titled(&client, "Not yours to archive").await;
        let stranger = second_client(&app);
        register_and_login(&stranger, "arch-stranger@example.com").await;
        let reason = [("reason", "Mine now")];
        let body = serde_json::json!({"reason": "Mine now"});
        stranger
            .post_form(&format!("{path}/archive"), &reason)
            .await
            .assert_status(404);
        stranger
            .post_json(&format!("/api{path}/archive"), &body)
            .await
            .assert_status(404);
        publish(&client, &path).await;
        stranger
            .post_form(&format!("{path}/archive"), &reason)
            .await
            .assert_status(403);
        stranger
            .post_json(&format!("/api{path}/archive"), &body)
            .await
            .assert_status(403);
        let logs = repo
            .query::<ArchiveLog>()
            .filter(ArchiveLog::POST_ID.eq(id_of(&path)))
            .count()
            .await
            .unwrap();
        assert_eq!(logs, 0);
        assert!(
            repo.fetch::<Post>(id_of(&path))
                .await
                .unwrap()
                .unwrap()
                .published
        );
    }

    /// A stranger cannot publish: the post is hidden (404) while it is a draft. Once the post is
    /// published the action is a no-op for the owner and refused for everyone else.
    #[tokio::test]
    async fn publish_is_refused_to_a_stranger_on_every_edge() {
        let (client, repo, app) = client_with_state().await;
        register_and_login(&client, "owner@example.com").await;
        let path = create_post_titled(&client, "Not yours").await;
        let stranger = second_client(&app);
        register_and_login(&stranger, "stranger@example.com").await;
        stranger
            .post_form(&format!("{path}/publish"), &[])
            .await
            .assert_status(404);
        stranger
            .post_json(&format!("/api{path}/publish"), &serde_json::json!({}))
            .await
            .assert_status(404);
        let result = mcp_call(
            &stranger,
            "post_publish",
            serde_json::json!({"id": id_of(&path)}),
        )
        .await;
        assert_eq!(result["isError"], true, "{result}");
        assert!(
            !repo
                .fetch::<Post>(id_of(&path))
                .await
                .unwrap()
                .unwrap()
                .published
        );
    }

    /// The bulk form of `publish` (`#[action(many)]`) is all or nothing: one id that the
    /// actor cannot publish stops the whole run.
    #[tokio::test]
    async fn bulk_publish_is_all_or_nothing() {
        let (client, repo, app) = client_with_state().await;
        register_and_login(&client, "bulk@example.com").await;
        let a = create_post_titled(&client, "Bulk A").await;
        let b = create_post_titled(&client, "Bulk B").await;
        let c = create_post_titled(&client, "Bulk C").await;
        // The index shows a checkbox for each draft of the author.
        let html = client.get("/posts").await.assert_ok().text().to_string();
        assert!(
            html.contains(&format!(r#"value="{}""#, id_of(&a))),
            "{html}"
        );
        assert!(html.contains(r#"name="ids[]""#), "{html}");

        let others = second_client(&app);
        register_and_login(&others, "bulk-other@example.com").await;
        let foreign = create_post_titled(&others, "Foreign").await;
        let published = |path: &str| {
            let (repo, id) = (repo.clone(), id_of(path));
            async move { repo.fetch::<Post>(id).await.unwrap().unwrap().published }
        };
        // One foreign draft in the list: 404, and nothing is published.
        let failed = client
            .post_form(
                "/posts/publish",
                &[
                    ("ids[]", &id_of(&a).to_string()),
                    ("ids[]", &id_of(&foreign).to_string()),
                ],
            )
            .await;
        failed.assert_status(404);
        assert!(!published(&a).await);
        // Two own drafts: both are published.
        client
            .post_form(
                "/posts/publish",
                &[
                    ("ids[]", &id_of(&a).to_string()),
                    ("ids[]", &id_of(&b).to_string()),
                ],
            )
            .await
            .assert_status(303)
            .assert_redirect("/posts");
        assert!(published(&a).await && published(&b).await && !published(&c).await);
        // MCP: `post_publish_many`.
        let result = mcp_call(
            &client,
            "post_publish_many",
            serde_json::json!({"ids": [id_of(&c)]}),
        )
        .await;
        assert_eq!(result["isError"], false, "{result}");
        assert!(published(&c).await);
    }

    /// `draft` is a collection action: it creates a row (through the create path, so the owner is
    /// stamped) from a title alone, over HTML, JSON and MCP.
    #[tokio::test]
    async fn draft_creates_a_post_from_a_title_on_every_edge() {
        let (client, repo, app) = client_with_state().await;
        register_and_login(&client, "drafter@example.com").await;
        client
            .post_form("/posts/draft", &[("title", "Quick HTML draft")])
            .await
            .assert_status(303);
        let resp = client
            .post_json(
                "/api/posts/draft",
                &serde_json::json!({"title": "Quick JSON draft"}),
            )
            .await;
        resp.assert_status(201);
        let result = mcp_call(
            &client,
            "post_draft",
            serde_json::json!({"title": "Quick MCP draft"}),
        )
        .await;
        assert_eq!(result["isError"], false, "{result}");
        let user = repo
            .find_by(User::EMAIL, "drafter@example.com")
            .await
            .unwrap()
            .unwrap();
        let drafts = repo.query::<Post>().all().await.unwrap();
        assert_eq!(drafts.len(), 3);
        assert!(
            drafts
                .iter()
                .all(|p| p.author_id == user.id && !p.published)
        );
        // A draft needs a login: the owner stamp has no one to name.
        let visitor = app.browser();
        visitor
            .post_form("/posts/draft", &[("title", "Anonymous draft")])
            .await
            .assert_status(401);
    }

    // ----- boot: strict pipeline coverage, CSP -------------------------------------------

    /// With `RUSH_STRICT_PIPELINE` on, `final_router` refuses any route group that is not
    /// certified. The blog composes only `PolicyRouter` groups, so it boots.
    #[tokio::test]
    async fn the_app_boots_with_the_strict_pipeline_on() {
        let mut config = Config::for_test();
        config.strict_pipeline = true;
        let app = boot(config).await;
        app.browser().get("/").await.assert_ok();
        app.browser().get("/api/posts/schema").await.assert_ok();
    }

    /// `final_router` is the router that `serve` runs, so the response carries the CSP header
    /// that `build_app` manages: nonce-gated `script-src`, with the CDN that htmx loads from.
    #[tokio::test]
    async fn pages_carry_the_nonce_gated_content_security_policy() {
        let client = client().await;
        let resp = client.get("/").await;
        let csp = resp
            .header("content-security-policy")
            .expect("the CSP header is sent")
            .to_string();
        assert!(
            csp.contains("script-src 'self' https://unpkg.com 'nonce-"),
            "{csp}"
        );
        let nonce = csp
            .split("'nonce-")
            .nth(1)
            .unwrap()
            .split('\'')
            .next()
            .unwrap();
        assert!(
            resp.text().contains(&format!("nonce=\"{nonce}\"")),
            "the live client script carries the nonce"
        );
    }

    /// The localized error copy of the framework, per app (`Onrush::error_pages`).
    #[tokio::test]
    async fn the_framework_error_pages_follow_the_visitor_locale() {
        let client = client().await;
        let resp = client.get(&format!("/posts/{ABSENT_POST}?locale=pl")).await;
        resp.assert_status(404);
        resp.assert_text_contains("lang=\"pl\"");
        resp.assert_text_contains("Strona główna");
        let resp = client.get(&format!("/posts/{ABSENT_POST}")).await;
        resp.assert_status(404);
        resp.assert_text_contains("Back home");
    }
}
