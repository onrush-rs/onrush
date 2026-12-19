# Resources & the ORM

An onrush **resource** is a Toasty `#[derive(Model)]` struct that you can also drive from a bag of string params.
It knows which attributes are writable and how to build its changeset.
It also knows how to translate validated changes into the typed create and update builders of Toasty.

`onrush-orm` is the crate behind it.
It is the data layer of [rush](https://github.com/onrush-rs/onrush).
It follows Elixir **Ash** and **Ecto**, and it builds on the **[Toasty](https://docs.rs/toasty)** ORM of the tokio team.
It works like this:

- You declare a model once. The `#[rush(...)]` attributes of each field feed validation *and* introspection.
- Writes go through a `Changeset` (cast → validate → persist).
- A single `Repo` runs it all: the CRUD verbs, `find_by` on unique columns, and the scoped `query` builder with typed `FieldRef` handles.

This is one example from start to end:

```rust,no_run
// Shown `no_run` for the same reason as `register_all()` further down this page:
// it registers every model declared anywhere in the merged doctest binary of this crate.
// This would collide on table names here. This is a property of doctest
// merging, not of `register_all()` in a real application binary.
use onrush::prelude::*;

#[onrush::resource]
struct Post {
    #[key] #[auto]
    id: Uuid,
    #[rush(required, max_length = 120)]
    title: String,
    #[rush(required)]
    body: String,
    published: bool,
}

# async fn demo() -> onrush::Result<()> {
// `register_all()` registers every declared model; `sync_schema()` creates the
// tables and self-checks the live schema against the models.
let repo = Repo::builder().register_all().connect("sqlite::memory:").await?;
repo.sync_schema().await?;

let mut params = std::collections::BTreeMap::new();
params.insert("title".into(), "Hello".into());
params.insert("body".into(), "World".into());
let post: Post = repo.create::<Post>(&params).await?;

// Typed, SQL-pushed querying via the generated field handles.
let recent: Vec<Post> = repo
    .query::<Post>()
    .filter(Post::PUBLISHED.eq(true))
    .order_by(Post::ID, SortDir::Desc)
    .limit(20)
    .all()
    .await?;
# let _ = (post, recent);
# Ok(())
# }
```

## Declaring a resource

`#[derive(Resource)]` is **the** way to declare a resource:

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required, min_length = 1)]
    body: String,
    published: bool,
}
```

`#[derive(Resource)]` generates these items:

- The **permitted allowlist**: the writable attributes (`title`, `body`, `published`). `id` is not in it, because it has `#[key]`.
- The **validating changeset**: `cast(params, (Post::TITLE, Post::BODY, Post::PUBLISHED)).validate_required((Post::TITLE, Post::BODY)).validate_length(Post::TITLE, Some(3), Some(140))…`.
- The **`ResourceSchema`**: name, fields with types and constraints, relationships, identities, and the standard CRUD action specs.
  The `/api` extensions and MCP tools report exactly what the server enforces.
