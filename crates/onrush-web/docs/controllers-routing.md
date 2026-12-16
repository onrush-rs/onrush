# Controllers & Routing

## The `Controller` trait

A controller is a unit struct that implements the `Controller` trait. Override only the actions
that you need. Each action that you do not implement defaults to `501 Not Implemented`.

**Every action takes exactly one parameter: a `Conn`.** The `Conn` is the request, already
unpacked.

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(required)] body: String,
#     published: bool,
# }
struct PostsController;

impl Controller for PostsController {
    fn base_path() -> &'static str { "/posts" }

    async fn index(conn: Conn) -> Result<Response> {
        // Query-string pairs arrive in `conn.input()`: `/posts?page=2`. A missing or
        // malformed value falls back to the default.
        let page = conn.input_or("page", 1);
        let posts = conn.repo().query::<Post>()
            .order_by(Post::ID, SortDir::Desc)
            .paginate(page, 25)
            .await?;
        // Shape the rows for the template, then render templates/posts_index.html.
        let rows: Vec<minijinja::Value> = posts.items
            .iter()
            .map(|post| context! { id => post.id, title => post.title })
            .collect();
        Ok(conn.render("posts_index.html", context! { posts => rows }))
    }

    async fn create(conn: Conn) -> Result<Response> {
        let post: Post = conn.repo().create::<Post>(conn.input()).await?;
        Ok(conn.flash(Flash::Success, "Created!").redirect(&format!("/posts/{}", post.id)))
    }

    async fn show(conn: Conn) -> Result<Response> {
        // Binds `{id}` as `Post`'s key type; a miss (or garbage id) is a 404.
        let post: Post = conn.record().await?;
        Ok(conn.render("posts_show.html", context! { title => post.title }))
    }
}
# let _ = PostsController::base_path(); // proves the impl above type-checks
```

The pages are `.html` files under `templates/`. minijinja renders them. See
[Views & Templating](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md).

You write no extractor preamble. You do not pass `&session` to the render and redirect helpers.
`conn.render(...)`, `conn.flash(...)` and `conn.redirect(...)` already have it.

Note the single `Result<Response>`. Its error type is `onrush::Error`, the same error that the repo
returns. `?` therefore works. A `create` can match `Err(Error::Validation(errors))` to render the
form again (see
[Changesets & Validation](https://github.com/onrush-rs/onrush/blob/main/docs/src/changesets-validation.md)).

Validation arms use `conn.render_invalid(name, ctx)`. This is
`conn.render_status(StatusCode::UNPROCESSABLE_ENTITY, name, ctx)`. It preserves the submitted input
and returns HTTP 422. Ordinary `conn.render` remains 200. Template failures remain server errors.
Bundled htmx 4 swaps 422 responses without special configuration.

## The seven actions

| Method & path | Action | Reads from the `Conn` |
|---|---|---|
| `GET /posts` | `index` | `params()` |
| `GET /posts/new` | `new` | `params()` |
| `POST /posts` | `create` | `params()`, `files()` |
| `GET /posts/{id}` | `show` | `id()?`, `params()` |
| `GET /posts/{id}/edit` | `edit` | `id()?`, `params()` |
| `PUT`/`PATCH /posts/{id}` | `update` | `id()?`, `params()`, `files()` |
| `DELETE /posts/{id}` | `destroy` | `id()?` |

## What's on a `Conn`

| Accessor | What it gives you |
|---|---|
| `conn.state()` | the `AppState` |
| `conn.repo()` / `conn.pubsub()` | the two handles that you use most, one call shorter |
| `conn.session()` | the signed session (CSRF token, flash, current user) |
| `conn.input()` / `conn.params()` | query string ∪ form body, as `Params`. `input` is the alias that reads as the opposite of `route_param` |
| `conn.local_input::<R>()` / `conn.local_input_for(&record)` | `input`, with each zone-less `#[rush(datetime)]` value of `R` read in the app zone (`RUSH_TIME_ZONE`), as `form_for` shows it. A skipped local time is `Error::Validation`. The `_for` form keeps the stored instant of an input that the user did not change. Pass it to `create` or `update` when the form came from `form_for` |
| `conn.input_or("page", 1)` | an input parsed as `T: FromStr`. An absent, blank or malformed input falls back to the default (never a 400) |
| `conn.id_for::<Post>()?` | the `{id}` segment as the key type of `Post` (`Uuid` or `i64`). Garbage is a `404` |
| `conn.id()?` | the `{id}` path segment as an `i64` (for `i64`-keyed resources). A value that is not an integer is a `404` |
| `conn.route_param::<T>("post_id")?` | a path segment parsed with `T: FromStr`. Garbage is a `404`. A segment that the route does not declare is a `500` that names the own segments of the route. The router fills every declared segment, so an absent name is a typo and not a missing row |
| `conn.record::<Post>().await?` | the `{id}` record itself. The key type is bound for you. The read goes through `as_actor` when `Post` is actor-aware (a row that the actor does not own is a `404`). Otherwise it is a trusted fetch (refused when `Post` eagerly loads actor-aware rows). Only `{id}` is read |
| `conn.record_updatable::<Post>().await?` | `conn.record` for an edit page. It also checks the update rule up front, without a write or a lock. A record that the actor can read but cannot update is a `403` (hidden or missing stays `404`). This is UX only: the `update` that the form posts to is the real guard |
| `conn.record_at::<R>("post_id")` | `conn.record` for a named path segment: the parent on `/posts/{post_id}/comments/{id}` (`record` reads only `{id}`) |
| `conn.under::<Post>().await?` | the `ActorRepo` narrowed to the parent on `/posts/{post_id}/comments/{id}`. The post is read under the scope of the actor (`404` if hidden). A `#[rush(parent)]` child (`Comment`) is read, written and run through it, with the parent key matched in the data layer. `conn.record` and `conn.as_actor()` refuse a parent-scoped child (`500`). `conn.child_record` and `child_query` narrow in the same way |
| `conn.actor().await` / `conn.as_actor().await` | the `Actor` (revocation-checked), and the `ActorRepo` scoped to it. Neither returns a `Result`: write no `?`. They are not memoized: `log_in` and `log_out` cycle the session |
| `conn.flash(kind, msg)` | queue a flash and return `&Conn`, so it chains: `conn.flash(Flash::Success, "Saved").redirect("/posts")`. Set it **last**. It is written to the session when called. A flash that you set before a fallible `?` is shown even if the request then fails |
| `conn.form("/posts")` | a `Form` with the CSRF token of this request already in it. Its terminals return `SafeHtml`, printed with plain `{{ form }}` |
| `conn.form_for::<Post>("/posts")` / `conn.form_for_record(url, &post)` | a `Form` derived from the schema of the resource (writable fields only), with old input from the request. `.errors(&errors)` is for a 422. The record variant holds its values and sends `PATCH`. See [Views & Templating](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md) |
| `conn.files()` / `conn.file("cover")` | files from a multipart body (empty otherwise) |
| `conn.service::<T>()` / `conn.expect_service::<T>()` | an app value that you attached with `.manage(…)` |
| `conn.render` / `conn.render_invalid` / `conn.fragment` / `conn.redirect` / `conn.redirect_flash` | the response helpers, with the session already supplied (`render_invalid` is a 422 render) |

**`params()` and `route_param()` read different data on purpose.** `params()` is what the *client
submitted*. It is the query string on a `GET` (`?page=2&q=rust`) and the form fields on a
`POST` or `PUT` (a key in both takes the value of the body). It merges them into one
`BTreeMap<String, String>`. This is exactly what `Changeset::cast` consumes. Pagination, filters
and prefills need no extra extractor. `route_param()` reads the path segments of the *route*. The router
matched them. The client did not submit them. Nothing that a form posts can therefore shadow the
id that a URL identifies.

`conn.service::<T>()` returns an `Option<&T>`. Use it when an integration can be wired or not.
`conn.expect_service::<T>()` is the same lookup for the usual case, where a missing value is a bug
in `main`. It panics. The message names the type and tells you to `.manage()` it. This is the
`state.get::<T>().expect("managed in main")` idiom, without the hand-written message at every call
site. See
[Core Concepts → App-owned state](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-core/docs/core-concepts.md).

