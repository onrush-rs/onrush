# The CLI

The CLI binary is `rush`. It is not on crates.io. The `rush-cli` crate there is an unrelated project. Install the CLI from git:

```sh
cargo install --locked --git https://github.com/onrush-rs/onrush --tag v0.63.0 onrush-cli
```

## Commands

### `rush new <name> [--id uuid|i64]`

Scaffold a runnable application:

```sh
rush new my_blog
cd my_blog
cargo run     # serve on http://localhost:4321
cargo test    # run tests/web.rs against an in-memory database
```

`--id` selects the key type of the records and users that the generators create. The values are `uuid` (the default) and `i64`.
Each `rush new` records `[package.metadata.onrush] id = "uuid"` in the `Cargo.toml` of the app. Each later
`rush gen resource|auth|job` follows it without a flag. `rush new` also adds a line to the `AGENTS.md` of the app (ids are opaque strings
in URLs, JSON and MCP). You do not add a `uuid` dependency, because the prelude re-exports `Uuid`.

`rush new my_shop --id i64` scaffolds a SQLite app with `i64` keys, like any other `rush new`. From 0.24, `i64` keys run on SQLite
and on PostgreSQL. Toasty 0.12 fixed the 4-byte storage that made onrush 0.18 to 0.23 refuse them on SQLite
([toasty#1200](https://github.com/tokio-rs/toasty/issues/1200)).

`--database sqlite|postgres` picks the database. The default is `sqlite`. The flag is independent of `--id`:
`rush new my_shop --database postgres` scaffolds a PostgreSQL app with uuid keys, and
`rush new my_shop --id i64 --database postgres` scaffolds a PostgreSQL app with `i64` keys. In 0.18 to 0.23, `--id i64`
implied PostgreSQL. It no longer does. A PostgreSQL app does these tasks, in addition to `id = "..."`:

- It records `database = "postgres"`.
- It builds with the `postgres` feature by default.
- It ships a `.env.example` with `postgres://` URLs for `DATABASE_URL` and `TEST_DATABASE_URL`.
- It generates `tests/common/mod.rs`. This file gives each test its own new database on the server that `TEST_DATABASE_URL` names. If `TEST_DATABASE_URL` is not set or is not a PostgreSQL URL, the tests fail with one clear message.

See [Choosing the id type](#choosing-the-id-type---id).

`rush new` creates a `my_blog/` directory with a complete, working app:

- `src/lib.rs`: `build_app(config)` builds the repo, the state and the router. It also has a demo live counter and a dev-mounted introspection MCP server.
- `src/main.rs`: the entry point. It serves what `build_app` builds.
- `src/resources/mod.rs`, `src/controllers/mod.rs`: module roots. `rush gen resource` registers generated files in them.
- `templates/home.html`: the welcome page. `page_template` renders it. Pages are minijinja HTML files under `templates/`.
- `src/bin/seed.rs`: the dev-data binary that `rush seed` runs.
- `src/bin/console.rs`: the REPL binary that `rush console` runs.
- `tests/web.rs`: end-to-end request tests that pass, through `onrush_test::TestClient`.
- `tests/common/mod.rs`: the one place that boots the app for tests (`test_config()`, `pooled_test_config()`, `app()`, `client()` and `signed_in_client()`). Every generated test file calls it. `client()` signs nobody in. `signed_in_client()` is what the generated CRUD and API tests of a resource call. Its default is `client()`. `rush gen auth` replaces that default with a sign-in as a user that the test makes in code. Write your own sign-in there (a role, a second user), and every generated test follows. `rush gen` never rewrites a body that you changed. `rush gen` writes the file when it is missing and adds a helper that it lacks. It never rewrites a helper that exists. The database follows `TEST_DATABASE_URL` through `onrush_test::test_config()` (a PostgreSQL app: `postgres_test_config()`), and onrush drops it with the app. The tests that need concurrent connections use `pooled_test_config()`, so they follow the database of the app.
- `static/vendor/htmx.min.js` and `rush-assets.json`: htmx, vendored and pinned by checksum. The CLI binary embeds it, so this step needs no network access. `Assets::default()` now points at it. See [Vendoring remote assets](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md#vendoring-remote-assets-checksum-pinned-no-cdn-trust-at-request-time). `build_app` serves `static/` with `static_assets("/static", "static", app.config().environment)?`.
- `AGENTS.md` and `.mcp.json`: agent tooling for the app itself.
- `Cargo.toml`: it has these entries:
  - edition 2024
  - ONE `onrush` git dependency, pinned to the release commit of the CLI with `rev = "<full commit>"` (a tag can move, a commit cannot; the README shows the same release as `tag = "v0.63.0"`), with `features = ["introspect", "dev-agent"]`. Every extension is a feature of that crate, and a comment lists them.
  - `onrush-test` as a dev-dependency
  - a `postgres` feature
  - `default-run = "<name>"`. The scaffold ships three binaries (the app, the seed and the console). `default-run` keeps a bare `cargo run` unambiguous.

The name must use only letters, digits, `_` or `-`. It must start with a letter. It must not be a Rust keyword (cargo rejects it as a package name).

### `rush dev`

Build the app, start it and watch for changes. This is the day-to-day loop that `cargo run` alone does not give you:

```sh
cd my_blog
rush dev
```

```text
rush dev — watching /path/to/my_blog
watching for file changes...
press r + Enter to rebuild manually

building...
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.2s
ready — http://127.0.0.1:4321
```

What happens when you save depends on what changed:

- **A Rust file or `Cargo.toml`**: `rush dev` cancels a build that is in progress and runs `cargo build`. When the build succeeds, it stops the previous process and starts the new one. The **previous build keeps serving** during the whole time. This includes a **failed** build. Cargo prints its own diagnostics to the terminal, as `cargo build` shows them. `rush dev` keeps watching. It does not exit.
- **Only a file under `templates/`**: nothing rebuilds or restarts. The `AutoReloader` of minijinja already reads the template again on the next render (see [Views & Templating](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md)). `rush dev` only tells each open browser tab to reload. You see the change and you keep the server state.

Press **r + Enter** at any time to start a rebuild by hand. The single `r` keypress of topcoat needs a raw terminal, and the minimal CLI of `rush` does not depend on one. `r` + Enter is the portable equivalent. **Ctrl-C** stops the running app and exits. This is reliable: `rush dev` kills and reaps the child process before it exits. It never leaves a process that holds the port.

onrush injects the browser-reload script automatically into each page that the onrush layout renders (`page_template`, `layout_template`). You do not edit templates. You do not add a `<script>` tag. The script talks to a dev-only endpoint (`/__rush/dev/reload`). `Onrush::serve` mounts this endpoint **only** when the app runs in development. That is when `Environment::Development` is active (`RUSH_ENV` is unset, `development` or `dev`). In every other environment the route does not exist. This is the same "no route in prod" guarantee that `dev_mode()` gives everywhere else in the framework.

The reload also works across a rebuild and restart, not only after a template edit. This includes the case where `rush dev` itself cannot push the reload. The process that would receive the push is the process that just died. This is how it works:

- Every event that the endpoint sends carries `id: <epoch>`. The process chooses this value one time in its lifetime.
- The `EventSource` of a browser remembers the last `id:` that it saw. It sends it again as `Last-Event-ID` on each reconnect. This is part of the SSE specification, and the client needs no code.
- When the id of a reconnecting tab does not match the epoch of the *new* process, the endpoint answers at once with the missed reload. The reload is the opening frame of the new connection.
- This prevents a race. Without it, `rush dev` could send a `POST` to a browser tab that did not reconnect yet.

`rush dev` does not set or override `PORT`, `RUSH_PORT`, `BIND_IP`, `RUSH_HOST`, `DATABASE_URL` or any other variable that you exported. The spawned app receives them as a plain `cargo run` passes them. The one exception is `RUSH_ENV`. `cargo run` tells the app that this is a local dev run. It sets `CARGO` in the environment of the child (see `local_dev_run` in the `app` module of `onrush-web`). This signal makes the built-in dev `SECRET_KEY_BASE` acceptable. `rush dev` spawns the built executable directly, so that implicit signal is not there. `rush dev` supplies the equivalent signal, `RUSH_ENV=development`. It does this **only** when you did not set `RUSH_ENV` yourself. An explicit value (for example, `RUSH_ENV=test`) always wins. Without this behavior, a new `rush new` app with its documented defaults (no `RUSH_ENV`, no `SECRET_KEY_BASE`) would build and boot under `rush dev`. Then it would refuse to serve at once.

```sh
PORT=8080 rush dev
RUSH_PORT=8080 rush dev   # same effect — an alias for PORT, checked when PORT is unset
```

`rush dev` watches the app root and everything under it. It excludes these items:

- `target/`
- `.git` and other hidden entries
- common editor temp files
- `*.log` files
- every path that the `.gitignore` of the app root excludes (and `.git/info/exclude`). The CLI reads the file again for each burst of changes. It reads only that file: a `.gitignore` in a subdirectory or in a parent directory does not count. A file that git ignores does not restart or reload the app, so do not ignore a template or a static file that you edit.
- the dev SQLite database (`rush.db` and its `-wal`, `-shm` and `-journal` files)
- the upload directory (`storage/`, or `RUSH_STORAGE_DIR`)

The log exclusion and the `.gitignore` rule stop a loop. For example, `rush dev > dev.log` inside the app directory writes a log line for each build. Without the exclusion, that write starts the next build.

Without the database exclusion, the file that `DATABASE_URL` writes to on every request would look like a source change. The app would rebuild on its own traffic.

### Generated wiring and `--dry-run`

`src/lib.rs` and `src/main.rs` have anchor comments. Each generator that has wiring to do inserts it there
itself. These are the anchors:

- `rush:routes`: inside `routes!`. It receives `resources`, upload routes and `declare`.
- `rush:schema`: after `prepare_schema(&repo)`, in `src/lib.rs` and in `src/bin/seed.rs`. It receives the jobs table, so the seed boots on the same schema as `build_app`.
- `rush:config`: inside `configure` in `src/lib.rs`. It is the place for the defaults of the app, such as `with_default_time_zone`. The generators insert nothing there.
- `rush:manage`: before `.startup()`. It receives attachment storage, the session-revocation verifier, the `Mailer` and the Tailwind stylesheet.
- `rush:live`: it receives the live registry.
- `rush:browser`: it receives the routes of the auth controller in the browser pipeline.
- `rush:router`: it receives the `--json` API group and the MCP mount.
- `rush:functions`: at the end of `src/lib.rs`. It receives `job_runner`, the one function that lists every job. It leaves a `rush:jobs` anchor behind, inside the function, for the `register` lines of later jobs.
- `rush:services`: in `main.rs`. It receives the call of `job_runner` and the `app.service(runner)` line, which `serve` starts and drains.

Keep the comments where they are. Inserted lines use
crate-rooted paths, so you import nothing. They go above the anchor. The anchor stays for the next generator.

Each edit notices when it is already there (a second run, or wiring that you wrote by hand). It then adds nothing. The generator prints the step as a recipe and writes nothing in these cases:

- An anchor is missing (for example, in an app generated before 0.18).
- The file holds something that the edit would clash with.

See the upgrade note in the CHANGELOG for the anchors to add.
A value of the same type that you wired yourself under another name counts as a clash. It is never a reason to insert a
second value. These are the checks:

- `gen mailer` finds a `Mailer` that you built in `src/lib.rs` (`Mailer::new(`, `Mailer::from_arc(`).
- `gen resource` finds a storage backend that you named there (`SharedStorage`, `LocalStorage::`, `CloudStorage::`, the cloud builders).
- `gen job` finds your `JobRunner`.
- `gen mcp` finds your MCP mount.

The generator leaves these values alone (`AppState::manage` keeps the last value, so a second one would silently replace
yours). It prints the recipe with a line such as `an existing Mailer was found at src/lib.rs:103; not adding another`.
You can build a Mailer or storage backend in another module and pass it to `.manage(…)`. This names no type in `src/lib.rs`, so the
generators cannot see it there. They count the step as done when an earlier run left its trace:

- A second `gen mailer` finds another module in `src/mailers/`.
- A second `gen resource` with an attachment finds another resource in `src/resources/` with a `#[rush(attachment)]` field.

It prints the recipe with `an existing Mailer is wired
through src/mailers/user_mailer.rs; not adding another`. The generators do not detect a helper-built value in an app with no earlier run.

`--dry-run` works on `gen resource`, `auth`, `mcp`, `live`, `job`, `mailer`, `migration`, `tailwind` and `eject`. It writes nothing and prints one JSON
document on stdout. **`--dry-run` alone is enough. There is no separate `--dry-run --json`.** The generator runs for
real on a scratch copy of the app. The report shows what the real run does exactly. A run that the generator would refuse (for example, a resource that
exists already) fails with the same error. The report is the difference:

- `files`: every path that the real run creates or modifies, each with its `kind` (`create` or `modify`). This includes the generated files. It also includes `Cargo.toml` (features and dependencies), the mod roots (`src/resources/mod.rs`,
  `src/controllers/mod.rs`, `src/jobs/mod.rs`, `src/live/mod.rs`, the `pub mod x;` lines in `src/lib.rs`) and
  `tests/common/mod.rs` in a PostgreSQL app.
- `edits`: the wiring at `// rush:` anchors, one entry for each edit. An entry has the `file`, the `anchor`, the `lines` that it inserts
  and a `status` of `insert`, `present`, `missing-anchor` or `conflict`. A conflict that your own wiring causes also has a `note`.

`--json` has one meaning, on `gen resource` only: generate a JSON API instead of an HTML resource. `gen resource Post --dry-run` previews the HTML resource. `gen resource Post --json --dry-run` previews the JSON-API resource.
The `generator` field of the report tells which one: `resource` or `resource --json`. Some generators have no `--json` option. If you give `--json` to one of them, the result is an error (`` `--json` is not an option of `rush gen auth`; `--dry-run` already prints JSON ``). The CLI does not take `--json` as a resource
name.

### `rush gen resource <Name> [field:type ...]`

Generate a resource and end-to-end CRUD tests. The command mounts the pages of the framework for the resource (the [derived pages](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#derived-pages)). You maintain no controller and no template. The name is **singular**. The generator makes it plural everywhere:

```sh
rush gen resource Post title:string body:text published:bool
rush gen resource Product name:string price:float stock:int active:bool
```

**Field types** (aliases accepted):

| CLI type | Rust type | DB column |
|---|---|---|
| `string` / `text` | `String` | TEXT |
| `int` / `integer` / `bigint` | `i64` | INTEGER |
| `bool` / `boolean` | `bool` | BOOLEAN |
| `float` / `real` / `double` | `f64` | REAL |
| `uuid` | `Uuid`, a required text input (a plain column; the key itself is `--id`, uuid by default) | BLOB (SQLite) / UUID (PostgreSQL) |
| `datetime` / `date` | `i64` epoch seconds with `#[rush(datetime)]` | INTEGER |
| `decimal` / `money` | `i64` minor units (cents) with `#[rush(decimal)]` | INTEGER |
| `numeric` | `Decimal` (`onrush::Decimal`), exact, up to 28 places. `Option<Decimal>` when the `{…}` block has no `required` | `numeric` (PostgreSQL) / TEXT (SQLite) |
| `references` / `belongs_to` | FK column of the **parent's key type** (`Uuid`, or `i64` for an i64 parent) **+** a Toasty `#[belongs_to]` relation field | INTEGER or BLOB/UUID (indexed) |

A bare field name with no `:type` is a `String`. A text field that is not `required` stays a `String`: a blank value is `""`, and there is no `None`. Only `numeric` becomes an `Option` without `required`, because a `Decimal` of zero is a real amount, so "unset" needs `NULL`. `int`, `float` and `bool` keep their plain type, and an absent value takes the default of the type. A `uuid` keeps its plain type too, but it has no default: an absent value is a 400. A bare `x:uuid` is `required`, so the form gets a field error instead. To get `Option<String>`, edit the generated field by hand. `string` and `text` are the same column type. The difference is the generated form control. `text` renders a multi-line `<textarea>` (`Field::textarea`). `string` renders a one-line `<input>` (`Field::text`).

**`datetime` and `decimal`** are the typed-`i64` conventions (see [Dates, times & money](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#dates-times--money--datetime-and-decimal)):

- The generated form pairs them with `Field::datetime_local` and a `Field::decimal(...).step("0.01")` money input.
- Edit forms pre-fill through `onrush::orm::format_datetime_local` and `format_decimal`.
- The generated CRUD tests submit the shapes that a browser submits (`"2026-01-02T03:04"`, `"19.99"`).
- Declared `{min=…,max=…}` bounds are in the stored units (epoch seconds or cents). A decimal bound is copied into the input in major units. Only the server enforces a datetime bound.

**`numeric`** is the exact `Decimal` type (see [Exact decimals](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#exact-decimals--decimal)):

- `price:numeric{required,min=0.01,max=999.99}` writes `#[rush(required, min = 0.01, max = 999.99)] pub price: Decimal`. A bound is exact text, never a float. The generator refuses a `min` above `max` and a bound with more than 28 digits.
- A `{…}` block without `required` makes the field `Option<Decimal>`. A bare `price:numeric` is required.
- The generator refuses `unique` on it: a `Decimal` has no `find_by` key.
- The generated tests submit `"19.50"` (inside the bounds), check a value just outside a bound, and do not sort or filter on the column. The tests pass on SQLite and on PostgreSQL. Compare, sort and sum on a `Decimal` are exact on both backends (0.30), so your own code can sort and filter on it. Add `scale=2` to the `{…}` block for money.
- Pick `decimal` (`i64` cents) instead when you want a plain integer column.
- Do not mix up the names. `decimal` is `i64` cents, and `numeric` is `onrush::Decimal`. The generator refuses `price:Decimal`, because that spelling is ambiguous.

The constraint spelling `when:int{datetime}` marks an existing int column in the same way.

**`references`** declares a relation to a parent resource. The field names the *relation*. The generator derives the parent struct from it:

```sh
rush gen resource Comment body:text post:references
```

This emits the following on the generated `Comment` (plus `use crate::resources::post::Post;`):

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[has_many] comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#[index]                                      // required for Post's #[has_many]
#[rush(required)]
pub post_id: Uuid,
#[belongs_to(key = post_id, references = id)]
pub post: BelongsTo<Post>,
# }
```

A **uuid** FK (the default) is `#[rush(required)]`. A flat `references` field (not `--nested`, not `{actor}`) gets derived pages (0.30), and its FK is a writable column. The derived form shows a `<select>` of the rows of the parent when the parent marks a text column `#[rush(label)]` (or has a struct-level `#[rush(label_with = ..)]`) and the viewer can read those rows. A parent that is not actor-aware, with no edge `Policy`, shows no rows to an anonymous viewer, unless the app mounts the derived pages of the parent (0.32). Without a label it shows a text input, and the generator prints a note that names the parent. The generated tests submit a fixed uuid. A key from a client must name a row that the caller can read (ADR 0015), and a fresh test database has no parent row. So the generated test `create_refuses_an_unknown_parent_and_lists` expects a `422` (`is not a valid choice`), as the `--json` test does. For a full round trip, create a parent through the repo and send its id. A bare `Uuid` that is absent has no default to use, so a blank form field must be a validation error. An `i64` FK, to an existing i64 parent, ships **without** `#[rush(required)]`. Nested-create handlers set it on the server (`Comment::changeset(&params).put(Comment::POST_ID, post.id)`), and a bare column keeps that the obvious path. The type of the column is the key type of the parent. The generator reads it from `pub id: <T>` in `src/resources/post.rs`. With no parent file, the column takes the id type of the app. See [Choosing the id type](#choosing-the-id-type---id). Constraints still combine with the FK column. The generator validates them against that type. An explicit `{required}` is honored. `user:references{actor}` marks the FK as the `#[rush(actor)]` owner column. If you write the column name (`post_id:references`), the generator gives a guided error. If the struct name of the parent differs from the field, edit the generated `#[belongs_to]` by hand. A nullable FK (optional parent) is `post:references?` (see below).

For a single reference the generator leaves the parent file alone. It prints the exact `#[has_many]` lines to paste into `Post`. This is recommended, because the declared inverse side gives `Post::COMMENTS` preloads and parent-destroy cascade their meaning. A resource with a flat `references` field gets derived pages (see below), or a controller with `--controller`. The index of that controller lists all records, because the signature of `index` in the `Controller` trait has no query-string extractor. Parent-scoped listing conventionally lives on the show page of the parent. The generated controller has the exact FK-filter snippet for it as a comment. See [Relationships](relationships.md).

**Field constraints**: an optional `{…}` suffix declares the `#[rush(...)]` constraints of a field explicitly. Quote the token in shells that expand braces (for example, zsh):

```sh
rush gen resource Post 'title:string{required,min_length=3,max_length=100}' body:text published:bool
rush gen resource Product name:string 'price:float{min=0}' 'sku:string{required}'
rush gen resource User 'email:string{required}' 'bio:text{private}'
```

The keys are the field vocabulary of the derive that the generator accepts. The full list is in `rush help`, which the generator renders from its own tables. The keys are:

- `required`, `min_length=N`, `max_length=N`, `min=N`, `max=N`
- `email` and `url` (string fields)
- `readonly`: a column that the server sets. It stays out of the forms and the generated tests. It takes every rule that checks a value, because the server `put` is checked: `one_of`, `min_length`, `max_length`, `min`, `max`, `email`, `url` and `scale` (0.30). Example: `status:string{readonly,one_of=open/closed}`. It cannot combine with `required` (a client never sends the field), `private`, `actor`, a timestamp or `soft_delete`. It also combines with a `datetime` or `decimal` type: `paid_at:datetime{readonly}`. The generated failing-input test skips a readonly field.
- `private`: the generator emits it as `Option<T>`. onrush never casts it from a form and never gives it a default, so server code `put`s it.
- `actor`: the i64 or uuid owner column
- `unique` enforces one value across the entire table. Use `unique(scope=column)` to make a pair unique. For example, `rush gen resource Reservation room:string 'slot:int{required,unique(scope=room)}'` emits `#[unique(room, slot)]`. Two rooms may use the same slot. A conflict on insert or update returns HTTP 409. Both columns must be non-null. Use the column name (`user_id` for `user:references{actor}`). The scope may come before or after the value. Unlike `sequence`, this leaves a submitted value writable.
- `created_at`, `updated_at`
- `soft_delete`: the generator emits it as `Option<i64>`
- `datetime` and `decimal`
- `default=V`: the value of a create that leaves the field out (`default=true`, `default=0`, `default=19.90` on `numeric`, `default=draft` on text). The generator checks it against the type and refuses a text value with a quote, backslash, brace or control character: write that default on the model by hand. The default must also pass the other rules of the field (`one_of`, `scale`, `min`/`max`, `min_length`/`max_length`), as the derive requires.
- `scale=N` (`numeric` fields, 0 to 28): the exact number of decimal places. Use `scale=2` for money. A bound with more places is an error.
- `label` (string fields): the column that names a row in a `<select>`. A resource has one.
- `title=Name` (any field): the display name of the column on the derived pages, in forms, and as the JSON Schema `title` (0.31). The name takes no quote, backslash, brace, comma or control character. For a richer name, write `#[rush(title = "..")]` on the model. `choices = ..` and `read_if = ..` need a path, so write them on the model by hand.
- `hide=index/show/form` (any field, 0.32): the derived pages that leave the column out. It is `#[rush(hide(index, show, form))]`. A slash separates the pages. It is layout only: the JSON API, the MCP tools and the CSV download still serve the column. For a secret, use `{private}` or `read_if`. `hide=index/show` prints a warning that says so. It does not combine with `private`. `hide=form` does not combine with `required` (give a `default=..` or drop `required`), and a `uuid` field needs `readonly` with it. The column stays in the JSON, MCP and CSV output.
- `score:int?` generates `Option<i64>`. The aliases `integer?` and `bigint?` work too. Use `'score:int?{min=0}'` for a nullable number with a lower bound. Omit `?` for required fields, owners, sequences and managed creation or update times.
- `note:string?` (0.32): optional text. The field is an `Option<String>` and never `required`, so an unset value is `NULL` and not `""`. It works on `string` and `text`, and (0.39) on `datetime`: `paid_at:datetime?` is an `Option<i64>` with `#[rush(datetime)]`. It does not combine with `required`.
- `customer:references?` (0.35): an optional reference. The FK is `Option<Uuid>` (or `Option<i64>`) and the relation is `BelongsTo<Option<Customer>>`. The key is a nullable `FOREIGN KEY`: a delete of the parent detaches the children (`SET NULL`). The generated tests leave it blank. Use `--model-only` for storage with either key type. When generating routes it needs derived pages and is refused with `--nested`, `--json`, `--controller` and `--id i64`, and it does not combine with `{actor}`.
- `sequence` and `sequence(scope=shop_id)` (0.35, `int` fields): the server numbers each new row 1, 2, 3 (for each value of the scope column). The generator emits `#[rush(sequence)]` with `#[unique]`, or `#[rush(sequence(scope = shop_id))]` with the struct-level `#[unique(shop_id, number)]`. The pair index starts with the scope column, so that column gets no `#[index]` of its own. The column stays out of the forms and the tests. It does not combine with `readonly`, `required`, `default`, `min`, `max` or a unit marker. The scope column must get its value from the server on every create: an `{actor}` owner or the parent of a `--nested` resource. A `readonly` scope is refused, because no generated create `put`s it (every create would be a `500`): for that, write the attribute by hand. Example: `rush gen resource Line --nested order:references qty:int 'number:int{sequence(scope=order_id)}'`. See [Sequences](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#sequences).
- A bare `created_at` or `updated_at` (0.32) is the lifecycle column: `rush gen` reads it as `created_at:int{created_at}` (an epoch-seconds `i64` that the server stamps) and prints a note. `created_at:int` is the same column, with the same note. Before 0.32 it was a `required` field. `created_at:string` is an error that names the right spelling.
- `one_of=a/b/c` (string fields): the accepted values. A slash separates them, because a comma separates constraints and `|` needs shell quotes. A value holds only letters, digits, `_`, `-`, `.` and spaces. Each value must fit `min_length` and `max_length`. `one_of` does not combine with `email`, `url` or `unique`. For other values, write `#[rush(one_of = [...])]` by hand.

The 0.21 spellings `min_len` and `max_len` were removed in 0.23. The generator refuses them and names `min_length` and `max_length`. `skip` and `attachment` are derive-only, and the generator rejects them. Other derive-only keys (`textarea`, `parent`) are rejected too, with the hand-written spelling in the error. Explicit constraints **replace** the default of the generator for that field. Without braces, every non-bool field gets `#[rush(required)]`. `{}` keeps that default. At generation time, the CLI rejects these cases. It gives the same guidance as the compile errors of the derive:

- unknown keys (with a did-you-mean: `{requierd}` → "did you mean `required`?"), and duplicate keys in one `{…}` block
- `min`/`max` on text fields (use `min_length`/`max_length`) and `min_length`/`max_length` on numeric fields (use `min`/`max`)
- `required` on a bare `bool` (an unchecked checkbox submits nothing, which must mean `false`)
- validation constraints (`required`, `min_length`/`max_length`, `min`/`max`) combined with `private` or `actor`. onrush never casts or validates these fields as client input, so the constraint would validate nothing (the derive enforces the same rule at compile time)
- `skip`: the generator emits only non-nullable columns, and `#[rush(skip)]` on one is a compile error. If you need it, add an `Option<…>` field by hand
- `actor` on anything but an `int`, `uuid` or `references` field

The default output is **three changes**:

- `src/resources/<name>.rs`: a Toasty model with `#[onrush::resource]`. Each non-bool field has `#[rush(required)]`, or your explicit `{…}` constraints. Bools stay bare, so an unchecked checkbox means `false` and not a validation error. A `references` FK column is `#[rush(required)]`, like any other non-bool column, when its parent has a uuid key (the default). When the parent has an `i64` key, the FK column stays bare, with sample value 1. The derive owns `Debug` and `Serialize`. Do not add them yourself.
- `tests/<table>_crud.rs`: end-to-end tests through the real router and through the derived pages. They run in memory on SQLite. A PostgreSQL app boots each test on a new database through `tests/common/mod.rs`. The tests cover these cases:
  - an index render
  - the new and edit forms
  - a failing-validation submission (the payload comes from the declared constraints, and the page re-renders with a 422)
  - a create → show → update → delete → 404 round trip
  - for a resource with an `{actor}` column, a second signed-in owner who gets 404 for every read and write of the record of the first owner
  - for a resource with no writable field, other tests. This is a resource whose every column is `sequence`, `readonly` or `actor`. Its update has no change, so the update step asserts the form-wide 422 "no changes to apply". With no `default` on a column, a client has nothing to create either. Then the create is the same 422, and the tests assert that refusal in place of the round trip and the other-owner test (a comment says how to create a record in code). The `--json` tests do the same. Neither shape has an `updated_params` helper.
- The module is registered in `src/resources/mod.rs` when that scaffold root exists. In an app without it, the CLI prints the `mod` declaration to add.

**An open resource.** A resource with no `{actor}` column prints a note on stderr. onrush trusts such a resource, so its pages are open to every visitor. The pages of a `--nested` child are open to every visitor who can read its parent. The note names the fix: add an owner column (`user:references{actor}`), or put the routes behind your own guard. An edge `Policy` does not gate the CRUD of derived pages. The note is not part of the `--dry-run` report. `--json` prints no note, because it writes an `AllowAll` policy and tells you to replace it. See [Authorization & Actors](authorization-actors.md).

The generated tests import the app crate by name (`my_app::build_app`). For this reason the `Cargo.toml` of the app must have a `[package] name`. Every `rush new` app has one.

The command then inserts the wiring itself. This is the `resources "/posts" => derived crate::resources::post::Post;` line inside the `onrush::routes! { ... }` block of the app at `// rush:routes` (see [Getting Started](getting-started.md#wire-it-into-the-app)). The model needs no registration, because the repo builder of the scaffold already calls `.register_all()`. Do not paste the line again. The command prints the line as a recipe only when the anchor is missing or the block holds something that the edit would clash with. It ends with the loop to run:

```text
Then:
  cargo test    # tests/posts_crud.rs drives create → show → update → delete
                # through the real router, in-memory
  cargo run     # then open http://localhost:4321/posts
```

**Owning the pages.** The built-in pages render from templates that the framework carries. The `templates/<table>_{index,show,form}.html` files of an app always win over them. `rush gen resource Post --eject` writes those three files in the same run. [`rush eject`](#rush-eject-name---pages---missing) does it later for a resource that you generated without it. They are copies of the built-in templates. Each one has `{% extends "onrush:layout" %}` and a header comment that names the context that it reads. They render exactly what the built-ins render until you change them. They carry no inline styles, only class names. The default stylesheet still styles them until you replace it (see [`rush gen tailwind`](#rush-gen-tailwind)). The context is a documented contract (see [Derived pages](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#derived-pages)).

**`--controller`** writes the older shape. The output is byte for byte what `gen resource` wrote before derived pages existed:

- `src/controllers/<name>_controller.rs`: a full seven-action controller. It has these parts:
  - an index with human-readable links
  - new and edit that share one form
  - create and update with validation re-render and value preservation
  - member actions that read the path id with `conn.id_for::<Post>()?`
  - a delete form on the show page
- `templates/<table>_index.html`, `_show.html` and `_form.html` that this controller renders
- tests for the controller
- a `resources "/posts" => crate::controllers::post_controller::PostsController;` line

Use `--controller` when you want to write the handlers yourself from the start.

An owner reference such as `user:references{actor}` uses derived pages in a UUID app.
The form omits the owner and the server sets it from the session. When the
user model exists the generator adds `belongs_to`. Otherwise it writes a
plain owner key and explains how to add the relation later.

**When a resource gets a controller on its own.** The generator says so (`note: generating a controller for Post: …`). It writes exactly the `--controller` output for these resources:

- A resource with an `attachment` field. The upload route and the storage cleanup on delete belong to a controller, and the derived form leaves attachment columns out.
- A resource with an `{actor}` column and a plain `references` field. Its isolation test needs a parent row, so it keeps the controller.
- `--id i64`. Its output is pinned byte for byte, and the derived pages are tested against uuid keys only.

**`--nested`** (`rush gen resource Comment body:text post:references --nested`) serves the child under its parent as derived pages (a uuid app). These are the results:

- The foreign key of the model is `#[rush(parent)]`. The URL stamps it. It is never a form field. It implies `readonly`.
- There is no controller and no template.
- The `resources "/comments" => derived …;` line of the child goes inside the block of the parent in `routes!`. This is true whether the parent is `derived` or a controller. An irregular plural under a controller parent gets its `as person_id`. A derived parent names the placeholder after its type.
- The tests cover the nested index, show, edit, an invalid update and delete. They also cover a create whose forged foreign key onrush ignores. Two more tests expect 404: a record of another parent, and a parent that the requester cannot see. In both forms, "another parent's index lists no such record" looks for the id of the record under the URL of the other parent. A link would be built from the URL of the requested parent either way.
- A child with no form fields has nothing to edit. Its generated round trip asserts that an update is refused (422, "no changes") instead of a redirect.
- `--eject` writes `templates/<child table>_{index,show,form}.html`, as for any derived resource. `rush eject` finds a nested child inside the block of its parent.

**Order.** Generate the parent first: `rush gen resource Post title:string`, then `rush gen resource Comment body:text post:references --nested`. A child that runs before its parent exists still writes its files, but the app does not compile and no route nests it. When `src/resources/<parent>.rs` is absent, the generator prints a step that names the order (0.39): run `rush gen resource <Parent> …`, then nest the child in the block of that parent, as the next step shows.

`--nested --controller` writes the older nested controller (`conn.parent()`, a `readonly` key). This is the previous output, with two exceptions. Under a `derived` parent, its test header names that mount. It also finds a parent that you mounted at another path. `--id i64` or a second `references` field (an `{actor}` owner) gets the older controller on its own, with the usual note. `--eject` with a controller is an error, because there is nothing derived to copy. `--eject` and `--controller` do not combine with `--json`.

One rule set governs naming everywhere. `Post` becomes module `post`, struct `Post`, controller `PostsController` when there is one (plural, Rails/Phoenix style), route `/posts` and headings "Posts". Other examples: `category` becomes `/categories` and `CategoriesController`. `person` becomes `/people` and `PeopleController`.

The generator validates names before it writes any file:

- Only letters, digits and `_`/`-` are allowed. The name must start with a letter. This prevents code injection through generated identifiers. The same check applies to field names.
- Rust keywords are rejected (`type`, `match`, … would generate a non-compiling `pub mod type;`).
- Names that collide with prelude types (`Session`, `Form`, `Field`, …) are rejected. The generated controller would shadow the framework type and fail with confusing trait errors.
- Names that are already plural are refused. The generator shows the mangled result and suggests the singular name. `rush gen resource Posts` would pluralize to `/postses` and `PostsesController`. It says "Did you mean `rush gen resource Post`?".
- `id` as a field name is refused. The generator emits the `id` column for you: `#[key] #[auto] pub id: Uuid`. Duplicate field names are also refused. This includes the relation field that a `references` token emits.

### Import an existing table

```sh
rush gen resource Supplier --from-db suppliers --dry-run
rush gen resource Supplier --from-db suppliers
```

The preview reads the catalog at `DATABASE_URL` and lists the proposed files.
The second command writes a model and registers its module. It adds no routes
and marks every non-key column private. It reads no application rows.

Use a file-backed SQLite table or a PostgreSQL table in the current schema.
Use snake_case names and one primary key called `id`. Check the generated key
against the table before writing any data. SQLite integer keys map to `i64`,
and a SQLite BLOB key is assumed to hold a 16-byte UUID. PostgreSQL keys can
be `bigint` or `uuid`. Map unsupported types and generated columns by hand.
Review constraints, defaults, foreign keys and permissions before exposing a
field. The generator leaves existing files alone if the model already exists.

Import the referenced table first. For example, after importing `Supplier`,
run `rush gen resource Part --from-db parts`. If `parts.supplier_id` references
`suppliers.id` and the model and key type match, the importer adds
`belongs_to`. Check the comments on unresolved keys. Add any inverse
`has_many` yourself after deciding whether deletes should cascade.

The importer copies ordinary column indexes and unique constraints,
including compound keys. Review partial, expression, descending and
specialized indexes separately. Keep the original migrations for defaults,
checks and database-specific details.

### Generate a join

```sh
rush gen resource PostTag post:references tag:references --join --editable
```

Generate both resources first. `--join` writes a resource with a unique pair,
registers its module and adds a [many-to-many field](relationships.md#many-to-many)
to both generated structs. The join gets no standalone CRUD routes. Preview the
edits with `--dry-run`. If you have customized the structs, you can declare the
fields by hand. Add scalar fields to the command to store extra link data.

`--editable` exposes the selection on the **first** resource. A derived or admin
picker needs a readable target with a `#[rush(label)]` field. Applications with
a custom controller, including generated `--id i64` controllers, can call
`sync` in their own handler.

### `rush eject <Name> [--pages] [--missing]`

Take ownership of the pages of a derived resource. The command writes `templates/<table>_index.html`, `_show.html` and `_form.html`. They are copies of the built-in templates. They render the same pages until you edit them. Each one opens with a comment that names the context that it reads. The names are the ones that the pages look up first for the mount of the resource. The CLI reads the path from the `resources "/…" => derived …` statement that names the resource in `routes!`. For example, `BlogPost` at `/blog_posts`, as generated, gives `templates/blog_posts_index.html`. The same resource moved to `/journal` gives `templates/journal_index.html`.

```sh
rush eject Post            # the three templates
rush eject Post --pages    # + a ResourcePages skeleton, mounted
rush eject Post --missing  # only the templates that do not exist yet
rush eject Post --dry-run  # the JSON report, nothing written
```

It refuses to overwrite. If any target exists, it writes nothing and names every existing file. `--missing` is the fill-in alternative. It writes only the templates that do not exist yet. It names the ones that it left alone. It does nothing (successfully) when all three exist. It never overwrites, and `--pages` still refuses an existing skeleton. The command also refuses these resources:

- a resource that has a controller (its templates are already the app's)
- a resource that does not exist
- a resource that no `derived` statement in `src/lib.rs` (or `src/main.rs`) mounts, for example a `--json` resource

`--pages` also does these tasks:

- It writes `src/controllers/<name>_pages.rs`. This is a `ResourcePages` implementation in which every override is commented out, so it changes nothing until you uncomment one. It also holds a commented `extend_context` sample: the hook that adds keys to the context of your ejected templates. There is no method for an action, because the engine alone gates and runs it.
- It registers the file in `src/controllers/mod.rs`.
- It rewrites the line of the resource in `routes!` to `resources "/posts" => derived crate::resources::post::Post with crate::controllers::post_pages::PostPages;`.

The rewrite is line-based. If the statement is not one line that starts with `resources "/posts" => derived …` (or already names a `with` type), the CLI leaves it and prints the line to use. When all three templates already exist (`gen resource --eject`), `--pages` writes only the skeleton. `--dry-run` reports the files. The `routes!` rewrite shows up as a modified `src/lib.rs`.

The ejected `index` and `show` templates print `{{ live_open }}` and `{{ live_close }}` around their body. Both are empty unless the mount is `derived … { live; }`. They keep the page live. If you change the structure of a template, keep both tags around the markup that must refresh. See [Derived pages that refresh themselves](live-views-pubsub.md#derived-pages-that-refresh-themselves). A template that you ejected before 0.23 has no tags and is not live. Add the two tags, or eject again.

### `rush eject css`

`rush eject css [--dry-run]` writes the built-in stylesheet to `static/app.css`. It then points the layout at it: `Assets::default().stylesheet_href("/static/app.css")` goes in at `// rush:manage` in `src/lib.rs`, the edit that `rush gen tailwind` makes. The scaffold serves `static/` with `static_assets`, so the page links the hashed URL. Edit the file to change the default look. The command refuses to overwrite an existing `static/app.css`. It also refuses a Tailwind app (one with `assets/tailwind.css`), because the next Tailwind build overwrites `static/app.css`. It refuses a layout that already links another stylesheet, because the copy would not load.

### `rush eject auth [--missing | --controller]`

`rush eject auth` copies the pages of the auth router (see [Authentication](authentication.md)). It writes all the built-in pages to `templates/auth/`: `{register,login,forgot,reset,confirm,change_password}.html`, the invitation pages and mail `{invite,invite_send,invite_email}.html` and the two-factor pages `mfa_{enroll,confirm,challenge,enroll_confirm,recovery_codes,disable}.html`, `passkeys.html` and `passkey_register.html`. The router renders these files before its built-in pages. `--missing` and `--dry-run` work as for a resource. `--pages` is an error, because the router has no pages type.

`rush eject auth --controller [--dry-run]` writes the handlers of the router into the app, so that you own the sign-in code. The command reads the model from the mount `onrush::auth::routes::<Model>()` in `src/lib.rs`. It writes `src/controllers/<model>_auth.rs` and registers the module. The file imports the model from the path that the mount names. The command replaces the mount with `crate::controllers::<model>_auth::<Model>Auth::routes()`.

The file holds register, log in, log out, forgot and reset, confirm, change password and "log out everywhere". It calls the same actions and renders the same pages. It keeps every rate limit, the signed-token gate, the session cycle, `notify_credential_revoked` and the `no-referrer` header. It issues and accepts the same token purposes as the router, so links in an inbox keep working. An `AuthSettings` struct in the file holds the limits and the redirects (`routes_with(AuthSettings::new()…)`). The file is rustfmt-clean.

The command never overwrites a file. These mounts in `src/lib.rs` stop it before it writes:

- no router mount: it says why;
- two or more router mounts: keep one, then run the command again.

A `routes_with::<Model>(config)` mount stays as it is, because the config does not carry over. The command writes the file and prints the line to use. The two-factor and passkey routes stay in the library. The file is yours: a fix in the library router does not reach it. The pages and `--controller` work together, in either order. `--missing` does not combine with `--controller`.

### Choosing the id type (`--id`)

`rush new`, `rush gen resource`, `rush gen auth` and `rush gen job` take `--id uuid|i64` (also `--id=i64`). (`gen resource --id i64` writes a controller, see above.) The CLI decides the type in this order:

1. the `--id` flag on the command
2. `[package.metadata.onrush] id = "uuid" | "i64"` in the `Cargo.toml` of the app (every `rush new` writes it)
3. `uuid`

An invalid `--id` value, or an invalid `id` in the manifest, is an error. It is never a silent fallback.

The default (`uuid`) generates these items:

- **Resources:** `#[key] #[auto] pub id: Uuid`. The controller reads the path id with `conn.id_for::<Post>()?` (garbage
  is a 404). The generated tests take the path of the record from the create redirect, because a uuid has no "row 1". Ids are
  opaque strings in URLs, JSON and MCP.
- **Auth:** the `User`, passkey and recovery-code keys and their `user_id` columns are `Uuid`. The library routes read the key type from the model.
- **Jobs:** `subject_id: Uuid`.

**`i64` keys run on SQLite and PostgreSQL.** A generated app runs on SQLite
(`DATABASE_URL=sqlite:rush.db`, `sqlite::memory:` in its tests) unless its manifest says otherwise. The second key in the
same table says so:

```toml
[package.metadata.onrush]
id = "i64"
database = "postgres"   # "sqlite" (the default) or "postgres"
```

`rush new --id i64` writes `id = "i64"` and no `database` key. `rush gen resource|auth|job` with `--id i64` (or `id = "i64"` in the
manifest) works in a SQLite app and in a PostgreSQL app. An unknown `database` value, or the table spelled another way, is an
error. In a PostgreSQL app, the tests boot on `tests/common/mod.rs` (`rush gen` writes it when it is missing) and not on
`sqlite::memory:`. Before 0.24, `--id i64` in a SQLite app was an error.
`database = "postgres"` with uuid keys is also valid. It only changes the URLs and the test helper of the scaffold. Uuid
resources can be next to i64 resources in a PostgreSQL app.

**A `references` FK follows the key of its parent**, whatever the type of the app itself. The generator reads `pub id: <T>` from
`src/resources/<relation>.rs` (the struct that the relation names). It follows `i64` and `Uuid`. These are the cases:

- `rush gen resource Comment post:references` in a uuid app gives an `i64` `post_id` when `Post` has an `i64` key (an
  existing app with an i64 parent). The generator prints no note.
- In a PostgreSQL i64 app, it gives a `Uuid` `post_id` when `Post` has a `Uuid` key.
- If the file of the parent does not exist yet, the FK takes the
  id type of the app and the command prints a note.
- If `pub id` is neither `i64` nor `Uuid` (a hand edit, such as a newtype),
  the FK also takes the id type of the app, with a warning. You change the type of the column by hand.

`user:references{actor}` follows the `User` key in the same way. `owner:uuid{actor}` is accepted for a plain column.

**Upgrading.** An app that was generated before 0.18 and runs `rush gen resource` now gets uuid keys. FKs to its existing
parents follow the key type of the parent. An existing i64 app must add `id = "i64"` to its `[package.metadata.onrush]` table to keep generating i64 resources. This works on SQLite since 0.24 (before, only a PostgreSQL app could). A PostgreSQL app also does these steps:

- Add `database = "postgres"` to the same table.
- Set `TEST_DATABASE_URL` for the generated tests.
- Use the `postgres` cargo feature (`default = ["postgres"]` like the PostgreSQL scaffold, or `cargo test --features postgres`).

### `rush gen auth [Name] [--registration open|closed|invite]`

This command generates the full authentication flow. It generates these items:

- a `User` resource with its typed account actions (`register`, `confirm_email`, `reset_password`, `change_password`, `revoke_sessions`)
- the mount of the library router `onrush::auth::routes::<User>()`: register, login, logout, password reset, email confirmation, change password and "log out everywhere"
- a small controller: the mount of the library two-factor routes (TOTP, recovery codes and passkeys) and two protected sample pages
- end-to-end tests

The command prints one line for each change to `Cargo.toml` and its reason: the `auth` and `mailer` features of onrush, the `hmac`, `sha1` and `data-encoding` dev-dependencies (the generated test computes a TOTP code with them), the optional `passkeys` feature, and `tracing` and `serde`. It also adds `[profile.dev.package.argon2]` and `blake2` with `opt-level = 3` when they are absent (`rush new` does not write them: cargo warns about a profile for a package that is not in the graph). Password hashing is slow by design: unoptimised, the auth tests take about 7 times longer. Cargo reads profiles only in the root manifest of a workspace. So in a workspace member, the command does not edit the member: it prints the two tables to add to the root `Cargo.toml`. The generated comments keep only the security notes. The resource keeps every column: the router reads the two-factor columns even for a user who never enrols.

`--registration` picks who may create an account. `open` is the default: the router mounts `/register`. `closed` mounts no sign-up route (it answers `404`, and the login page has no link to it). Create the accounts in code. `invite` also mounts no sign-up route, and it adds the invitation flow: a `src/resources/invite.rs` resource, an `accept_invite` action on the user, the pages `/invite` and `/invite/{token}`, and `tests/<name>_invites.rs`. A signed-in user invites an address. The router mails a single-use, expiring link. The link creates the account. The generated `invite` policy refuses every user: edit it to allow a role before you use `/invite`. In a `closed` or `invite` app the generated `tests/<name>_auth.rs` creates its accounts in code and leaves out the tests of the sign-up form. See [Closed registration and invitations](authentication.md#closed-registration-and-invitations).

The command also names the user model in the one repo builder: `.actor_model::<User>()` at the `// rush:repo` anchor of `src/lib.rs`. The app then boots with no "repo does not know the user model" warning. The command does not mark the `email` column `#[rush(label)]`. Every signed-in user may read every row of the generated User, so a label on `email` would show the email of each user to each signed-in viewer (owner columns, History, CSV, the admin, a `<select>` of users). The History of an `audited` resource and the owner column of an `#[rush(actor)]` resource print the user id. To print a name, add a public column with `#[rush(label)]`. See [the authentication chapter](authentication.md).

The command writes no handler for the basic flows. A template at `templates/auth/<page>.html` replaces a built-in page. `rush eject auth` copies the built-in pages there. `rush eject auth --controller` writes the handlers into the app. `--controller` does not exist for `rush gen auth`.

The output is short. It lists the files, the wiring that the command did, and only the steps that it could not do (a missing anchor or a missing dependency). The passkey wiring and the warning about turning passkeys off are in the [authentication chapter](authentication.md#passkeys-turn-the-feature-on).

The command also changes the tests of the app. When `signed_in_client()` in `tests/common/mod.rs` still has its default body, the command replaces that body with a sign-in as a user that the test makes in code (`client.log_in_new(..)`). A body that you changed stays. The owner tests (`{actor}`) that an earlier `rush gen resource` wrote sign in with a primed `client.log_in(..)`. The app now checks each session against a real account, so these tests get a 401. The command names these files and prints the `sign_in` helper that replaces the primed one.

`rush gen auth --upgrade [Name]` is for an app from an older `rush gen auth`. It reads the app and prints the steps to the router: the actions block of the model, the router mount, the `declare` list, and the handlers to delete from the controller (sign-in and two-factor), with the `account_label` method of `MfaUser` and the templates to move. It names only the steps that the app still needs. It writes nothing.

The complete reference is in the [Authentication](authentication.md) chapter.

`--id uuid|i64` selects the key type of the user, recovery-code and passkey tables (and
of every user id that the flows carry). See [Choosing the id type](#choosing-the-id-type---id).

### `rush gen mcp [server-name]`

Generate an MCP server module. `src/mcp.rs` has an example `#[mcp_tool]` and a
`routes()` that mounts it at `/mcp` (OAuth-ready):

```sh
rush gen mcp my_app
```

The command also enables the `mcp` feature of onrush in the `Cargo.toml` of the app. It adds
the name to the features list of the one pinned `onrush` dependency. The command declares `pub mod mcp;` and mounts the routes
(at `rush:router`) itself. It prints these two steps only when it could not do them. The mount is its own
`PolicyRouter::independently_authenticated` group. MCP clients are token and JSON
callers with no CSRF token. A mount inside the browser group would return 403 for every call. In the
`build_app` of the scaffold, the mount goes right after the `let mut router = …;` statement,
like the introspect mount:

```rust
# use onrush::prelude::*;
# mod mcp { pub fn routes() -> onrush::prelude::Router<onrush::prelude::AppState> { onrush::prelude::Router::new() } }
# fn wire(mut router: PolicyRouter) -> PolicyRouter {
router = router.merge(PolicyRouter::independently_authenticated(crate::mcp::routes()));
# router
# }
# fn main() {}
```

To author tools, resources and prompts, to expose the CRUD of a Resource, and to protect the
endpoint with OAuth, see the [MCP servers](mcp.md) chapter.

### `rush gen form <Name> field:type ...`

```sh
rush gen form OrderForm title:string total:decimal day:date 'payment:decimal?[]' --locale pl-PL
```

This creates `src/forms/order_form.rs`, `templates/forms/order_form.html` and `tests/order_form.rs`. Include the template on a page with a POST handler. The form posts back to that URL with CSRF protection. Choose the handler and authorize it in the app. Use `--dry-run` to inspect the plan.

Types are `string`, `int`, `bool`, `decimal`, `date` and `month`. A `month` control generates `BusinessMonth` and `<input type="month">`. Append `?` for optional, `[]` for repeated or `?[]` for repeated with blank entries. Quote brackets in the shell. Duplicate the repeated input in the template as needed.

### Generate a parent and line editor

```sh
rush gen form Invoice --editor --dry-run
rush gen form Invoice --editor
cargo test --test invoice_editor
```

Use a fresh name. The editor adds two resources and their handlers in
`src/forms/invoice.rs`, one template in `templates/forms`, four browser
routes and an integration test. It follows the app's key type. The test
sets up two users and an in-memory SQLite database. It covers a rejected
edit, a rollback, a validation preview and two simultaneous saves.

Sign in to open `/invoices/new`. Run `rush gen auth` if the scaffold has
no sign-in flow yet. Replace the sample `CATALOG` in the generated module.
The server uses it to check the category and item on every write.
The generated example stores unit prices in cents. Replace the sample
tax calculation before using the live totals in your app.
See the [walkthrough](tutorial/relationships.md#try-the-generated-editor).

To keep existing models, name the child with `--lines`.

```sh
rush gen form Invoice --editor --lines Line --dry-run
rush gen form Invoice --editor --lines Line
cargo test --test invoice_editor
```

This adds handlers under `/editors/invoices`, a page template and a sign-in
test. It leaves the existing routes and models in place. The command looks
for public structs in `src/resources/invoice.rs` and `src/resources/line.rs`.
The parent needs `#[rush(actor)]`. The child needs `#[rush(parent)]` on the
key used by its `BelongsTo<Invoice>` relation to `id`. Both UUID and i64 keys
work. The older `--nested --controller` output (also used by `--id i64`)
sets a `readonly` key in the handler. That key lacks the required scope.
The generator refuses the pair before writing files.

`NestedEditor` reads the form fields, constraints and relationships from
the resource schemas. See [relationship forms](relationships.md#save-a-form-together)
for dependent selects and conflict review.

### `rush gen resource <Name> --model-only`

Use this for a table that a workflow writes internally. For example, an audit entry may have no staff member attached.

```sh
rush gen resource AuditEntry --model-only --id i64 'staff_id:int?{readonly}' event:string --dry-run
rush gen resource AuditEntry --model-only --id i64 'staff_id:int?{readonly}' event:string
```

The generator writes `src/resources/audit_entry.rs` and registers it in `src/resources/mod.rs`. The scaffold's `register_all()` picks up the model. There is no route, controller, template or CRUD test. Test the workflow that writes the row. When you use migrations, run `rush db diff add_audit_entries` and review the SQL before `rush db migrate`.

The usual key selection, references and field constraints apply. A nullable reference also works with integer keys in this mode. Choose a single mode. `--model-only` cannot be combined with `--json`, `--controller`, `--eject`, `--nested`, `--join`, `--draft` or `--from-db`.

### `rush gen resource <Name> --draft`

Run `rush gen resource OrderDraft --draft` to store progress for a signed-in
user. This adds a resource with an owner, a private payload, a revision and
an update time. The app supplies the routes and decides when to expire drafts.

1. Start with `onrush::FormDraft::<OrderForm, 3>::new(data)`. Your data type
   needs Serde for storage. Use `params.single("amount")?` for a field that
   may occur only once. For JSON imports, `onrush::strict_json::parse::<OrderForm>(text)`
   rejects repeated keys even in nested objects.
2. Call `draft.advance(1, |old| validate_step(old, input))?`. Return the new
   data on success. An error keeps the old step and data. Use `back(2)` to edit.
3. Save `draft.encode()?` with `Changeset::new().put(OrderDraft::PAYLOAD, value)`
   through the actor's repo. Use `update_with_version` for later edits.
4. Fetch through the same actor and call `FormDraft::<OrderForm, 3>::resume(&row.payload)?`.
   Keep the payload on the server. At the final step, check the revision,
   call `draft.finish(validate_all)?`, save the result and delete the draft
   in one transaction. Recheck access to any referenced rows there. Use
   `tx.destroy::<OrderDraft>(id).await?` and roll back if it returns false.

### `rush gen resource <Name> --json [field ...]`

This is the JSON-API variant of `gen resource`. It uses the **same model**. One declaration is the
single source of truth in both cases. Instead of an HTML controller and page
templates, it emits an end-to-end API test (`tests/<table>_api.rs`: create → `201`,
list, invalid → `422`). With a `references` field, the create sends a key that names no row, so the test expects `422` (`is not a valid choice`). To test a `201`, create a parent row and send its id. The router side is a single `JsonApi` mount, so
there is nothing else to generate. The command enables the `json` feature of onrush for you
and inserts the wiring itself (at `rush:router`). The wiring includes the **required** authorization `Policy` layer.
With no policy installed, onrush denies every data request (secure by default). The
inserted block has the `AllowAll` opt-in, with a comment on when to write your own policy instead.
The command prints the same block as a recipe when the anchor is missing. See
[JSON API](json-api.md).

### `rush gen live <Name>`

Generate a template-first live view. These are the outputs:

- `src/live/<name>.rs`: the state is in the struct. Events use `rush-click`. The mount is gated by `socket.connected()`.
- `templates/<name>.html`: the fragment that the live view renders.
- A `LiveSession`-driven test. `cargo test` covers mount and events from day one. No WebSocket is involved. The test boots the app through `tests/common` (`common::app()`), so a view that reads the repo (`socket.repo()`) is testable. The command adds `tests/common/mod.rs` if it is missing.

```sh
rush gen live Ticker
```

The command creates and registers the module root (`src/live/mod.rs` and the `pub mod live;` declaration) for you. It inserts the registry registration at `rush:live`. The printed recipe covers the one remaining step: render the view in a handler with `conn.live("<name>", &Value::Null).await?`, which puts the first paint in the HTML. It covers the registration only if the anchor is missing. See
[Live Views & Pub/Sub](live-views-pubsub.md).

### `rush gen job <Name>`

Generate a background job. It is a serializable args struct with an async `perform`
(see [Background Jobs](jobs.md)). The command also generates an inline test that runs the job through
`onrush::jobs::testing::drain`. Nothing sleeps and no worker task starts:

```sh
rush gen job SendWelcomeEmail   # subject_id: Uuid
```

The `subject_id` of the job (the id of the record that it works on) follows the id type of the app
([`--id`](#choosing-the-id-type---id)). The args struct derives `Default` (0.32), so you can register
it as a [periodic job](jobs.md#periodic-jobs-intervals-and-cron) with no change. The generated test
enqueues `SendWelcomeEmail::default()`, so a rename of `subject_id` does not break it.

The command does these tasks:

- It enables the `jobs` feature of onrush.
- It adds the `serde` and `tracing` dependencies that the generated code imports (when they are missing).
- It wires the boot steps itself: `onrush::jobs::sync_schema` in `build_app` and in the seed, and one `pub fn job_runner(app: &Onrush) -> JobRunner` in `src/lib.rs`. That function lists every job, once. `main` calls it and serves the runner. The generated test calls it too, so the list of jobs is never copied. A later job adds one `register` line to the same function.
- An app that runs migrations (`rush db baseline` switched `prepare_schema`) gets no `sync_schema` call. Its `onrush_jobs` table comes from `rush db diff`, then `rush db migrate`. The command says so.
- An app that an older release wired keeps its wiring. If `main.rs` builds the `JobRunner` and `src/lib.rs` has no `job_runner`, the job is registered in `main` as before, and the test builds its own runner. The generator says how to move to the single function. An app with no `// rush:functions` anchor gets the function as a recipe.
- It prints an `enqueue` example.

### `rush gen mailer <Name>`

Generate a mailer module. It has plain functions that return `Email` values. You can test them
with no transport (the emitted module ships a rendered-MIME test):

```sh
rush gen mailer Receipt
```

The module has one message function that is named after the mailer: `receipt(to, name)` with the
subject `Receipt` (0.32). For `UserMailer` it is `user`, because the `_mailer` suffix is dropped. Add
one function for each message of the mailer.

The command enables the `mailer` feature of onrush. It builds a logging `Mailer` and carries it on the state
with `.manage(…)` (at `rush:manage`). It prints how to deliver from any
handler through `state.get::<Mailer>()`, and from a job through `ctx.get::<Mailer>()?`. See [Mailers](mailers.md).

### `rush gen tailwind`

Scaffold a no-Node **Tailwind v4** setup for the standalone Tailwind CLI:

```sh
rush gen tailwind
```

The command creates `assets/tailwind.css`. Tailwind v4 is CSS-first, so this one file replaces `tailwind.config.js` entirely:

```css
@import "tailwindcss";
@source "../templates/**/*.html";
@source "../src/**/*.rs";
```

`@source` points Tailwind at your `templates/**/*.html` files, where the class names are. It also points at your `.rs` files, for markup that you build from strings. Download the v4 binary from the [tailwindcss releases page](https://github.com/tailwindlabs/tailwindcss/releases) and build:

```sh
tailwindcss -i assets/tailwind.css -o static/app.css --minify   # add --watch in dev
```

`rush gen tailwind` adds this line to `build_app` itself (at `rush:manage`). It prints the step instead when the app
has no anchor or already calls `.assets(…)`:

```rust
# use onrush::prelude::*;
# fn wire(app: Onrush) -> Onrush {
let app = app.assets(Assets::default().stylesheet_href("/static/app.css"));
# app
# }
```

The scaffold already serves `static/` (`static_assets("/static", "static", app.config().environment)?`). Its Dockerfile copies `static/` into the image. For this reason `static/app.css` needs no further mount. Build it before `docker build`.

This line replaces the default stylesheet: onrush links `static/app.css` and inlines no default CSS, also on the error pages. The built-in pages use class names only. Tailwind reads them from your ejected templates. See [Replace the default stylesheet](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md#replace-the-default-stylesheet).

For a dev shortcut with no build step, use `.assets(Assets::default().tailwind_play())`.

### `rush gen migration <name>`

Create an empty, timestamped SQL migration for hand-written changes. These are the changes that the differ cannot derive (renames, type changes, data fixes). The command also creates **a paired `.down.sql` stub** for the reverse SQL (`rush db rollback`):

```sh
rush gen migration rename_subtitle_to_tagline
# + migrations/20260610120000_rename_subtitle_to_tagline.sql
# + migrations/20260610120000_rename_subtitle_to_tagline.down.sql
```

The up file starts with a `-- dialect:` header for the database in `DATABASE_URL` (`sqlite` or `postgres`), and the command writes both files to the directory that `rush db migrate` reads for it (`migrations/postgres` when that directory exists). The header lets `rush db baseline` tell the dialects apart. The down stub starts with an `-- irreversible:` marker. `rollback` refuses the version until you write the reverse SQL and remove the marker. If the change truly cannot be undone, leave the marker. Names use lowercase letters, digits and `_`. They become part of a filename, and the lexicographic order of the filenames is the apply order. Write your SQL in the file. Then apply it with `rush db migrate`. `--dry-run` writes nothing and prints the two files that it would create as JSON. See [Migrations](migrations.md).

### `rush gen secret`

Print a new `SECRET_KEY_BASE` (64 random bytes, base64url-encoded):

```sh
SECRET_KEY_BASE=$(rush gen secret)
```

### App checks and scaffold comparison

`rush doctor` checks the runtime configuration, dependency pins, migration files,
template syntax, registered catalogs, local asset links and vendored checksums.
It reports each group and returns a failing status if any check fails. It never
starts a server or opens your database. Use `rush db status` to compare migrations
with a live database and `rush routes --check-templates` to check route names.

Add `--database` to run the application's `db check` command after the
offline checks pass. This may compile the app. It checks the configured schema
against registered models, including required indexes, nullability and foreign
keys. A missing foreign key fails this check even when startup would warn.
The check does not apply migrations. Review the proposed SQL with `rush db diff`
before changing your database.

For the deployment environment run `rush doctor --production`. It also requires
production settings, an HTTPS origin, a persistent database URL for the declared
backend, a lockfile and a digest for an app with a static directory. Run it from
the source checkout with the same environment as the app.

Run `rush upgrade` with the CLI built from the revision you want. It previews both
dependency pins and lists the differences from a fresh scaffold with the same
name, key type and database. A difference may be your own customization.
Use `rush upgrade --out ../review` to write the fresh scaffold to a new directory.
The command leaves your app and its lockfile unchanged.

```sh
rush upgrade --out ../review
git diff --no-index src/lib.rs ../review/src/lib.rs
```

After reviewing the scaffold, apply the CLI revision to the app's Git pins.

```sh
rush upgrade --apply-pins
git diff -- Cargo.toml
cargo check
cargo test --locked
```

`--apply-pins` changes only `Cargo.toml`. It replaces the `tag`, `branch` or
`rev` selector on `onrush` and, if present, `onrush-test` with the full commit
used to build this CLI. It preserves comments, features and app code.
It checks both dependencies before writing. Run `cargo check` to update
`Cargo.lock`, including when a previous run already updated the pins.

Use the scaffold's direct Git dependencies on `https://github.com/onrush-rs/onrush`.
Handle workspace inheritance, local paths, renamed dependencies and forks
manually. Keep the two revisions together.

### Review a scaffold patch

Before changing CLI versions, use the old CLI to save a clean scaffold with
`rush upgrade --out ../previous`. Use the same package name, database and
key type as your app. Then run the new CLI in the app.

```sh
rush upgrade --patch-from ../previous > ../scaffold.patch
git apply --stat ../scaffold.patch
git apply --check ../scaffold.patch
```

This needs Git. It compares the app, the saved scaffold and a fresh scaffold
in a temporary directory. It writes a patch to stdout and names conflicts
on stderr. Local additions and deletions at a changed path and files with
overlapping edits stay out of the patch. It never deletes obsolete files.
Review the skipped paths separately. An empty patch means there are no
automatic changes. The patch can contain local context, so keep it private.

Inspect the patch and apply it with `git apply ../scaffold.patch` when
ready. Run `rush upgrade --apply-pins` to handle any remaining direct Git
pins, `cargo check` to refresh the lockfile, then `cargo test --locked`.

### `rush gen deployment`

Preview the files with `rush gen deployment --dry-run`. The generator writes a
checklist and four shell scripts in `deploy/`. Run them with `sh`. See the
[deployment guide](deployment-configuration.md#single-host-release) for the order
and environment. The generator refuses to replace existing files.

### Translation files

```sh
rush gen i18n pl en --dry-run
rush gen i18n pl en
rush i18n extract --scan
rush i18n extract --scan --apply --dry-run
rush i18n extract --scan --apply
rush i18n add de
rush i18n stats
rush i18n check
```

The generator sets up a scaffold and creates Fluent files. For an app that already
loads catalogs, use `rush i18n init pl en` to set just the languages. Commit
`locales/.onrush.json` with the catalogs. It records the source language and
the last reviewed text hashes.

* Run `rush i18n extract` after adding literal `t("key", "Default")` calls in
  `templates/` or `t!("key", "Default")`, `MessageKey::new` and translation
  method calls in `src/`. It reads all the existing Fluent files and appends
  missing entries to each `main.ftl`. It preserves comments and translations.
  A commented TODO lets the source language show until you translate it.
* `rush i18n audit` lists literal text, mixed nodes and attributes such as
  `placeholder`, `alt`, `title`, `aria-label` and `hx-confirm`. It never rewrites
  files. Use `--strict` to fail on candidates. Review names, product terms and
  examples yourself. The audit cannot judge whether a translation is correct.
* `--scan` lists candidates in existing templates. Only `--scan --apply` rewrites
  them. It wraps plain labels such as `<button>Save</button>`. Review the diff
  and handle mixed text, attributes, scripts and raw examples by hand.
  `--dry-run` previews writes. Dynamically computed keys need manual review.
* `check` exits with an error for conflicts, missing messages, mismatched
  variables, outdated entries and unused app keys. Framework keys beginning with
  `onrush-` are exempt from the unused check. Use `stats` for a count per language.
* When source text changes, review the existing translations. Edit the affected
  entries and run `rush i18n extract` again. If a translation is still right,
  record that decision with `rush i18n accept en report-title`.

See [Internationalization](i18n.md) for a template, a flash and a plural example.

### `rush assets digest` and `rush assets clean`

```sh
rush assets digest
rush assets clean --dry-run
```

Run `rush assets check` after the digest. It compares all source hashes to the
manifest, verifies current and retained files, decodes compressed copies, checks
vendor pins and looks for broken literal static links in templates. It makes no
network requests. Dynamically assembled paths need a request test.

Build CSS and vendor dependencies first. The digest writes versioned copies under
`static/.rush-digest/files/`, adds gzip and Brotli copies for supported formats,
then publishes `static/.rush-digest/manifest.json`. Deploy the whole `static/` tree,
including that hidden directory. The generated Dockerfile runs the digest through
the app binary during the build. No database or installed CLI is needed in the image.

Use `{{ asset('/static/app.css') }}` in templates. `rush routes --check-templates`
flags literal static links. CSS and JavaScript references inside files are unchanged.
Development hashes source files at boot. Production uses a digest when present
and rejects a malformed manifest. Without a manifest it also hashes at boot.

Rebuilding in the same directory retains old versions for open tabs. Carry the
previous digest into a fresh build if you need that behavior across releases.
Once old pages have expired, `rush assets clean` removes retired versions from
that directory. It keeps current files and sources.

### `rush assets vendor [--file <path>]`

Download every asset that `<path>` declares (default `rush-assets.json` at the app root). The command verifies each asset against its pinned `sha256:` checksum before it writes the asset. This is the build-time replacement for "trust a CDN" or "download it yourself and hope you got the URL right":

```json
{
  "asset": [
    {
      "url": "https://unpkg.com/htmx.org@4.0.0/dist/htmx.min.js",
      "checksum": "sha256:<from `rush assets checksum <url>`>",
      "dest": "static/vendor/htmx.min.js"
    }
  ]
}
```

```sh
rush assets vendor
```

The command is idempotent. If a `dest` is already on disk and its hash matches `checksum`, the command leaves it alone and makes no network call. A checksum mismatch is a hard error, and the command writes nothing. A mismatch means that the remote file changed since you pinned it, or that you mistyped the checksum. `dest` must resolve inside the app root. The command rejects an absolute path or a `..` segment (`"../../etc/thing"`) with a named error before it fetches or writes anything. It never writes silently outside the app tree. See [Vendoring remote assets](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md#vendoring-remote-assets-checksum-pinned-no-cdn-trust-at-request-time).

### `rush assets checksum <url>`

Download `<url>` and print its `sha256:<hex>`. Paste this pin into the `"checksum"` field of a vendor declaration after you review the file yourself. This command only reports what it downloaded. It does not vouch for it:

```sh
rush assets checksum https://unpkg.com/htmx.org@4.0.0/dist/htmx.min.js
```

### `rush assets fingerprint <mount> <dir> --out <path>`

Make a content hash of every file under `<dir>`. This is the same hashing that `RouterExt::fingerprinted_static` runs at boot. The command writes the mapping to `<path>` as JSON, without a start of the app:

```sh
rush assets fingerprint /static public --out static-manifest.json
```

This pairs with one of two deploy types:

- A CDN deploy. Upload the hashed files of `<dir>`. Ship `<path>` with the binary. Load it with `onrush::view::assets::load_manifest(mount, path)` and `hosted_at(mount, base_url)`. The app registers no route for `<mount>` at all.
- An immutable local deploy. `RouterExt::fingerprinted_static_with_manifest` still serves `<dir>` itself. It does not hash it again on every boot.

See [The manifest](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md#the-manifest-resolving-urls-without-the-files-on-disk).

### `rush db diff [name]`

Derive a migration from the models of the app and the live database schema. It adds a `CREATE TABLE IF NOT EXISTS` for each table of an extension (`onrush_jobs`, `onrush_idempotency_keys`) that no file creates. The command refuses while migrations are pending (it says: run `rush db migrate` first, then `rush db diff` again), and on a `sync_schema` database that has no migration yet (use `rush db baseline`). It takes `--features`, as `cargo run` does. The command writes it to `migrations/<UTC timestamp>_<name>.sql` for review (default name `schema_diff`). It also writes a paired `<timestamp>_<name>.down.sql` rollback payload. The models exist only in the app binary. For this reason the command delegates to `cargo run --quiet --bin <package> -- db diff`. It requires the `maybe_run_cli_with` hook of the scaffold in `src/main.rs` (the older `maybe_run_cli(&config)` works too). It refuses with the wiring recipe when the hook is missing. It also plans the `FOREIGN KEY` of each `belongs_to` that the database lacks: `ADD CONSTRAINT … NOT VALID` and `VALIDATE CONSTRAINT` on PostgreSQL, and a table rebuild on SQLite (see [Migrations](migrations.md#foreign-keys-on-an-existing-database)). A column whose NULL-ability changed, and a key whose `ON DELETE` action changed, are planned too. A new `NOT NULL` uuid column (an owner) is added as a nullable column, with `-- review:` lines for the backfill and the next run that makes it `NOT NULL`; a column that becomes `NOT NULL` gets the `UPDATE` with its declared default. After it writes a file, the command names the directory of another dialect, if the app keeps one and that directory has no file of this name yet: run it there too. When there is no drift, it prints `schema is up to date` and writes nothing.

### `rush db baseline [name] [--catch-up]`

Adopt managed migrations at any point (default name `baseline`). The command writes into the directory of the database in use: `migrations`, or `migrations/<dialect>` when the files in `migrations` that have a `-- dialect:` header all name another dialect (a file with no header is neutral). When no file has a header, the command refuses and says how to separate the dialects. Run it again with `DATABASE_URL` on a database of the second dialect to add that dialect. The command writes the first migration: a `CREATE TABLE` for every model, and its `.down.sql` file. A database without the model tables keeps the baseline pending, and `rush db migrate` applies it. A database that already has the tables and matches the models records the baseline as applied and does not run it. A database that is behind the models is refused, with nothing written. With `--catch-up` the command first adds the missing columns and indexes, in one transaction with the ledger row. The baseline holds the tables of the extensions that the app uses too (`onrush_jobs`, `onrush_idempotency_keys`); a database that lacks only such a table needs no `--catch-up`. Then it switches `prepare_schema` in `src/lib.rs` to apply migrations. It delegates to the app binary, so it takes `--features`. See [Adopting migrations](migrations.md#adopting-migrations).

### `rush db mark-applied <version> [--catch-up | --force]`

The version is the full name of the file, its whole timestamp, or a longer start of the name. See `rush db rehash`.

Record a migration as applied without running it. Use it when the database already matches the file. The command is standalone, like `migrate`. It refuses an unknown version and a version that the ledger records already. First it checks the shape: every table and column that the file creates (`CREATE TABLE`, `ADD COLUMN`, after the drops and renames of the file) must exist. Each column that the file creates, adds or alters must have the NULL-ability of the file. Each foreign key of the file must exist, with its `ON DELETE` action. A mismatch is an error that lists each one, and nothing is recorded. `--force` skips the check. `--force` and `--catch-up` do not combine. With `--catch-up`, the command first adds the columns and indexes that the database lacks, in one transaction with the ledger row. Use it on a production database that `sync_schema` made with older models. It delegates to the app binary, so it takes `--features`. The gap is the one between the database and the **file**: each table, column and index that the baseline file creates and the database lacks. The later files are for `rush db migrate`, which you run next ([the first deploy](migrations.md#the-first-deploy)). The command refuses, with nothing changed, when the ledger records a version, when the file holds a statement that is not `CREATE TABLE` or `CREATE INDEX`, and when a column that exists differs in NULL-ability or key. Each refusal names the next step.

### `rush db migrate`

Apply pending migration files in order, from the directory of the database in use (`RUSH_MIGRATIONS_DIR`, else `migrations/<dialect>` if it exists, else `migrations`). The command records each one in the `schema_migrations` table, with the checksum of the file. Before it applies anything, it checks every applied file against its recorded checksum. It refuses, with one `error:` line, when an applied file changed (see [Applied files do not change](migrations.md#applied-files-do-not-change)). It runs **standalone**. It connects directly to `DATABASE_URL` (default `sqlite:rush.db`, resolved at the app root) and reads `DATABASE_POOL_SIZE` and `DATABASE_POOL_TIMEOUT`. A pool of one on PostgreSQL is refused. It needs no `SECRET_KEY_BASE`. It does not compile your app, so it is suitable for deploy scripts. It takes a lock for the run (a PostgreSQL advisory lock, or a lock file next to a SQLite database), so several instances can run it at once: one applies each file, the others wait and find nothing to do (see [Several instances at once](migrations.md#several-instances-at-once)). It applies each file in one transaction. A failure names the file and the statement and records nothing. A file whose first line is `-- rush:no-transaction` runs with no transaction of its own, and the command records the version after the last statement. A failure in such a file undoes only what an open transaction of the file held: see [A file that runs outside the transaction](migrations.md#a-file-that-runs-outside-the-transaction). `rollback` does the same for a down file with the marker.

### `rush db rollback [n]`

Undo the newest `n` applied migrations (default 1), newest first. The command applies their `*.down.sql` files and removes the `schema_migrations` rows. It is standalone, like `migrate`. It refuses **up front**, and rolls back nothing, when a targeted version has no down file or has an `-- irreversible:` marker. See [Rolling back](migrations.md#rolling-back).

### `rush db rehash <version>`

Record the checksum of an applied file as it is on disk now. The version is the full name of the file, or its whole timestamp (`20260610120000`), or a longer start of the name that fits one file. A shorter start, such as `2026`, names no file. A start that fits several files is a refusal that lists them. The output names the full file. Use it when you edited an applied file on purpose (a comment, or a change that you ran by hand) and `rush db migrate` refuses it. It refuses a version that the ledger does not record. It does not run the file. It is standalone, like `migrate`. See [Applied files do not change](migrations.md#applied-files-do-not-change).

### `rush db status`

List every migration with its state (`applied` or `pending`). The command flags versions without a down file, and an applied file that changed on disk (`modified since it was applied`). It is standalone, like `migrate`.

### SQLite backups and restores

Use a fresh destination name for every copy. The directory must already exist and
support hard links. Explicit file arguments are relative to the current directory.
The live source for `backup` and `maintenance` comes from `DATABASE_URL`, with the same
app-relative SQLite default as `rush db status`. Neither command creates a missing
source. Use a file-backed SQLite database.

```sh
rush db backup office-backup.db
rush db verify office-backup.db
rush db restore office-backup.db --to office-rehearsal.db
rush db verify office-rehearsal.db
rush db rehearse office-backup.db --to office-upgraded.db
```

`rehearse` runs the app's [migrations](migrations.md#rehearse-sqlite-migrations)
on a copy and checks the result. Omit `--to` to discard the copy.

Backup uses SQLite's online backup API to read a snapshot including committed WAL
changes. It holds a read transaction for the copy, so plan for WAL growth or writer
delays on large databases. Restore uses the same procedure with an explicit input.
Both commands check integrity and foreign keys before publishing a standalone file.
They refuse an existing destination or a leftover WAL, shared memory or journal file
under its name. Keep the destination unused until the command succeeds.

`verify` opens the supplied file read-only. It checks database structure and foreign
keys. To rehearse recovery, also run the app's own checks against the restored file.
Stop writers before switching the app to a restored database. Keep the original
database and its sidecars together until recovery is confirmed. Store backups in a
protected location. They contain private fields and exclude external attachment files.

### `rush db maintenance <operation>`

Choose one SQLite operation per invocation. `optimize` lets SQLite refresh query
planner statistics. `checkpoint` requests a truncating WAL checkpoint and reports
a blocked checkpoint or a database outside WAL mode. `vacuum` rebuilds the database
to reclaim space. Schedule it during downtime with a verified backup and enough
disk space for another copy of the database.

### `rush db copy --from <url> --to <url>`

Copy every table of one database into another. SQLite and PostgreSQL work in both directions, and two databases of one kind work too. The command needs the models, so it delegates to the app binary (`cargo run --quiet --bin <package> -- db copy …`) and takes `--features` (use `--features postgres` for a PostgreSQL URL). It reads no `DATABASE_URL`.

Both databases need their schema already (`rush db migrate`). The target must be empty. `--truncate` deletes the rows of the copied tables first. It is refused when the source has no rows (a swapped `--from` and `--to`). Two URLs that reach one database are refused. `--table <name>` also copies a table that no model declares. `--skip <name>` leaves a table out. The target needs `onrush_jobs` when the source has it: an app with migrations has it from its files, so `--skip onrush_jobs` is not needed. `--batch <rows>` sets the size of a read window (default 1000). The copy keeps ids and values exactly, runs in one transaction on the target, and moves the PostgreSQL sequences and identity columns past the copied rows. It prints one line for each table and checks the row counts. It copies the model tables, `onrush_audit`, `rush_sequences` and `onrush_jobs`. It does not copy `schema_migrations`, `onrush_idempotency_keys` or sessions. Stop the app first. See [Moving a database to another backend](migrations.md#moving-a-database-to-another-backend).

The standalone commands (`migrate`, `rollback` and `status`) speak **PostgreSQL out of the box**. The CLI builds the PostgreSQL driver of Toasty unconditionally, so any `rush` install works against a `postgres://` `DATABASE_URL`. The driver was a `default = ["postgres"]` feature before. This meant that the advertised "SQLite-only build" needed `--no-default-features`. Now the driver is selected in exactly one place, the own `postgres` feature of `onrush-orm`.

A refusal of a `rush db` command prints one line, `error: <reason and next step>`, and the exit status is `1`. This holds for the built app binary too (`./my_app db migrate`), which needs no `SECRET_KEY_BASE` for a `db` command. `rush` adds no second line for it. The words `internal error` mean a bug of onrush.

For the full story of dev sync and managed migrations, see the [Migrations](migrations.md) chapter.

### `rush routes [--json]`

Print the HTTP routes that onrush generated for the app. This is the offline counterpart of the `list_routes` tool of the [introspection MCP server](introspection-observability.md). It needs no server and no MCP client:

```text
$ rush routes
METHOD  PATH             SOURCE         DESCRIPTION
GET     /health          observability  liveness probe
GET     /posts           controller     Posts#index
POST    /posts           controller     Posts#create
…
$ rush routes --json
[ { "method": "GET", "path": "/posts", "source": "controller", "note": "Posts#index" }, … ]
```

The route registry is filled **while the router is built**, and it lives in the app binary. For this reason the command delegates to `cargo run --quiet --bin <package> -- routes`. The explicit `--bin` keeps the seed binary of the scaffold out of the picture. The post-build `onrush::web::routes::maybe_run_cli` hook of the scaffold handles the call. The hook is in `src/main.rs`, between `build_app` and `serve`. The command refuses with the wiring recipe when the hook is missing.

**Known limitation:** the registry does not contain handlers that you register by hand with `.route(...)`. Axum does not expose its routing table. They appear only if the app registers them itself, one line for each route:

```rust
onrush::web::routes::register("GET", "/about", "app", "About page");
```

### `rush routes --check-templates [DIR]`

Lint `templates/**` (or `DIR`, or the configured templates directory of the app) against the
declared-route table that an `onrush::routes! { ... }` invocation fills. This is a static scan.
It finds a broken `href`, `action` or `hx-*` attribute, or a `path(...)` call in a
template that names no declared route. It renders no page. The exit code is `0`
when there is nothing to fix. Otherwise it is `1`, with one `file:line: "candidate" — reason` for each finding:

```text
$ rush routes --check-templates
templates/posts_show.html:12: "/postz" — no route matches "/postz" — did you mean "/posts"?
routes --check-templates: 1 unresolved link(s) under templates
```

Since 0.21, the command also prints a **note** for this case: a `path(...)` call
is in the normalized spelling, and the declared route names its placeholders. A note is never a finding. It does not change the
exit code, and `assert_templates_link_to_known_paths` ignores it. For example, `path("/posts/{}", p.id)` against a declared `/posts/{id}` prints
`templates/posts_show.html:3: "/posts/{}" — note: write the declared spelling "/posts/{id}" instead of the normalized "/posts/{}" (…)`.
The normalized spelling still works. It is not one of the 0.23 removals.

If an app has not declared any routes with `routes!` yet, there is nothing to check against.
The command says so. It does not claim a clean scan. It needs a table that `routes()` fills, as plain `rush routes` above does. See [Controllers &
routing](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#verified-paths) for what the check covers and what it does not cover. The `cargo test` form of the
same check is `assert_templates_link_to_known_paths` in `onrush-test`.

### `rush schema [--json]`

Print every registered resource schema: fields with constraints, relationships, identities, actions and private columns. This is the offline counterpart of the MCP `describe_resource` tool:

```text
$ rush schema
Post
  fields:
    title      text     required, max_length=100
    body       text     required
    published  bool
  actions: create, list, show, update, destroy
```

`--json` emits a JSON array with one full schema object for each resource (the same shape that `describe_resource` returns). The schemas live in the resource inventory of the app binary. For this reason the command delegates to `cargo run --quiet -- schema`. The same pre-build `onrush::orm::migrations::maybe_run_cli` hook as for the `db` commands handles the call. The command touches no database.

### `rush seed [-- args]`

Fill the development data. The command runs `src/bin/seed.rs` of the app. This is the Rust analogue of `db:seed` in Rails. Rust cannot interpret a loose script, so the seed is a real binary. `rush seed` runs `cargo run --quiet --bin seed`. It forwards everything after `--` to the arguments of the seed binary:

```sh
rush seed
rush seed -- --count 50      # everything after `--` is passed to seed.rs
```

`rush seed --help` (or `-h`) prints usage.

Like `routes` and `schema`, the command is app-bound. Outside an onrush app, it refuses with the same `not inside an onrush app` message. If `src/bin/seed.rs` is missing (an older app, or an app that `rush new` did not scaffold), it refuses with a clear error. The error names the file and points at `rush new`. Without this, cargo would emit the opaque "no bin target named `seed`":

```text
error: this app has no src/bin/seed.rs, so `cargo run --bin seed` has nothing to run.
       Create one (a `#[tokio::main] async fn main`) that gets the repo from the
       `connect_repo(&config.database_url)` of src/lib.rs (the function that
       build_app calls), calls the `prepare_schema(&repo)` of src/lib.rs, and inserts
       rows with `repo.create::<Model>(&params)`. An app without `connect_repo` moves
       its `Repo::builder()` chain from build_app into one (docs/src/cli.md). Apps
       made with `rush new` (this CLI's version) already include it.
```

`rush new` scaffolds `src/bin/seed.rs` for you. It builds the repo through `connect_repo` of `src/lib.rs`, the one repo builder that `build_app` uses too: `my_blog::app_config()`, `my_blog::connect_configured_repo(&config)`, then the `prepare_schema` of the app (`sync_schema`, or the migrations after `rush db baseline`). The seed touches the same database that the server reads. It has commented `repo.create::<T>(&params)` examples to fill in:

```rust,no_run
# // no_run: it opens the configured database.
# mod my_blog { pub async fn prepare_schema(_: &onrush::prelude::Repo) -> onrush::Result<()> { Ok(()) } pub fn app_config() -> onrush::Result<onrush::prelude::Config> { unimplemented!() } pub async fn connect_configured_repo(_: &onrush::prelude::Config) -> onrush::Result<onrush::prelude::Repo> { unimplemented!() } }
use onrush::prelude::*;
use std::collections::BTreeMap;

// Link this app's library crate into the seed binary. `register_all()` (in `connect_repo`) collects
// the `#[derive(Resource)]` registrations the *linked* code contributes, and a binary
// that never names the lib doesn't link it — so without this the seed would connect to
// a database with no tables. Any real `use my_blog::…` makes this line redundant.
use my_blog as _;

#[tokio::main]
async fn main() -> onrush::Result<()> {
    // A refusal (a bad variable, an in-memory `DATABASE_URL` in production) prints as one
    // plain `error: <advice>` line and exits with code 1, as in `src/main.rs`.
    onrush::exit_on_refusal(seed().await)
}

async fn seed() -> onrush::Result<()> {
    // The config of the app (`app_config` in src/lib.rs), so the seed sees the same time zone
    // (`RUSH_TIME_ZONE` or the default of `configure`) as the server.
    let config: Config = my_blog::app_config()?;
    config.require_persistent_database()?;

    // The very repo of `my_blog::build_app` (`connect_configured_repo` in src/lib.rs): every
    // model linked in, and every repo choice of the app (roles from `claims_from`). Then
    // prepare the schema the way the app does (`prepare_schema` in src/lib.rs: `sync_schema`
    // or managed migrations) so the tables exist before we insert.
    let repo = my_blog::connect_configured_repo(&config).await?;
    my_blog::prepare_schema(&repo).await?;

    // Insert example rows. `repo.create::<R>` runs the resource's changeset, so the
    // params are validated exactly as a form submission would be. After
    // `rush gen resource Post title:string body:text published:bool`, uncomment
    // (nothing to register — `register_all()` in `connect_repo` already has it):
    //
    //     use my_blog::resources::post::Post;
    //
    //     let mut params = BTreeMap::new();
    //     params.insert("title".to_string(), "Hello, world".to_string());
    //     params.insert("body".to_string(), "The first seeded post.".to_string());
    //     let post = repo.create::<Post>(&params).await?;
    //     println!("seeded post #{}", post.id);
    //
    //     let mut params = BTreeMap::new();
    //     params.insert("title".to_string(), "Second post".to_string());
    //     params.insert("body".to_string(), "Another one.".to_string());
    //     repo.create::<Post>(&params).await?;

    // `BTreeMap` is the param shape `repo.create` takes; reference it so the skeleton
    // compiles warning-free before you add resources (delete once you have real seeds).
    let _params: BTreeMap<String, String> = BTreeMap::new();

    println!("Seeded the database. Add `repo.create` calls in src/bin/seed.rs.");
    Ok(())
}
```

The `use my_blog as _;` at the top is load-bearing. It is not only tidiness. `register_all()`
collects the `#[derive(Resource)]` registrations that the *linked* code contributes.
A freestanding `src/bin/*.rs` that never names the lib crate of the app does not link it
at all. Without that import, the seed connects to a database with no tables. Any
real `use my_blog::…` makes it redundant. One example is the `use my_blog::resources::post::Post;` in the commented
example. (`src/bin/console.rs` has the same line
for the same reason.)

`repo.create::<R>` runs the changeset of the resource. onrush validates seeded params exactly as it validates a form submission. The skeleton builds and runs with no warnings against a new app. It connects, syncs and reports. This is the typical workflow:

```sh
rush gen resource Post title:string body:text published:bool   # generate + wire it
# edit src/bin/seed.rs: uncomment the create calls (no registration needed)
rush seed                                                        # populate dev data
```

### `rush console [-- args]`

Open an interactive REPL over the own database of the app. This is the onrush analogue of `rails console` in Rails or `iex -S mix` in Phoenix. Rust cannot `eval` at runtime, so the console is also a real binary. `rush console` runs `cargo run --quiet --bin console`. It forwards everything after `--`. For the scaffolded `console.rs`, which reads stdin only, this does nothing. The forwarding is for a custom `console.rs` that you edit. It mirrors the own `-- args` of `rush seed`:

```sh
rush console
```

```text
onrush console — `help` for commands, `exit` (or Ctrl-D) to quit.
> resources
  Post                     4 field(s)
> schema Post
Post
  id                   Integer
  title                Text
      Required
  body                 Text
      Required
  published            Bool
> select id, title from posts
  [I64(1), String("Hello, world")]
> exit
```

`rush console --help` (or `-h`) prints usage. Like `seed`, it is app-bound. If `src/bin/console.rs` is missing (an older app, or an app that `rush new` did not scaffold), it refuses with a clear error that names the file.

`src/bin/seed.rs` needs your `repo.create` calls. `console.rs` is different. It needs **no per-app editing at all**. It is useful as soon as a model exists. `rush new` scaffolds it with the same repo that the seed and `build_app` use: `connect_repo` of `src/lib.rs`, which calls `Repo::builder().register_all()`. This call picks up every `#[derive(Resource)]` model in the app automatically. (`rush db diff` and `rush schema` use the same mechanism.) The scaffold also has a `use my_blog as _;` import. It exists only to link the lib crate of the app into the binary. Without it, `register_all()` sees no models at all. A freestanding `src/bin/*.rs` has no other reason to pull in the code of the app.

There are three built-in commands. Everything else is SQL that runs against the exact connection that the app itself would use. This is real read and write data access. It is not a restricted query language:

- `resources`: list every registered resource.
- `schema <Name>`: describe the columns, types and constraints of one resource. This shows every column that raw SQL can address. It includes the `#[key]` id and the timestamps that the framework manages. It does not show only the mass-assignable columns that a form submission covers. A bare `schema` (no name) prints a usage hint. It does not fail as SQL.
- anything else: run as SQL. Each query runs in its own task. One bad query (for example, a mistyped table name, where the sqlite driver of Toasty can panic instead of returning an `Err`) prints a message. The console keeps going. It does not end the whole session. A result with zero rows prints `OK (0 rows)`. This covers an empty `SELECT` and a successful `INSERT`, `UPDATE` or `DELETE` (which also has no rows to return). It does not read like nothing happened.

There is no undo. `rush console` has the same trust level as `psql` or `sqlite3` against the own database of the app. It is not a sandboxed tool. This first version has no autocomplete, no history and no multi-line editing. It is a bare `stdin` loop. This matches the philosophy of this CLI for anything that Rust cannot `eval`: "even the dumb version beats nothing".

#### One config path and one time zone

Since 0.41, `src/lib.rs` has one config path. The seed and the console get the same config and the same time zone as the server:

- `configure(config)` is the one place for the defaults of the app. Add `config.with_default_time_zone("Europe/Warsaw")` at its `// rush:config` anchor. `build_app` runs every config through it.
- `app_config()` is `configure(Config::from_env()?)`. `main`, the seed and the console call it.
- `connect_configured_repo(&config)` is `connect_repo(..)`, then the zone and the clock of the config. `build_app`, the seed and the console call it.

Without the last step, a repo that no app has booted works in UTC. A seed that books a visit then books it in the wrong hour. `RUSH_TIME_ZONE` and `with_default_time_zone` now reach every binary. A test that calls `build_app(Config::for_test())` gets the default zone too, because `build_app` runs `configure` itself. `rush db` commands read no zone and still use `connect_repo(&url)`.

#### One repo builder for the app, the seed and the console

Since 0.32, `src/lib.rs` has one function that builds the repo: `connect_repo(database_url)`. `build_app`, `src/bin/seed.rs` and `src/bin/console.rs` all call it. A repo choice therefore holds in all three. The most important one is `claims_from`, which resolves the roles of a user. Add such a choice at the `// rush:repo` anchor in `connect_repo`:

```rust,ignore
// ignore: the anchor sits inside the chain of `connect_repo` in your `src/lib.rs`.
pub async fn connect_repo(database_url: &str) -> onrush::Result<Repo> {
    Repo::builder()
        .register_all()
        .claims_from::<crate::resources::user::User>(|u| Claims::roles(u.role.split_whitespace()))
        // rush:repo
        .connect(database_url)
        .await
}
```

A repo without `claims_from` resolves no role. Before 0.32, the seed and the console built their own repo, so a seed that ran a role policy (`actor.has_role("manager")`) failed there.

**An app made before 0.32** has a `Repo::builder()` chain in `build_app`, in `seed.rs` and in `console.rs`. To move to one builder:

1. Add `connect_repo` to `src/lib.rs` (above `build_app`) with the chain of `build_app`, up to and including `.connect(database_url).await`.
2. In `build_app`, write `let repo = connect_repo(&config.database_url).await?;`.
3. In `seed.rs` and `console.rs`, write `let repo = my_app::connect_repo(&config.database_url).await?;` and remove their own `Repo::builder()` chain.

### `rush version`

Print the CLI version (also `--version` / `-V`).

### `rush help`

Print usage information (also `--help` / `-h`, or no arguments at all).

## Aliases and help

- `rush gen` = `rush generate` = `rush g`. `gen resource` = `gen res`.
- `-h` and `--help` also work after any subcommand: `rush new --help`, `rush gen resource --help` and `rush db --help` each print their own usage. They do not complain about an invalid name.
- Unknown commands, unknown generators and unknown field types fail with exit code 1. The message names the token that is wrong and the valid options.

## Project detection

These commands run only **inside an onrush app**:

- the file-writing generators (`gen resource`, `gen auth`, `gen mcp`, `gen migration`, `gen tailwind`)
- `eject`
- the app-bound commands (`db`, `routes`, `schema`, `seed`)

The CLI walks up from the current directory. It looks for a `Cargo.toml` that depends on `onrush`. It works relative to that root. The commands work from any subdirectory of an app. Outside an app they refuse with this message:

```text
error: not inside an onrush app: no Cargo.toml with an `onrush` dependency found here or in any parent directory.
       Create one with `rush new <name>`, or cd into an existing app first.
```

`rush new` and `rush gen secret` run anywhere.

## Pin check

These commands compare the `onrush` git pin of the project with the CLI: `rush dev`, `gen`, `db`, `routes`, `schema`, `seed` and `console`. They compare it with the tag that the version of this CLI names (`v0.63.0`) or with its commit. The pin is `tag = "…"` or `rev = "…"`. The CLI reads it from the own `Cargo.toml` of the project, or from the workspace
one that it inherits from. When
they differ, the command prints a `warning:` and continues. The generated code and the printed
wiring follow the release of the CLI, not the release of the project. Install the matching CLI or move the
pin. Set `RUSH_NO_PIN_WARNING=1` to silence the warning (for example, for a CLI that you skewed on purpose, or a CI log).

## Generator safety

`rush new`, `rush gen resource`, `rush gen auth` and `rush eject` refuse to overwrite existing files. The check runs before anything is written. When you run a generator again, it never overwrites your edits. It also never leaves a half-written set of files. The commands create parent directories as needed.

## Generated code formatting

Each generator formats the Rust files that it creates with `rustfmt`. The files are clean for `cargo fmt --check` right away. The command uses the `edition` of your `Cargo.toml` (default `2024`) and the `rustfmt.toml` of your app, as `cargo fmt` does. If `rustfmt` is not installed, fails or takes more than 20 seconds, the command writes the files unformatted. The wiring edits to `src/lib.rs` and `src/main.rs` also follow the `rustfmt` layout.

## Quick reference

```text
rush <command> [args]

COMMANDS:
    new <name> [--id uuid|i64] [--database sqlite|postgres]  Scaffold a new application (with tests + agent tooling)
    dev                                 Build, serve, and watch: rebuild/restart on a Rust change,
                                         reload the browser on a template change (r + Enter to rebuild)
    gen resource <Name> [field:type]    Generate a resource (model + derived pages + CRUD tests; --controller: a controller + templates)
    gen resource <Name> --model-only    Generate and register a model without routes
    gen resource <Name> --draft         Private owner-scoped form progress without routes
    gen resource <Name> --from-db <table>  Import a private model from a live table
    gen resource <Name> --join          Link two generated resources through a unique pair
    doctor [--production] [--database]  Check an app, optionally including the live schema
    upgrade [--out <new-directory>]      Preview dependency and scaffold changes
    upgrade --patch-from <directory>     Print a three-way scaffold patch
    upgrade --apply-pins                 Update Onrush Git pins in Cargo.toml
    gen deployment [--dry-run]          Generate host deployment, backup and health scripts
    gen i18n <default> [languages...]   Set up Fluent and translation files
    i18n audit [--strict]               Find literal text and attributes in templates
    i18n init|add|extract|check|stats|accept  Manage translations (see `rush i18n --help`)
    gen form <Name> field:type ...      Typed form + HTML + parsing test
    gen form <Name> --editor [--lines <Child>]  New or existing resource editor
    gen resource <Name> --json [field]  The JSON-API variant (model + JsonApi wiring + API tests)
    eject <Name> [--pages] [--missing]  Copy a derived resource's page templates into the app (--pages: a ResourcePages override skeleton too; --missing: only the absent ones)
    eject auth [--missing]              Copy the auth router's page templates to templates/auth/
    eject auth --controller             Write the auth router's handlers into the app (src/controllers/<name>_auth.rs)
    eject css                           Write the built-in stylesheet to static/app.css and switch the layout to it
    gen auth [User]                     Generate password authentication (resource + actions + router mount + 2FA controller + tests)
    gen auth --registration invite      Same, with no /register: a user invites by mail and the link creates the account (`closed`: no sign-up route)
    gen mcp [name]                      Generate an MCP server module (tools + OAuth-ready) at /mcp
    gen live <Name>                     Generate a template-first live view + LiveSession tests
    gen job <Name>                      Generate a background job + inline drain test
    gen mailer <Name>                   Generate a mailer module (Email builders + MIME test)
    gen migration <name>                Create empty timestamped up + down migrations (hand-written SQL)
    gen tailwind                        Scaffold a no-Node Tailwind v4 (standalone CLI) setup
    gen secret                          Print a fresh SECRET_KEY_BASE
    assets check                        Check references, vendor pins and digest contents
    assets digest                       Build physical versioned assets and compressed copies
    assets clean [--dry-run]            Retire previous versions
    assets vendor [--file <path>]       Download + checksum-verify assets declared in rush-assets.json
    assets checksum <url>               Print the sha256: pin for a URL to declare
    assets fingerprint <mount> <dir>    Write a content-hash manifest offline (see `rush assets`)
    db diff [name]                      Derive a migration + its .down.sql from the models (via `cargo run -- db diff`)
    db baseline [name] [--catch-up]     Adopt migrations: first migration from the models, recorded if the tables exist
    db mark-applied <version>           Record a migration as applied without running it (checks the shape; --force, --catch-up)
    db rehash <version>                 Record the checksum of an edited applied migration as it is now
    db migrate                          Apply pending migrations/*.sql against DATABASE_URL
    db rollback [n]                     Undo the newest n applied migrations via their *.down.sql files
    db status                           List migrations and whether each is applied
    db backup <file>                    Write a verified SQLite snapshot
    db verify <file>                    Check SQLite integrity and foreign keys
    db rehearse <backup> [--to <new>]    Test migrations on a SQLite backup
    db restore <file> --to <new>         Restore SQLite into a new file
    db maintenance <operation>          SQLite optimize, checkpoint or vacuum
    db copy --from <url> --to <url>     Copy every table into another database (SQLite or PostgreSQL; --truncate, --table, --skip)
    routes [--json]                     Print the app's routes (via `cargo run -- routes`)
    routes --check-templates [DIR]      Lint templates for links to undeclared routes
    schema [--json]                     Print every resource schema (via `cargo run -- schema`)
    seed [-- args]                      Populate dev data via src/bin/seed.rs (`cargo run --bin seed`)
    console [-- args]                   Open a REPL over the app's database (`cargo run --bin console`)
    version                             Print the version
    help                                Show this help

FIELD TYPES:
    string | text            → TEXT / String (`text` renders as a multi-line <textarea>; with no `required` it stays a String: blank is "", not None; `string?` is an Option<String>)
    int | integer | bigint   → INTEGER / i64
    bool | boolean           → BOOLEAN / bool
    float | real | double    → REAL / f64
    numeric                  → NUMERIC (PostgreSQL) / TEXT (SQLite), onrush::Decimal exact decimal of any scale; `{min=0.01,max=999.99}` bounds are exact; an `{…}` block without `required` makes it `Option<Decimal>` (a zero amount is a real value, so unset must be NULL); compare, sort and sum are exact on both backends
    uuid                     → UUID / uuid::Uuid (a required text input; the key itself is `--id`, uuid by default)
    datetime | date          → INTEGER / i64 epoch seconds (#[rush(datetime)] + a datetime-local form input)
    decimal | money          → INTEGER / i64 minor units, cents (#[rush(decimal)] + a step-0.01 money input; never f64 for money; for an exact onrush::Decimal, use `numeric`)
    attachment               → TEXT / Option<String> blob storage key (#[rush(attachment)], set by the upload helper)
    references | belongs_to  → an indexed FK column of the parent's key type (read from src/resources/<parent>.rs; with no parent file, the app's id type: uuid by default, or `[package.metadata.onrush] id`) + a Toasty #[belongs_to] (post:references → post_id + a relation to Post)

FIELD CONSTRAINTS (optional {…} suffix, replaces the default `required`):
    title:string{required,min_length=3,max_length=100}   price:float{min=0}   bio:text{private}
    Keys: required, min_length=N, max_length=N, min=N, max=N, email, url, readonly, private, actor, created_at, updated_at, soft_delete, datetime, decimal, default=V, unique, scale=N, label, title=Name, one_of=a/b/c, hide=index/show/form, sequence
    Optional: `note:string?` (an Option<String>, never required), `count:int?` and `paid_at:datetime?` (Option<i64>), `customer:references?` (a nullable key).
    Use `slot:int{required,unique(scope=room)}` to make a slot unique per room.
    Sequence: `number:int{sequence}` or `number:int{sequence(scope=shop_id)}` (the server numbers each row).
    Lifecycle: a bare `created_at` or `updated_at` is the epoch-seconds column that the server stamps.

ID TYPE (`new`, `gen resource`, `gen auth`, `gen job`):
    --id uuid|i64   the key type of generated records and users: the flag, then
                    `[package.metadata.onrush] id` in Cargo.toml (`rush new` writes it),
                    then uuid. A `references` FK follows its parent's key. `i64` runs on
                    SQLite and PostgreSQL.

DRY RUN (`gen resource|auth|mcp|live|job|mailer|tailwind`):
    --dry-run       write nothing; print a JSON report of every path the run would create or
                    modify (with its kind) and each edit it makes at a `// rush:` anchor.
                    `--json` is only `gen resource`'s option (the JSON-API variant), so
                    `gen resource Post --json --dry-run` previews that one; elsewhere it is an error.

EXAMPLES:
    rush new my_blog
    rush new my_shop --id i64          # an app with i64 keys
    rush gen resource Post 'title:string{required,max_length=100}' body:text published:bool
    rush gen resource Comment body:text post:references
    rush gen resource Order total:money
    rush db diff add_subtitle && rush db migrate
    rush routes --json
    SECRET_KEY_BASE=$(rush gen secret)
```

## Typed forms and saved drafts

Use a form struct when a submission spans several records. A form only parses inputs. Check access and business rules again when you write.

```rust,ignore
use onrush::prelude::*;
use std::collections::BTreeMap;

#[derive(FromParams)]
struct Line {
    title: String,
    #[form(present)]
    price: Option<i64>,
}

#[derive(FromParams)]
struct OrderForm {
    #[form(rows)]
    lines: BTreeMap<usize, Line>,
    #[form(repeated)]
    payment: Vec<i64>,
    #[form(prefix = "hours_")]
    hours: BTreeMap<i64, Option<i64>>,
    #[form(default)]
    revision: i64,
}

let form: OrderForm = conn.input().parse_form()?;
```

For an **Add line** button, send the current form to a handler. Use `conn.input().next_row_index("lines")?` to name the new controls. If the remaining lines are 0 and 2, the next index is 3. Treat each index as a position in this form only.

Add `#[form(trim, required)]` to reject missing or blank text and remove surrounding spaces. A field can also have `#[form(validate = check)]`, where `fn check(value: &Decimal) -> Result<()>` checks the parsed value. Return `Error::invalid` or `Error::invalid_key` to attach a message to this control. Form parsing collects validation errors across controls and rows. Other errors return immediately.

Call `params.parse_form_in::<OrderForm>(conn.locale().tag())?` to pass the locale through rows, repeated controls and keyed fields. A struct can fix its own locale with `#[form(locale = "pl-PL")]`. The default is English. `BusinessDate` accepts ISO dates, plus DD.MM.YYYY in Polish and MM/DD/YYYY for en-US. Decimal controls support Polish comma input and grouped spaces. Enable `i18n-icu` for other decimal comma locales.

`BusinessMonth` reads `YYYY-MM` in every locale. In a seed or test, pass decoded pairs in submission order. For example, `Params::from_pairs([("month", "2028-02"), ("score", "4"), ("score", "7")])` preserves both scores for `#[form(repeated)]`. The same input fails validation if `score` is a scalar.

A scalar must occur once. Strings preserve whitespace. An absent checkbox is false. Missing or blank optional fields become `None`. Use `present` to require the control even if it is blank. Use `default` for a missing control. Unlisted controls are ignored. Implement `FormValue::parse_value` for app types. Add `#[form(validate = check)]` on the struct to call `fn check(form: &OrderForm) -> Result<()>` once after parsing.

For a select or radio group, derive `FormValue` on an enum with no data in its variants. A variant like `InReview` accepts `in_review`. Use `#[rush(rename = "...")]` for another spelling. Names are case-sensitive. Add `#[form(trim)]` on the field to accept surrounding spaces. Derive `InputEnum` as well if a typed action uses the same choices.

```rust
use onrush::prelude::*;
use onrush::orm::audit::AuditMetadata;

#[derive(FormValue, InputEnum)]
enum Decision {
    InReview,
    #[rush(rename = "accept")]
    Approved,
}

#[derive(FromParams)]
struct DecisionForm {
    decision: Decision,
    #[form(default, trim, validate = AuditMetadata::validate_reason)]
    reason: String,
}

let fields = Params([("decision".into(), "accept".into())].into());
let form = fields.parse_form::<DecisionForm>()?;
assert!(matches!(form.decision, Decision::Approved));
assert!(form.reason.is_empty());
# Ok::<(), onrush::Error>(())
```

This form checks the [audit reason limit](audit-trail.md#recording-why-a-write-happened) before showing a preview. A missing reason defaults to an empty string. An unknown decision produces a validation error on `decision`.

`lines[8][price]` keeps index 8 even when earlier lines are missing. Validation errors carry the same index. Repeated controls keep submission order. A prefix like `hours_` accepts canonical integer keys. Check those ids against the actor's allowed rows.

New `--draft` resources implement `StoredDraft`. Read a scoped row and call `row.resume_draft::<Order, 2>(now, 3600)?` for a one-hour lifetime. At the expiry second the draft becomes unusable. A read does not delete it. In an actor transaction, `tx.take_draft::<OrderDraft>(id, revision).await?` locks and removes the matching revision. Discard it or resume and finish it there. Propagate any failure so the transaction restores the draft. Existing generated models can implement the three getters for payload, revision and update time without a migration.
