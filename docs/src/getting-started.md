# Getting Started

## Prerequisites

- **Rust 1.95+**. Install it from [rustup.rs](https://rustup.rs).
- **SQLite** (the default database) is bundled. You do not need to install it for development. To use PostgreSQL, scaffold with `rush new my_blog --database postgres`.

## Install the CLI

Install the `onrush-cli` package from crates.io. It provides the `rush` command.

```sh
cargo install --locked onrush-cli
```

Check the installation:

```sh
rush --version
```

> Do not run `cargo install rush-cli` or `cargo install rush`. Those names resolve to unrelated crates.io projects.

## Try a notebook

For a quick tour, create this separate example. The rest of the guide uses `my_blog`.

```sh
rush new field_notes
cd field_notes
rush gen resource Note 'title:string{required,max_length=140}' body:text
cargo test --test notes_crud
cargo run
```

Open [the notes page](http://localhost:4321/notes) and create a note. Leave the title empty to see validation. The demo has no login. Keep it local. Stop the server with Ctrl+C and run `cd ..` before continuing.

## Scaffold a new app

```sh
rush new my_blog
cd my_blog
cargo run
```

Then open <http://localhost:4321>. A welcome page with a working live counter shows.

Stop the server with Ctrl+C. Run the scaffold’s request tests in the same directory.

```sh
cargo test
```

## Project layout

A scaffolded app has this layout:

```text
my_blog/
├── Cargo.toml            # matching onrush and onrush-test versions
├── src/
│   ├── main.rs           # entry point: load config, build the app, serve it
│   ├── lib.rs            # build_app(config): repo + state + router — all wiring lives here
│   ├── bin/
│   │   ├── seed.rs       # dev-data binary, run via `rush seed`
│   │   └── console.rs    # console binary, run via `rush console`
│   ├── resources/
│   │   └── mod.rs        # `rush gen resource` registers generated resources here
│   └── controllers/
│       └── mod.rs        # `rush gen resource --controller` registers controllers here
├── templates/
│   ├── home.html         # welcome page rendered by `conn.render`
│   └── errors/           # customize error pages here (404.html, default.html)
├── static/
│   └── vendor/htmx.min.js  # vendored htmx (checked by rush-assets.json)
├── rush-assets.json
├── tests/
│   └── web.rs            # end-to-end request tests via onrush-test's TestClient
├── AGENTS.md             # app-level notes for coding agents
├── .mcp.json             # points agents at the dev introspection MCP endpoint
├── README.md
└── .gitignore
```

The split between lib and main is deliberate. `src/lib.rs` exposes

```rust
# use onrush::prelude::*;
pub async fn build_app(config: Config) -> onrush::Result<(Onrush, PolicyRouter)>
# { unimplemented!() }
```

`src/main.rs` serves what `build_app` builds. `src/lib.rs` also has `configure` and `app_config`: the one config path that `main`, `build_app`, the seed and the console share. Put app defaults such as `with_default_time_zone(..)` in `configure`. `tests/web.rs` drives the *same* router in memory. You test exactly what you ship.

In development, `build_app` also mounts the [introspection MCP server](introspection-observability.md) at `/_introspect/mcp`. An agent uses the scaffolded `.mcp.json` to connect to it. The agent can then do these tasks on the running app:

- list resources and routes
- read recent logs
- run read-only SQL

## Generate a resource

```sh
rush gen resource Post title:string body:text published:bool
```

Field types: `string`/`text` → `String`, `int`/`integer`/`bigint` → `i64`, `bool`/`boolean` → `bool`, `float`/`real`/`double` → `f64`. A bare field name with no `:type` is a `String`.

More types:

- `uuid` is a `Uuid`.
- `datetime` is an `i64` of epoch seconds.
- `decimal` is an `i64` of minor units, such as cents.
- `numeric` is an exact `Decimal`. Use it for money, and add `scale=2` to fix the places: `price:numeric{required,min=0.01,scale=2}`.
- `references` is a foreign key to another resource (`post:references`). `post:references?` makes it optional (a nullable key).
- `attachment` is an uploaded file.

[The CLI](cli.md) lists every type and constraint.

A field can also declare its `#[rush(...)]` constraints inline with a `{…}` suffix. Examples: `'title:string{required,min_length=3,max_length=100}'`, `'price:float{min=0}'`, `'bio:text{private}'`. Quote the token in shells that expand braces. Explicit constraints replace the default `required`. The generator rejects invalid combinations (for example, `min` on a text field) at generation time. It gives the same guidance as the derive. See [The CLI](cli.md).

The generator does these tasks:

- It emits a Toasty model with `#[onrush::resource]` and `#[rush(required)]` constraints (`src/resources/post.rs`).
- It emits end-to-end CRUD tests (`tests/posts_crud.rs`).
- It registers the module in the `mod.rs` root of the scaffold.
- It mounts the framework's own pages for the resource: an index with paging, a show page, one form for new and edit with validation re-render, and a delete button.

There is no controller and no template to maintain. To edit a page, run [`rush eject Post`](cli.md#rush-eject-name---pages---missing). It copies the templates into `templates/`. To get a `PostsController` and templates that you edit by hand, run `rush gen resource Post … --controller`. A resource with an `attachment` field, an owner plus a second reference or `--id i64` gets a controller on its own. A flat `references` field stays derived. See [The CLI](cli.md).

## Wire it into the app

The CLI does this wiring for you. It inserts one line inside the `onrush::routes! { ... }` block
at the top of `src/lib.rs`. The line goes above the `// rush:routes` anchor comment. Keep that comment. The
line is crate-rooted, so you add no import. The model needs no registration:
the repo builder in `build_app` already calls `.register_all()`. That call picks up every
`#[derive(Resource)]` model that is linked into the binary. You paste nothing. If you add
the line again, it fails with `routes!: duplicate route`. If the anchor is missing (an app
generated before 0.18), the CLI prints the line. Then you add it to the block yourself.

The line wires the router *and* makes `path!`/`path()` verify every link to `/posts`. This applies to
generated code and to your own code (see [Controllers & routing](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#verified-paths)).
After the generator runs, the block reads:

```rust
# use onrush::prelude::*;
# async fn home() -> &'static str { "home" }
# mod resources { pub mod post {
#     use onrush::prelude::*;
#     #[onrush::resource]
#     pub struct Post { #[key] #[auto] pub id: Uuid, #[rush(required)] pub title: String }
# } }
onrush::routes! {
    get "/" => home;
    resources "/posts" => derived crate::resources::post::Post;
    // rush:routes
}
# fn main() {}
```

Then run `cargo run` and open <http://localhost:4321/posts>. These [derived pages](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#derived-pages) give full CRUD with these features:

- CSRF-protected forms
- validation re-render with preserved input
- a delete button on the show page
- flash messages

Stop the server with Ctrl+C. `cargo test` now covers the new resource too. The generated `tests/posts_crud.rs` drives create → show → update → delete through the real router in memory. See the [Testing](testing.md) chapter.

## Generate a custom form

For a page that takes several inputs before deciding what to save, try a form in the same project.

```sh
rush gen form ReviewForm headline:string due:date fee:decimal --locale pl-PL
cargo test --test review_form
```

Look at `src/forms/review_form.rs` and `templates/forms/review_form.html`. The generator leaves routing and authorization to your handler. Follow [Review an article](tutorial/editor-review.md) to check a negative fee and save a private version.

## Environment variables

| Variable | Default | Notes |
|---|---|---|
| `RUSH_ENV` | `development` | `development`, `test`, or `production` |
| `PORT` / `RUSH_PORT` | `4321` | TCP port to listen on (`RUSH_PORT` is an alias. onrush checks it when `PORT` is not set) |
| `BIND_IP` | `127.0.0.1` | IP to bind |
| `DATABASE_URL` | `sqlite:rush.db` (`sqlite::memory:` in test) | `postgres://…` with the `postgres` feature |
| `DATABASE_POOL_SIZE` / `DATABASE_POOL_TIMEOUT` | Toasty's default / `5` | The pool limits. The server, the seed, the console and the `db` commands read them. A bad value stops the boot or the command |
| `SECRET_KEY_BASE` | dev default (local runs only) | **Required in production** — generate with `rush gen secret` |
| `SECRET_KEY_BASE_PREVIOUS` | — | Optional prior secret. onrush accepts it for verification only (graceful key rotation) |
| `RUSH_HOST` / `PHX_HOST` | `http://localhost:PORT` | External origin for absolute URLs |
| `MAX_BODY_BYTES` | 8 MiB | Max request body size |

`Config::from_env()` reads these variables. In a local development run, a missing `SECRET_KEY_BASE` uses a well-known dev default and logs a warning. A local run is a loopback bind that `cargo run` starts, or that has `RUSH_ENV=development` set. A built binary that you start by hand needs `RUSH_ENV=development` or its own `SECRET_KEY_BASE`. In production, a missing `SECRET_KEY_BASE` is a hard error. The `db` commands (`rush db migrate` and the others) need no secret: they read only `DATABASE_URL`.

> **SQLite URL form:** the correct spelling is `sqlite:rush.db` (no `//`). The Postgres-style `sqlite://rush.db` makes `rush.db` a URL *host* and opens a temporary database that is lost later. onrush detects that spelling, rewrites it, and shows a loud warning at boot.

## Generate a secret

```sh
SECRET_KEY_BASE=$(rush gen secret)
```

## Auto-reload in development

```sh
rush dev
```

`rush dev` builds the app, starts it and watches for changes:

- A change to Rust code or the manifest rebuilds and restarts the app.
- A change to `templates/` alone does not rebuild the app. The `AutoReloader` of minijinja already picks it up. `rush dev` reloads any open browser tab.
- Press `r` and Enter to rebuild manually. Press Ctrl-C to stop.

See [The CLI](cli.md#rush-dev) for more detail. It also explains why `rush dev` is the one CLI command that manages a *second* process (the app) in addition to itself.

## Run the blog example

The full blog lives in `examples/blog` in the
[Onrush repository](https://github.com/onrush-rs/onrush). If you only
installed the CLI, open a terminal outside `my_blog` and get a copy.

```sh
git clone https://github.com/onrush-rs/onrush.git
cd onrush
```

Run the example from the root of that checkout.

```sh
cargo run -p blog
# then open http://localhost:4321
```

It uses every layer:

- posts with validation
- sessions, CSRF and flash
- a live reactions widget for each post (PubSub synchronizes it across browsers)
- typed actions (`publish`, `draft`) and a read policy, shared by the HTML pages, the JSON API and MCP
- the JSON API extension
- a data rule (`#[invariant]`): a trashed post takes no new comment, from any writer
- a data rule over sibling rows (`#[invariant(aggregate, ..)]`): a post holds at most a set number of comments, also in a race
- a retried JSON write (`Idempotency-Key`): the post exists once
- a write of a trashed post (`with_trashed()`): rename it before you restore it
- the MCP extension
- an end-to-end test suite built on `onrush-test`