- **Typed field handles**: one `pub const` for each scalar column, in `SCREAMING_SNAKE_CASE`: `Post::TITLE: FieldRef<Post, String>`, `Post::PUBLISHED`, … (see below).
  Also one **typed relation handle** for each Toasty relation field (`Post::COMMENTS: RelationRef<Post, Comment>`). It feeds `.preload(...)` (see [Relationships](https://github.com/onrush-rs/onrush/blob/main/docs/src/relationships.md)).
- The Toasty create/read/update/delete **bridge**, and the **query bridge** behind `repo.query::<Post>()`.
- **Process-wide registration** with `inventory::submit!`. It is the basis for discovery and `register_all()`.
- **`Serialize` and `Debug` impls** with structural redaction (see the next section).

The compiler **type-checks constraints**:

- `min` and `max` fit only numeric fields.
- `min_length` and `max_length` fit only text fields.
- `required` is rejected on a bare `bool`.
- `skip` on a column that the INSERT cannot omit is a compile error.
- A contradictory range (`min` above `max`, or `min_length` above `max_length`) is a compile error. Otherwise it would reject every input forever, because no value satisfies both bounds.

Constraints must also be **checkable**.
A validation constraint combined with `private`, `actor`, `skip`, or a server-managed column attribute is a compile error.
The framework never casts or validates those fields as client input, so the constraint would validate nothing.

A misspelled attribute gets an "expected one of …" error with a did-you-mean suggestion.
A repeated attribute on the same field is an error at the repeat.

The model must be a concrete, `'static` type.
`#[derive(Resource)]` on a generic struct is a compile error.
The generated `FieldRef` consts, `Changeset` and ownership impls have nowhere to carry a type parameter.
The [Attribute Reference](https://github.com/onrush-rs/onrush/blob/main/docs/src/attribute-reference.md) has the full rules.

### The derive owns `Debug` and `Serialize`

The derive generates the `Serialize` and `Debug` impls of the model **for every derived resource**.
This makes `#[rush(private)]` a real boundary, not advice.

- **`Serialize` omits private fields completely.** It also omits relation fields, which are lazy-loaded handles, not data.
  So `Json(model)`, `serde_json::to_value(&model)`, and any value that embeds the model can never carry a secret.
- **`Debug` prints private fields as `"[redacted]"`.** The field name appears. The value never does.
  So `{model:?}` in a log line, span or panic cannot leak a secret.

The derive owns these impls.
A model with `#[derive(Resource)]` must **not** also derive `Debug` or `serde::Serialize`. This is a conflicting-impl error (E0119).
Derive only `Clone` and `toasty::Model` with `Resource`.
Or write `#[onrush::resource]`, the short form of exactly that trio.

`#[onrush::resource]` also inserts a uuid `id` key when you declare none (`#[onrush::resource(id = i64)]` for the integer key). The inserted key takes the visibility of the struct.
Write the key out in code that you want readers to copy. To omit it is a shortcut.

Write the attribute above any `#[derive]`s.
A `#[derive]` above it expands first, and the attribute cannot see it.
Inert attributes such as `///` above it are fine.

Besides the prelude, the expansion glob-imports `toasty` into the module that holds the model.
So `toasty::Deferred<..>` resolves there without an import of your own.
The derive stays the long form that this chapter documents.

## Typed field handles (`FieldRef`)

Every scalar column gets a typed handle. It is the alternative to names as strings, and the compiler checks it.
`Changeset<R>` takes handles of `R` only. A runtime column name needs `RawChangeset`.
This example runs from start to end against an in-memory database:

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[unique]
#     #[rush(required, min_length = 3, max_length = 140)] slug: String,
#     #[rush(required)] title: String,
#     #[rush(required, min_length = 1)] body: String,
#     published: bool,
# }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
// Handles build query filters. The compiler checks that operation and type fit:
let recent: Vec<Post> = repo
    .query::<Post>()
    .filter(Post::PUBLISHED.eq(true))
    .order_by(Post::ID, SortDir::Desc)
    .limit(20)
    .all()
    .await?;

// A changeset takes handles. The value must fit the type of the column:
let cs = Changeset::new().put(Post::TITLE, "Hello");

// find_by takes a handle of a #[unique] column and a value of its type:
let found = repo.find_by(Post::SLUG, "hello-world").await?;

// ValidationErrors::get takes &str. A handle derefs to one:
let mut errors = ValidationErrors::new();
errors.add(Post::TITLE.name(), "can't be blank");
let _ = errors.get(&Post::TITLE);
# let _ = (recent, cs, found);
# Ok(())
# })
# }
```

`Post::TITLE.eq(42)` and `Post::VIEWS.like("x%")` do not compile, because the handle carries the Rust type of the column.
To list handles of *different* field types, use a tuple: `cast(params, (Post::TITLE, Post::PUBLISHED))`.
A tuple holds up to 16 handles. For a longer list, use an array of `AnyField`s: `[Post::TITLE.any(), Post::BODY.any()]`. Only a `Writable` handle has `.any()`.

### Writing classes

Each handle also has a writing class, `FieldRef<M, T, W>`. The derive picks `W` from the attributes of the column:

| Class | Columns | `put` and rules | `cast` |
|---|---|---|---|
| `Writable` (the default) | plain columns, plain `belongs_to` keys | yes | yes |
| `ServerSet` | `readonly`, `parent`, `private`, `actor`, `attachment` | yes | no |
| `Managed` | `#[key]`, `created_at`, `updated_at`, `soft_delete`, `skip` | no | no |

Reads, filters, `order_by`, aggregates and `add_error` take every class.
The compiler refuses the other uses, so the mass-assignment boundary is a type:

```rust,compile_fail,E0277
use onrush::prelude::*;

#[onrush::resource]
struct Post {
    #[key] #[auto] id: Uuid,
    title: String,
    #[rush(readonly)] published: bool,
}

// `published` is `ServerSet`: `put` sets it, `cast` cannot copy it from params.
let params = std::collections::BTreeMap::new();
let _ = Changeset::<Post>::new().cast(&params, Post::PUBLISHED);
```

A `put` of the key or of a timestamp does not compile either.
The markers are `onrush::orm::{Writable, ServerSet, Managed}`. They are not in the prelude.

## The `#[rush(...)]` attributes (summary)

| Attribute | Type | Effect |
|---|---|---|
| `required` | flag | The field must be present and not blank. Adds `validate_required`. Compile error on a bare `bool` (an unchecked checkbox submits `false`, never *blank*). It is fine on `Option<bool>` |
| `min_length = N` | `usize` | Minimum character count. **Text fields only** (the compiler checks this). 0.23 removed the 0.21 spelling `min_len`. It is now a compile error that names `min_length` |
| `max_length = N` | `usize` | Maximum character count. Text fields only. 0.23 removed the 0.21 spelling `max_len`, like `min_len` |
| `min = N` | `i64` | Minimum numeric value. **Numeric fields only** (the compiler checks this). The range check treats `f64` fields as floats |
| `max = N` | `i64` | Maximum numeric value. Numeric fields only |
| `email` | flag | The text must look like an email address (`validate_email`: one `@`, a dotted domain, no whitespace or control characters; this is not an RFC parse). Text fields only. Schema: `Constraint::Email` |
| `url` | flag | The text must be an absolute `http`/`https` URL with a host that is not empty and no whitespace or control characters (`validate_url`; this is not an RFC 3986 parse). It rejects any other scheme, `javascript:` included. Text fields only. Schema: `Constraint::Url` |
| `one_of = ["a", "b"]` | strings | The text must be one of the listed values, case-sensitively (`validate_one_of`). Text fields only. Schema: `Constraint::OneOf` |
| `readonly` | flag | A column for the server only. It is never mass-assignable (the write path drops a hand-built `cast` that names it, like a `private` one). You can set it with `Changeset::put`. It is serialized and queryable. On create it is its declared `default`, else `Default::default()`. See [Server-set columns and cross-field rules](#server-set-columns-and-cross-field-rules) |
| `sequence` / `sequence(scope = col)` | flag | A human number, assigned by the server on create: 1, 2, 3 (0.31). An `i64` column, `readonly`, with `#[unique]`. With `scope = col` it counts for each value of the column, and the struct needs `#[unique(col, number)]`. See [Sequences](#sequences) |
| `default = <literal>` | literal | The value of the column when a create does not send it (0.30). See [Column defaults](#column-defaults) |
| `textarea` | flag | A long text field. `conn.form_for` renders a `<textarea>`. Text fields only |
| `label` | flag | The text column that names a row in a `<select>` of this resource. One for each resource, a text column that is not `private`, `skip` or `attachment`. A derived form shows a writable `belongs_to` key as a select only when the target has a label or a `label_with` function. A struct-level `picker_label_with` function gives the options of the select their own text (0.32). See [Controllers](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md) |
| `title = "SKU"` | string | The display name of the column (0.31). It replaces the humanized name on the derived pages, in forms and error lists, in the admin, and as the JSON Schema `title` in `/schema`, OpenAPI and MCP. A string literal only. Not on `private` or a relation. See [Controllers](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#display-names-hidden-columns-and-pickers) |
| `hide(index, show, form)` | pages | **Warning: `hide` is layout only. It does not hide the column from JSON, MCP, CSV or `/schema`. For a secret, use `read_if` or `private`.** Leaves the column out of the listed pages of the derived HTML (0.31). Presentation only: JSON, MCP, CSV, `/schema` and `Serialize` keep the column. Use `read_if` or `private` to hide it from an edge. A column that the form hides is still writable (use `readonly` for a server-set column). `hide(form)` on a `required` column with no `default`, or on a writable `Uuid` that is not an `Option`, is a compile error |
| `read_if = path::fn` | `fn(&Actor) -> bool` | Who may read the column (0.33). A viewer who may not read it gets no key for it on any edge, no filter or sort on it, and no value in the audit trail. A write of it is dropped. `System` and the trusted `Repo` read every column. **The `Serialize` of the model ignores the rule:** a hand-written template or endpoint puts `conn.view(&row).await` (or `onrush::orm::project_for(&row, &actor)`) in its output, never the model. See [Field read rules](https://github.com/onrush-rs/onrush/blob/main/docs/src/authorization-actors.md#field-read-rules) |
| `choices = path::fn` | `fn(&Actor) -> Filter<Target>` | On the key of a `belongs_to` (0.31). It narrows the rows of the `<select>` of this key. UX only: the write path does not apply it |
| `datetime` | flag | A writable `i64` (or `Option<i64>`) column of Unix epoch seconds, UTC. The changeset casts `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM[:SS]` and plain integers. `min` and `max` use epoch seconds |
| `decimal` | flag | A writable `i64` (or `Option<i64>`) column of minor units (cents). The changeset casts `"12.34"` to `1234` and rejects more than two decimal places. Never use `f64` for money. A `Decimal` field needs no marker (see [Exact decimals](#exact-decimals--decimal)) |
| `attachment` | flag | An `Option<String>` column that holds the storage key of an uploaded file. It is not mass-assignable. See [Uploads](https://github.com/onrush-rs/onrush/blob/main/docs/src/uploads.md#first-class-attachments-rushattachment) |
| `skip` | flag | Removes this non-key field from the writable set completely. It is still serialized. Compile error on a non-nullable, non-`#[auto]` field (every `create` would fail) |
| `private` | flag | You can set it inside the server (with `Changeset::put`), but it is not mass-assignable. `Serialize` output omits it, and `Debug` shows `"[redacted]"` |
| `actor` | flag | Marks the owner column (`i64` or `Uuid`). Not mass-assignable (the server stamps it). Kept in serialized output. It drives the generated ownership policy. See [Authorization & Actors](https://github.com/onrush-rs/onrush/blob/main/docs/src/authorization-actors.md) |
| `created_at` | flag | Marks an `i64` column that the server stamps once on create (Unix epoch seconds). The server manages it: not writable, kept in output, queryable. See [Auto timestamps](#auto-timestamps) |
| `updated_at` | flag | Marks an `i64` column that the server stamps on every create and update. The server manages it, like `created_at` |
| `soft_delete` | flag | Marks a nullable `Option<i64>` marker column. `destroy` hides the row, and default reads exclude it. See [Soft deletes](#soft-deletes) |
| `parent` | flag | The one foreign key that a **nested resource** stamps from its parent (the key type of the parent, not an `Option`; implies `readonly`; needs the `#[belongs_to(key = <it>, ..)]` relation that names the parent). An actor reaches such a resource only through `repo.as_actor(a).under::<Parent>(id)`. It reads the parent under the scope of the actor and carries the key on every read and write. See [Relationships](https://github.com/onrush-rs/onrush/blob/main/docs/src/relationships.md#parent-scoped-resources-rushparent) |
| `references_unchecked` | flag | On the key column of a `belongs_to`. A key that a client sends is not checked against the read scope of the target (0.30). Use it only when the app must reference rows that the actor cannot read. A `put` is never checked. See [Authorization](https://github.com/onrush-rs/onrush/blob/main/docs/src/authorization-actors.md#foreign-keys-the-key-must-name-a-row-the-actor-can-read) |

`email`, `url` and `one_of` skip **blank** input.
An optional field that you leave empty in a form is not a format error.
A `required` field reports only "can't be blank".
The JSON and MCP schemas carry `format` or `enum` for the values that are not blank. A field that is not `required` also accepts `""`.

### Column defaults

`#[rush(default = <literal>)]` gives a column a value for a create that does not send it.
The literal fits the written type: `true` for a `bool`, a whole number for an `i64` (also a `datetime` in epoch seconds, or a `decimal` in minor units), a number for an `f64`, a string for a `String`, and a string or number for a `Decimal` (it keeps its text, so it is exact).

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Product {
    #[key] #[auto] id: Uuid,
    #[rush(required)] name: String,
    #[rush(default = true)] active: bool,
    #[rush(default = 0, min = 0)] stock: i64,
    #[rush(default = "19.90", scale = 2)] price: Decimal,
    #[rush(readonly, default = "open")] state: String,
}

# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
let repo = Repo::builder().register::<Product>().connect("sqlite::memory:").await?;
repo.sync_schema().await?;
let params = std::collections::BTreeMap::from([("name".to_string(), "Tea".to_string())]);
let tea = repo.create::<Product>(&params).await?;
assert!(tea.active && tea.stock == 0 && tea.state == "open");
assert_eq!(tea.price.to_string(), "19.90");
# Ok(())
# })
# }
```

The rules:

- **Every create path fills it.** Derived pages, the JSON API, MCP, `Repo::create`, `create_with`, a transaction and a collection action all use one finisher. The finisher runs before the field rules and the hook, so `cs.get(F)` in the hook reads the default.
- **A default fills a column that the request left out.** A blank number input counts as left out on a plain column (`stock=""` is the default). On an `Option` column, a blank input or an explicit `null` clears the value, and the default does not return. A text value stays, also `""`. A cast value on a `readonly` column is dropped, and the column takes its default.
- **`required` and a default work together.** An absent field takes the default. A blank value still fails with "can't be blank". So a `required` field with a default is optional in the JSON Schema.
- **An update never applies a default.** A column that the update leaves out keeps its stored value.
- **A server `put` wins.** A `readonly` column with a default is the usual way to start a state: `put` changes it later.
- **The derive checks the literal.** It refuses a literal of the wrong type, a value outside `min`, `max`, `min_length`, `max_length` or `one_of`, more places than `scale`, and a blank default on a `required` text field. It also refuses a default on a `#[key]`, `#[auto]`, `private`, `actor`, `skip`, `parent`, `attachment`, timestamp or `soft_delete` column. A `Uuid` has no default, because the engine mints it. The derive reads the written type, so it refuses a type alias.
- **The database.** `rush db diff` and `rush db baseline --catch-up` add a column with the default as its `DEFAULT`, so the rows that exist get the declared value. A `CREATE TABLE` has no `DEFAULT` clause: the app supplies the value on every create. See [Migrations](https://github.com/onrush-rs/onrush/blob/main/docs/src/migrations.md).
- **The schema.** `Constraint::Default` shows as `default` in `/schema`, OpenAPI and MCP. `conn.form_for` pre-fills the new-record form with it.

### Sequences

`#[rush(sequence)]` numbers the rows of a resource 1, 2, 3, and so on. The server assigns the number when it creates the row. Use it for an order number, an invoice number or a ticket number: a number that a person reads out.

`sequence(scope = shop_id)` counts for each value of another column. Each shop then has its own order 1.

```rust
use onrush::prelude::*;

#[onrush::resource]
#[unique(shop_id, number)]
struct Order {
    #[key] #[auto] id: Uuid,
    #[rush(readonly)] shop_id: Uuid,
    #[rush(sequence(scope = shop_id))] number: i64,
    #[rush(required)] customer: String,
}

# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
let repo = Repo::builder().register::<Order>().connect("sqlite::memory:").await?;
repo.sync_schema().await?;
let (north, south) = (Uuid::new_v4(), Uuid::new_v4());
let params = std::collections::BTreeMap::from([("customer".to_string(), "Ann".to_string())]);
for (shop, expected) in [(north, 1), (north, 2), (south, 1), (north, 3)] {
    let order = repo
        .create_with::<Order>(Order::changeset(&params).put(Order::SHOP_ID, shop))
        .await?;
    assert_eq!(order.number, expected);
}
# Ok(())
# })
# }
```

`rush gen resource` writes both forms: `number:int{sequence}` and `number:int{sequence(scope=shop_id)}` emit the attribute and its unique index (see [the CLI chapter](https://github.com/onrush-rs/onrush/blob/main/docs/src/cli.md)).

The unique index `(shop_id, number)` also serves a lookup by `shop_id` alone. onrush adds no index of its own. Do not write `#[index]` on the scope column: it would be a second index with the same first column.

The rules:

- **The server owns the number.** The column is `readonly`: no form shows it, a client cannot send it, and a `put` of the column on a create is replaced by the next number. An update that writes the number or the scope column is a `500` that names the column (also `update_all`). A moved number could equal a number that the counter gives later, and the unique index would then refuse every later create in that scope.
- **The scope column is server-set.** It must be `readonly` (and you `put` it), the `actor` column or the `parent` key: the derive refuses a column that a client can write. It must have a value when the create runs. A create with no scope value is a `500` that names the column.
- **No gaps that a failed create caused.** The create takes the number inside its own transaction. A create that fails (a validation rule, a unique key, a policy) rolls the counter back too. A create that is not in a transaction opens one when the resource has a sequence. A create that is in a transaction (a collection action, `TxRepo::create`) joins it.
- **Creates in one scope run one after the other.** The counter row is locked until the transaction ends. The second create waits for the first one. PostgreSQL locks the row, and SQLite has one write lock. Do not use a sequence for a scope that takes a heavy write load.
- **A `destroy` does not give the number back.** A deleted row leaves a hole, as it does in a paper invoice series. A soft-deleted row keeps its number.
- **The database refuses a repeat.** Write `#[unique]` on the column, or `#[unique(scope, number)]` on the struct with a scope. The derive requires it. It is a second wall: it stops a raw `INSERT` that skips the counter. Do not write the column outside onrush: a row with a number that the counter has not given yet blocks the counter at that number.
- **The counter table.** onrush owns the table `rush_sequences` (a key and the last number). The repo registers it when a registered resource has a sequence. `sync_schema` creates it. With migrations, `rush db diff` and `rush db baseline` plan it.
- **A prefix or a format is the app's job.** The column is a plain `i64`. Write `#2026-0042` in a template.

The compiler refuses a sequence on a column that is not an `i64`, on `#[key]`, `private`, `actor`, `skip`, `attachment`, `default`, a timestamp or `soft_delete`, a second sequence on the same resource, a missing `#[unique]`, and a scope that names no column, a key, a relation, an `Option` or a column that a client can write.

The [Attribute Reference](https://github.com/onrush-rs/onrush/blob/main/docs/src/attribute-reference.md) has the complete rules.
They include the struct-level `#[rush(validate = …)]`, `#[rush(describe = false)]`, `#[rush(operations(..))]`, `#[rush(sign_in_required)]`, `#[rush(label_with = …)]` and `#[rush(picker_label_with = …)]`.

## Choose the operations that the edges expose

A resource has five CRUD operations: `list`, `show`, `create`, `update` and `destroy`. The generated edges expose all of them. These are the derived HTML pages, the JSON API, the MCP tools and the `/schema` and OpenAPI documents.

A policy that always refuses an operation does not hide it. The edge still lists the route or the tool, and every call fails. Declare the operations that the resource has instead:

```rust
use onrush::prelude::*;

/// A ledger line: readers see it, writers append it, nobody edits or deletes it.
#[onrush::resource]
#[rush(operations(list, show, create))]
struct LedgerLine {
    #[key] #[auto] id: Uuid,
    #[rush(required)] memo: String,
}
```

`LedgerLine` has no `update` or `destroy` on any edge:

- Derived HTML: the routes answer `404`. The pages show no edit link and no delete button.
- JSON: the member route has no `PUT`, `PATCH` or `DELETE` (a `405`). The OpenAPI document and `GET /schema` leave them out.
- MCP: `tools/list` has no `ledger_line_update` and no `ledger_line_destroy`.
- Admin: its pages follow the derived HTML rule.

The attribute narrows the edges only. Rust code is not an edge, so `repo.destroy::<LedgerLine>(id)`, a job and a seed still work. The data-layer rules (policies and owner scope) stay in force for every operation that the edges expose. A typed action narrows itself with `#[action(edges(..))]`.

An HTML index page links each row to its show page. If you leave out `show` but keep `list`, the row links lead to a `404`.

`routes!` cannot read the attribute. A `derived` line still declares all seven routes, so `path!("/ledger_lines/{id}/edit", id)` compiles, and the route answers `404`. The live streams (`GET {base}/live` and `{base}/{id}/live`) follow `list` and `show`.

The attribute covers the five CRUD operations only. A typed action stays on its edges. A collection action creates a row through the create path, so it still creates rows when `create` is left out. Narrow it with `#[action(edges(..))]`.

## Typed actions

An action is a named, validated change to one record.
Declare it with `#[onrush::actions]` on an `impl` block.
Each `#[action]` fn **returns the `Changeset` to apply**:

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Post {
    #[rush(required, max_length = 140)] title: String,
    #[rush(readonly)] published: bool,
    #[rush(actor)] author_id: i64,
}

#[onrush::actions]
impl Post {
    /// Publish a draft so readers can see it.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        if self.published {
            return Ok(Changeset::new().add_error(Post::PUBLISHED, "is already published"));
        }
        Ok(Changeset::new().put(Post::PUBLISHED, true))
    }
}

# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
let me = repo.as_actor(Actor::user(1));
# let post = me.create::<Post>(&std::collections::BTreeMap::from([("title".to_string(), "Hi".to_string())])).await?;
let post = me.run(Post::ACTION_PUBLISH, post.id).await?;   // the updated record
assert!(post.published);
// the post of someone else (or a missing one) is a 404, never a 403
assert!(repo.as_actor(Actor::user(2)).run(Post::ACTION_PUBLISH, post.id).await.is_err());
# Ok(())
# })
# }
```

The engine runs in one transaction with the row locked (`FOR UPDATE` on PostgreSQL; the write lock of SQLite).
So an action that computes from the record (`self.count + 1`) never loses a concurrent update.
The engine does these steps:

1. It fetches the record under the scope of the actor. A hidden or foreign record is a 404.
2. It authorizes.
3. It calls your fn with the stored record.
4. It applies the returned changeset through **the same update path as `update_with`**.

This update path includes the mass-assignment guard, the per-field rules (so a `put` value must meet `max_length`, `min`, …), the hook, and then the write.
An invalid changeset is an `Error::Validation` (422).
There is no `&mut self` diff-persist. The action says *what changes*, and the engine decides whether it may.

- **An action that finds nothing to do returns `Changeset::unchanged()`.** An empty `Changeset::new()` is a `422` ("no changes to apply"), because a form that changes nothing is an error. An idempotent action, such as a webhook that arrives twice, answers success instead:

  ```rust
  # use onrush::prelude::*;
  # #[onrush::resource]
  # struct Order { #[key] #[auto] id: Uuid, #[rush(readonly)] paid: bool }
  # #[onrush::actions]
  # impl Order {
  /// Mark the order as paid. A second call changes nothing.
  #[action]
  fn mark_paid(&self) -> Result<Changeset<Self>> {
      if self.paid {
          return Ok(Changeset::unchanged());
      }
      Ok(Changeset::new().put(Order::PAID, true))
  }
  # }
  ```

  The engine then returns the stored row. It writes nothing, does not move `updated_at`, runs no validation hook and sends no change notice. Every edge answers success with the row: `run` returns it, JSON answers `200`, and an MCP call is not an error. It is for a member action. A collection action creates a row, so `unchanged()` is a `422` there. A `put` after `unchanged()` makes the changeset an ordinary one.

  **Give an idempotent action its own policy.** An action with no policy of its own takes the `update` policy. If that policy refuses a closed row (a paid order, say), the repeat call is refused before the action runs, so `unchanged()` is never reached: the caller gets `403` or `404`, not success. Declare `#[policy(action = mark_paid)]` and let it allow the row in both states.

- **Two shapes, told apart by the signature.** `fn(&self) -> Result<Changeset<Self>>` and `async fn(&self, ctx: &ActionContext) -> Result<Changeset<Self>>`.
  `ctx` gives the actor (`ctx.actor()`), the cast arguments (`ctx.arg(Post::TITLE)?`) and the transaction that the write commits in (`ctx.unscoped_tx().await`, a guard that dereferences to `TxRepo`; `ctx.tx().await` is the same transaction scoped to the actor, and both have `query`). Hold one guard at a time. A second `ctx.tx()`, `ctx.unscoped_tx()` or `ctx.enqueue(..)` while a guard is alive fails at once: the action ends with a `500`. The log line and the dev error page say "Drop the earlier guard first". Two sibling futures of the body (`join!`) that each take a guard fail the same way. Call `drop(tx)`, or use the guard that you hold: `tx.as_actor(*ctx.actor())` reads as the actor, and `tx.enqueue(..)` queues a job.
  Rows that you read or write through it commit or roll back with the action.
  `ctx` also has the time of the app: `ctx.clock()`, `ctx.now()` (Unix seconds), `ctx.today()` (the local day, `.range()` is its epoch range) and `ctx.time_zone()`. These return values (`i64`, `Clock`, `TimeZone`, `LocalDay`), the same as on every other edge.
  It is the clock that stamps `created_at`, and a test can set it (`client.set_time(..)`). Do not read `SystemTime::now()` in an action.

  As its name says, it is **not** scoped to the actor.
  The engine fetched and authorized only the record that the action runs on.
  If you read the row of another owner through it, or write a row through it, the code of the action is responsible. Filter on `ctx.actor()` yourself.
- **Arguments** are the own writable scalar fields of the resource: `#[action(args(Post::TITLE))]` (or `args("title")`).
  An actor, private, readonly, managed or key field, or the handle of another resource, is a compile error. Set such a field with `put`. Only a `Writable` handle fits `ctx.arg`.
  The engine casts and validates arguments like any write.

  They are required unless the field is nullable (a blank value counts as missing). The engine drops any other param.

  The engine writes arguments to the record as given, under what the action `put`s (a `put` of the same field wins).
  An `async` action reads them with `ctx.arg(Post::TITLE)?`. It gives an `Option`. Use `ctx.required_arg(Post::TITLE)?` for an argument that the action cannot run without: it gives the value, or a `500` that names the action and the field. The engine refuses an absent or blank argument of a non-`Option` column with a `422`, so for such a column `required_arg` does not fail. An `Option` column can be absent, also with `required`. Read it with `arg`. The handle must be a declared argument of the action: in the action body, a handle of another model or an undeclared one is a compile error.

  `run_with_args`, `run_collection_with_args` and `run_many_with_args` read a `datetime` argument as UTC, because Rust code has no form zone. The HTML edge reads the local text of a form in the app zone. To pass local text from Rust, convert it first: `state.time_zone().parse_local("2026-12-03T15:05")` gives the epoch seconds, and you send them as the string param.
- **Authorization.** On an `#[rush(actor)]` resource, an action is for the owner only. Foreign, missing and anonymous callers all get the same 404.
  A non-`System` `as_actor` caller gets a `403` on a resource without an actor column, like every other call.
  `repo.run(..)` is the trusted `System` path. On the JSON and MCP edges, the own `Policy` of the edge governs it.
- **Handles and descriptions.** `Post::ACTION_PUBLISH` is an `ActionRef<Post>` in its own namespace (`ActionRef<Post, Input>` when the action takes an input struct), so it never collides with the `Post::PUBLISHED` of a field.
  The first `///` paragraph of the fn becomes the `ActionSpec` description.
  `ActionSpec::accepts` lists the arguments (look up the fields with `ResourceSchema::action_inputs`).
- **Dispatch by name.** `Actions::run` and `run_as` run a declared action by name.
  The JSON and MCP edges call `run_as` (see [Edges](#edges-json-and-mcp)).
- **Struct-form arguments: `#[derive(ActionInput)]`.**
  An action can read values that it does not write as columns: a reason, a count, a token.
  Put them in a struct, and take it as a typed `&T` parameter.
  Write `fn snooze(&self, input: &Snooze)`. The async form is `(&self, input: &Snooze, ctx: &ActionContext)`.
  A collection action takes the same parameter.
  The macro reads the type from the signature, so the action needs no attribute.
  `ctx.input::<Snooze>()?` gives the same value.

  ```rust
  use onrush::prelude::*;

  #[derive(InputEnum)]
  enum Level {
      Low,
      #[rush(rename = "very-high")] VeryHigh,
  }

  #[derive(ActionInput)]
  struct Snooze {
      /// How many days to snooze.
      #[rush(min = 1, max = 90)] by_days: i64,
      /// How urgent the task is afterwards.
      level: Level,
      #[rush(max_length = 40)] reason: Option<String>,
  }

  #[onrush::resource]
  struct Task {
      #[rush(required)] title: String,
      #[rush(readonly)] snoozed_days: i64,
      #[rush(actor)] owner_id: i64,
  }

  #[onrush::actions]
  impl Task {
      /// Snooze the task.
      #[action]
      fn snooze(&self, input: &Snooze) -> Result<Changeset<Self>> {
          Ok(Changeset::new().put(Task::SNOOZED_DAYS, input.by_days))
      }
  }

  // A Rust caller passes the struct. The compiler checks the type against the action.
  async fn snooze_for_three_days(repo: &Repo, task: &Task) -> Result<()> {
      let input = Snooze { by_days: 3, level: Level::Low, reason: None };
      repo.run_with(Task::ACTION_SNOOZE, task.id, &input).await?;
      Ok(())
  }
  ```

  - **Rules.** Fields take the validation words of a resource: `min_length`, `max_length`, `min`, `max`, `email`, `url`, `one_of`, `textarea`, `datetime`, `decimal`, and `references = Resource` on a `Uuid` or `i64` field (the derived action form shows a select of that resource).
    The messages and error keys are the same as for a column. The engine reports every error at once as one `422`, together with the errors of the column arguments.
  - **Types.** `String`, `i64` (the only integer), `f64`, `bool`, `Uuid`, `Secret` and a unit enum. `Option<T>` makes a field optional.
    The type decides if a field is required, so `required` is a compile error here.
    A blank value counts as missing. On an `Option` field, it is `None`.
    This includes a blank text. A text column argument (`args(..)`) is different: a blank value is the empty string, unless the column is `required`.
    `Vec`, maps and other integer types are compile errors.
  - **Enums.** `#[derive(InputEnum)]` on a fieldless enum makes it a field type. The wire name of a variant is its name in `snake_case`. The derive adds `as_str()` and `Display`, both the wire name.
    Write `#[rush(rename = "very-high")]` on a variant to set another name. The cast is case-sensitive.
    An unknown name is a `422` with the message of `one_of` (`must be one of: ..`).
    The names are the `one_of` rule of the field. So JSON Schema and MCP list them as `enum`, and the derived form and the admin render a `<select>`.
    `one_of` on an enum field is a compile error, because the type already has the choices. A variant that carries data is a compile error too.
  - **Names.** An input field must not have the name of a column of the resource. That is a compile error: write `args(Post::COLUMN)` to write a column. `id`, `ids` and names that start with `_` are reserved.
  - **Struct hook.** `#[rush(validate = path)]` on the struct takes `fn(Changeset<Model>) -> Changeset<Model>`. It runs after the field rules. Use it for rules over several fields.
  - **Secrets.** A `Secret` field holds a password or a token. `Debug` prints `[secret]`. The type has no `Serialize`, `Display` or `Clone`, and it zeroizes on drop.
    No 422 body, re-rendered form, change notice or log line holds the value. Read it with `input.password.expose()` or `ctx.secret("password")`.
    JSON Schema marks it `writeOnly` with `format: password`, and the derived form renders `type="password"`.
    A `Secret` on an action with the `mcp` edge is a compile error. Write `edges(html, json)`.
    Each edge zeroes the secret values in the params that it holds when the run ends, on success and on error.
    `ActionSpec::scrub_secrets(&mut params)` does the same for a map that you own.
    The JSON edge also tries to zero its request body. This rarely works behind a real server, because a single-frame body is usually a slice of the shared read buffer of hyper. Only a uniquely owned buffer is zeroed.
    Copies remain in the bytes that a proxy, the server or a body parser kept, and in the shared body buffer.
  - **Callers in Rust.** `run_with(ACTION, id, &input)` takes the input struct itself.
    The handle of an action with an input is an `ActionRef<Task, Snooze>`, so another type, or an action with no input, does not compile.
    `run_many_with` and `run_collection_with` take the same value, and `Repo` and `ActorRepo` both have all three.
    The value goes through the same engine as a request: the cast, the `#[rush(..)]` rules, the hook, `prepare`, the policies and one transaction.
    A bad value is a `422`. A blank text counts as missing, as on the wire: `None` for an `Option`, else a `422`.
    The call zeroes its own copies of a `Secret` when it ends, also when you drop the future. Your `Secret` value zeroes when you drop it.
    `run_with_args(ACTION, id, &params)` stays for the string params of the wire (the edges use it).
    An action that has both `args(..)` and an input takes `run_with_args`.
  - **`prepare`.** `PrepareContext::input::<T>()` and `PrepareContext::secret(name)` read the same cast value, before the transaction opens.
- **Collection actions.** A `#[action]` with no receiver creates one row (`fn draft() -> Result<Changeset<Self>>`; async takes `ctx: &ActionContext`).
  The changeset runs through the same create path as `create` (guards, per-field rules, hook, owner stamp, create policy), in one transaction.
  It runs after the own `fn(&Actor) -> Access` policy of the action.

  Its `ACTION_*` const is a `CollectionActionRef`. To use it:
  - Run it with `repo.as_actor(actor).run_collection(Post::ACTION_DRAFT)` or `run_collection_with_args`.
  - Ask `may_run_collection`.
  - For a nested resource, use `as_actor(a).under::<Post>(id).run_collection(..)`.

  The return type picks the result. Today only `Changeset` is possible, and it creates one row.
  In the body, `ctx.actor()` is the caller, and the reads of `ctx.tx()` are scoped to it.
  `ctx.unscoped_tx()` is wider than in a member action. In a member action, the engine authorized one row first. Here it authorized none.

  So the code of the body is trusted for what it reads or writes through it.

  The `#[policy(create)]` rule judges the inserted row after the body ran.
  A refusal rolls back the writes of the body in the transaction. It does not roll back effects outside it (an email, an HTTP call).
  `new`, `edit`, `schema` and `live` are reserved action names.

  **The parent of a nested action.** `ctx.parent_id::<Order>()` is the key of the parent that the run is narrowed to (0.30).
  Every edge sets it: the derived pages, the JSON nested mount, the MCP tools and `under::<Order>(id).run_collection(..)`.
  The parent was read under the scope of the actor first, so the key names a row that the actor may see.
  A member action gets the parent of its row. A run with no parent, or under another parent type than the one you ask for, is a `500` that names both.
  In an action on the parent itself, the parent is `self`: use `ctx.tx().await.under::<Order>(self.id).await?.create_with(..)` to add a child as the actor (0.33). See "Add a child row in an action" in the [actors chapter](https://github.com/onrush-rs/onrush/blob/main/docs/src/authorization-actors.md).

  **Server-set values on a create.** The derived `create` casts the form and writes nothing else, and it has no hook for a `put`.
  To derive a column from another row at create time (a price snapshot, a running total), write a collection action instead:
  - Declare the writable fields it takes with `#[action(args(..))]`.
  - Read what you need through `ctx.tx()` (scoped) or `ctx.parent_id`.
  - `put` the result in the returned changeset.

  The action creates the row through the create path, so the rules, the hook and the policies still apply.
  List it in `routes!` (`actions collection add_line;`) for a form on the index.
  To stop a client from creating a row without it, narrow the plain create with `#[rush(operations(list, show, update, destroy))]`.
  The `validate` hook is for rules on the row. It cannot read the database. `extend_context` only adds keys to a page.

  JSON and HTML answer `POST {base}/{name}` (JSON: `201` with `Location`). MCP gets a tool with no `id`.
- **Bulk over selected ids: `run_many`.**
  `repo.as_actor(actor).run_many(Post::ACTION_PUBLISH, &ids)` runs a **member** action over the ids in **one** transaction, all or nothing.
  It returns the updated records in input order.
  Also available: `run_many_with_args`, `may_run_many`, the same calls on `Repo` for a trusted run, and on an `under::<P>(id)` handle for a child.

  Each distinct id goes through the member engine that a single `run` uses.
  It has its own row lock and its own authorization:
  - hidden or missing: `404`
  - readable but refused by a write policy: `403`
  - invalid: `422`, with a `_base` message that names the id

  The first failure rolls back every id.
  The engine removes duplicate ids. An empty list is `Ok(vec![])`.
  More than `onrush_orm::RUN_MANY_MAX` (100) ids is a `400` before any work.
  It takes the `ActionRef` of a member action. The handle of a collection action does not type-check (by name, as the edges dispatch, it is a `400`).

  The ORM needs no declaration.
  The **edges** are opt-in for each action with `#[action(many)]`, beside `args(..)` and `edges(..)`.
  `many` is a compile error on a collection action. It is also a compile error when another action has the name `{name}_many`, because that would be the same MCP tool.
  The edges are:
  - JSON `POST {base}/{name}` with `{"ids": [..], ..args}`
  - MCP tool `{resource}_{name}_many`
  - the checkboxes and bulk button of the derived index page (list the action as `actions many {name}` in `routes!`)
- **Edges.** `#[action(edges(json, mcp))]` limits the edges that project an action. The default is every edge.
  The names are `html`, `json` and `mcp`. An unknown or repeated name, or an empty `edges()`, is a compile error.
  `edges(none)` is the one spelling for "no edge". Only Rust code runs the action (`run`, `run_many`, `run_collection`).
  No JSON route, OpenAPI operation, MCP tool, derived button or admin form exists for it, and `/schema` leaves it out.
  `none` beside another edge, or with `many`, is a compile error. Listing the action in `routes!` is also a compile error.
  `html` gates the derived HTML surface: `derived Post { actions publish; }` of `routes!` mounts only an action whose edges include it (a compile error otherwise).

- **Availability and flash text.** `#[action(available = Self::is_open)]` names a `fn(&Self) -> bool`.
  The derived show page hides the button of the action when it says `false`. It is a hint for those pages only.
  The engine, the policies, JSON, MCP and Rust callers never read it, so the body of the action checks the state.
  A collection action has no row, so `available` on it is a compile error.
  `#[action(done = "Order closed.")]` sets the flash text of a successful run on those pages. The default is `Done: close.`.

- **Prepare.** `#[action(prepare = hash_it)]` names an `async fn(&PrepareContext) -> Result<T>`.
  The engine runs it **before** it opens the transaction, so slow work holds no lock and no pooled connection.
  The body reads the value with `ctx.prepared::<T>()?`. The action must be `async`.
  - `PrepareContext` has `actor()`, `id()` (`None` for a collection action), `arg(F)`, `required_arg(F)` and `repo()`. The repo is read-only and scoped to the actor. It has no transaction.
  - The engine authorizes the call **before** `prepare`, with the rule of the run. A hidden row is a `404` and a refused row is a `403`. So a refused caller cannot make `prepare` do slow work.
  - `prepare` runs before the engine locks the row. The transaction authorizes again on the locked row. Treat what `prepare` reads as a hint. The body decides.
  - For a `#[rush(parent)]` child that you run through `under`, `repo()` reads under that parent.
  - A missing or mistyped value is a `500` that names the action and both types. The compiler does not check `T`.
  - An error from `prepare`, such as a `422`, ends the call before any write.
  - `run_many` authorizes every id first. Then it runs `prepare` once for each distinct id, in id order, before the transaction. A collection action runs it once, after its create pre-check.

  `ActionSpec::typed` and `ActionSpec::edges` carry both (`ActionSpec` stays `Copy` and `const`-built).
- **Limits, by design.**
  - One `#[onrush::actions]` block for each resource.
  - A collection action only creates one row (its return type is `Result<Changeset<Self>>`).
  - An action name must not collide with any of these names:
    - an inherent method of Toasty (`create`, `update`, `delete`, `all`, `filter`, `get_by_*`, …)
    - a built-in CRUD name
    - a relation
    - the handle of a field
    - a route segment of the own pages of the resource (`new`, `edit`, `schema`, `live`)
  - Each violation is a compile error that says what to rename.

### Edges: JSON and MCP

One declaration feeds every edge, and one policy decides in the data layer.

The JSON API (`JsonApi::resource`) mounts each typed action as `POST {base}/{id}/{action}`:

- The body is a JSON object of the declared arguments. The API drops undeclared keys.
- The response is the updated record, in the same shape as `show`.
- A hidden or missing row is a `404`.
- A readable row that the policy refuses is a `403`.
- A bad argument is a `422` with the error envelope of `update`.

The MCP edge (`Mcp::resource`) advertises a tool `{resource}_{action}`.
The tool takes `id` and the arguments.
`destructiveHint` comes from `mutating` of the action, and `idempotentHint` is `false`.

OpenAPI, the `inputSchema` of the tool and `/schema` list the arguments from the same field specs that create and update use.
So `format`, `enum` and `maxLength` carry over.
An argument is required unless its column is nullable.

Both edges check an installed edge `Policy` first (asked for `Action::Custom(name)`).
If there is none, the data layer decides for an actor-aware or policy resource.
A resource without an actor column stays deny-by-default.
See the [JSON API](https://github.com/onrush-rs/onrush/blob/main/docs/src/json-api.md#typed-actions) and [AI / MCP](https://github.com/onrush-rs/onrush/blob/main/docs/src/ai-mcp.md#typed-actions-as-mcp-tools) chapters.

## Policies

You declare who may do what next to the actions, in the same `#[onrush::actions]` block.
The data layer decides it. HTML, JSON, MCP and a job get the same answer.

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Post {
    #[rush(required)] title: String,
    #[rush(readonly)] published: bool,
    #[rush(actor)] author_id: i64,
}

#[onrush::actions]
impl Post {
    /// Readers see published posts; authors also see their drafts. A read policy that
    /// forgot `owned_by` would hide an author's own drafts from them.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Post> {
        Filter::owned_by(actor).or(Post::PUBLISHED.eq(true))
    }

    /// Only the author, and only while it is a draft: checked inside the write's transaction.
    #[policy(update)]
    fn editable(actor: &Actor) -> Filter<Post> {
        Filter::owned_by(actor).and(Post::PUBLISHED.eq(false))
    }

    /// A record-level rule, for what a SQL filter cannot say.
    #[policy(destroy)]
    fn removable(actor: &Actor, post: &Post) -> Access {
        if actor.user_any_id() == Some(post.author_id.into()) { Access::allow() } else { Access::deny() }
    }

    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::PUBLISHED, true))
    }
}

# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let params = |t: &str| std::collections::BTreeMap::from([("title".to_string(), t.to_string())]);
let (ann, bob) = (repo.as_actor(Actor::user(1)), repo.as_actor(Actor::user(2)));
let draft = ann.create::<Post>(&params("draft")).await?;

assert_eq!(bob.list::<Post>().await?.len(), 0);                       // the read filter hides it
assert_eq!(bob.fetch_or_404::<Post>(draft.id).await.unwrap_err().status_code(), 404);
let draft = ann.run(Post::ACTION_PUBLISH, draft.id).await?;           // no action policy: the update rule
assert_eq!(bob.list::<Post>().await?.len(), 1);                       // now readable ...
// ... so a write it may not make is a 403, not a 404
assert_eq!(bob.destroy::<Post>(draft.id).await.unwrap_err().status_code(), 403);
assert_eq!(ann.update::<Post>(draft.id, &params("x")).await.unwrap_err().status_code(), 403); // published: no longer editable
# Ok(())
# })
# }
```

- **Operations.** `#[policy(read)]`, `#[policy(create)]`, `#[policy(update)]`, `#[policy(destroy)]` and `#[policy(action = publish)]` (a declared action).
  Each operation has at most one policy.
  An unknown operation, a duplicate, and an action that the resource does not declare are compile errors.
- **Read** is always a filter, `fn(&Actor) -> Filter<Post>`, because it scopes lists, counts and pages in SQL.
  The engine ANDs it into every actor-scoped read (`list`, `count`, `fetch`, `find_by`, `query`, the aggregates, and the record that an update, destroy or action loads).
  No `.filter`, `.with_trashed()` or aggregate can drop it.
  A hidden row is a `404` (`Ok(false)`, `None`).
- **Write** policies take one of three shapes. The signature tells them apart.
  - `fn(&Actor) -> Filter<Post>` is checked **against the stored row, inside the transaction of the write, on the row that the engine already locked**.
    So a concurrent change cannot enter between the check and the write.
  - `fn(&Actor, &Post) -> Access` is the escape hatch for a record-level rule (`Access::allow()`, `deny()` for a `403`, `deny_with("reason")` for a `403` with a public reason, `deny_with_key(MessageKey::new("key", "reason"))` for a reason that a locale can translate, `deny_as_not_found()` for a `404`).
  - `fn(&Actor, &Comment, &Post) -> Access` is the same, on a `#[rush(parent)]` child, with the parent row. The engine locks the parent in the transaction of the write, so "no comment on a closed post" is one rule. See [A policy that reads the parent](https://github.com/onrush-rs/onrush/blob/main/docs/src/authorization-actors.md#a-policy-that-reads-the-parent).

  The engine checks a **create** policy against the *inserted* row, inside the transaction of the insert. It rolls the insert back on a miss.
  A bulk write (`query().update_all` / `destroy_all`) carries a filter policy as an extra `WHERE`.
  An `Access` policy cannot go down to SQL, so a bulk write over it is refused.
- **403 or 404.** A row that the actor cannot *read* is always `404`.
  A row that the actor can read, but a write policy refuses, is `403`.
  The actor already knows that the row exists, and "you may not edit this" is the useful answer.
  Use `Access::deny_as_not_found()` where even that must not be told.
- **Defaults.** A resource with `#[rush(actor)]` and no policy keeps the owner rule exactly.
  A declared policy **replaces** the default for its operation. A read policy that forgets the owner widens access.
  To compose with the owner rule in one call, use `Filter::owned_by(actor)` (`System` → `Filter::always()`, anonymous → `Filter::never()`).
  `Filter::is_actor(actor)` is the rule "the row is the actor". It matches `id = <the actor's id>` and needs no owner column.
  `System` gives `always()`. Anonymous gives `never()`. A user id of the other kind than the key gives `never()`.
  An action without a policy of its own takes the `update` rule.

  A resource with policies, but no owner column and no policy for an operation, refuses that operation.
  `Actor::System` is not subject to policies.
- **Precedence.** The order is: a declared `#[policy]`, then the derived owner default.
  The edge `Policy` that JSON and MCP take is a coarse gate. When it is installed, it is checked *before* all of these, never instead of them.
  A resource with policies needs none, like an actor-aware one.
- **Pre-image only.** The engine checks a write policy on the row as stored *before* the write. It never checks again on the row as written.
  An update or action can change a column that the policy reads.
  Then it can move the row out of the scope of the actor, or into the scope of another actor.
  Keep such columns `readonly`, or check the post-image in a validation hook.
  (A create policy is checked on the inserted row.)
- **In an action.** `ctx.tx()` is the transaction of the action, scoped to the actor (`fetch`, `list`, `count`, `find_by`, `query` with its bulk writes, `create_with`, `update_with` and `update_with_version` for a child through `under`).
  `ctx.unscoped_tx()` is the trusted one: `ctx.unscoped_tx().await.query::<OrderLine>().filter(..)` is a filtered query on the same transaction.
- **Limits.** `preload` and relation predicates over a resource with policies stay refused on a scoped query.
  The related rows would not carry their own read policy.
  Fetch them through `as_actor` instead.
  `Filter::always()` and `Filter::never()` are explicit. An empty `any_of([])` is still an error.

### Doc comments are public descriptions

The schema publishes the first paragraph of a `///` comment on the struct and on a writable or queryable field as its `description`.
The paragraph ends at the first blank line (the rustdoc summary convention).
The description reaches the JSON `/schema` endpoint, the OpenAPI document, and the descriptions and input schemas of MCP tools.
Those edges are public (the `/schema` endpoints are not gated).
So **audit the `///` on your resource structs and fields before you upgrade, and use plain `//` for maintainer notes.**

The schema does not publish docs on `private`, relation, `skip`, soft-delete and attachment fields (they are not schema fields).

There are two opt-outs:

- `#[doc(hidden)]` on one struct or field keeps its doc as a source comment.
- The struct-level `#[rush(describe = false)]` suppresses the description of the struct and of every field.

```rust
use onrush::prelude::*;

/// A short note shown to API readers.
///
/// Everything after the blank line stays in the source: it is not published.
#[onrush::resource]
struct Note {
    #[key] #[auto] id: Uuid,
    /// The note text.
    body: String,
    #[doc(hidden)]
    /// Maintainer note: never published.
    scratch: String,
}

#[onrush::resource]
#[rush(describe = false)]
struct Draft {
    #[key] #[auto] id: Uuid,
    /// Not published either.
    body: String,
}

let schema = <Note as Resource>::resource_schema();
assert_eq!(schema.description, Some("A short note shown to API readers."));
assert_eq!(schema.field_description("body"), Some("The note text."));
assert_eq!(schema.field_description("scratch"), None);
assert_eq!(<Draft as Resource>::resource_schema().field_description("body"), None);
```

### Toasty attributes (read by the derive)

`#[derive(Resource)]` also reads these attributes of Toasty. You declare them once, to Toasty:

| Attribute | Effect on the resource |
|---|---|
| `#[key]` | Marks the primary key. It is not in the writable set |
| `#[auto]` | Auto-increment column |
| `#[index]` or `#[index(a, b)]` | Index a field or an ordered group of fields for lookups. See [Choosing indexes](https://github.com/onrush-rs/onrush/blob/main/docs/src/indexes.md) |
| `#[unique]` | Becomes an `IdentitySpec`. Enables `repo.find_by(T::FIELD, value)` |
| `#[belongs_to(key = fk)]` | Becomes a `RelationshipSpec` with `kind: BelongsTo` (the FK is recorded). It is not part of scalar writes. It gets a typed `RelationRef` const (`Comment::POST`) for `.preload(...)` |
| `#[has_many]` | Becomes a `RelationshipSpec` with `kind: HasMany`. It is not part of scalar writes. It gets a `RelationRef` const (`Post::COMMENTS`). It also gives the **destroy** of the parent its defined (cascade or nullify) semantics |
| `#[has_one]` | Becomes a `RelationshipSpec` with `kind: HasOne`. It is not part of scalar writes. It gets a `RelationRef` const |

A model with no `#[key]` field is a compile error.

Relationships have their own chapter: [Relationships](https://github.com/onrush-rs/onrush/blob/main/docs/src/relationships.md).
It describes these topics:

- how to declare both sides (relation fields are the prelude aliases `HasMany<T>`, `BelongsTo<T>` and `HasOne<T>` of `toasty::Deferred<…>`)
- the `rush gen resource … parent:references` generator
- the loading patterns (`preload` or the FK filter, and the N+1 problem)
- what destroy does to children

## The `Repo` CRUD surface

All operations go through `Repo`, the single doorway to the database:

```rust,no_run
// Shown `no_run`, not because `register_all()` itself is in question, but because
// of what it *means* here: it registers every `#[derive(Resource)]` model
// that `inventory::submit!` registered anywhere in the process. In the
// merged-doctest binary of this crate, this includes every other `Post`/`Comment`/… that
// the *other* examples on this page declare. Running it for real would try to build a
// schema from all of them at once, and it would collide on table names. This is a property of
// doctest merging, not of `register_all()` in a real application binary (which
// only has your own models).
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
# }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
// Register every #[derive(Resource)] model declared in the binary.
// The model declaration is the single source of truth. You forget nothing in main():
let repo = Repo::builder()
    .register_all()
    .connect("sqlite::memory:")
    .await?;
repo.sync_schema().await?;   // create tables from registered models + schema self-check
# Ok(())
# })
# }
```

`register::<Post>()` still works for one model. It also works with `register_all()`, when a binary needs only a subset.
Suppose you call a repo method on a model that you did not register.
It fails with a **named** internal error (`` `Post` is not registered with this Repo — add `.register::<Post>()` … ``).
Without this, you would get a deep Toasty panic.

### Schema sync and the self-check

`sync_schema()` creates tables for registered models (you need no migration files in development).
Then it **verifies the live schema for each table**.
Every declared table, column and index must exist. Otherwise boot fails with a named error that tells you what to do. Examples:

- "table `posts` is missing …"
- "table `posts` lacks column `subtitle` — the model changed after the table was created; adopt migrations (`rush db baseline --catch-up`) or delete the dev database"
- "table `posts` lacks the unique index …"

It also compares **column types** where a mismatch would crash the driver:

- The model stores a column as a `Uuid` or bytes (BLOB, native `uuid`), but the database has an integer. The reverse case also applies. Typically `id: i64` was switched to `Uuid`, or a foreign key to such a key.
- A `Uuid` column has a live type of a different class (PostgreSQL `uuid` vs `bytea` vs text; SQLite `BLOB` vs text).

In these cases, boot fails with "column `posts.id` is declared as a BLOB/uuid … but is an integer … Recreate the table". Without this check, the first request would panic.

`sync_schema()` is idempotent and safe on every boot.
It creates *each* missing table separately, parents before children.
So if you register a second resource against a database that already has tables, it works on the next boot.
Each `#[belongs_to]` gets a `FOREIGN KEY` in the `CREATE TABLE` of its child (`ON DELETE NO ACTION`, or `SET NULL` for a nullable key; see [Relationships](https://github.com/onrush-rs/onrush/blob/main/docs/src/relationships.md#the-database-keeps-the-keys)).
A table from an older onrush has none. The boot logs a warning for each missing key and goes on. `rush db diff` plans the keys.

`repo.check_schema()` runs the same probe on its own. Use it for apps that connect to a database that migrations manage, and that do not sync on purpose.
The probe reads only catalog tables (`sqlite_master`/`pragma_table_info` on SQLite, `information_schema` on PostgreSQL). It skips other backends as well as it can.

When a database holds data that you cannot recreate, switch from `sync_schema` to **managed migrations**.
They also come from the models, like Ash: `rush db baseline` writes the first `migrations/*.sql` file, and later `rush db diff` writes a file that you can review, from the difference between the model and the catalog.
`rush db migrate` applies and records it.
`sync_schema` refuses a database that `schema_migrations` manages, so the two modes never fight.
See the [Migrations](https://github.com/onrush-rs/onrush/blob/main/docs/src/migrations.md) chapter.

### CRUD methods

The standard verbs are `create`, `fetch`, `list`, `update` and `destroy`. They match the `Controller` trait one to one:

| Method | Description |
|---|---|
| `repo.create::<Post>(&params)` | Run the changeset, insert, return the record |
| `repo.create_with::<Post>(changeset)` | The same, but from a pre-built `Changeset` |
| `repo.fetch::<Post>(id)` | Fetch by primary key. Returns `Option<Post>` |
| `repo.fetch_or_404::<Post>(id)` | Fetch by primary key, or fail with `Error::NotFound` (the error names the resource) |
| `repo.list::<Post>()` | List all records (for filters, ordering or pagination, use `query`) |
| `repo.query::<Post>()` | The scoped query builder (next section) |
| `repo.find_by(Post::SLUG, &slug)` | Find one record by a `#[unique]` field (returns `Option<Post>`) |
| `repo.update::<Post>(id, &params)` | Update from params. It is **partial**: fields that are absent from `params` keep their current values (see below) |
| `repo.update_with::<Post>(id, changeset)` | Update from a pre-built `Changeset`, with the same partial semantics |
| `repo.destroy::<Post>(id)` | Delete. Returns `bool` (`true` if a row was removed). On a soft-delete model, it *hides* the row instead. See [Soft deletes](#soft-deletes) |
| `repo.count::<Post>()` | Count all records (for a filtered count, use `query(…).count()`) |
| `repo.restore::<Post>(id)` | Clear a soft-delete marker (show the row again). Returns `Result<bool>`. See [Soft deletes](#soft-deletes) |
| `repo.purge::<Post>(id)` | Hard `DELETE` (bypasses soft delete). Returns `Result<bool>`. Works on any model |

**Partial updates are first-class** (like the update semantics of Ecto).
`update` and `update_with` (and the actor-scoped `update`) touch only the fields that are present in the params or changes.
A `required` field that is *completely absent* keeps its current database value. It does not fail with "can't be blank".
So a PATCH-style body that sends only `{title}` succeeds on a model whose `body` is also required.

A field that you *explicitly submit blank* (`""` or whitespace) still fails validation. An update cannot blank out a required column.
Every other declared validation applies to the fields that arrive.
An update whose params carry no changes at all is a `422` validation error with a form-wide base message ("no changes to apply"). A typed action that finds nothing to do is different: it returns `Changeset::unchanged()` (see [Typed actions](#typed-actions)).
It is the same `Error::Validation` that every other changeset failure produces, so the form re-render arm covers it too.

Note this limit.
The engine relaxes only requiredness that you declare through `#[rush(required)]` or `validate_required`.
You can write a presence rule by hand with `add_error` or `validate_with` in a changeset that you build. The framework cannot interpret that custom message.
So it stays strict on updates.
To get partial-update semantics, declare requiredness through the attribute.

Two guard rails on the write path:

- **Unknown changeset keys are a loud error.** A `Changeset::put` or `cast` key that does not match a writable column makes `create` or `update` fail.
  The internal error names the key and the writable set.
  The old behavior was to drop the value without an error. That caused silent data loss on a typo.
- **Actor-owned resources refuse a trusted create without an owner.** The resource has `#[rush(actor)]`, and the owner column is not in the changes.
  Then `repo.create` fails with a clear `400`.
  The error tells you to go through `repo.as_actor(actor)` (which stamps the owner) or to set the column with `create_with`.
  Without this, you would get an unclear NOT NULL 500.

### `find_by` constraints

On a plain handle, `find_by` requires a **`#[unique]` scalar field** (`String`, `i64`, `f64`, `bool`, `Uuid`, also through type aliases).
Toasty generates the typed lookup. onrush exposes it only where the generated query exists and at most one row is returned.

A parent can supply one half of a unique key.
For example, declare `#[unique(board_id, day)]` on `Report` and `#[rush(parent)]` on its `board_id`.
Then `let board = repo.as_actor(actor).under::<Board>(id).await?;` lets you use
`board.find_by(Report::DAY, "Monday").await?` and the same lookup inside `board.transaction(...)`.
The query includes the parent key and the read policy. A report for Monday on another board cannot match.
The pair can be declared in either order. The second column must be publicly queryable, without an owner or `read_if` rule.
A plain `repo.find_by(Report::DAY, ...)` still requires a globally unique day.

`repo.find_by(Post::SLUG, value)` is typed. The handle names the model, so the call returns `Option<Post>` with no turbofish.
The value must convert into the type of the column (`impl Into<T>`). For an `Option` column, it is the inner type, and the lookup never matches `NULL`.
So a handle of another model, or an integer for a text column, is a compile error.

`repo.find_by_column::<Post>("slug", "hello-world")` takes a column name and a text value. Use it only for a name that is known at run time, such as `U::IDENTITY_FIELD` in generic code.
The text is parsed as the type of the column. Text that cannot be that type (`"x"` for an `i64` or a `Uuid` column) matches nothing (`Ok(None)`).

If you name a field that is not unique or does not exist, you get an **internal** error.
This is a programmer mistake. The hint goes to the logs, never to a client.
The type of a handle does not say whether its column is unique, so the call compiles and fails when it runs (a test that reaches it finds it).
The text names the column and lists the unique columns of the model.
For a column that is not unique, it shows the query that works: `repo.query::<Shop>().filter(Shop::NAME.eq(..)).first()`.
Add `#[unique]` to the field when it must hold one row for each value.
For a name that is not a column (`find_by_column`), it lists the columns.
For the owner column, it names the scoped query.

`find_by` excludes the owner column of an actor-aware resource, even if it is `#[unique]`. `find_by` is unscoped, so it would read across owners.

## The query builder: `repo.query::<Post>()`

The query builder is the middle ground between `list` (everything) and `find_by` (one unique column).
Toasty compiles everything to SQL, and it is **pushed down to the database**.
There is no in-memory fallback on purpose, so nothing degrades to a full-table scan without a warning.

The query-builder examples in this section share the schema below: a `Post` with a `has_many` to `Comment`:

```rust
# use onrush::prelude::*;
#[onrush::resource]
struct Post {
    #[key] #[auto] id: Uuid,
    #[rush(required, max_length = 140)] title: String,
    #[rush(min_length = 1)] subtitle: Option<String>,
    published: bool,
    views: i64,
    #[has_many]
    comments: HasMany<Comment>,
}

#[onrush::resource]
struct Comment {
    #[key] #[auto] id: Uuid,
    #[rush(required)] body: String,
    #[index] post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
}
```

Basic filtering, ordering, and the terminal methods:

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(min_length = 1)] subtitle: Option<String>,
#     published: bool,
#     views: i64,
# }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
let page: Vec<Post> = repo
    .query::<Post>()
    .filter(Post::PUBLISHED.eq(true))   // AND-combined by chaining .filter(...)
    .filter(Post::VIEWS.gt(10))
    .order_by(Post::ID, SortDir::Desc)  // chain for tie-breakers
    .limit(20)
    .offset(20)                          // offset REQUIRES limit (a Toasty constraint)
    .all()
    .await?;

let first: Option<Post> = repo.query::<Post>()
    .filter(Post::TITLE.like("Hello%"))
    .order_by(Post::ID, SortDir::Asc)
    .first()                             // forces LIMIT 1
    .await?;

let n: u64 = repo.query::<Post>()
    .filter(Post::PUBLISHED.eq(false))
    .count()                             // counts every match; order/limit/offset ignored
    .await?;
# let _ = (page, first, n);
# Ok(())
# })
# }
```

You can combine OR, IN and NULL tests. They go to SQL:

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[rush(min_length = 1)] subtitle: Option<String>,
#     published: bool,
#     views: i64,
# }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
let hits: Vec<Post> = repo.query::<Post>()
    .filter(Post::TITLE.like("rust%").or(Post::VIEWS.gt(1_000)))
    .filter(Post::SUBTITLE.is_not_null())
    .all()
    .await?;
let listed = repo.query::<Post>()
    .filter(Post::TITLE.is_in(["Alpha", "Beta"]))   // empty list matches nothing
    .count()
    .await?;
// OR/AND over a list that you build at run time:
let any = repo.query::<Post>()
    .filter(any_of([all_of([Post::PUBLISHED.eq(true), Post::VIEWS.ge(75)]),
                    Post::SUBTITLE.is_null()]))
    .all()
    .await?;
# let _ = (hits, listed, any);
# Ok(())
# })
# }
```

These handles match text on `String` and `Option<String>` columns:

| Handle | Matches | Wildcards in your argument |
|---|---|---|
| `like(p)` | `LIKE p` | live (`%`, `_`). No `ESCAPE` clause |
| `ilike(p)` | `ILIKE p` | live |
| `contains(s)` / `starts_with(s)` / `ends_with(s)` | the text literally | escaped (`\`, `%` and `_` in `s` match themselves) |
| `icontains(s)` | `contains`, case-insensitive | escaped |

The literal forms go through `onrush_orm::escape_like` and render `LIKE … ESCAPE '\'`.
So `contains("50%")` finds only a literal `50%`, and `starts_with("a_b")` does not match `axb`.

The backend decides case folding.
PostgreSQL `ILIKE` folds case by the collation of the column. It folds Unicode under the usual `*.UTF-8` collations, and ASCII only under `C`.
**SQLite has no `ILIKE`.** `ilike` and `icontains` run as `LIKE`, which folds **ASCII only**.
So `icontains("żółw")` does not match `"ŻÓŁW"` there.

Raw `like` is case-insensitive for ASCII on SQLite, and case-sensitive on PostgreSQL.
The same rules hold for `sum`, `min`, `max` and bulk writes, because they render the same operators in raw SQL.

`FilterOp` is `#[non_exhaustive]`. A `match` over it outside onrush needs a `_` arm.

Relation predicates filter the *parent* by conditions on its `has_many` children. They go to SQL as a subquery.
See [Relationships](https://github.com/onrush-rs/onrush/blob/main/docs/src/relationships.md) for the full story:

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     published: bool,
#     #[has_many]
#     comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] body: String,
#     #[index] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)]
#     post: BelongsTo<Post>,
# }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().register::<Comment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
// Eager-load a declared relation in the same query (no N+1). See Relationships:
let posts = repo.query::<Post>().preload(Post::COMMENTS).all().await?;

// Relation predicates: filter the PARENT by conditions on its has_many children:
let flagged = repo.query::<Post>()
    .filter(Post::COMMENTS.any(Comment::BODY.like("%spam%")))   // ≥ 1 matching child
    .all()
    .await?;
let clean = repo.query::<Post>()
    .filter(Post::COMMENTS.none(Comment::BODY.like("%spam%")))  // no matching child
    .count()
    .await?;
# let _ = (posts, flagged, clean);
# Ok(())
# })
# }
```

Typed aggregates run over the filtered rows. They use the same filters and the same type checks:

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     published: bool,
#     views: i64,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] body: String,
#     #[index] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)]
#     post: BelongsTo<Post>,
# }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().register::<Comment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
let total:  Option<i64> = repo.query::<Post>().filter(Post::PUBLISHED.eq(true)).sum(Post::VIEWS).await?;
let mean:   Option<f64> = repo.query::<Post>().avg(Post::VIEWS).await?;   // AVG of ints is fractional
let peak:   Option<i64> = repo.query::<Post>().max(Post::VIEWS).await?;
let per_post: Vec<(Uuid, u64)> = repo.query::<Comment>().group_count(Comment::POST_ID).await?;
// Views per `published` value: one `GROUP BY` query, keys ascending.
let views_by_state: Vec<(bool, Option<i64>)> = repo.query::<Post>().group_sum(Post::PUBLISHED, Post::VIEWS).await?;
# let _ = (total, mean, peak, per_post, views_by_state);
# Ok(())
# })
# }
```

**Supported.** The `FieldRef` handles enforce op and type compatibility at compile time:

- `eq` / `ne` on every scalar field.
- `gt` / `ge` / `lt` / `le` on numeric fields (`i64`/`f64`, and their `Option`s).
- `like` on text fields (`String`/`Option<String>`). You supply the `%` and `_` wildcards. Case sensitivity is the own `LIKE` behavior of the backend.
- `is_in(values)` (SQL `IN`) on every scalar field, typed like `eq`. 0.23 removed the 0.21 spelling `in_`.
  An **empty** list matches nothing, as in SQL.
  The builder folds it to a constant. Toasty 0.7 could not execute a constant-`false` filter. Toasty 0.12 can, but the fold stays.
  So a query whose filters reduce to `false` gets a match-nothing answer without a database round trip.
- `is_not_in(values)` (SQL `NOT IN`), typed like `is_in`.
  An **empty** list matches **everything**. It is the complement of `is_in([])`, and the builder folds it without a round trip.
  As the whole child filter of a relation predicate (`.any(…)`/`.none(…)`), it is an error. An "always true" subquery filter cannot be executed.

  The three-valued logic of SQL applies on `Option` columns: `NOT IN` does *not* match a `NULL` value (`NULL NOT IN ('a')` is unknown).

  To include those rows, add `.or(Field.is_null())`.
  **Footgun with bulk writes:** `filter(X.is_not_in(keep)).destroy_all()` with an empty `keep` matches every row and destroys every row. Guard the list.
- `is_null()` / `is_not_null()` on **nullable (`Option`-typed) fields only**. On a non-nullable column, the method does not exist (compile error).
- **Combining.**
  - Chained `.filter(…)` calls are AND-combined.
  - `a.or(b)` and `a.and(b)` chain two filters.
  - `any_of([...])` and `all_of([...])` combine a list. An **empty** combinator is an explicit error at execution, because an empty `OR` has no defined rows.
  - Groups nest freely: `any_of([a.and(b), c])` is `(a AND b) OR c`.
- **Relation predicates** on `has_many` relations.
  `Post::COMMENTS.any(child_filter)` matches parents with at least one child that satisfies the filter.
  `.none(child_filter)` matches parents with none (true for a parent with no children).
  The child filter is typed against the **child** model. `Post::COMMENTS.any(Post::TITLE.eq(…))` does not compile.

  It combines and nests like any other filter, including predicates on the own relations of the child.
  Both `has_many` and `many_to_many` handles have these methods. See the [join resource example](https://github.com/onrush-rs/onrush/blob/main/examples/blog/examples/post_tags.rs) for `attach`, `detach` and `sync`.
  `.any()` on a `belongs_to` is a compile error. Filter on the FK column instead.
  See [Relationships](https://github.com/onrush-rs/onrush/blob/main/docs/src/relationships.md#filtering-parents-by-their-children) for the SQL shape and the nullable-FK case.
- `preload(Model::RELATION)` loads a declared relation in the same query execution.
  See [Relationships](https://github.com/onrush-rs/onrush/blob/main/docs/src/relationships.md) for the loading patterns and the `Deferred` contract.
- `order_by(field, SortDir::Asc|Desc)`, chained for tie-breakers.
- `limit(n)` / `offset(n)`. Toasty gives one limit: `OFFSET` cannot be expressed without `LIMIT`.
  So `.offset(n)` without `.limit(m)` is an explicit error at execution. It is never a silent scan.
- Terminal methods: `all()`, `first()` (forces `LIMIT 1`; combine it with `order_by` to make "first" deterministic), `count()`, and the typed aggregates below.

**Typed aggregates.** `sum`, `avg`, `min`, `max`, `group_count` and the grouped `group_sum`, `group_avg`, `group_min` and `group_max` aggregate over exactly the rows that the filters match, in the database.
The typed statement layer of Toasty 0.12 expresses no aggregate beyond `COUNT`.
So these run as **SQL that onrush renders**:

1. The builder renders its own filter tree for each backend (SQLite or PostgreSQL). Relation predicates become correlated `[NOT] EXISTS` subqueries.
2. It binds every value as a driver-level **parameter** (numbered placeholders, never string interpolation).
3. It executes the SQL through the raw-SQL API of Toasty.

Like `count`, they ignore `order_by`, `limit`, `offset` and `preload`.

- `sum(Post::VIEWS)` / `avg(Post::VIEWS)` work on numeric fields only (compile-checked).
  `sum` of an `i64` column is `Option<i64>`. `sum` of an `f64` column is `Option<f64>`.
  `avg` is always `Option<f64>`, because the average of integers is fractional.
- `min(field)` / `max(field)` work on numeric **and** text fields (text compares by the collation of the database).
  `bool` has no useful extreme, and it does not compile.
- `group_count(field)` returns the rows per group key as `Vec<(key, u64)>`.
  Example: `repo.query::<Comment>().group_count(Comment::POST_ID)` is "comments per post" in one query.
  - Keys are discrete columns (`i64`/`String`/`bool`/`Uuid`, compile-checked). Floats are a grouping footgun, and onrush rejects them.
  - A `Uuid` key works with any storage (a 16-byte BLOB, a native `uuid`, or `#[column(type = text)]`).
    onrush binds and decodes it by the storage of the column.
    It never uses the own uuid mapping of the SQLite driver, which panics.
  - There is no `sum`/`min`/`max` over a uuid.
  - A nullable key column gives `Option<…>` keys with one `None` group for the `NULL`s.
  - Results are ordered by key ascending, with the `NULL` group last, on both backends.
  - Groups with no rows do not appear (SQL semantics).
- `group_sum(key, value)`, `group_avg`, `group_min` and `group_max` run one `SELECT key, <aggregate>(value) … GROUP BY key`.
  Example: sales per payment method is `repo.query::<Payment>().filter(..).group_sum(Payment::METHOD, Payment::AMOUNT)`.
  They return `Vec<(key, Option<value>)>`.
  - The key follows the rules of `group_count`: its types, its order (key ascending, the `NULL` group last), the filters, the soft-delete default, the scope of an `ActorRepo` query and `tx.query()`.
  - The value follows the rules of the scalar aggregate with the same name (`sum`, `avg`, `min`, `max`).
  - The value is `None` for a group where every value is `NULL`. The group still appears.
  - There is **one** key column, and there is no `HAVING`. To filter on an aggregate, filter the returned `Vec` in Rust, or drop to raw SQL through `repo.db()`.
  - The key parameter is `impl GroupKey<R>`. A column handle is one such key. `Payment::PAID_AT.local_day(&tz)` is another: see "Local days" below.
- **A `Decimal` aggregate has one text on both backends.** `sum`, `avg`, `min` and `max` (and the grouped forms) give the same value on SQLite and PostgreSQL.
  - A column with `#[rush(scale = N)]` gives a result with `N` places: `2.50 + 2.50` is `5.00`. An `avg` that needs more places keeps them (`5.025`). A read of the column pads in the same way.
  - A column with no `scale` gives the shortest form, with no trailing zeros: `2.5` and `2.50` give `2.5`. The stored text does not matter.
  - `avg` divides the exact sum by the row count and rounds to 28 digits, on both backends.
  - A sum that you make in Rust does not follow the column. `Decimal::ZERO` prints `0`. `rows.iter().map(|r| r.amount).sum::<Decimal>()` keeps the largest scale of the values: values of a column with no `scale` can give `28.5`. A `None` from `sum` is not `0.00`, either. Call `value.rescale(2)` on a `mut` value, or print with `{{ x | money }}` or `{{ x | decimal(2) }}` in a template.
  - `Decimal::round_dp` rounds half to even (banker's rounding). Money rules such as VAT usually round half up. Use `round_dp_with_strategy` with `RoundingStrategy`, which onrush re-exports next to `Decimal` (`use onrush::prelude::*;`): `price.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)` rounds `2.675` to `2.68`. You need no direct `rust_decimal` dependency.
- **`NULL` semantics follow SQL.** Every scalar aggregate returns `None` when *no row contributed a value*.
  This happens with zero matching rows, or with a nullable column whose matching values are all `NULL`.
  `sum` over nothing is `None`, never an invented `0`. The aggregates skip `NULL`s in a nullable column. They do not convert them.
- A filter that folds to a `false` constant (an empty `is_in([])`) answers `None` or an empty `Vec` without a database round trip. This is the same value that SQL would compute.

**Not in this op set.** For these, use the typed query API of Toasty or raw SQL through `repo.db()`:

- `NOT` of an arbitrary group
- *counted* relation predicates ("posts with at least N comments"). The typed layer of Toasty cannot express them as a composable subquery. A raw-SQL rendering could not compose with the typed `all()`/`first()` path.
- multi-step `via` traversals
- nested includes
- aggregates beyond `sum`, `avg`, `min`, `max` and `count` (plain and grouped by one column). There is no `HAVING`, no group by two columns and no computed key.

Only `#[derive(Resource)]` models support the builder.
The query bridge comes from the fields of the model.
So a hand-written `impl Resource` uses the defaults of the trait, which return an explicit error (again: no silent fallback).
This includes the aggregates and relation predicates.

One asymmetry exists, and tests pin it.
A relation predicate whose **child** has no filter bridge gives an error on the row-returning paths (`all`, `first`, `count`).
On these paths, the child must supply its own typed filter translation.
It works under the aggregates.
Their SQL renderer resolves the FK link from the runtime schema of Toasty, which every registered model has.

One caveat applies to the type-driven ops (`like`, `is_null`/`is_not_null`).
The derive wires them from the **written** type of the field.
So a `String` or `Option<…>` behind a type alias type-checks at the handle, but gives an explicit error at execution.
Write the type out for full support.

### Bulk writes

A bulk write ends the query builder. It runs **one statement** and returns the row count (`u64`).

| Terminal | What it does |
|---|---|
| `update_all(changeset)` | Writes the same columns on every matching row |
| `update_all_skipping_hook(changeset)` | The same, for a resource with a `validate` hook |
| `destroy_all()` | Destroys every matching row. Soft-delete aware |
| `purge_all()` | Hard-deletes every matching row |
| `delete_unless_last(guard, field)` | Deletes at most one row, and only if a sibling remains. It returns `0` or `1` |

```rust,ignore
// Needs a registered `Post` model and a live repo, so the doctest cannot run it.
let hidden = repo.query::<Post>().filter(Post::VIEWS.lt(5)).destroy_all().await?; // soft on a soft_delete model
let gone = repo.query::<Post>().filter(Post::PUBLISHED.eq(false)).purge_all().await?;
let n = repo.query::<Post>().filter(Post::VIEWS.gt(100)).update_all(Changeset::new().put(Post::PUBLISHED, true)).await?;
```

- **Loud errors.** `order_by`, `limit`, `offset` and `preload` on a bulk write are errors. They are never ignored.
- **Soft or hard.** On a `soft_delete` resource, `destroy_all` stamps the marker (an `UPDATE`). `purge_all` is the real `DELETE`. `destroy_all` with `with_trashed()` is an error, because it is ambiguous. `delete_unless_last` does not support `soft_delete` resources.
- **Cascade.** A real `DELETE` follows the relations that `#[has_many]` and `#[has_one]` declare, as a single `destroy` does.
  - A required foreign key deletes the children. A nullable one detaches them.
  - The walk includes grandchildren, required `has_one` parents and trees.
  - All statements run in one transaction. A failure changes nothing.
  - Only the children of the deleted rows are touched. No policy runs again on a child.
  - A soft `destroy_all` cascades nowhere.
  - On PostgreSQL the cascade needs the `TEMPORARY` privilege (the default for most roles).
- **Field rules and guards.** `update_all` checks the field rules on the values it sets, including `put` values. It drops a cast `private`, `readonly`, owner or attachment column. It refuses a `put` or `cast` of a managed column: the primary key, a `created_at`, `updated_at`, `soft_delete` or `skip` column. A derived handle of such a column does not compile. A hand-built handle gets an internal error (500) that names the column and its class. It always stamps `updated_at` with the current time, and it type-checks values.
- **The hook refusal.** A resource with `#[rush(validate = …)]` refuses `update_all` (an internal error). A bulk write has no stored row for the hook to judge. Update the rows one at a time. For a deliberate server-side write, call `update_all_skipping_hook`. The hook does not run, but the field rules and guards still apply.
- **Policies.** A filter `#[policy]` is added to the bulk write as a `WHERE`. An `Access` policy refuses a bulk write. `System` is exempt.
- **Invariants.** A resource with an `#[invariant]` for the operation refuses `update_all`, `destroy_all`, `purge_all` and `delete_unless_last` (an internal error). `System` is **not** exempt: an invariant binds every writer. An aggregate invariant also refuses the bulk write of its subject (`update_all`) and of its `touched_by` children. For a repair, run the bulk write in `repo.without_invariants(async |tx| ..)`. See [An invariant](https://github.com/onrush-rs/onrush/blob/main/docs/src/authorization-actors.md#an-invariant-a-rule-that-binds-system-too).
- **Change notices.** A bulk write sends notices after the commit. They name up to 1000 ids. A larger write sends one coarse `Bulk` notice. The cascade sends notices for the children that it deletes or detaches. See [Live views](https://github.com/onrush-rs/onrush/blob/main/docs/src/live-views-pubsub.md).
- **Footgun.** The filter decides what the write touches. `filter(X.is_not_in(keep)).destroy_all()` with an empty `keep` destroys every row. Guard the list.

### Pagination: `paginate(page, per_page)`

`paginate` is a terminal method on the builder.
It runs a `COUNT` and a windowed `SELECT`, and returns a `Page<T>`.
Filters, ordering and `preload` apply to the window.
`total` uses the **same** filters:

```rust
use onrush::prelude::*;

# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     published: bool,
#     views: i64,
# }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
let page: Page<Post> = repo
    .query::<Post>()
    .filter(Post::PUBLISHED.eq(true))
    .order_by(Post::VIEWS, SortDir::Desc)
    .paginate(1, 20)        // page is 1-based, per_page is the page size
    .await?;

for post in &page.items { let _ = post; /* … */ }
if page.has_next() { /* fetch page.next_page() */ }
# Ok(())
# })
# }
```

The engine **clamps** `page` and `per_page` to `>= 1`. There is no page 0 and no zero-row page.
A page past the end comes back with an empty `items` and the correct `total`.

`Page<T>` carries the rows and the counts that you need to render controls:

| Field | Type | |
|---|---|---|
| `items` | `Vec<T>` | the rows of the window |
| `total` | `u64` | rows that match the filters (the whole set, not the page) |
| `page` | `usize` | the requested page (clamped) |
| `per_page` | `usize` | the page size (clamped) |

Methods:

- `len()` and `is_empty()` (over `items`)
- `total_pages() -> usize` (always `>= 1`)
- `has_next()` and `has_prev()`
- `next_page()` and `prev_page() -> Option<usize>`
- `meta() -> PageMeta`

`Page<T>` serializes as a body with the rows under `items` and the counts under `meta`. You can return it from a handler as `Json(page)`:

```json
{
  "items": [ /* … */ ],
  "meta": { "page": 1, "per_page": 20, "total": 57, "total_pages": 3, "has_prev": false, "has_next": true }
}
```

Both `Page` and `PageMeta` are in the prelude.

### Error → HTTP status mapping

| `Error` variant | HTTP status |
|---|---|
| `Error::BadRequest` | 400 |
| `Error::Unauthorized` | 401 |
| `Error::Forbidden` | 403 |
| `Error::NotFound` | 404 |
| `Error::Conflict` (unique violation, or a delete that other rows still use) | 409 |
| `Error::PayloadTooLarge` | 413 |
| `Error::Validation` | 422 |
| `Error::ServiceUnavailable` | 503 (bounded work admission is exhausted: retry later) |
| `Error::Internal` | 500 (message never leaked to clients) |

### Database error mapping

The `map_toasty_err` boundary classifies database-driver errors:

- A unique or duplicate violation → `Error::Conflict` (409) with a generic message. Column and table names and the offending value never leak.
  The exception: a resource with exactly one single-column `#[unique]` returns `Error::Validation` keyed `taken` ("has already been taken"). So the form re-renders. Several identities or a composite one stay 409.
- A foreign-key violation on an insert or an update → `Error::BadRequest` (400) with a generic message. It covers a write that names no parent.
- A delete that other rows still use → `Error::Conflict` (409). `destroy`, `purge`, `destroy_all` and `purge_all` count the rows of each blocking table before the delete, in the same transaction.
  The message names them: `Product is still used by 3 order lines`. It does not count the rows of a model that a read rule guards (`Product is still used by notes`): the count would tell about rows that the caller cannot read.
  The foreign key stays the real guard. A violation that the count missed is a `409` with the generic message `these rows are still used by other records`.
- Schema drift ("no such table", "no column named", "does not exist", …) → `Error::Internal` (500). The message on the server has a hint for the fix.
  The hint says to call `sync_schema()`. Or it says that the model changed after the table was created, so you must migrate or reset the dev database.
- Everything else → `Error::Internal` (500). Only the server log gets the raw message.

## Optimistic locking

When two people edit a record, the second save can overwrite the first.
Give the resource one managed `i64` column to detect a stale edit.

```rust
# use onrush::prelude::*;
#[onrush::resource]
struct Note {
    #[key] #[auto] id: Uuid,
    #[rush(required)] title: String,
    #[rush(lock_version)] revision: i64,
}

# async fn save(repo: &Repo, id: Uuid, submitted_revision: i64) -> Result<()> {
let changes = Changeset::new().put(Note::TITLE, "Updated title");
let saved = repo.update_with_version(id, submitted_revision, changes).await?;
# assert_eq!(saved.revision, submitted_revision + 1);
# Ok(())
# }
```

A new row starts at 1. Send back the revision from the original read, even after a validation error.
The server compares it with the locked row after authorization. A mismatch returns a 409 and leaves the row alone.
Reload the current record and reconcile the edits before retrying.

With `rush gen resource`, add the annotated column to the model by hand after generation.
Include the revision in the generated update test as well. A freshly created record has revision `1`.
A conflict propagated from a transaction rolls back its other writes too.

- `update(id, &params)` requires the revision under the declared column name. A missing or malformed revision gives a 422.
  Derived edit forms and `form_for_record` carry the value in a hidden input. OpenAPI and the MCP update tool list it as required.
  For example, a JSON PATCH body can be `{"title":"Updated title","revision":1}`.
- `update_with_version(id, revision, changeset)` is available on trusted, actor-scoped and transactional handles.
  `update_with` remains unconditional for server-side changes. Both increment the version on a write.
  A typed action that updates the record, `update_all`, soft deletion and restoration also increment it.
- A changeset cannot `cast` or `put` the version. For an existing table, backfill the column with 1 in the migration.
  If code writes directly through SQL or Toasty, it must maintain the version itself.

## Auto timestamps

Mark an `i64` column with `#[rush(created_at)]` or `#[rush(updated_at)]`. The server then stamps it from the clock, never from client input.
This example runs from start to end:

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Article {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
}

# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
let repo = Repo::builder().register::<Article>().connect("sqlite::memory:").await?;
repo.sync_schema().await?;

let mut params = std::collections::BTreeMap::new();
params.insert("title".to_string(), "Hello".to_string());
let article: Article = repo.create::<Article>(&params).await?;
// A freshly created record has created_at == updated_at.
assert_eq!(article.created_at, article.updated_at);
# Ok(())
# })
# }
```

- `created_at` is stamped **once**, on `create`.
  `updated_at` is stamped on **every** `create` and `update`.
  Both read the clock of the app (Unix epoch **seconds**), so a new record has `created_at == updated_at`. A test can set that clock (see the testing chapter).
- The columns are **server-managed**.
  They are not in the writable or mass-assignable surface. A client cannot forge them: `cast` drops a `created_at` in the params.
  Validation skips them.
  But serialized output **keeps** them, and you can query them through the generated handle (`Article::CREATED_AT`, `Article::UPDATED_AT`).
- Each is optional and independent. A model can have only `created_at`, only `updated_at`, both, or neither.

The compiler guards these rules:

- The column must be `i64`.
- Each resource has at most one `created_at` and one `updated_at`.
- You cannot combine a timestamp attribute with `#[key]`, `#[rush(private)]`, `#[rush(actor)]` or `#[rush(skip)]`.

See the [Attribute Reference](https://github.com/onrush-rs/onrush/blob/main/docs/src/attribute-reference.md).

## Dates, times & money — `datetime` and `decimal`

The data layer stores six scalar types (`String`, `i64`, `f64`, `bool`, `Uuid`, `Decimal`, and their `Option`s).
Timestamps and money are two classic cases. `datetime` and `decimal` are **typed `i64` columns**.
For an exact amount of any scale, use the `Decimal` type instead (see [Exact decimals](#exact-decimals--decimal)).
You mark the field. The framework handles the input parsing, the form rendering and the schema.
The column stays a plain integer that you can compare, sort and sum exactly.

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Order {
    #[key] #[auto]
    id: Uuid,
    /// Total in the currency's minor unit (cents) — exact integer money.
    #[rush(decimal, min = 0)]
    total: i64,
    /// When it ships — Unix epoch seconds, UTC.
    #[rush(required, datetime)]
    ships_at: i64,
}
```

**`#[rush(datetime)]` is Unix epoch seconds, UTC.**
It is the `#[rush(created_at)]` convention, extended to writable columns.
The derived changeset casts the three shapes in which a datetime reaches a server.
Junk input is a **field validation error** that shows the form again (never a 400):

- `YYYY-MM-DD` (an `<input type="date">`) → the **UTC midnight** of that day.
- `YYYY-MM-DDTHH:MM[:SS]` (an `<input type="datetime-local">`) → read as **UTC**. The framework stores UTC. The changeset does not read the app zone. The derived HTML pages convert a form value from the app zone to epoch seconds before the cast. A hand-written controller does the same with `conn.local_input::<R>()`. JSON and MCP send the value to the cast unchanged.
- A plain integer → the epoch seconds unchanged (for API clients that send stored values back).

Impossible dates (`2026-02-30`, a Feb 29 outside a leap year) are rejected.
They do not roll into the next month.
Compare and sort numerically (`Order::SHIPS_AT.ge(now)`).
The derived pages, the admin and the `local_time` and `local_date` template filters show the value in the app zone (`2026-12-03 15:05 CET`, with the `<time datetime>` attribute in UTC).
To render in Rust, use `TimeZone::format`. `TimeZone::format_input` fills a `datetime-local` input in the zone. `onrush::orm::format_datetime_local` is its UTC form.
In forms, use it with `Field::datetime_local`.

**Local days.** A shop has a local day. The app zone (`RUSH_TIME_ZONE`, default `UTC`) says where it starts.
`state.today()` (also `conn.today()`) is the local day that holds now, by the clock of the app. A test can set that clock (see the testing chapter). `TimeZone::today()` reads the system clock. `.range()` is the epoch-second range `start..end`, with `end` excluded.
A day is 24 hours long, except on the day a clock change happens (23 or 25 hours). So never add `86_400` to a start:

```rust
use onrush::prelude::*;
use onrush::time::TimeZone;

# #[onrush::resource]
# struct Payment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] method: String,
#     #[rush(datetime)] paid_at: i64,
#     #[rush(decimal)] amount: i64,
# }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Payment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
let tz = TimeZone::parse("Europe/Warsaw")?; // in an app: `state.time_zone()`
// Today's sales: the payments of the local day that holds now.
// In an app, write `state.today()`: it reads the clock of the app, which a test can set.
let today = tz.today().range();
let todays_sales: Option<i64> = repo
    .query::<Payment>()
    .filter(Payment::PAID_AT.ge(today.start))
    .filter(Payment::PAID_AT.lt(today.end))
    .sum(Payment::AMOUNT)
    .await?;
// Sales for each local day, in one statement. The key is the date: "2026-12-03".
let per_day: Vec<(String, Option<i64>)> = repo
    .query::<Payment>()
    .group_sum(Payment::PAID_AT.local_day(&tz), Payment::AMOUNT)
    .await?;
# let _ = (todays_sales, per_day);
# Ok(())
# })
# }
```

`local_day(&tz)` is a `GroupKey` for an `i64` or `Option<i64>` column of epoch seconds.
Both backends give the same buckets, also on the days of a clock change.
PostgreSQL asks its own tz database (`AT TIME ZONE`).
SQLite has none, so onrush puts the clock changes of the zone between 1970 and 2100 in the statement, as a binary search. An instant outside that range takes the nearest known offset, so it can differ from PostgreSQL.
The `tzdata` of PostgreSQL and the one that onrush bundles can differ for a zone that changed its rules lately.

**`#[rush(decimal)]` is a fixed-point amount in the minor unit of the currency** (cents, grosze, pence: hundredths).
**Never use `f64` for money.** Binary floats cannot represent most decimal amounts (`0.1 + 0.2 ≠ 0.3`).
Rounding drift in money is a bug that you find in production.

The changeset casts `"12.34"` → `1234` and `"12"` → `1200`.
**More than two decimal places is a validation error** ("has more than two decimal places"). It is not a silent rounding.
Sum freely, because integer arithmetic is exact.
To render, use `onrush::orm::format_decimal` (`1234` → `"12.34"`).
In forms, use it with `Field::decimal(...).step("0.01")`.
`#[rush(decimal)]` on a `Decimal` field is a compile error with a hint. A `Decimal` needs no marker.

Both markers require an `i64` (or `Option<i64>`) column. Any other type is a compile error.
Both change what schema consumers see:

- The field reports `FieldType::DateTime` or `Decimal` to JSON APIs, MCP tools and generated forms.
- The input shape is the canonical *string* form above. The serialized *output* carries the stored integer.
- Declared `min`/`max` bounds are in the stored units (epoch seconds / cents).

The generator uses the same types.
`onrush gen resource Event starts_at:datetime price:decimal` (aliases: `date`, `money`) writes the marked model and the matching form inputs.
It also pre-fills the inputs with the `format_*` inverses.

## Exact decimals — `Decimal`

`onrush::Decimal` (also in the prelude) is a first-class field type for an exact number of any scale.
It is `rust_decimal::Decimal`: 96 bits of digits and up to 28 decimal places. Use it for prices, rates and quantities.
It never passes through `f64`.

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Invoice {
    #[key] #[auto]
    id: Uuid,
    /// The unit price, in any scale.
    #[rush(required, min = 0.01, max = "99999.99")]
    unit_price: Decimal,
    /// An optional tax rate such as `0.0725`.
    tax_rate: Option<Decimal>,
}

let price: Decimal = "19.90".parse().unwrap();
assert_eq!(price.to_string(), "19.90");           // the scale is part of the value
assert_eq!(price, "19.9".parse::<Decimal>().unwrap()); // and equal as a number
let _ = Invoice::UNIT_PRICE.gt(price);            // a typed filter handle
```

**Pick the type by what you do with the column.**

| | `#[rush(decimal)] i64` (minor units) | `Decimal` |
|---|---|---|
| Scale | Fixed at two places | Any, up to 28 |
| Storage | `INTEGER` / `BIGINT` | Native `numeric` on PostgreSQL, `TEXT` on SQLite |
| Compare, sort, `sum`, `avg`, `min`, `max` | In SQL, on both backends | In SQL, on both backends, with the same answers (0.30) |
| `eq`, `ne`, `is_in` | In SQL, on both backends | In SQL, on both backends (`1.5` equals `1.50`) |
| In Rust | An `i64` of cents. Format with `format_decimal` | A `Decimal` with exact arithmetic |
| JSON output | The stored integer (the MCP edge shows `"12.34"`) | A string, with the stored scale |

Pick `i64` cents when the amount has a fixed currency scale and you want plain integer columns.
Pick `Decimal` when the scale varies (rates, quantities, crypto, unit prices of `0.0035`), or when you want exact `Decimal` arithmetic in Rust. Add `#[rush(scale = 2)]` for money (see below).

The PostgreSQL column is plain `NUMERIC`, also with `scale = 2`. It has no `(precision, scale)`. onrush enforces the scale on every write path, so the database needs no second check. A plain `NUMERIC` also keeps old databases valid and plans no `ALTER` in `rush db diff` ([ADR 0065](https://github.com/onrush-rs/onrush/blob/main/docs/design/0065-scaffold-run10.md)).

**Casting.** The changeset parses the text digit by digit (`Changeset::cast_numeric`). It keeps the scale (`"1.50"` stays `1.50`).
Blank text is no value. Junk, an exponent (`1e3`), a thousands separator, `NaN` or a value that needs more than 28 places is a field validation error (`not_a_decimal`). The cast never rounds.
`min` and `max` compare exactly. A bound is a whole number (`min = 0`), a decimal literal (`min = 0.01`) or a string (`max = "999.99"`).
The derive reads the text of the literal, so no `f64` is involved. A bound has at most 28 digits and no exponent.
It is a compile error when `min` is above `max`, or when a field that is not a `Decimal` has a fractional bound.
A hand-built `Value::Float` is refused. Put a `Decimal` with `Changeset::put`.

**Edges.** A decimal is a string on every edge. JSON, OpenAPI and MCP use `{"type": "string", "format": "decimal", "pattern": "^-?\d+(\.\d+)?$"}`.
A bound is a string too. `/schema` lists it as `{"min": "0.01"}`. OpenAPI and MCP add it to the description of the field (`at least 0.01`), because JSON Schema `minimum` does not apply to a string.
OpenAPI also has the exact bound as `"x-minimum": "0.01"` and `"x-maximum"`. MCP does not, because a model API can refuse a keyword that it does not know.
A client must send `"19.99"`. A JSON integer is exact and accepted. A JSON float (`19.99`) is a `400` that names the field, because a JSON number has already lost its digits.
The derived forms render `<input type="text" inputmode="decimal">`. A text input has no `min` or `max` attribute, so only the server enforces a bound. The form shows the error again. An `ActionInput` field can be a `Decimal` too.

**SQLite.** SQLite has no decimal type, so onrush stores the canonical text. Reads and writes are exact and keep the scale.
A comparison, `IN`, `order_by`, `sum`, `avg`, `min` and `max` on a `Decimal` column are exact too (0.30, no storage change).
Text would sort `"10"` before `"2"` and treat `"1.5"` as unequal to `"1.50"`, so onrush renders its own SQL.
It turns the text into six integers (the integer part and the fraction, each cut into three chunks of ten digits).
Tuple order of the six integers is the numeric order, whatever the scale. A `sum` adds each chunk in SQL and finishes the carry in Rust.
A query that compares or sorts such a column runs in two steps: raw SQL picks the keys (with the filters, the order, the limit and the owner scope), then Toasty loads the rows by key.
A query with no such comparison is unchanged. PostgreSQL has a native `numeric` and never takes this path.
This also holds for a `private` or `skip` decimal column, and for a client `filter[price][gt]=1.5` or `sort=price` on the JSON or MCP list.
Do not call the `filter_by_<field>` method that Toasty generates for an `#[index]` decimal: on SQLite, Toasty panics.

**Equality and `#[unique]`.** On PostgreSQL, `eq` compares numbers: `1.5` equals `1.50`.
`find_by` has no `Decimal` key (it is for `#[unique]` columns).
A field-level `#[unique]` on a `Decimal` is a compile error on both backends.
This is on purpose. The backend is a run-time choice (the database URL), so a rule that holds on PostgreSQL only cannot be a compile-time rule.
A `postgres` feature switch would let the same code compile and then fail at `connect` on SQLite.
To find a row by an exact amount, use `query().filter(Invoice::UNIT_PRICE.eq(price)).first()`. It is exact on both backends.
A struct-level `#[unique(name, price)]` that includes a `Decimal` works on PostgreSQL.
On SQLite, `connect` refuses it and names the column, because the index would compare text (`1.5` and `1.50` would be two keys).

**Fixed places: `#[rush(scale = N)]`** (0 to 28, on `Decimal` and `Option<Decimal>`, 0.30). Use it for money.
- A write with more than `N` places is the field error `too_many_decimals` (422). onrush never rounds a write: round in a hook or before `put` when you want it.
- A write with fewer places is padded (`2.2` is stored as `2.20`). Every write path runs the rule again: HTML, JSON, MCP, actions, a server `put` and `update_all`.
- The serialized value always has `N` places (`"2.20"`). A stored value with more places (a row from before you added `scale`) is shown as stored.
- `scale` is allowed on `readonly` and `private` fields, because a server `put` is normalised too. A `min` or `max` bound with more places than `N` is a compile error. `scale` on a field that is not a `Decimal` is a compile error.
- JSON Schema, OpenAPI and MCP get `pattern` `^-?\d+(\.\d{1,N})?$` and the words "at most N decimal places". OpenAPI adds `x-scale`. The derived form input gets the same pattern. When `min` is zero or more, every one of these patterns drops the `-?`.
- A `Decimal` field of an `ActionInput` takes `#[rush(scale = N)]` too.
- In templates, `{{ x | decimal(2) }}` and `{{ x | money }}` format a value that has no declared scale (see the [views chapter](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md)).
- `scale` does not change the PostgreSQL column: it stays `NUMERIC`, with no `(p, s)`. onrush declares a scale but no precision, and it checks the places on every write, a server `put` too. A `NUMERIC(p, s)` column would round a raw insert in silence, and `rush db diff` would rewrite each money column. To make the database refuse a raw write as well, add a `CHECK (scale(price) <= 2)` by hand in a migration.

**Scale and range.** A read gives the value with its stored scale (`1.50` stays `1.50`), with two exceptions:
- A zero loses its scale on PostgreSQL: `0.00` reads back as `0`. SQLite keeps `0.00`. The two values are equal as numbers.
- A negative zero (`-0.00`) reads back as zero, with no sign, on both backends.

A `sum` past the range of a `Decimal` (about 7.9e28) is an internal error that gives the value.
An `avg` with more than 28 places is rounded to 28 places.
PostgreSQL can store a `numeric` that is larger than this range, for example a value that another tool wrote.
Toasty cannot read such a row: its driver panics.

**Migrations.** `rush db diff` adds a `NUMERIC` column on PostgreSQL and a `TEXT` column on SQLite.
A NOT NULL decimal gets the default `0` (`'0'` on SQLite). The boot schema check verifies the column type on both backends.
`rush gen resource price:numeric` writes a `Decimal` field (see the [CLI chapter](https://github.com/onrush-rs/onrush/blob/main/docs/src/cli.md)). `price:decimal` stays an `i64` of cents.

## UUID columns

A `Uuid` is an ordinary column type.
It can be a unique external id, a reference to a row in another system, or a nullable pointer.
(See [UUID keys](#uuid-keys) below for a uuid **key**.)
`Uuid` is in the prelude, and `onrush::uuid` is the crate itself. So an app needs no `uuid` dependency.

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Shipment {
    #[key] #[auto]
    id: Uuid,
    #[rush(required)]
    carrier: String,
    /// The id the carrier knows this shipment by.
    #[unique]
    external_id: Uuid,
    /// Optional pointer to a related shipment.
    parent_ref: Option<Uuid>,
}
```

- **Storage:** a 16-byte `BLOB` on SQLite, a native `uuid` on PostgreSQL.
  The database has no default for it, so you must supply a plain `Uuid` column on create.
  An absent or blank value is an error, never `Uuid::nil()`. An `Option<Uuid>` takes NULL.
- **Input:** the changeset casts text with `Uuid::from_str`.
  Hyphenated, simple, braced and `urn:uuid:` forms all work, in either case.
  Junk is a field validation error with the key `not_a_uuid` ("is not a valid uuid").
  `find_by` and `filter[external_id]=` in JSON and MCP lists use the same parse.
- **Filters:** `Shipment::EXTERNAL_ID.eq(id)`, `.is_in([..])`, and the ordered `.gt`, `.ge`, `.lt`, `.le`.
  v7 ids are time-ordered. The comparison is bytewise.
- **Output:** a hyphenated lowercase string everywhere.
  The schema reports `FieldType::Uuid` (`"uuid"`). OpenAPI and MCP describe the column as `{"type": "string", "format": "uuid"}`.
- **Raw SQL:** `group_count`, the grouped aggregates, `update_all`, `destroy_all`, `delete_unless_last` and every aggregate that a uuid filters work on both backends.
  - onrush binds a uuid by the storage of the column: 16 bytes for a BLOB, a native `uuid`, or the hyphenated string for `#[column(type = text)]`.
  - `update_all` accepts a uuid (`Value::Uuid`) into a uuid column. It still rejects text.
  - A text or integer filter value against a uuid column is also rejected. SQLite would compare a BLOB with text and match nothing.
  - In your **own** raw SQL, never `.bind(uuid)`, because the SQLite driver panics.
    Bind `onrush::orm::sql::id_value(&repo, id)`. It gives 16 bytes on SQLite and a native uuid on PostgreSQL.
    For a `#[column(type = text)]` column, bind `id.to_string()`.
    Decode with the `FromSqlScalar` of `Uuid`.
  - A uuid read is decoded by what the cell is. It is never decoded under a typed uuid hint, which panics a driver when the live column differs.
    So a column that drifted gives an `Err`, not a dead task.
- **Text storage:** `#[column(type = text)]` on a `Uuid` column is **refused at `Repo::connect` on PostgreSQL** (toasty 0.12 still panics on typed filters over it there).
  It stays allowed on SQLite, but typed filters on a text-stored uuid are unreliable there (they match nothing, with no error).
  A 16-byte `BLOB`, the default, is the supported storage.
- **Schema check:** the boot check compares column types too.
  A table that was created for an `i64` model and is now declared `Uuid` (or the reverse) fails boot with a named error. It does not panic on the first read (see the self-check above).
  The check tells a native `uuid` from `bytea` and from text on PostgreSQL, and a `BLOB` uuid from text on SQLite.
- **Cost:** a `Uuid` key is 16 bytes, against 8 for `i64`.
  On SQLite, a BLOB primary key sits in its own unique index beside the rowid, so a key lookup searches two B-trees.
  One measurement (SQLite, release build, 100k rows in one transaction, run once, not alternated) showed no slowdown at that size.
  Measure your own workload before you rely on it.

`Value`, `FieldType` and `ScalarKind` are `#[non_exhaustive]`. A `match` over them needs a `_` arm.

## UUID keys

The `#[key] id` field can be an `i64` or a `Uuid`.
`Uuid` is the recommended default. An `#[auto]` `i64` key works on PostgreSQL and on SQLite.
The derive reads the type from the field and sets `Resource::Id` to it.
A `Uuid` key needs `#[auto]`: onrush never writes the key, so toasty makes it (a v7, time-ordered uuid).

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Shipment {
    #[key] #[auto]
    id: Uuid,
    #[rush(required)]
    carrier: String,
    #[has_many]
    parcels: HasMany<Parcel>,
}

#[onrush::resource]
struct Parcel {
    #[key] #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    /// A foreign key to a uuid key is a plain `Uuid` column.
    #[index]
    shipment_id: Uuid,
    #[belongs_to(key = shipment_id, references = id)]
    shipment: BelongsTo<Shipment>,
}

# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
let repo = Repo::builder()
    .register::<Shipment>()
    .register::<Parcel>()
    .connect("sqlite::memory:")
    .await?;
repo.sync_schema().await?;

let params = [("carrier".to_string(), "DHL".to_string())].into();
let shipment = repo.create::<Shipment>(&params).await?;
// Every id parameter is `R::Id`, passed by value.
let found = repo.fetch_or_404::<Shipment>(shipment.id).await?;
assert_eq!(found.carrier, "DHL");
// Actions take the key type too: `ActionCall<K = i64>`.
let _show = ActionCall::<Uuid>::new().id(shipment.id);
# Ok(())
# })
# }
```

- **Where the id type shows up:**
  `repo.fetch`, `update`, `destroy`, `purge` and `restore` (and the `ActorRepo` and `TxRepo` twins) take `R::Id` by value.
  So do the `rush_*` bridges. `ActionCall<Self::Id>` carries the id into `Actions::run`.
  An `i64` app changes nothing. `ActionCall` is `ActionCall<i64>`, and a literal such as `repo.fetch::<Post>(5)` still infers.
- **Storage:** like any uuid column, a `BLOB` on SQLite and a native `uuid` on PostgreSQL.
  toasty makes the ids, not the database.
  So a raw-SQL insert (a seed, a hand-written migration) must supply the id itself.
- **Foreign keys must be stored like their key.**
  Suppose you declare `#[column(type = text)]` on a uuid key, but not on the uuid foreign keys that reference it.
  Then the database cannot join them.
  toasty panics on PostgreSQL, and it silently matches nothing on SQLite.
  So `Repo::builder()...connect()` refuses it with an error that names both columns.
  Put the same `#[column(type = ...)]` on both, or on neither.
  (An `i64` foreign key to an `i64` key always matches.)
- **`#[auto]` `i64` keys work on SQLite from onrush 0.24.**
  Toasty 0.9 to 0.11 stored an auto-increment `i64` on SQLite as a 4-byte integer (tokio-rs/toasty#1200).
  So onrush 0.18 to 0.23 refused such a model at `Repo::builder()...connect()`.
  Toasty 0.12 stores 8 bytes, and onrush no longer refuses the model.
  Ids above 2147483647 round-trip, and relation includes and `.any()`/`.none()` work.
  `onrush_orm::check_auto_keys` is gone.

## Soft deletes

Mark a **nullable** `Option<i64>` column with `#[rush(soft_delete)]` (for example `deleted_at`). Then `destroy` hides the row. It stamps the marker and does not issue a `DELETE`.
This example runs from start to end:

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
let repo = Repo::builder().register::<Note>().connect("sqlite::memory:").await?;
repo.sync_schema().await?;

let mut params = std::collections::BTreeMap::new();
params.insert("title".to_string(), "Reminder".to_string());
let note: Note = repo.create::<Note>(&params).await?;

repo.destroy::<Note>(note.id).await?;   // stamps deleted_at: the row is now hidden
let live = repo.list::<Note>().await?;  // every default read excludes hidden rows
assert!(live.is_empty());

let everything = repo.query::<Note>().with_trashed().all().await?;
assert_eq!(everything.len(), 1);
# Ok(())
# })
# }
```

- **`destroy` hides the row and does not delete it.** It returns whether it hid a **live** row.
  It is idempotent: an id that is already hidden or missing returns `Ok(false)`.
- **Every default read excludes hidden rows:** `fetch`, `list`, `count`, `find_by`, `query` (`all`, `first`, `count`), the aggregates (`sum`, `avg`, `min`, `max`, `group_count`, `group_sum`, `group_avg`, `group_min`, `group_max`), and the actor-scoped reads.
- **`destroy` skips the "still used by" guard.** A hard delete of a parent with children is a `409` that names the blocker (see [Relationships](https://github.com/onrush-rs/onrush/blob/main/docs/src/relationships.md)). A soft `destroy` is an `UPDATE`, so it never meets the foreign key. The parent is hidden, and its children keep their key. This is by design: a `restore` brings the parent back with its children. If you add `soft_delete` to a resource that had the guard, the guard is gone for `destroy`. Only `purge` keeps it, and the guard counts a hidden parent. To keep it for `destroy`, use one of these:
  - write a typed action (`delist`) that counts the children with `ctx.unscoped_tx().await.query::<Child>().filter(..).count()`. If the count is not zero, it returns `Error::invalid(..)`. Else it calls `destroy` on the same transaction and returns `Changeset::unchanged()`. Keep `destroy` off the edges with `#[rush(operations(list, show, create, update))]`;
  - give the resource no `soft_delete`, so `destroy` is a hard delete with the `409`;
  - delete for good with `purge`.
- **Escape hatches:**
  - `repo.restore::<Note>(id)` → `Result<bool>` clears the marker (shows the row again). It is idempotent: a live or missing row gives `Ok(false)`.
  - `repo.purge::<Note>(id)` → `Result<bool>` is a real hard `DELETE`. It works on **any** model, soft-delete or not.
  - `repo.query::<Note>().with_trashed()` includes hidden rows in `all`, `first`, `count`, `paginate` and the aggregates (shown above).
- The marker column is **server-managed**: not writable, queryable with its handle. It is not in the output schemas (JSON, MCP, OpenAPI), because no edge returns a hidden row. `Serialize` writes it only when it is set, so a live row has no `deleted_at` key and a `with_trashed` row has its timestamp.
  `Resource::soft_delete_field()` returns the column name (`Some("deleted_at")`), or `None` for a model that is not soft-delete.
- On a model **without** a soft-delete column, `destroy` is an ordinary hard delete. `restore` fails with a clear error (`not a soft-delete resource`).

### Write a hidden row on purpose

A default write never reaches a hidden row. `update_with` of a hidden row is a `404`.
The text is always `Product not found`, so it never tells a caller that a hidden row exists.
When a trusted verb (`Repo`, `TxRepo`) finds the row soft-deleted, it also writes a `warn` log line (target `onrush::orm`) that says so and names `with_trashed()`.

To write a hidden row, ask for it with `with_trashed()` on the handle that you already have:

| Handle | Call | Rules |
|---|---|---|
| `Repo` | `repo.with_trashed().update_with::<R>(id, cs)` | Trusted. One transaction. |
| `TxRepo`, `ctx.unscoped_tx()` | `tx.with_trashed().fetch_locked::<R>(id)`, then `.update_with::<R>(id, cs)` | Trusted. On the open transaction. |
| `ActorRepo` | `repo.as_actor(a).with_trashed().update_with::<R>(id, cs)` | Scoped. One transaction. |
| `ScopedTx`, `ctx.tx()` | `tx.as_actor(a).with_trashed().update_with::<R>(id, cs)` | Scoped. On the open transaction. |

Each handle also has `fetch` and `fetch_or_404`. The handles of a transaction have `fetch_locked`: it locks the row, then reads it, a hidden row included. A scoped `fetch_locked` locks only a row that the actor may read.

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    stock: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
let repo = Repo::builder().register::<Product>().connect("sqlite::memory:").await?;
repo.sync_schema().await?;
let mug = repo
    .create_with::<Product>(Changeset::new().put(Product::NAME, "mug").put(Product::STOCK, 3_i64))
    .await?;
repo.destroy::<Product>(mug.id).await?; // the shop delists the mug

// A refund puts the unit back. Lock the row, read it, then write it.
repo.transaction(async |tx| {
    let row = tx.with_trashed().fetch_locked::<Product>(mug.id).await?.expect("the mug exists");
    tx.with_trashed()
        .update_with::<Product>(mug.id, Changeset::new().put(Product::STOCK, row.stock + 1))
        .await?;
    Ok(())
})
.await?;

let stored = repo.with_trashed().fetch_or_404::<Product>(mug.id).await?;
assert_eq!(stored.stock, 4);
assert!(stored.deleted_at.is_some()); // the mug stays delisted
# Ok(())
# })
# }
```

- **The row stays hidden.** A write changes the columns that it names. It does not clear the marker. `restore` is the one way back.
- **A write keeps every rule of a live write.** The field rules, the `validate` hook, the `readonly` and `private` guards, the audit row, the change notice and the `updated_at` stamp all apply. The hook sees the stored row, with its marker: `cs.get(Product::DELETED_AT)` is `Some` for a hidden row. A rule that must judge a hidden row in a different way reads it there.
- **Lock before you decide.** `update_with` locks the row only when `R` has a hook or is audited, as it does for a live row. A decision on the stored value (a restock, a counter) needs `fetch_locked` first. On PostgreSQL, two refunds of one delisted product lose a unit without it. SQLite serializes every write transaction, so only a PostgreSQL test shows the loss.
- **A scoped write follows the rules of a live row.** The read scope (`#[policy(read)]`, else the owner rule) must show the row, or it is the plain `404`. The `update` rule (`#[policy(update)]`, else the owner rule) must allow it, or it is `403`. A child must belong to the parent of `under`. A `put` of the owner column or of the parent key is `403`. There is no policy kind for a hidden row. A rule that must tell it apart reads the marker of the row: `row.deleted_at.is_some()`.
- **`Repo::with_trashed()` is a trusted verb.** Do not call it with client input. The edges (JSON, MCP, derived pages) never reach a hidden row.
- **A bulk write is the other way.** `query().with_trashed().filter(..).update_all(cs)` writes many hidden rows in one statement. It locks nothing and runs no hook for each row. Use `with_trashed().update_with` when one row decides.

The compiler guards these rules:

- The column must be `Option<i64>`.
- Each resource has at most one.
- You cannot combine it with `#[key]`, `#[rush(private)]`, `#[rush(actor)]`, `#[rush(skip)]` or a timestamp attribute.

See the [Attribute Reference](https://github.com/onrush-rs/onrush/blob/main/docs/src/attribute-reference.md).

## Server-set columns and cross-field rules

A rule that you declare on the resource holds on **every** write path.
HTML controllers, the JSON API, the MCP tools and `Actions::run` all write through `Repo`.
`Repo` applies two kinds of rule:

- The per-field rules. They are in the derived `changeset`, and the write path checks them again on the values that it writes. So a hand-built `Changeset::new().cast(..)` or a `put` value must meet them too.
- The struct-level hook (at the write path).

Two declarations extend this.

**`#[rush(readonly)]`** marks a column that only server code writes.
It is outside the mass-assignment allowlist (the engine ignores a value from a client).
But, unlike `skip`, it stays in the write bridge, so `Changeset::put` can set it.
It is serialized and queryable. It is `Default::default()` on create when nothing `put` it.

It needs no `Option`.
The schema lists it under `queryable_fields` with `Constraint::ReadOnly` (JSON Schema `readOnly: true`), not among the writable `fields`.

**`#[rush(validate = path::to::fn)]`** on the struct names a `fn(Changeset<Model>) -> Changeset<Model>` hook.
The hook **runs once per write, after the per-field rules, with the record as it will be written**.
Cross-field rules live here.

`cs.get(F)` reads the record **as it will be written**. The result is typed: `Option<i64>` for an `i64` column.
A nullable column is already flattened: `note: Option<String>` gives `Option<String>`, not `Option<Option<String>>`. `None` means "no value" (the column is `NULL`, or a create left it out). Match `Some(text)` and do not unwrap twice.
On an update, they return the received value when the field was sent. Otherwise they return the **stored** value.
So a client cannot break `ends_at > starts_at` if it sends only one side.
`cs.change(F)` is only what the client sent. `cs.has_change(F)` tells whether the client sent the field.
An error stays on the field that the hook records it against, sent or not.

```rust
use onrush::prelude::*;

fn event_rules(cs: Changeset<Event>) -> Changeset<Event> {
    let (Some(start), Some(end)) = (cs.get(Event::STARTS_AT), cs.get(Event::ENDS_AT)) else {
        return cs; // a create that left out one end: nothing to compare
    };
    if end <= start { cs.add_error(Event::ENDS_AT, "must be after the start") } else { cs }
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = event_rules)]
struct Event {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, one_of = ["draft", "live"])]
    status: String,
    #[rush(email)]
    contact: Option<String>,
    starts_at: i64,
    ends_at: i64,
    #[rush(readonly)]
    published: bool,
}

# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
let repo = Repo::builder().register::<Event>().connect("sqlite::memory:").await?;
repo.sync_schema().await?;

let params = |pairs: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
};

// The hook rejects an inverted range ...
let bad = repo
    .create::<Event>(&params(&[("status", "draft"), ("starts_at", "9"), ("ends_at", "3")]))
    .await;
assert!(matches!(bad, Err(Error::Validation(_))));

// ... a client cannot publish by mass assignment ...
let event = repo
    .create::<Event>(&params(&[
        ("status", "draft"), ("starts_at", "1"), ("ends_at", "3"), ("published", "true"),
    ]))
    .await?;
assert!(!event.published);

// ... a partial update is checked against the stored other end ...
let event = repo.update::<Event>(event.id, &params(&[("starts_at", "2")])).await?;
assert_eq!((event.starts_at, event.ends_at), (2, 3));
let late = repo.update::<Event>(event.id, &params(&[("starts_at", "7")])).await;
assert!(matches!(late, Err(Error::Validation(_))));

// ... and server code publishes with `put`.
let event = repo
    .update_with::<Event>(event.id, Changeset::new().put(Event::PUBLISHED, true))
    .await?;
assert!(event.published);
# Ok(())
# })
# }
```

The hook runs **exactly once per write**, at the write path.
The write path is `create`, `update`, `create_with` and `update_with`, also through `TxRepo` and `ActorRepo`.
It never runs inside `Event::changeset(..)`, which applies the per-field rules only.
So the hook also judges a hand-built changeset, and a value that you `put` after `changeset(..)`. There is no double run to account for.

To preview the verdict of the hook without a write (a live form), call `Event::changeset(&params).validated()`.
It has no stored row, so on an update it judges only what the client sent.

On an update, the order is:

1. the mass-assignment guard
2. load the stored row
3. relax `required` for fields that the client did not send
4. run the hook
5. apply

The hook is therefore *not* relaxed.
A `validate_required` that it calls reads the same merged view as `cs.get(F)`.
It judges the stored value for a field that the client left out.
For example, `status=rejected` requires a `reason`, and a stored blank `reason` fails an update that sends only `status`.
Every built-in `validate_*` helper reads that merged view inside a hook.
The view also holds the key and the managed columns, read-only: `cs.get(Post::CREATED_AT)` reads the stored stamp.
`change` and `has_change` stay empty for them. A `private` column reads `None`. On a create, the key and the stamps read `None`.
A `soft_delete` column reads `None`, because an update never reaches a deleted row.
The `cast_*` conversions touch only what the client sent.

That works in both directions.
A stored row can already break a rule that you added to the hook later (for example an email that no longer passes `validate_email`).
Then every update of that row is rejected, unless the update fixes the value. This is true even for an update that never sends the field, as in Rails.
Write the rule over `cs.change(F)` if it must judge only edits.

The declared per-field rules (`#[rush(email)]`, `max_length`, …) are different.
They judge only the values that a write sets. They never judge a stored value that the write leaves alone.

The stored row costs one extra read for each update of a hooked resource.
That read and the write are **one transaction**:

- On PostgreSQL, the row is locked `FOR UPDATE`.
- On SQLite, the write lock serializes the writers.
- An open `TxRepo` is reused.

So two concurrent one-sided updates cannot both pass against the same stale row.
A hooked update inside `Repo::transaction_with` that was opened with a deferred SQLite mode is refused with an error, because that transaction would not serialize writers. Use the default (`Immediate`).
A `#[rush(private)]` column is never part of the stored view, and `Debug` never prints it.

`Query::update_all` has no single stored row.
So on a resource with a hook, it is **refused** with an internal error that names the hook. This is a programmer error, not a validation failure.
`Query::update_all_skipping_hook` is the deliberate bulk write on the server.
The hook does **not** run, so the engine does not check a cross-field rule on the rows that it writes.

The engine *does* check the per-field rules (`min_length`/`max_length`, `min`/`max`, `email`, `url`, `one_of`) on the values that the changeset sets, `put` values included.
The `readonly`, `private` and server-managed guards still apply.

## Transactions and change notices

`repo.transaction(async |tx| { ... }).await` commits on `Ok` and rolls back on `Err`.
`tx` has the same CRUD surface, and a nested `tx.transaction` is a savepoint.

To decide on stored state and then write, lock first:

- `tx.lock_row::<R>(id)` locks one row until the transaction ends. PostgreSQL runs `SELECT … FOR UPDATE`. On SQLite, the default `Immediate` transaction already holds the only write lock, so the call only checks the mode.
- Read the state after the lock, never before. Every writer that must wait for this one must take the same lock.
- `tx.fetch_locked::<R>(id)` locks the row, then reads it. A missing or soft-deleted row is `None`, never an error. To lock and read a soft-deleted row, use `tx.with_trashed().fetch_locked::<R>(id)` (see [Write a hidden row on purpose](#write-a-hidden-row-on-purpose)). (`lock_row` on a missing row is `Ok` and locks nothing.) The scoped form, `ctx.tx().await.fetch_locked::<R>(id)`, locks only a row that the actor may read. A hidden row is `None` and stays unlocked.
- A typed action locks **only its own row**. A decision on another row, such as the stock of a product, needs `fetch_locked` on that row. SQLite serializes every write transaction, so a missing lock passes each SQLite test. Run a race test on PostgreSQL.
- `tx.count_where::<R>(filter)` counts the matching rows on the open transaction. It is a trusted read with no actor scope.
- `tx.update_with_skipping_hook::<R>(id, changeset)` is the one-row form of `update_all_skipping_hook`. Use it only for a deliberate server-side write.

### Queries inside a transaction

`tx.query::<R>()` is `repo.query::<R>()` on the open transaction.
It has the whole builder: `filter`, `order_by`, `limit`, `offset`, `preload`, `with_trashed`, `first`, `count`, `paginate`, the aggregates and the bulk writes.
Every statement runs on the transaction. It sees the writes that the transaction made, and it commits or rolls back with them.
It is a trusted query: no actor scope applies.

`tx.as_actor(actor)` is the scoped one (`ScopedTx`, the type behind `ctx.tx()`).
Its `query`, `fetch`, `list`, `count` and `find_by` follow the rules of `repo.as_actor(actor)`. The code is the same.
The read scope (`#[policy(read)]`, else the owner rule) is part of every query, and no builder method drops it.
A bulk write carries the write rule as a `WHERE`. A per-record `Access` policy refuses it.
A resource that is not actor-aware is `403`.
Use `ScopedTx::create_with` for an insert and `update_with` or `update_with_version` for a live row.
You can also get this handle directly with `repo.as_actor(actor).transaction(async |tx| { ... })`.

```rust
use onrush::prelude::*;

/// A blog post.
#[onrush::resource]
struct Post {
    #[key] #[auto] id: Uuid,
    #[rush(required)] title: String,
    #[rush(readonly)] published: bool,
    #[rush(actor)] author_id: Uuid,
}

# async fn demo(repo: Repo, author: Uuid) -> Result<()> {
let (drafts, mine) = repo
    .transaction(async |tx| {
        // Lock the rows that the decision rests on. The count is the number of locked rows.
        let drafts = tx.query::<Post>().filter(Post::PUBLISHED.eq(false)).lock_rows().await?;
        // Trusted: a filtered bulk write, in the transaction.
        tx.query::<Post>()
            .filter(Post::PUBLISHED.eq(false))
            .update_all(Changeset::new().put(Post::PUBLISHED, true))
            .await?;
        // Scoped: only the rows that this actor may read.
        let mine = tx.as_actor(Actor::user(author)).query::<Post>()?.count().await?;
        Ok((drafts, mine))
    })
    .await?;
# let _ = (drafts, mine);
# Ok(())
# }
```

- **Notices.** A bulk write in a transaction queues its change notice with the others. It goes out after the outermost commit, and never on a rollback.
- **Cascades.** A bulk delete of a model with relations is a savepoint inside the transaction. A failure in it undoes its own statements only.
  `delete_unless_last` is a savepoint too.
- **`lock_rows()`.** `Query::lock_rows` locks every matching row until the transaction ends, and returns the count. PostgreSQL runs `SELECT … ORDER BY <key> FOR UPDATE`.
  On SQLite the transaction already holds the write lock, so the call counts the rows. A deferred SQLite transaction is refused.
  On the pool it is an error, because a lock that ends with its statement protects nothing.
  `order_by`, `limit`, `offset` and `preload` are refused.
- **Parent-scoped children.** A `#[rush(parent)]` child is reached through its parent: `tx.as_actor(actor).under::<Order>(order_id).await?`.
  `under` reads the parent through the scope of the actor (`404` when hidden), up its own chain.
  Then every read and bulk write of the child carries `order_id = <order>`. A handle without `under` is a `500` that names it.
  There is no automatic narrowing: an action may run on a row that is not the parent, so the code names the parent.

Every committed write also produces a **change notice**.
A notice holds the table, the kind, the ids, the names of the changed non-private columns, the parent key and the action name. It never holds row data or the actor.
Live views and other subscribers follow these notices.
The tests pin these rules:

- A write **outside** a transaction publishes right after its statement succeeds.
- A write **inside** a transaction is buffered on the `TxRepo`.
  The engine publishes nothing until the **outermost** commit succeeds.
  A rollback, an `Err`, or a commit that itself fails (a deferred constraint) publishes nothing.
- A savepoint that rolls back drops its own notices. A savepoint that is released merges them into its parent.
- A write that changed nothing publishes nothing. Examples: an empty update, a bulk write that matched no row, the delete of an absent row.
  A transaction that writes more than 256 rows of one resource collapses them into one coarse bulk notice.
- The **bulk writes** (`update_all`, `destroy_all`, `purge_all`) name the rows they touch.
  - A bounded probe (`SELECT 1 … LIMIT 1001`, same filters) runs first. When it finds at most 1000 rows, the statement returns the ids with `RETURNING`.
  - The notice is an ordinary `Updated`, `Destroyed` or `Purged` notice with these ids. A `#[rush(parent)]` resource gets one notice for each parent.
  - Past 1000 rows, on a composite key, or after `query.coarse_notice()`, the notice is the coarse `Bulk(op)` with the row count.
  - A coarse notice names the parent when the query ran through `ActorRepo::under`.
  - A write over more than 1000 rows does not use `RETURNING`, so its memory does not grow with the row count. `coarse_notice()` also skips the probe.
- A notice of a parent-scoped row carries the parent key on every write, including destroy, purge and restore.
  - The write reads the key with one primary-key `SELECT` before it writes, in the same executor.
  - The notice also goes to the parent topic.
  - An update that moves the row to another parent also publishes a notice for the old parent. A bulk move is coarse and names no parent.
- A cascade delete publishes notices for the children it removes (see below).
  Raw SQL and direct Toasty writes through `repo.db()` publish nothing.
  Say so yourself with `repo.notify_changed_now::<Post>(kind, ids)` or, inside a transaction, `tx.notify_changed::<Post>(kind, ids)`.
- A **cascade delete** notifies the children.
  - A `destroy` (of a resource without `soft_delete`) or a `purge` removes the rows of each declared `has_many` or `has_one` child. The Toasty engine plans these deletes inside the delete of the parent. The ORM reads the reached rows first, on the same executor, and records the notices in the outbox of the parent's notice.
  - Each child table gets the notices of a bulk delete: precise ids (and the parent key) up to 1000 rows, else one coarse `Bulk` notice. Grandchildren get their own.
  - A nullable `belongs_to` detaches the children. They get an `Updated` notice that names the key column (not a `#[rush(private)]` one). A tree (a nullable relation of a model to itself) is detached one level.
  - A required `has_one` (`HasOne<T>`) makes the engine delete the parent with the child. The parent and its children get notices too.
  - A soft delete of the parent does not cascade, so it sends no child notice. A soft `destroy_all` does not cascade either.
  - A bulk `destroy_all`, `purge_all` or `delete_unless_last` cascades as a single delete does, and sends the same notices. See "A bulk delete cascades" below.
  - The cost is one bounded `SELECT` for each reached table. A resource with no relation costs nothing. On PostgreSQL inside a transaction, the reads run under a savepoint (two more statements), so a read that fails gives a coarse notice and does not fail the delete.
  - On PostgreSQL inside a transaction, the read of the parent key (for a `#[rush(parent)]` resource) also runs under a savepoint. A read that fails gives a notice with no parent.
- A **bulk delete cascades** through the declared relations, as a single `destroy` or `purge` does.
  - A model with relations runs one transaction. A model without relations runs one statement, as before.
  - The statements run in this order:
    1. Capture the matched rows of the model in a temporary table. The query filters choose them, so the owner scope, the `under` scope and a policy filter apply. On PostgreSQL this statement also locks the rows (`FOR UPDATE`). A row that a concurrent transaction changes is checked again against the filters, as a plain `DELETE` does.
    2. Read the rows that each relation reaches, for the notices.
    3. Delete or detach each reached table, from the leaves up.
    4. Delete the captured rows.
  - The children come from the captured rows, not from the filter. A filter on the children (`Post::COMMENTS.any(..)`) or on a key that a detach changes therefore still chooses the same parents.
  - A required foreign key deletes the child. A nullable `belongs_to` detaches it (the key becomes `NULL`). The `belongs_to` field decides, not the column. The walk follows grandchildren, required `has_one` parents and trees.
  - A soft `destroy_all` is an `UPDATE` of the marker, so it cascades nowhere. `purge_all` cascades, and it deletes a child with `soft_delete` for good.
  - If one statement fails, the transaction rolls back. No row changes and no notice goes out.
  - No policy or owner rule runs again on a child. A single `destroy` does the same.
  - On PostgreSQL, the role needs the `TEMPORARY` privilege on the database. `PUBLIC` has it by default. Without it, the bulk delete fails with an error that names the privilege, and no row changes.
- Notices are always on. `Repo::builder().change_notices(false)` is the kill switch.
- Two resources that share one table are refused at `connect`, with an error that names both (give one a `#[table = "..."]`). The topic is the table name.

```rust,no_run
use onrush::prelude::*;

/// A blog post.
#[onrush::resource]
struct Post {
    #[key] #[auto] id: Uuid,
    #[rush(required)] title: String,
}

# async fn demo(repo: Repo) -> Result<()> {
let post = repo
    .transaction(async |tx| {
        let post = tx.create::<Post>(&[("title".to_string(), "Hi".to_string())].into()).await?;
        // If something else fails later in the closure, the `Err` rolls the insert back.
        // The engine then never publishes a notice.
        Ok(post)
    })
    .await?;
// The commit succeeded. One `Created` notice for `post.id` went out, after the commit.
// Raw SQL that touched `posts` must say so itself:
repo.notify_changed_now::<Post>(ChangeKind::Updated, [post.id])?;
# Ok(())
# }
```

## Advanced: the Toasty query API

For anything beyond the op set of the builder, use Toasty directly:

```rust,no_run
// Illustrative. `Post::filter` and `Post::fields()` depend on the exact Toasty model
// that your own schema generates. No single `Post` in this doctest could
// make the commented-out call resolve.
use onrush::prelude::*;

# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await?;
let db: &toasty::Db = repo.db();
let mut conn = db.connection().await
    .map_err(|e| Error::internal(format!("could not acquire connection: {e}")))?;
// From here, use the typed query builders of Toasty, for example:
// Post::filter(Post::fields().published().eq(true)).all().exec(&mut conn).await
//     .map_err(onrush::orm::map_toasty_err)?;
# let _ = conn;
# Ok(())
# })
# }
```

`onrush::orm::map_toasty_err` translates Toasty errors into the vocabulary of onrush (the same mapping that the framework paths use). So hand-written queries report errors in the same way.

## Typed JSON in text columns

For a document in a text column, use `#[rush(private)] payload: JsonDoc<Day>` inside `#[onrush::resource]`. Derive Clone, Debug, Serialize and Deserialize on Day. Create a changeset with `Changeset::new().put_json(Report::PAYLOAD, &day)?`. Read `&report.payload.0` directly. Use `Option<JsonDoc<Day>>` for a nullable column. A required document needs a value on create. Use `readonly` in place of `private` only if all readers can see the encoded document as a JSON string. Documents are server-set and excluded from client filters and sorting. Store searchable keys in their own columns.

The resource attribute supplies `#[column(type = text)]`. Add it yourself with the long-form Toasty derive. The ORM spells this type `onrush::orm::Json<T>`. The prelude uses `JsonDoc` to leave the HTTP response type `Json` available.

To keep a String field, use the adapter. Declare a constant such as `const DATA: JsonColumn<Self, Day> = JsonColumn::new(Self::PAYLOAD, |row| &row.payload);` on a resource with a private or readonly String column. Use `Self::DATA.read(self)?` and `Changeset::new().put_json(Self::DATA, &day)?`. A writable column takes `onrush::orm::Writable` as the third type parameter. This helper keeps the existing storage and visibility. The application still owns document validation and format upgrades.

## Read children across a workspace

Inside a business-scoped actor transaction use `tx.across::<Shop, Sale>().await?.filter(Sale::PAID.eq(true)).all().await?`. The parent query applies the current scope. The child query applies its own read rule and excludes other shops. An empty set returns no sales. The result only supports reads. Use `under` for writes. The database checks the parent scope in an IN subquery. Application memory and the number of bind parameters no longer grow with the number of visible parents.