The trait **fixes the signature**. An action cannot take *extra* extractors (adding one is E0050).
Guard actions in the body (see
[Authentication → Guarding a `Controller` action](https://github.com/onrush-rs/onrush/blob/main/docs/src/authentication.md)).
For anything that a `Conn` cannot carry (a typed `Query<T>`, a custom extractor), wire that route
by hand. A standalone handler composes plain axum extractors exactly as before.

Member actions read their id with `conn.id_for::<Post>()?`. It returns `404` for a missing or
malformed segment. This is the right answer for `/posts/banana`. onrush is on axum 0.8, so route
strings use `{id}`, not the old `:id`.

### Uuid keys

Uuid is the default key. A resource with a `Uuid` key (`#[key] #[auto] id: Uuid`) reads its id with
`conn.id_for::<R>()?`. It parses the segment as the own key type of the resource. `conn.id()` stays
an `i64`. It is the one-liner for an `i64`-keyed resource, and `i64` keys run on SQLite and PostgreSQL.
`id_for` accepts any form that `Uuid::from_str` accepts (hyphenated, simple, uppercase). It answers
`404` for anything else, including an integer. The URLs that onrush renders are always in the
canonical hyphenated form (`/articles/67e55044-10b1-426f-9247-bb680e5fe0c8`).

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Article {
    #[key] #[auto] id: Uuid,
    #[rush(required)] title: String,
}

struct ArticlesController;
impl Controller for ArticlesController {
    fn base_path() -> &'static str { "/articles" }
    async fn show(conn: Conn) -> Result<Response> {
        let article = conn.repo().fetch_or_404::<Article>(conn.id_for::<Article>()?).await?;
        Ok(Html(article.title).into_response())
    }
}
# let _ = ArticlesController::base_path();
```

For a nested route, `conn.route_param::<Uuid>("article_id")?` reads the parent segment. It replaces `param_i64`, which 0.32 removed.

## Uploads in a controller

`Conn` parses the body itself. A `multipart/form-data` submission therefore reaches a controller
action **with its files intact**. `create` and `update` can accept an upload directly. You need no
separate hand-wired route:

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(required)] body: String,
#     published: bool,
# }
# struct PostsController;
impl Controller for PostsController {
    fn base_path() -> &'static str { "/posts" }

    async fn create(conn: Conn) -> Result<Response> {
        // The text fields are in `params()` as always — a form that *gains* a file
        // input doesn't change how its other fields are read.
        let post: Post = conn.repo().create::<Post>(conn.params()).await?;
        if let Some(cover) = conn.file("cover") {
            let storage = conn.expect_service::<SharedStorage>();
            cover.store_in(&**storage, format!("covers/{}", post.id)).await?;
        }
        Ok(conn.redirect_flash(&format!("/posts/{}", post.id), Flash::Success, "Created!"))
    }
}
# let _ = PostsController::base_path();
```

`UploadLimits` apply exactly as they do to `FormData` (same parser underneath). `conn.files()` is
empty for an ordinary url-encoded form. An action that never expects an upload pays nothing. Build
the form with `.multipart(true)` and a `Field::file(…)`. See
[Uploads](https://github.com/onrush-rs/onrush/blob/main/docs/src/uploads.md).

## Mounting with `resources`

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(required)] body: String,
#     published: bool,
# }
# struct PostsController;
# impl Controller for PostsController {
#     fn base_path() -> &'static str { "/posts" }
# }
onrush::routes! {
    resources "/posts" => PostsController;
}
# fn _example(state: AppState) {
// `PolicyRouter::browser` puts the group in the browser pipeline (session, CSRF, origin).
let router = PolicyRouter::browser(routes(), state);
# let _ = router;
# }
# fn main() {}
```

Use the `resources "/posts" => PostsController;` entry inside `routes!`. The one declaration also
feeds `path!`, `path()` and the template linter. A bare router call cannot do this. Underneath, it
delegates to `RouterExt::resources::<C>()`. That call wires all seven RESTful routes at once. It
records them in the route registry, so that `list_routes` of `onrush-introspect` can report them.
HTML forms that need `PUT`, `PATCH` or `DELETE` use a hidden `_method` field. The framework handles
this at the **route level** (not in middleware), so that axum routing sees the right verb.

## Nested resources

A child that makes sense only under a parent (`/posts/{post_id}/comments`) is declared inside the
`resources` statement of the parent. It is in the same `routes!` table that feeds `path!`, `path()`
and the linter:

```rust
use onrush::prelude::*;

onrush::routes! {
    resources "/posts" => PostsController {
        resources "/comments" => CommentsController;
    }
}

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[rush(actor)] owner_id: i64,
#     #[has_many] comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] body: String,
#     #[index] #[rush(readonly)] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
# }
# struct PostsController;
# impl Controller for PostsController {
#     fn base_path() -> &'static str { "/posts" }
# }
struct CommentsController;

impl Controller for CommentsController {
    /// The child's own segment, relative to the parent.
    fn base_path() -> &'static str { "/comments" }

    async fn index(conn: Conn) -> Result<Response> {
        // The parent first, through the requester's read scope: a post they cannot see is a 404.
        let post: Post = conn.parent().await?;
        let comments = conn
            .child_query(Comment::POST_ID, &post).await?
            .order_by(Comment::ID, SortDir::Desc)
            .all().await?;
        Ok(Html(format!("{} comments", comments.len())).into_response())
    }

    async fn create(conn: Conn) -> Result<Response> {
        let post: Post = conn.parent().await?;
        // The foreign key comes from the verified parent, never from the form.
        let changeset = Comment::changeset(conn.input()).put(Comment::POST_ID, post.id);
        let comment = conn.repo().create_with::<Comment>(changeset).await?;
        Ok(conn.redirect(&path!("/posts/{post_id}/comments/{id}", post_id = post.id, id = comment.id)))
    }

    async fn show(conn: Conn) -> Result<Response> {
        let post: Post = conn.parent().await?;
        // `{id}` must also belong to *this* post: another parent's comment is a 404.
        let comment = conn.child_record(Comment::POST_ID, &post).await?;
        Ok(Html(comment.body).into_response())
    }
}
# fn main() {}
```

The block expands to these routes: `/posts/{post_id}/comments`, `…/comments/new`,
`…/comments/{id}` and `…/comments/{id}/edit`. It also expands to the four own routes of the parent.

- The placeholder is the singular of the parent path plus `_id` (`/posts` gives `post_id`,
  `/blog-posts` gives `blog_post_id`).
- A path that is not a regular plural must name it
  (`resources "/people" => PeopleController as person_id { … }`). Read the parent with
  `conn.record_at::<Person>("person_id")`.
- The nested pattern is a first-class entry. `path!("/posts/{post_id}/comments/{id}", post_id = post.id, id = comment.id)`,
  `path("/posts/{post_id}/comments/{id}", …)` in a template, `ROUTE_PATTERNS` and
  `rush routes --check-templates` all see it. A misspelled nested literal is a compile error.
- Nesting is **one level deep**. A `{ }` block inside a nested statement is a compile error. So is
  `as id` (the own member segment of the child is `{id}`).
- The child is not mounted flat. `/comments` is a 404. If you declare the same controller flat as
  well, this is a compile error.

**Keep a hand-written nested child off flat edges.** The parent check lives in the nested
controller. It does not live in the model of the child. `JsonApi::resource::<Comment>("/api/comments")`,
`Mcp::resource::<Comment>()` or another, flat controller read comments through the own scope of
`Comment` only. A comment under a post that the requester cannot see is therefore listed there,
unless `Comment` itself is owner-scoped or has a `#[policy(read)]` that hides it. To make every edge
check the parent for you, mark the foreign key `#[rush(parent)]` (see "Nesting" under "Derived
pages" below). A flat derived, JSON, MCP or admin mount of it is then refused. These are not
checked: a hand-written flat controller and direct `repo.as_actor(..)` calls.

Three `Conn` helpers carry the data-layer guarantees:

- `conn.parent::<Post>()` reads the `{post_id}` segment under the rules of [`Conn::record_at`]. An
  actor-aware parent (an owner column or declared policies) is read through the scope of the actor.
  A parent that the requester cannot see, a parent that does not exist and a malformed id all give
  the same `404`. This happens before the app reads, creates, changes or deletes any child.
- `conn.child_query(Comment::POST_ID, &post)` is the own scoped query of the child (its owner rule
  or `#[policy(read)]` applies) with `post_id = post.id` ANDed in. Filter, order and paginate on top
  of it.
- `conn.child_record(Comment::POST_ID, &post)` is `conn.record()` plus the check that `record`
  cannot make: the foreign key of the child must equal the id of the parent. So
  `/posts/A/comments/<a comment of B>` is a `404`.

Mark the foreign key `#[rush(readonly)]` and stamp it with `put`, as above. The column is then off
the writable surface of the form, and the app ignores a posted `post_id`.

`rush gen resource Comment body:text post:references --nested --controller` writes the model, this
controller, its templates and tests (including the cross-parent and hidden-parent cases). It adds
the line to the block of the parent. Plain `--nested` writes the derived form instead. A child that
marks its foreign key `#[rush(parent)]` is mounted with `resources "/comments" => derived Comment;`
and needs no controller. It also nests on JSON (`/api/posts/{post_id}/comments`) and on MCP (a
required `post_id` argument). The generator writes only the HTML mount.

## Derived pages

A resource that needs no custom page logic needs no controller either.
`resources "/notes" => derived Note;` mounts the seven RESTful routes. The default pages of the
framework serve them. They are read from the schema of the resource:

- an index table with paging,
- a show page,
- one form for `new` and `edit`,
- flash and redirect after a write.

A `routes!` line is the only declaration. Nothing is mounted implicitly. Every derived route is in
`ROUTE_PATTERNS`, `path!`, `rush routes` and the template linter, like a hand-written one.

```rust
use onrush::prelude::*;

onrush::routes! {
    // The seven routes, default pages.
    resources "/notes" => derived Note { actions publish; };
    // The same, with one page overridden (see below).
    resources "/memos" => derived Memo with MemoPages;
}

# #[onrush::resource]
# struct Note {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(readonly)] published: bool,
# }
#[onrush::actions]
impl Note {
    /// Publish the note.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Note::PUBLISHED, true))
    }
}
# #[onrush::resource]
# struct Memo {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
# }
struct MemoPages;

impl ResourcePages<Memo> for MemoPages {
    // Only `show` is custom; the other six pages stay the defaults.
    async fn show(conn: Conn) -> Result<Response> {
        let memo: Memo = conn.record().await?;
        Ok(Html(format!("memo: {}", memo.title)).into_response())
    }

    // An override can extend a page: run the default, then adjust the response.
    async fn index(conn: Conn) -> Result<Response> {
        let page = onrush::crud::index::<Memo>(conn).await?;
        Ok(page)
    }
}

# fn wired_by_hand(router: Router<AppState>) -> Router<AppState> {
// What `routes!` expands to, for wiring by hand:
router.derived_resources::<Memo, MemoPages>("/memos", &[])
# }
# fn main() {}
```

- **Collection actions are marked.** `{ actions publish, collection draft; }` also mounts
  `POST /notes/draft` for a receiver-less action. The index page has a button form for it
  (`collection_actions` in the template context, `errors` under the form). Success gives `303` to
  the created record. Invalid input gives a `422` index re-render. The compiler checks the
  `collection` marker against the handle of the action. For hand wiring, use
  `derived_resources_any`.
- **Bulk actions are opt-in.** An action that you mark `#[action(many)]` also mounts
  `POST /notes/{name}` (for example `/notes/publish`). List it as `{ actions many publish; }`.
  The compiler checks the `many` marker against the action in both directions.
  - The index page gets a checkbox for each row (`ids[]`) and a button for each such action
    (`bulk_actions` and `bulk_table` in the template context).
  - The run is `run_many` (all or nothing, at most 100 ids).
  - Success is a `303` to the index with a flash.
  - Any failure re-renders the index with the status of the failure and changes nothing: `404`
    hidden or missing, `403` refused, `422` naming the id, `400` malformed or over the cap.
  - If an edge `Policy` is installed, the app asks it `Custom(name)` once for each distinct id.
  - The `many` marker puts the route in `path!` and `ROUTE_PATTERNS`. You can also read it from
    `bulk_actions[].url`.
- **Actions are listed, not discovered.** `{ actions publish; }` also mounts
  `POST /notes/{id}/publish` (and gets its `path!` arm). An action that the resource declares but
  the block does not list has no route, and the show page has no button for it. A request to it
  is a `405`. The mount logs a warning at boot that names the action and the line to add. To
  silence it for an action that other edges run, narrow it with `#[action(edges(json, mcp))]`.
  - The macro checks the name against `Note::ACTION_PUBLISH`. A misspelled action is a compile
    error. Listing an action whose `#[action(edges(..))]` leaves out `html` is also a compile error.
  - The show page renders each listed action as a form with CSRF. The form has an input for each
    declared `args(..)` field. The values of the form body for those fields are the arguments of the
    action. Invalid values re-render the show page with a `422`.
- **Overrides.** `with MemoPages` names a type that implements `ResourcePages<R>`. Every method
  defaults to the engine function with the same name (`crud::index::<R>`, `show`, `new`, `create`,
  `edit`, `update`, `destroy`). An override writes only the page that it changes. It can
  call `crud::show::<Memo>(conn)` itself to extend a page and not replace it. For hand wiring, use
  `router.derived_resources::<Memo, MemoPages>("/memos", &[])` (the last lines of the example).
  - **An action has no page method.** The engine alone gates and runs `POST /notes/{id}/publish`,
    a collection action and a bulk run. It asks the edge `Policy` for `Custom(name)`, and then the
    data layer. An override cannot skip the check. To change how an action looks, use
    `extend_context` and a template (next item).
- **Customise one step at a time.** Start with a template, then `extend_context`, and replace a
  page method last.
  - `ResourcePages::extend_context(conn, page, extras)` adds keys to the context of the index,
    show, new and edit pages. Use it for data that your own `{table}_show.html` needs, such as a
    list for a `<select>`. It runs on every render, the re-render after a refused write
    included. `extras.insert("products", &rows)?` adds a key. A key that the page already has is a
    `500`: the hook adds data and never edits a control that the engine decided.
  - A refused `create`, `update`, action, collection action or bulk run calls the page method that
    shows the error again: `new`, `edit`, `show` or `index`. A method that you replaced is used
    there too. It reads the refusal with `conn.page_failure()`. The status of the refusal (`422`)
    is the status of the response, unless your page answers with something other than `200`.
  - The show page of a parent lists its derived nested children in `children`, for example
    `/orders/{id}/order_lines`. A parent that has no derived children has an empty list. Each
    entry has `label` (the plural name of the child, as its index names it), `url` (the
    child index) and `inline`. When `inline` is true, the page also
    prints the table of the children, and the entry has `table` (the escaped `<table>`),
    `records`, `total`, `more`, `can_create`, `new_url`, `new_label`, `view_all` and `empty`.
    - The table is the first rows of the child index: the same scope, order, columns and
      labels, read as the viewer. A column with `read_if` that the viewer may not read, and a
      column with `hide(index)`, are not in it. Each row links to the child page.
    - `ResourcePages::INLINE_ROWS` of the **child** sets the cap (default 10). `0` turns the
      table off: the entry is a link only. `more` is true when there are more rows than the
      table shows, and `view_all` (`View all 12`) links to the child index.
    - The table is absent (`inline` is false) when the child has no `list` on the HTML edge
      (`operations(..)`), when the viewer cannot read the parent, or when the viewer may not
      list the child (an anonymous viewer of an owned child, `sign_in_required`). The parent
      page stays readable.
    - `can_create` follows `ActorRepo::may_create`. A custom `{table}_show.html` can use the same
      entries.
  - The show page of an `#[rush(audited)]` resource has a **History** section: the latest
    entries of the audit trail of the record, newest first. It is in `history`
    (`[{at, operation, actor, impersonator, changes}]`).
    - Only a viewer who may update the row, or may run one of the actions that the mount
      lists, sees it. An action-only resource (`operations(list, show)`) shows it to the viewers
      who may run an action. A resource that is not actor-aware is
      trusted (the derived pages ask no edge `Policy` for an update), so every viewer who
      reaches the page sees it. The page reads the trail with
      `AuditQuery::readable_by(viewer)`, so a column with `read_if` is left out for a viewer who
      may not read it, and a `private` column shows "changed (value not recorded)".
    - `actor` is the `#[rush(label)]` of the user, when the app names its user model:
      `claims_from::<User>(..)` or `Repo::builder().actor_model::<User>()` (it needs a
      `label` column or `label_with`). A user whom the viewer may not read prints `(hidden)`.
      Without a user model, the page prints `user {id}`. A write with no actor prints `system`.
    - A change to a column that the page does not print (`hide(show)`, a soft-delete marker) is
      left out of the section. A column that is only redacted still shows that it changed,
      unless `hide(show)` or a read rule hides it. Values print as the page prints them (a time
      in the app zone). A key with a labelled target prints the label of the row, or `(hidden)`
      for a row that the viewer may not read. It never prints that key.
    - `ResourcePages::HISTORY_ROWS` (default 20) sets the cap. `0` turns the section off.
  - A foreign key becomes a `<select>` of the rows that the viewer can read. Mark one text column
    of the target `#[rush(label)]`, or give the target a `#[rush(label_with = path::fn)]`
    function (see below). The derived forms then show each writable `belongs_to` key of
    a resource as a `<select>`. An action input does the same when it says
    `#[rush(references = Product)]`. The first option is blank. An actor-aware target is read
    through the scope of the actor. A target that is not actor-aware is read trusted, as its own
    derived pages are. An installed edge `Policy` is asked `Action::List` for it. With no edge
    `Policy`, a signed-in viewer gets the select, and an anonymous viewer gets it only when the app
    mounts the derived pages of the target (they list the same rows to the same viewer). A target without a label or with
    a parent scope gets no select. Above 200 options, derived new and edit forms
    search a text label with htmx and show 30 matches plus the current selection.
    Action inputs and computed labels keep the plain input fallback. An edit form keeps the
    stored key as an option, named by the key, when the viewer cannot read that row. The write path
    checks the same rule (0.30): a key that names a row the actor cannot read is a `422` on the field,
    whatever the form says. A resource that is not actor-aware is written trusted, and its
    pages still check the key as the viewer (`repo.trusted_as(actor)`). See [Authorization](https://github.com/onrush-rs/onrush/blob/main/docs/src/authorization-actors.md#foreign-keys-the-key-must-name-a-row-the-actor-can-read).
    For your own form, call `conn.choices_for::<R>()` and `conn.form_for_with::<R>(url, &choices)`.
- **A foreign key reads as its target.** The label of a `belongs_to` key is the name of its
  relation: `customer_id` of `customer: BelongsTo<Customer>` is "Customer", not "Customer id". A
  `#[rush(title = "..")]` on the key wins. The index and the show page print the `#[rush(label)]`
  (or `label_with`) text of the target, as a link to its show page. The read is the viewer's.
  A target that is not actor-aware has no edge `Policy` in the usual app. A signed-in viewer
  reads its labels. An anonymous viewer reads them when the app mounts the derived pages of the
  target, because the page that the label links to is open to the same viewer. Otherwise the
  label is `(hidden)`. onrush cannot see a middleware layer or a custom page method that closes
  the pages of the target. If you close them that way, install an edge `Policy` that refuses
  `List` and `Show` to an anonymous viewer: the select and the labels then follow it.
  - A key that the viewer cannot read, and a key that names no row, print `(hidden)`. Neither the
    label nor the key of that row is in the page.
  - One query reads the labels of each key column of a page.
  - A target with no label prints the raw key. `fields[].value` holds the text and `fields[].url`
    the link. `record` keeps the raw key.
- **The owner column reads as its user (0.38).** A `#[rush(actor)]` column has no relation, so it
  used to print "Cashier id" and a raw key. When the app names its user model
  (`Repo::builder().actor_model::<User>()`, or `claims_from::<User>(..)`) and the model has a
  `#[rush(label)]` column or a `label_with` function, the index and the show page print the
  owner like a labelled foreign key:
  - The title drops `_id` ("Cashier"). A `#[rush(title = "..")]` on the column wins.
  - The cell is the label of the user, as a link when the app mounts the derived pages of the
    user model. The read is the viewer's. A user whom the viewer may not read, and a key that
    names no user, print `(hidden)`. Neither the label nor the key is in the page.
  - One query reads the labels of a page.
  - The CSV export has a label column after the key, with the same rule.
  - Without a user model, the column prints the raw key. Then `startup()` logs one `warn` (once
    for each process) that names the resources with an owner column or `audited`, and the fix.
  - `record`, the JSON list and MCP keep the raw key.
  - Without a user model, or when it has no label, the cell keeps the key. The title still
    drops `_id`. Any other `*_id` column that has no relation gets the same title.
  - A `required` key that has no `<select>` (the viewer cannot read the list) stays in the form as a
    plain input, and not silently out of it. An optional key stays out.
- **An anonymous browser goes to the login page.** Manage a `LoginPage` at boot:
  `.manage(onrush::auth::login_page::<User>())` (`rush gen auth` adds it), or
  `.manage(onrush::crud::LoginPage::at("/sign-in"))` for your own page. A derived page then
  answers an anonymous browser with a `303` to that path and a flash, as `CurrentUser` does.
  This replaces the `401` of an actor-aware resource, and also the `404` that hides one of its
  rows, because every key gets the same redirect. An htmx fragment request, a JSON request, a
  request for the login page itself and an app with no `LoginPage` keep their status. The value
  belongs to one app: two apps in one process do not share it.
  `#[rush(sign_in_required)]` on a resource gives the same redirect for a read policy that lets an
  anonymous caller through ([Authorization & Actors](https://github.com/onrush-rs/onrush/blob/main/docs/src/authorization-actors.md#sign-in-required)).
  This holds for every page of the resource: the form pages (`new`, `edit`), the show page, the
  nested child pages and the admin pages, not only the index.
  A `new` page also refuses a viewer who cannot create (`may_create` is false, for example an
  anonymous viewer of an owner resource): an anonymous browser goes to the login page (`401`
  without one), a signed-in viewer gets a `403`. A form that no create can follow is not shown.
  The page keeps the same cosmetic limit as `can.create`: a rule that needs the new row is not
  asked here, so the form still shows and the create decides.
- **A refusal with a reason is a flash, not an error page.** A write policy that returns
  `Access::deny_with("reason")` makes the update form, the edit page, the destroy button and the
  actions answer `303` back to the record page (the index for a create) with the reason as an
  error flash. A bare `Access::deny()` keeps the `403` page. An error that an action returns with
  `Error::invalid("message")` is a `422` that shows the message above the form. A reason or a
  message with a key (`Access::deny_with_key`, `Error::invalid_key`) and the field errors of
  the form show in the language of the request once the app installs `error_pages_locale`.
- **A button can follow the state of the row.** `#[action(available = Self::is_open)]` names a
  `fn(&Self) -> bool`. The show page hides the button when it says `false`. This is a hint for
  the pages only: the engine, the policies, JSON and MCP never read it. A policy decides who may
  run the action, and the body of the action checks the state.
- **The flash after an action reads naturally.** The default is `Done: open.`. For your own text,
  write `#[action(done = "Order opened.")]`. A bulk run keeps its count: `Done: open (3 records).`
  A catalogue can translate every built-in text of these pages: see "Localizing the derived pages"
  in `docs/src/i18n.md`.
- **Templates.** The built-in pages are `onrush:resource/index.html`, `show.html` and `form.html`.
  Each one extends `onrush:layout`.
  - Suppose the template directory of the app has `{table}_index.html`, `{table}_show.html` or
    `{table}_form.html`. `{table}` is the mount without its slash: `/notes` is `notes`. These are
    the names that `rush gen resource --controller` and `rush eject` write. The framework then
    renders that file instead, with the same context.
  - `rush gen resource` (derived by default) mounts the built-in pages and writes no template.
  - `--eject`, or `rush eject Note` later, copies the three built-in templates into `templates/` as
    the own templates of the app. They render the same pages until you edit them.
  - `rush eject Note --pages` also writes a `ResourcePages` skeleton. It adds `with …NotePages` to
    the mount.
  - Only the names match the templates of a controller. A template that was written for a
    `--controller` resource expects the context of that controller. Delete or rewrite it when you
    switch the resource to `derived`.
  - The built-in pages need no templates directory. An app that never called `Onrush::templates(..)`
    renders them from the own copies of the framework. It has no `{table}_*.html` overrides. Its own
    `page_template` calls still need the directory.
  - The built-in pages offer a control only to an actor who can use it. The index `New` link, the
    `Edit` link and `Delete` button of the show page, and the form of each action are left out when
    the data-layer rule for that actor certainly refuses. Examples are an owner-scoped row that
    someone else can read, a `#[policy(destroy)]` that says no, an anonymous visitor on an
    owner-scoped resource, and an edge `Policy` that denies the action. This is cosmetic. The routes
    decide for themselves, with the rules below, exactly as before. Templates read the answer as
    `can` and `action.allowed`. On the index, only `can.create` is decided. `can.edit` and
    `can.destroy` are always `true` there.
  - The index and show tables show `#[rush(datetime)]`, `#[rush(created_at)]` and
    `#[rush(updated_at)]` columns as times in the app zone (`RUSH_TIME_ZONE`, default `UTC`):
    `2026-12-03 15:05 CET`, in a `<time datetime>` that keeps the UTC instant. They omit the
    `#[rush(soft_delete)]` column. The admin pages do the same. A `datetime-local` input shows
    and reads the app zone: a skipped local time is a field error, and a repeated one is the
    earlier instant.
  - The context that each page receives is documented, and it is a public contract, in the rustdoc
    of the `onrush::crud` module. Every value is escaped. A `#[rush(private)]` column is in none of
    it.
  - A hand-written page can reuse these pieces: `crud::record_table_in`, `crud::record_details_in`
    (pass `&conn.time_zone()`; `record_table` and `record_details` print UTC) and
    `conn.action_button(url, label)` (a one-button `POST` form with CSRF).
- **Authorization is the one of the `Conn` helpers.**
  - `show` reads with `conn.record()`.
  - `edit` and `update` read with `conn.record_updatable()`. A readable row that the update rule
    refuses is a `403`, not a form. With a reason (`Access::deny_with`), it is a redirect with a
    flash.
  - `index` goes through the read scope of the actor.
  - `create` goes through `as_actor()` on an actor-aware resource, so the owner is stamped.
  - `destroy` and actions also go through the actor scope there. A hidden row is a `404`. A refusal
    by a policy is a `403`.
  - A resource that is **not** actor-aware is trusted, as in the generated controllers. Guard its
    routes yourself or add `#[rush(actor)]`.
  - A typed action on such a resource also runs trusted. If an edge `Policy` is installed, the app
    asks it about `Action::Custom(name)` first. (The JSON edge instead denies without a policy.)
- **Nesting.** A derived resource can be the parent of a nested block. A resource that marks its
  foreign key to the parent `#[rush(parent)]` can be a derived child:
  `resources "/posts" => derived Post { resources "/comments" => derived Comment; }` serves
  `/posts/{post_id}/comments[/new|/{id}[/edit]]`.
  - `{post_id}` is the name of the parent type in snake case plus `_id`. `as person_id` renames it.
    Under a `Controller` parent, it is the singular of the path, as above.
  - `derived Comment with CommentPages { actions flag; }` takes the same `with` and `actions` as a
    flat mount.
  - Every page loads the parent first **under the own read scope of the parent**. A hidden, missing
    or malformed parent is a `404` before the app touches the child.
  - The list uses the foreign key as a filter. Members are read with a foreign-key match (the child
    of another parent is a `404`). Create stamps the key with `put`. Update never accepts the key
    from the form.
  - The links of the built-in pages use the nested path. `resource.base_path` is the URL as
    requested. `resource.parent_url` is the page of the parent. `resource.table` is the own segment
    of the child.
  - Only one level deep is possible.
  - These cases are compile errors that name the fix: a derived child without `#[rush(parent)]`, a
    flat derived mount of a `#[rush(parent)]` resource, and a child nested under a parent other than
    the one that its `belongs_to` names.
  - The hand-wired spelling is `derived_nested_resources::<R, P>(parent_base, param, base, &[..])`.
- **Live pages (opt-in).** Write `resources "/notes" => derived Note { live; };` to make the index
  page and show page refresh themselves. The mount can also have `actions …;`, `with` and a nested
  block.
  - The mount adds `GET /notes/live` and `GET /notes/{id}/live`. Both routes are declared for
    `path!`.
  - The built-in page body goes in a `#rush-live-region`, and the page has the client script.
  - The stream carries no data. After a burst of change notices, it reads under the scope of the
    viewer. It sends `refresh` only if the digest of the page changed. The browser then gets the
    page again.
  - A custom template stays live if it prints `{{ live_open }}` and `{{ live_close }}` around its
    body. Both are empty without `live;`.
  - `live;` is a compile error on a controller mount. Listing it twice is also an error.
  - A nested derived child takes `live;` in its own block:
    `resources "/posts" => derived Post { resources "/comments" => derived Comment { live; }; }`.
    - It adds `GET /posts/{post_id}/comments/live` and `GET /posts/{post_id}/comments/{id}/live`.
    - Each mount opts in on its own. `live;` on the parent does not make the child live. `live;` on the child does not make the parent live.
    - The child stream reads the parent under the scope of the viewer. A hidden parent gives `404` before the stream opens.
    - The index stream listens to the change notices of that one parent. A write to the children of another parent does not wake it.
    - The parent page does not refresh when its children change, also when it prints their table.
  - See [Live Views & Pub/Sub](https://github.com/onrush-rs/onrush/blob/main/docs/src/live-views-pubsub.md),
    "Derived pages that refresh themselves".

### Display names, hidden columns, and pickers

Four attributes shape what a derived page shows (0.31, [ADR 0028](https://github.com/onrush-rs/onrush/blob/main/docs/design/0028-derived-display.md)).
None of them changes a write rule or what JSON and MCP serialize.

```rust,ignore
# // ignore: the example only shows the attributes; the chapter has no model for it
#[onrush::resource]
#[rush(title = "Catalog item", label_with = product_label)]
struct Product {
    #[key] #[auto] id: Uuid,
    #[rush(required, max_length = 8, title = "SKU")] sku: String,
    #[rush(required)] name: String,
    #[rush(readonly)] stock: i64,
    #[rush(hide(index, form))] internal_note: Option<String>,
}

fn product_label(p: &Product) -> String {
    format!("{} — {} ({} in stock)", p.sku, p.name, p.stock)
}

#[onrush::resource]
#[rush(title = "Order line")]
struct Line {
    #[key] #[auto] id: Uuid,
    #[rush(required, choices = active_products)] product_id: Uuid,
    #[belongs_to(key = product_id, references = id)] product: BelongsTo<Product>,
}

fn active_products(_: &Actor) -> Filter<Product> {
    Product::ACTIVE.eq(true)
}
```

- **`#[rush(title = "SKU")]` on a field** is the name of the column. It replaces the humanized
  name (`Sku`) in the index header, the show label, the form label, the list of errors above a
  form, the labels of an action form, the admin pages, and the JSON Schema `title` of the field in
  `/schema`, OpenAPI and the MCP input schemas. On a `belongs_to` key it replaces the name of the
  relation. It must be a string literal.
- **`#[rush(title = "Order line")]` on the struct** is the singular name of the resource. The
  headings (`New order line`), the page title and the flash text (`Order line created.`) use it.
  It is also the `title` of the schema of the resource in `/schema` and OpenAPI. The plural still
  comes from the mount.
- **`#[rush(hide(index, show, form))]`** leaves the column out of the listed pages.
  **Warning: this is layout only. JSON, MCP, CSV and `/schema` still serve the column to every
  reader. For a secret, use `read_if` or `private`.** A JSON or MCP mount logs a warning at boot
  for a column that no read page shows (`hide(index, show)`) and that has no `read_if`. `index` is the
  table, `show` is the details, `form` is the new and edit forms. The record keeps the column:
  JSON, MCP, `/schema` and `Serialize` still carry it. To keep a column off every edge, use
  `#[rush(private)]`. A column that the form hides is still writable: a client that sends it
  writes it. To keep it server-set, use `#[rush(readonly)]` and `put` it. `hide(form)` is a
  compile error on a `required` column that has no `default`, and on a writable `Uuid` that is
  not an `Option`, because no form could send the value.
- **`#[rush(read_if = path::fn)]`** (0.33) is the data rule. The function is `fn(&Actor) -> bool`.
  A viewer that it refuses gets no table column, no line on the show page and no form input for
  the column, and a write of it from that viewer is dropped. The admin applies the rule to the
  acting actor. `hide(..)` is for layout, `read_if` is for access. The `Serialize` of the model
  ignores `read_if`: a hand-written template gets `conn.view(&row).await` (or `conn.view_all(&rows)`),
  never the model (ADR 0061). See
  [Field read rules](https://github.com/onrush-rs/onrush/blob/main/docs/src/authorization-actors.md#field-read-rules).
  `crud::record_table_in` and `record_details_in` read as `Anonymous`: use `record_table_for` and
  `record_details_for` to pass the viewer. A hand-built `conn.form_for` and `form_for_record` read
  as `Anonymous` too: use `form_for_as` and `form_for_record_as`.
- **`#[rush(label_with = path::fn)]` on the struct** names a row from the whole row. The function
  is `fn(&Product) -> String`. Its text is the text of each `<select>` option and of the link that
  the index and show pages print for a key. A blank result falls back to the key. Use it instead
  of `#[rush(label)]`, not with it. The function can read every column of the row, `private` ones
  included: do not print a secret.
- **`#[rush(picker_label_with = path::fn)]` on the struct** (0.32) gives the `<select>` options
  their own text. The function is `fn(&Product) -> String`, like `label_with`. The pages and the
  links keep the text of `label` or `label_with`. Use it for text that belongs to the choice and
  not to the record: the live price or the stock next to the name, when the page shows the
  price that was stored. It needs `label` or `label_with` as well. A blank result falls back to
  the key. Do not print a secret.
- **`#[rush(choices = path::fn)]` on a `belongs_to` key** narrows the rows of its `<select>`. The
  function is `fn(&Actor) -> Filter<Product>`. It runs for each page, with the viewer, and the
  filter is added to the read of the target. The usual read rules still apply: the viewer sees
  only rows that the target allows. The same attribute works on an action input with
  `#[rush(references = Product)]`.
  - The filter is for the picker only. A client that sends another key still writes it, and
    the key must still name a row that the actor can read. To refuse a row, add a
    `#[policy(read)]` to the target or a rule in the `validate` hook.
  - The limit of 200 rows applies after the filter.

### CSV download

The index of a derived page links to `{base}?format=csv` (`Download CSV`). That URL answers `text/csv`: every row that the actor can read, not only one page, up to 100,000 rows. A larger list is a `400` that asks for a filter.

- **The same rows as the page.** The file goes through the same gate and read scope as the index (the owner rule, a `#[policy(read)]`, the parent of a nested mount, the edge policy on an admin mount). It lists newest first when the resource has a `created_at` column. `filter[..]` and `sort` work as on the [JSON list](https://github.com/onrush-rs/onrush/blob/main/docs/src/json-api.md#csv-export). `page` is ignored.
- **The columns of the JSON list.** `hide(..)` does not apply: it is a presentation setting for the pages. A `#[rush(private)]` column never appears. A column with `read_if` has no column for a viewer that the rule refuses, and `filter[..]` or `sort` on it is a `400`. The header row names each column like the page does (`title`, else the humanized name). A foreign key with a labelled target has a second column with the label, read as the viewer (`(hidden)` when the viewer may not read the row). A date-time is ISO 8601 with an offset, in the app zone. `?headers=names` shows the raw column names, with no label column.
- **Safe in a spreadsheet.** A text cell that starts with `=`, `+`, `-`, `@`, a tab, a carriage return or a line feed gets a leading `'`. The check looks past leading spaces and takes the full-width forms too.
- **Your own page.** The context of `index.html` has `csv_url`. The built-in page prints the link when it is set. An ejected page shows it with `{% if csv_url %}<a href="{{ csv_url | sanitize_url }}" download>Download CSV</a>{% endif %}`.

A derived index orders its rows with `?sort=field` (ascending) or `?sort=-field` (descending). It uses the parser and the allow-list of the JSON list. A column that does not exist, or that a `read_if` rule hides from the viewer, is a 400. A page with no `sort` shows the newest rows first (`created_at`), else by key. The links of the pager, the live stream and the CSV link keep the `sort`. The index has no `filter[..]` parameters: a hand-written controller reads them with `ListQuery`.

A derived index reads `?format=csv` only. It does not read the `Accept` header. The [JSON API](https://github.com/onrush-rs/onrush/blob/main/docs/src/json-api.md#csv-export) reads both.

## Verified paths

In Phoenix, `~p"/orders/#{id}"` is a compile error when the pattern does not match a declared
route. The router of onrush is imperative `axum` calls, not a compile-time macro. The same guarantee
is built in a different way. `routes!` makes the route table a **declarative, item-position
macro**. It generates a `path!` macro with one arm for each declared pattern. An undeclared or
misspelled literal matches no arm and fails to compile.

Invoke `routes!` once, near the **top** of the root of the app crate (`src/lib.rs` or
`src/main.rs`). Put it above every `mod` declaration whose code calls `path!`. See below for the
reason:

```rust,ignore
onrush::routes! {
    get  "/"                       => home;
    get  "/about"                  => about;
    resources "/posts"             => PostsController;
    post "/posts/{id}/comments"    => create_comment;
    get,post "/subscribe"          => subscribe;      // several verbs, one handler
    get  "/uploads/{*key}"         => serve_upload;
    declare "/login", "/logout";                       // wired by a merged router
}
```

This one declaration expands to three things. The macro generates them together, so they can never
drift apart:

- `path!` is a macro with one arm for each declared pattern. It also has a catch-all that fails to
  compile with a "did you mean" suggestion (Levenshtein distance ≤ 3) against the declared table.
  - The call-site literal of `path!` is written in the **declared, named** spelling. The
    `resources "/posts"` entry above lets you write `path!("/posts/{id}", id)`. The normalized
    spelling is equivalent (`{}`/`{*}`: `path!("/posts/{}", id)`).
  - Named placeholders must match the declaration exactly. `path!("/posts/{post}", id)` against a
    declared `{id}` is a compile error that names the declared spelling.
  - When a pattern has more than one placeholder, bind the arguments by name:
    `path!("/posts/{post_id}/comments/{id}", post_id = post.id, id = comment.id)`. The names must be
    the declared ones in declared order. A wrong name or order is a compile error that lists the
    declared names. Swapped ids can therefore no longer compile.
  - Plain positional arguments stay accepted for every pattern (`path!("/posts/{id}", id)` for one
    placeholder is the taught form). They fill the placeholders in order, unchecked.
  - `p!`, the older name of the same macro, was removed in 0.23. `routes!` no longer emits it. A
    call gives the rustc error "cannot find macro `p`".
  - The arity of every arm is fixed by the pattern. A missing or extra argument is also a compile
    error.

  ```rust,ignore
  // Renders "/posts/42", percent-encoding the value into its slot.
  let href = path!("/posts/{id}", post.id);
  conn.redirect_flash(&href, Flash::Success, "Created!");

  // A wildcard tail keeps its `/` separators literal.
  let upload = path!("/uploads/{*key}", "a/b.png"); // "/uploads/a/b.png"

  // Query params: `?key = value` pairs after the path arguments. A bare
  // value is always present; an `Option<T>` is skipped on `None`.
  let listing = path!("/posts", ?page = 2, ?q = maybe_search);
  let comment = path!("/posts/{post_id}/comments/{id}", post_id = post.id, id = c.id, ?tab = "edit");
  ```
- `pub const ROUTE_PATTERNS: &[(&str, &str)]` holds every declared `(method, pattern)`. It also
  feeds `rush routes`, which now lists hand-written routes too, not only the routes that a
  controller, JSON or MCP generated. It feeds the template linter also (see
  [Views & Templating](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md)).
- `pub fn routes() -> Router<AppState>` is the real router wiring for every entry that is not
  `declare`d. `resources` delegates to `RouterExt::resources` unchanged. Everything else becomes
  `.route(pattern, get(handler)…)`. Build on top of it exactly as you would on `Router::new()`:

  ```rust,ignore
  let router = PolicyRouter::browser(routes().merge(some_other_router), state.clone());
  ```

  `PolicyRouter::browser` is `.layer(from_fn_with_state(state, browser_pipeline))` plus a
  certificate for strict mode (`RUSH_STRICT_PIPELINE=1`). A raw `.layer` leaves the group
  uncertified, and strict mode rejects it.

**`{name}` and `{*name}` (axum 0.8 syntax) are the only placeholder forms.** A pattern must start
with `/`. It must not end with `/` (except the bare `"/"`). A `{*name}` wildcard must be the last
segment of the pattern. Each rule is a targeted `compile_error!` at the offending literal. It is not
a route that silently gives a 404 in production.

### `path!`'s scoping — why `routes!` goes at the top

Macro *expansion* generates `path!`. You do not write it by hand. It therefore behaves differently
from an ordinary `#[macro_export]` macro. It is **not** reachable through an absolute path such as
`crate::path!` from anywhere in the crate (rustc denies that:
[rust-lang/rust#52234](https://github.com/rust-lang/rust/issues/52234)). It follows ordinary
**textual scope** instead. It is visible as a bare `path!` from any code that is positioned after
the `routes!` invocation. This includes the inside of a `mod foo;` that you declare afterward. This
is how a generated controller in `src/controllers/` reaches it. Always call it unqualified, as
`path!(...)`. Never call it as `crate::path!(...)`.

**Troubleshooting: `cannot find macro `path` in this scope`.** You get this error if you declare a
`mod` *before* `routes!` and it calls bare `path!(...)`. The macro is not in textual scope yet at
that point in the crate. The own suggestion of rustc here is a trap. Its note about the built-in
`#[path]` attribute is a red herring:

```text
error: cannot find macro `path` in this scope
 --> src/nav.rs:2:5
  |
2 |     path!("/about")
  |     ^^^^
  |
  = note: `path` is in scope, but it is an attribute: `#[path]`
help: consider importing this macro through its public re-export
  |
1 + use crate::path;
  |
```

If you follow the `use crate::path;` suggestion, it does **not** fix the error. Macro expansion
generates `path!`. It is not `#[macro_export]`ed by hand. An absolute path to it is exactly what the
own future-incompat lint of rustc denies (see the explanation of "`path!`'s scoping" above). You get
more cryptic errors instead. The first of them is the macro-expansion lint below:

```text
error: macro-expanded `macro_export` macros from the current crate cannot be referred to by absolute paths
 --> src/nav.rs:1:5
  |
1 | use crate::path;
  |     ^^^^^^^^^^^
  |
  = warning: this was previously accepted by the compiler but is being phased out; it will become a hard error in a future release!
  = note: for more information, see issue #52234 <https://github.com/rust-lang/rust/issues/52234>
note: the macro is defined here
 --> src/main.rs:3:1
  |
3 | / onrush_web::routes! {
4 | |     get "/about" => about;
5 | | }
  | |_^
  = note: `#[deny(macro_expanded_macro_exports_accessed_by_absolute_paths)]` (part of `#[deny(future_incompatible)]`) on by default
```

Neither message mentions the actual fix. The fix is: **move the `mod` declaration below the
`routes!` invocation**. Keep calling `path!` bare, not `crate::path!`:

```rust,ignore
onrush::routes! {
    get "/about" => about;
}

mod nav; // after routes!, so `nav`'s bare `path!(...)` calls are in scope
```

### What is — and isn't — verified

The compiler checks these things:

- A `path!` call uses a pattern that you declared (`get`, `post`, …, `resources`, `declare`).
- Its argument count and its wildcard or named shape match.
- When you write `name = value` arguments or a named spelling, the placeholder names and their
  order match.

The compiler does **not** check these things:

- The *type* of a param. `path!("/posts/{id}", "not-a-number")` compiles, even though the real route
  parses a `Uuid`.
- A path that you build by string concatenation instead of `path!`.
- A route that you wire outside `routes!` altogether: a plain hand-written `.route(...)` call, or a
  route that arrives through `.merge(some_router)` (auth, a live-view server, an MCP mount).

For the last case, `declare` the pattern or patterns. Then `path!`, the template `path()` global and
the linter know that they are real. `routes!` does not also try to wire them:

```rust,ignore
onrush::routes! {
    get "/" => home;
    declare "/login", "/logout", "/dashboard"; // UserAuthController::routes() wires these
}
// … later, still merge the real router:
let router = routes().merge(UserAuthController::routes());
```

`rush gen resource` and `rush gen auth` insert the lines `resources "/x" => XController;` and
`declare "…";` themselves. They insert them at the `// rush:routes` anchor inside `routes!`. Do not
paste them again (a second copy is `routes!: duplicate route`). They print the lines as a recipe
only when the anchor is missing (an app that you generated before 0.18). Then you apply the printed
lines yourself.

One more caveat comes from the `onrush_view::path` encoder that is under `path!`. A placeholder
value that is exactly `.` or `..` cannot be escaped. No percent-encoding of a dot-segment survives
the URL normalization of a client (RFC 3986 §5.2.4). `path!("/posts/{id}/edit", "..")` therefore
renders `/posts/../edit`. This resolves to a **different path on the same origin**, not to the slot
where you placed it. It never goes off-origin. `path!` and `path()` do guard against a value that
would otherwise produce a protocol-relative `//host` open redirect. Validate a placeholder value
that comes from untrusted input before you splice it in, as you do for any other user data.

## `_method` override

HTML forms can only `GET` or `POST`. onrush lets a form reach `PUT`, `PATCH` or `DELETE` through a
hidden field:

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(required)] body: String,
#     published: bool,
# }
# fn _example(post: Post, session: Session) {
// A delete form, as `SafeHtml` for a template's plain `{{ form }}`:
let delete_form = Form::new(format!("/posts/{}", post.id))
    .method("delete")
    .csrf(session.csrf_token())
    .submit("Delete");
# let _ = delete_form;
# }
```

`Form::method("delete")` renders `<input type="hidden" name="_method" value="DELETE">`. It uses
`method="post"` on the `<form>` element. The `RouterExt::resources` routes dispatch on `_method`,
so axum routes the request to `destroy`.

A bare `POST` to a member path (no `_method`) returns `405 Method Not Allowed` with an `Allow` header
that lists the accepted methods. An unrecognized `_method` value returns `501`.

## Extractors

A controller action takes `Conn` and nothing else. A **hand-wired** route composes whatever it
needs. None of these extractors went away:

| Extractor | Type | Purpose |
|---|---|---|
| `conn` | `Conn` | The whole request unpacked (what a `Controller` action takes) |
| `State(state)` | `State<AppState>` | Access the application state / repo |
| `session` | `Session` | The signed request session |
| `Path(id)` | `Path<Uuid>` | The `{id}` path segment, parsed by axum (`Path<i64>` for an `i64` key) |
| `Params(params)` | `Params` | Query string ∪ form body as `BTreeMap<String, String>` |
| `form` | `FormData` | The same map *plus* the uploaded files (multipart) |
| `Query(q)` | `Query<T>` | Query string deserialized into a typed `T` (hand-wired routes) |
| `HxRequest(b)` | `HxRequest` | Whether htmx sent this request — see [htmx headers](#htmx-headers) |

`Conn`, `Params` and `FormData` all read the body. In a handler that takes one of them, it must be
the **last** parameter.

`Params` wraps a `BTreeMap<String, String>`. It holds the query-string pairs merged with the form
body (the body wins on a key collision). It is one map for `GET` filters and `POST` submissions
alike. It has exactly the shape that `Changeset::cast` consumes. Use the `Query<T>` of axum only when
a hand-wired route needs *typed* query deserialization. `parse_query(query_string)` remains for
parsing a query string that you already hold as a `&str`.

## Response helpers

In a controller, these helpers hang off the `conn` (`conn.render`, `conn.fragment`, `conn.redirect`,
`conn.redirect_flash`) with the session already supplied. The free functions below are what a handler
calls when it holds a bare `Session`. The `conn` methods delegate to them.

| Helper | `Conn` method | Purpose |
|---|---|---|
| `page_template(&session, "name.html", context! { … })` | `conn.render(…)` | Render an HTML template inside the default layout, with flash messages, the CSRF `<meta>` tag, and the live/htmx assets |
| `layout_template("name.html", context! { … })` | — | The same, **without a session** (no flash, no CSRF meta); use for static/cached pages |
| `render_template("name.html", context! { … })` | — | Render a bare template with **no** layout and no session |
| `fragment(&session, "_name.html", context! { … })` | `conn.fragment(…)` | A chrome-less htmx partial that still carries the session's CSRF token |
| `redirect("/posts")` | `conn.redirect(…)` | `303 See Other` redirect (the `conn` form issues an `HX-Redirect` to htmx) |
| `redirect_with_flash(&session, "/posts", Flash::Success, "Done!")` | `conn.redirect_flash(…)` | Redirect + set a flash message |
| `Html(body)` | — | Wrap a finished-HTML `String` as an HTML response (no layout) |

Flash kinds are the typed `Flash` enum: `Flash::Success`, `Flash::Info`, `Flash::Warning` and
`Flash::Error`. The default layout styles them as `.flash--success` and so on. It renders them on the
next page load. Everywhere that a kind is accepted, it takes `impl Into<FlashKind>`. A custom string
kind therefore also works (for apps that style their own). But a typo in the enum cannot give an
unstyled flash.

## htmx headers

htmx sends a few `HX-*` headers on every request. It acts on a few that it finds on the response. The
`htmx` module (in the prelude) types both sides. You do not hand-write `headers.get("HX-Request")`.
None of it is required. An `hx-post` against an ordinary handler works.

### One route, two renderings

The dominant htmx pattern is to serve a full page to a navigation and a bare fragment to a swap. You
do not write that branch. `page_template` does it by convention. Write a sibling of your page template
with a `_` prefix: `posts/index.html` gives `posts/_index.html`. htmx requests then get the partial:

```rust
use onrush::prelude::*;

# let posts: Vec<String> = Vec::new();
async fn index(session: Session) -> Response {
#     let posts: Vec<String> = Vec::new();
    // posts/index.html for a navigation; posts/_index.html for an htmx swap,
    // if you wrote it. No branch, no second route.
    page_template(&session, "posts/index.html", context! { posts })
}
```

The convention is opt-in by writing the partial. With no sibling that has a `_` prefix, htmx gets the
same full page as everyone else. The framework renders a template that you ask for by its `_` name
as it is. It never adds the prefix twice.

To render a partial explicitly, outside the convention, use `fragment(&session, name, ctx)`. It is
*not* the same as `render_template`. `fragment` injects the CSRF token and the assets of the session,
so a partial that contains a form actually submits. `render_template` renders with no context of its
own. A form inside it gives a 403 far from the cause.

Two things differ on the fragment path. Both are deliberate:

- A **pending flash is left pending**. A fragment has no layout to render a flash into. If the
  fragment consumed the flash, it would show the message to nobody.
- The response emits **no `Content-Security-Policy` header**. The layout weaves the nonce into the
  HTML, and it did not run.

To show a flash *on the swap* instead of on a later page, use `fragment_with_flash`. It consumes the
flash. It appends an out-of-band banner that htmx applies to the flash region of the layout
separately from the swap. It is opt-in and not the default for this reason. htmx **discards** an
out-of-band element whose target `id` is not on the page. An app whose shell lacks the
`<div id="rush-flash">` of the default layout would consume the message and show it nowhere. To lose
a flash outright is worse than to show it one page late.

### Keep a form open on a validation error

Give the form an empty message area such as `<div id="errors" role="alert"></div>`.
In the validation branch, use a selector from your template. The browser replaces
the contents of that area and keeps the inputs, including any unsaved rows.

```rust
use onrush::prelude::*;

fn invalid(conn: &Conn, message: &str, values: &Params) -> Response {
    if conn.session().wants_fragment() {
        return conn.invalid_fragment("#errors", "errors.html", context! { message });
    }
    conn.render_invalid("form.html", context! { message, values => &values.0 })
}
```

The fragment returns HTTP 422 with `HX-Retarget` and `HX-Reswap: innerHTML`.
A template failure keeps its original error status. On the next successful
submission, clear the message or replace the form that contains it.

### Testing the htmx paths

`TestClient::htmx()` sends requests as htmx does. It shares the same cookie jar, session and CSRF
token as the plain client:

```rust,ignore
client.htmx().get("/posts").await.assert_ok().assert_fragment();
client.get("/posts").await.assert_ok().assert_full_page();

// HX-Redirect is not a 3xx, so it has its own assertion.
client.htmx().post_form("/posts", &[("title", "hi")]).await
    .assert_hx_redirect("/posts");
```

`assert_fragment` and `assert_full_page` are the checks that these routes need. A handler can quietly
fall back to the full page. It still returns 200 with the right text in it. So
`assert_ok().assert_text_contains(…)` passes in both cases. `.target(…)`, `.source(…)` and
`.boosted()` add the other request headers when a route varies on them.

The request extractors are all infallible. A missing or malformed header reads as `false` or `None`.
It never gives a rejected request:

| Extractor | Header | Value |
|---|---|---|
| `HxRequest` | `HX-Request` | `bool` — came from htmx at all |
| `HxBoosted` | `HX-Boosted` | `bool` — came from an `hx-boost` element |
| `HxHistoryRestoreRequest` | `HX-History-Restore-Request` | `bool` — htmx is restoring from its history cache |
| `HxCurrentUrl` | `HX-Current-URL` | `Option<Uri>` — the browser's current URL |
| `HxSource` | `HX-Source` | `Option<HxElement>` — the element that triggered the request |
| `HxTarget` | `HX-Target` | `Option<HxElement>` — the element being swapped into |
| `HxRequestType` | `HX-Request-Type` | `Option<HxRequestKind>` — `Partial` or `Full` |

`HxElement` is the `tag#id` form of htmx 4 (`button#save`, or a bare `div` for an element with no
id). Read it with `.tag()` and `.id()`. The id arrives `encodeURI`-encoded. onrush deliberately leaves
it that way and does not half-decode it.

### Redirects

`redirect()` is the plain 303. **htmx does not do what you want with it.** `fetch` follows a 303
transparently. htmx then swaps the whole body of the *redirect target* into the fragment slot. It
does not navigate.

`redirect_with_flash` already handles this. It issues an `HX-Redirect` when htmx made the request. It
issues the ordinary 303 otherwise. The signature does not change. The page that htmx lands on shows
the flash. `redirect_for(&session, "/posts")` is the same rule without a flash. Use bare `redirect()`
only in two cases: where no session is in hand, or for a destination that the filter refuses on
purpose.

**The scheme is filtered.** These helpers run the URL through `onrush_view::sanitize_url_or`:
`redirect_for`, `redirect_with_flash`, `conn.redirect`, `conn.redirect_flash`, `HxRedirect`,
`HxLocation` and `HxResponse::redirect`/`location`. `javascript:`, `js:`, `data:` and any scheme
other than `http`, `https`, `mailto` and `tel` redirect to `/`. This matters for two reasons. htmx
assigns an `HX-Redirect` value to `location.href`. It evaluates an `HX-Location` URL that starts with
`js:` or `javascript:`. `conn.redirect(params.get("next"))` would otherwise be script execution (we
checked this against the vendored `htmx.min.js`). For the JSON form of `HX-Location`, the filter
applies to the `path`. The free `redirect(..)` is the raw escape hatch (a custom-scheme deep link
such as `myapp://open`). It filters nothing. **This is a scheme filter. It is not open-redirect
protection.** `https://evil.example` and `//evil.example` pass. Check a user-supplied destination
against your own origin or an allowlist.

### Response headers

Response headers are `IntoResponseParts`. You put them in a tuple with the body:

```rust
use onrush::prelude::*;

async fn create() -> Response {
#     let errors = String::new();
    (HxRetarget::new("#errors"), HxReswap::new("innerHTML"), Html(errors)).into_response()
}
```

For more than one or two headers, `.hx()` reads better. It also works on a `Response` that you
already have:

```rust
use onrush::prelude::*;

# fn example(session: Session, errors: Vec<String>) -> Response {
// The classic invalid-submit round-trip: re-render just the form, with its
// errors, swapped back over the form the user submitted.
fragment(&session, "posts/_form.html", context! { errors })
    .hx()
    .retarget("#post-form")
    .reswap("outerHTML")
    .into_response()
# }
```

| Type | Header | Effect |
|---|---|---|
| `HxRetarget::new(sel)` | `HX-Retarget` | Swap into a different element than the one that asked |
| `HxReswap::new(swap)` | `HX-Reswap` | Override the swap style (any `hx-swap` value) |
| `HxReselect::new(sel)` | `HX-Reselect` | Use only the matching part of the response |
| `HxRedirect::new(url)` | `HX-Redirect` | Full page navigation (see below) |
| `HxLocation::new(url)` | `HX-Location` | Client-side navigation, no full load |
| `HxTrigger::new(ev)` | `HX-Trigger` | Fire a client-side event after the swap |
| `HxRefresh` | `HX-Refresh` | Full page reload |

`HxRedirect` is useful for form posts. `fetch` follows an ordinary `303`, so htmx swaps in the body
of the *redirect target*. It does not navigate. `redirect()` is still right for flows that do not
use htmx. Use `HxRedirect` when htmx made the request.

### htmx-driven forms

`Form` also builds the attributes. A form can then submit through htmx without hand-written markup:

```rust
use onrush::prelude::*;

# fn example(session: Session) -> SafeHtml {
Form::new("/posts")
    .hx()
    .hx_target("#posts")
    .hx_swap("afterbegin")
    .csrf(session.csrf_token())
    .field(Field::text("title"))
    .submit("Save")
# }
```

`hx_target` and `hx_swap` imply `hx()`. The htmx attributes sit *alongside* `action` and `method`.
The form still submits normally if htmx has not loaded. What the server sees does not change. A
`delete` form still posts with the `_method` override. It does not issue a native `DELETE`. Routing,
CSRF and `_method` dispatch behave identically on both paths.

### Guarding fragment routes

A route that returns a bare partial renders as an unstyled scrap if someone opens it directly.
`htmx_only` returns 404 for anything that htmx did not send:

```rust
use onrush::prelude::*;

# fn example(router: Router<AppState>) -> Router<AppState> {
router.layer(from_fn(htmx_only))
# }
```

This guards against accidental access. It does not guard against forgery. `HX-Request` is a plain
header that any client can set. It is not an authorization control.

> **This module tracks htmx 4, which reshaped these headers.** `HX-Trigger` is no longer a *request*
> header. htmx 4 sends `HX-Source` instead. `HX-Trigger` survives only as a response header (it
> fires an event, an unrelated feature). `HX-Trigger-Name` and `HX-Prompt` are gone from requests.
> `HX-Request-Type` is new. There are deliberately **no** helpers for the removed headers. There are
> none for `HX-Push-Url` and `HX-Replace-Url` either. The core of htmx 4 parses those two but acts on
> neither, so a helper would be a silent no-op. Use the `hx-push-url` and `hx-replace-url`
> attributes instead. This is also why onrush does not depend on a third-party htmx-header crate. The
> ones that exist predate htmx 4. They still ship extractors that are dead against the pin of onrush.

## Standalone handlers

Controller actions are plain `async fn`s with axum extractors. You can also use them as standalone
handlers:

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(required)] body: String,
#     published: bool,
# }
# struct PostsController;
# impl Controller for PostsController {
#     fn base_path() -> &'static str { "/posts" }
# }
async fn about(session: Session) -> Result<Response> {
    Ok(page_template(&session, "about.html", context! { title => "About" }))
}

onrush::routes! {
    resources "/posts" => PostsController;
}
# fn _example() {
let router = routes()
    .route("/about", get(about));
# let _ = router;
# }
# fn main() {}
```

## Path parameters and query parsing

```rust
use onrush::prelude::*;

// A path with multiple segments — use axum's Path extractor
async fn show_comment(
    State(state): State<AppState>,
    session: Session,
    Path((post_id, comment_id)): Path<(Uuid, Uuid)>,
) -> Result<Response> {
    // … look up `comment_id` scoped to `post_id`, then render …
    let _ = state;
    Ok(page_template(&session, "comments/show.html", context! { post_id, comment_id }))
}

// Query string → a struct
#[derive(serde::Deserialize)]
struct ListQuery { page: Option<u32>, per_page: Option<u32> }

async fn index(
    State(state): State<AppState>,
    session: Session,
    Query(q): Query<ListQuery>,
) -> Result<Response> {
    // q.page, q.per_page
    let _ = state;
    Ok(page_template(&session, "posts/index.html", context! {
        page => q.page, per_page => q.per_page,
    }))
}
# let _ = (show_comment, index); // proves both signatures/bodies type-check
```

## Static pages (ISR)

Wrap a response in `StaticPage::new(resp).ttl_secs(n)`. Apply the `static_cache` middleware for
incremental static regeneration:

```rust
use onrush::prelude::*;

async fn about() -> Result<Response> {
    // No session: layout_template renders the shell with no CSRF/flash, so the page is
    // safe to cache across sessions.
    let body = layout_template("about.html", context! { title => "About" });
    Ok(StaticPage::new(body).ttl_secs(3600).into_response())
}

let cache = StaticCache::in_memory();  // or StaticCache::with_dir("public")
let router = Router::<AppState>::new()
    .route("/about", get(about))
    .layer(from_fn_with_state(cache.clone(), static_cache));
# let _ = router;
```

onrush populates the cache only when all of these conditions hold:

- The response is `200` with no `Set-Cookie`.
- The request carried no `Authorization` header.
- If the request carried a session cookie, the handler rendered without touching the session.

Per-user content therefore cannot end up in a shared cache entry by accident. The
`x-rush-cache: HIT|MISS` response header lets you verify the caching behavior. Invalidate with
`cache.purge("/path")`, `cache.purge_prefix("/posts")`, `cache.purge_all()`, or reactively with
`cache.watch_purges(&pubsub, "topic")`.

## Testing routes

Use the `TestClient` of `onrush-test`. It drives the real router in-memory. It has a browser-like
cookie jar and automatic CSRF handling. This example runs end to end against an in-memory database.
It needs no external services:

```rust
use onrush::prelude::*;
use onrush_test::TestClient;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(required)] body: String,
#     published: bool,
# }
# struct PostsController;
# impl Controller for PostsController {
#     fn base_path() -> &'static str { "/posts" }
#     async fn index(conn: Conn) -> Result<Response> {
#         // The token the TestClient scrapes for its form submissions — the default
#         // layout puts this meta tag on every session page; this fixture has no
#         // template dir, so it emits the same tag by hand.
#         Ok(Html(format!(r#"<meta name="csrf-token" content="{}">index"#, conn.session().csrf_token())).into_response())
#     }
#     async fn create(conn: Conn) -> Result<Response> {
#         let post: Post = conn.repo().create::<Post>(conn.params()).await?;
#         Ok(redirect(&format!("/posts/{}", post.id)))
#     }
#     async fn show(conn: Conn) -> Result<Response> {
#         let post = conn.repo().fetch_or_404::<Post>(conn.id_for::<Post>()?).await?;
#         Ok(Html(post.title).into_response())
#     }
#     async fn destroy(conn: Conn) -> Result<Response> {
#         conn.repo().destroy::<Post>(conn.id_for::<Post>()?).await?;
#         Ok(redirect("/posts"))
#     }
# }
# fn build_router(state: &AppState) -> Router<AppState> {
#     Router::new()
#         .resources::<PostsController>()
#         .layer(from_fn_with_state(state.clone(), browser_pipeline))
# }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await.unwrap();
repo.sync_schema().await.unwrap();
let state = AppState::new(&Config::for_test(), repo, PubSub::new());
let repo = state.repo().clone();
let client = TestClient::new(build_router(&state), state);

client.get("/posts").await.assert_ok();
let created = client.post_form("/posts", &[("title", "Hello"), ("body", "world")]).await;
// The redirect names the created row (its id is a `Uuid`, minted by the database).
let post = repo.list::<Post>().await?.remove(0);
created.assert_redirect(&format!("/posts/{}", post.id));
client.submit("delete", &format!("/posts/{}", post.id), &[]).await.assert_redirect("/posts");
# Ok(())
# })
# }
```

See the [Testing](https://github.com/onrush-rs/onrush/blob/main/docs/src/testing.md) chapter for the full
guide. See `examples/blog/src/lib.rs` for a complete end-to-end suite.
