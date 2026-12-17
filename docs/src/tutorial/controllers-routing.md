# 3. Controllers & routing

The model is the data. A **controller** is the code that handles web requests for the data.
It shows a list, renders a form and saves a submission. `rush gen resource … --controller` wrote
one and connected it to `/posts`.

> **Derived pages need no controller.** Without `--controller`, `rush gen resource` writes only
> the model and mounts the built-in pages (`resources "/posts" => derived Post;`). That is the
> right start for a plain CRUD resource. This tutorial uses `--controller` on purpose, so that
> you can read and change every action. See
> [derived pages](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#derived-pages) for the default.

## The generated controller

Open `src/controllers/post_controller.rs`. It is a struct that implements the
`Controller` trait. This listing is trimmed to its shape:

```rust
# mod resources { pub mod post {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post { #[key] #[auto] pub id: Uuid, #[rush(required)] pub title: String }
# } }
# onrush::routes! { resources "/posts" => PostsController; }
use crate::resources::post::Post;
use onrush::prelude::*;

pub struct PostsController;

impl Controller for PostsController {
    fn base_path() -> &'static str { "/posts" }

    async fn index(conn: Conn) -> Result<Response> {
        // A paginated query (`?page=N`). A missing or malformed value falls back to page 1.
        // The `Page` goes straight into the template.
        let page = conn.input_or("page", 1);
        let records = conn.repo().query::<Post>()
            .order_by(Post::ID, SortDir::Desc)
            .paginate(page, 25)
            .await?;
        Ok(conn.render("posts_index.html", context! { title => "Posts", records => records }))
    }

    async fn create(conn: Conn) -> Result<Response> {
        let created = match conn.local_input::<Post>() {
            Ok(input) => conn.repo().create::<Post>(&input).await,
            Err(e) => Err(e),
        };
        match created {
            Ok(record) => Ok(conn
                .flash(Flash::Success, "Post created!")
                .redirect(&path!("/posts/{id}", record.id))),
            Err(Error::Validation(errors)) => {
                // Re-render the form with the errors and the old input.
                let form = conn.form_for::<Post>(&path!("/posts")).errors(&errors);
                Ok(conn.render_invalid("posts_form.html", context! { title => "New Post", form => form }))
            }
            Err(other) => Err(other),
        }
    }

    // new, show, edit, update, destroy …
}
# fn main() {}
```

### The seven actions = seven routes

A `Controller` defines up to seven actions. `base_path()` returns `"/posts"`. This is
all that onrush needs to map the actions to conventional URLs:

| Action | Method & path | What it does |
|---|---|---|
| `index` | `GET /posts` | list all posts |
| `new` | `GET /posts/new` | show the "new post" form |
| `create` | `POST /posts` | save a new post |
| `show` | `GET /posts/{id}` | show one post |
| `edit` | `GET /posts/{id}/edit` | show the "edit" form |
| `update` | `PATCH /posts/{id}` or `PUT /posts/{id}` | save edits |
| `destroy` | `DELETE /posts/{id}` | delete a post |

Implement only the actions that you need. The other actions return a harmless `501` by default.

### How an action reads a request

Every action takes exactly one argument: a `Conn`. This is the request, already unpacked.
Everything comes from it:

- `conn.state()` is the shared app state. `conn.repo()` and `conn.pubsub()` are the two
  handles that you use most. They are one call shorter.
- `conn.session()` is the session (a signed cookie). You use it for flash messages and CSRF.
- `conn.input()` is the query string and the submitted form fields, in one map. `conn.params()` is an alias.
- The generated `create` action uses `conn.local_input::<Post>()`. The
  `update` action uses `conn.local_input_for(&record)`. Both read `datetime`
  fields in the app’s time zone. This post has none.
- `conn.id_for::<Post>()?` is the `{id}` from the URL, parsed as the key type of `Post`. Garbage gives a `404`.
  Use `conn.route_param::<Uuid>("post_id")?` for any other path segment. Garbage is a `404`.
- `conn.files()` and `conn.file("cover")` are the uploaded files, when the form is multipart.
- `conn.render(...)`, `conn.render_invalid(...)`, `conn.fragment(...)`, `conn.redirect(...)` and
  `conn.flash(...).redirect(...)` are the response helpers. They already have the session,
  so you do not pass it on.

Every action returns `Result<Response>`. The `repo` returns the *same* error type that your
handler returns, so `?` works. A validation failure is a value that you can match
(`Err(Error::Validation(errors))`). It is not an exception.

## Wiring it in (the CLI already did)

`rush gen resource` inserted the wiring into `src/lib.rs` itself. It put it at the `// rush:routes`
anchor inside the `routes!` block. Do not add it again. A second copy fails with
`routes!: duplicate route`. This section explains what that line does. If the anchor
is missing (an app generated before 0.18), the CLI prints the line. Then you
add it to the block by hand.

**1. No import is needed.** The inserted line names the controller by its crate path,
`crate::controllers::post_controller::PostsController`.

The model needs no import and no registration line. The repo builder in `connect_repo` already
calls `.register_all()`. It collects every `#[derive(Resource)]` model that is linked into
the binary. The database learns about `Post` (and `sync_schema()` creates its
table) and you remember nothing.

> If you build a `Repo` by hand and register models one at a time
> (`.register::<Post>()`), the old failure mode is still possible. onrush tells
> you which `.register::<…>()` line is missing. The query does not fail
> without a reason. You do not hit this in a scaffolded app.

**2. The `resources` line** is inside the `onrush::routes! { ... }` block at
the top of `src/lib.rs`:

```rust
# use onrush::prelude::*;
# async fn home() -> &'static str { "home" }
# mod controllers { pub mod post_controller {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post { #[key] #[auto] pub id: Uuid, #[rush(required)] pub title: String }
#     pub struct PostsController;
#     impl Controller for PostsController { fn base_path() -> &'static str { "/posts" } }
# } }
onrush::routes! {
    get "/" => home;
    resources "/posts" => crate::controllers::post_controller::PostsController; // ← all seven routes at once
    // rush:routes
}
# fn main() {}
```

The `resources "/posts" => …PostsController;` line turns the seven actions
into the seven routes in the table above. It does more than a plain
`.resources::<PostsController>()` router call:

- It makes `path!`/`path()` verify every link to `/posts` against a
  real, declared route. This applies to the generated templates and to templates that you write.
- The base path of `resources` must match
  `PostsController::base_path()` exactly. If it does not match, the app fails to boot and names the mismatch. It does not wire a router that returns 404.
- `routes()` is generated by this block and called from `build_app`. It already runs *inside* the `browser_pipeline` layer.
  Every route declared here gets sessions and CSRF automatically.

For more detail, see [Verified
paths](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#verified-paths).

> **Forms and PATCH/DELETE.** HTML forms can send only `GET` and `POST`. onrush bridges the
> gap. The edit form submits a `POST` with a hidden `_method=PATCH` field. The Delete button of the show
> page is a small form with `_method=DELETE` (plus the CSRF token).
> The `resources` entry dispatches these submissions to `update` and `destroy`.
> A standalone `put` route expects an HTTP PUT. If a form POST gets a 405, check
> that the path uses `resources` or give the form its own `post` handler.

## Run it

```sh
cargo test    # the generated tests/posts_crud.rs drives create → show → update →
              # delete through the router you just wired, in-memory
cargo run
```

Open <http://localhost:4321/posts>. You have a full CRUD interface:

- an empty list with a "New Post" button
- a form that validates (try to submit a blank title)
- per-field error messages that preserve what you typed
- a Delete button on the page of each post
- flash messages
- CSRF-protected submissions

All of this comes from one model and one generated
controller. Stop the server with Ctrl+C before running it again.

Where did that HTML come from? The next chapter explains.

---

**[The view layer →](views.md)**
