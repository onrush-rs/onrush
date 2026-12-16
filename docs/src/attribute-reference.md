# Reference

## `#[rush(...)]` attribute table

### Field attributes

These attributes apply to single fields on a `#[derive(Resource)]` struct:

Each attribute has a writing class. The derive writes the class into the handle const (`Post::TITLE`).
A column with no class line is `Writable`: `cast` and `put` accept it. See [Changesets](changesets-validation.md#writing-classes).

| Attribute | Argument | Effect |
|---|---|---|
| `required` | — | The field must be present and not blank. Generates `validate_required` |
| `min_length = N` | `usize` | Minimum character count (text fields). Generates `validate_length(field, Some(N), None)`. 0.23 removed the 0.21 spelling `min_len`. It is now a compile error that names `min_length` |
| `max_length = N` | `usize` | Maximum character count. Generates `validate_length(field, None, Some(N))`. 0.23 removed the 0.21 spelling `max_len`, like `min_len` |
| `email` | — | A text field must look like an email: exactly one `@`, a local part that is not empty, a dotted domain with no empty label, and no whitespace or control characters. This is not an RFC 5322 parse. Generates `validate_email`. JSON Schema `format: email` |
| `url` | — | A text field must be an absolute `http`/`https` URL with a host that is not empty. The scheme match ignores case. No whitespace or control characters are allowed. This is not an RFC 3986 parse: it does not validate the host or path syntax, and it accepts userinfo (`https://user@host`). Every other scheme (`javascript:`, `data:`, `ftp:`) is rejected, so the value is safe as an autoescaped `href`. Generates `validate_url`. JSON Schema `format: uri` |
| `one_of = ["a", "b"]` | string literals | A text field must equal one of the values, **case-sensitively** (`"Live"` is not `"live"`). Generates `validate_one_of`. JSON Schema `enum` with exactly these values |
| `readonly` | — | A column for the server only (it combines with `datetime` and `decimal` since 0.30). It is never mass-assignable. This includes a hand-built `Changeset::cast` that names it: the write paths drop it, like a `private` field. You can set it with `Changeset::put`. It is serialized and queryable, and on create it is its `default = ..`, else `Default::default()`. The value rules (`one_of`, `email`, `url`, `min_length`, `max_length`, `min`, `max`) check each server `put` of the field, never the type default: put the field on every create, or declare a `default`, which the derive checks against the rules. `required` and `textarea` are compile errors there. Schema: `Constraint::ReadOnly` on `queryable_fields`, JSON Schema `readOnly: true`. Class: `ServerSet`. `put` sets it, and `cast` does not compile with it. |
| `parent` | — | The foreign key that a **nested resource** stamps from its parent. Exactly one for each resource. It is not an `Option`, and it has the same type as the key of the parent. It implies `readonly` (never mass-assignable, `put` by the engine, serialized and queryable). It needs the `#[belongs_to(key = <it>, ..)] x: BelongsTo<Parent>` relation, which names the parent model. On every edge, the resource is mounted only nested: derived HTML `resources "/posts" => derived Post { resources "/comments" => derived Comment; }`, JSON `.resource::<Comment>("/api/posts/{post_id}/comments")`, and MCP tools with a required `post_id` argument. A flat mount is a compile or boot error. Metadata: `Resource::parent_field()`. See [Relationships](relationships.md#parent-scoped-resources-rushparent). Class: `ServerSet`. `put` sets it, and `cast` does not compile with it. |
| `references_unchecked` | — | On the key column of a `belongs_to`. A key that a client sends is not checked against the read scope of the target (0.30). Use it only when the app must reference rows that the actor cannot read. A `put` is never checked. See [Authorization](authorization-actors.md#foreign-keys-the-key-must-name-a-row-the-actor-can-read) |
| `min = N` | `i64`, or a decimal on a `Decimal` field | Minimum value (numeric fields). Generates `validate_number` after the type cast of the field (`validate_number_f64` for `f64` fields, so `"4.5"` validates as a float). A `Decimal` field takes a whole number, a decimal literal (`min = 0.01`) or a string (`min = "0.01"`) and compares exactly (`validate_decimal_range`). A bound has at most 28 digits and no exponent. A fractional bound on any other field is a compile error. For `datetime`/`decimal` fields, the bound is in the **stored** units (epoch seconds / cents) |
| `max = N` | `i64`, or a decimal on a `Decimal` field | Maximum value (numeric fields). It takes the same forms as `min` |
| `datetime` | — | Marks a **writable** `i64` (or `Option<i64>`) column that holds Unix epoch **seconds**, UTC. The changeset casts `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM[:SS]` and plain-integer input (`RawChangeset::cast_datetime`). The schema reports `FieldType::DateTime`. `onrush::orm::format_datetime_local` renders the value for a `datetime-local` input. Derived pages, the admin and `form_for` show it in the app zone (`RUSH_TIME_ZONE`). The derived pages and the admin read a form input in the app zone; a hand-written controller uses `conn.local_input::<R>()`. JSON and MCP read UTC |
| `decimal` | — | Marks a **writable** `i64` (or `Option<i64>`) column that holds a fixed-point amount in **hundredths** (minor units, cents). The changeset casts `"12.34"` → `1234` and rejects more than two decimal places (`RawChangeset::cast_decimal`). The schema reports `FieldType::Decimal`. `onrush::orm::format_decimal` renders it again. A `Decimal` field needs no marker: `#[rush(decimal)]` on one is a compile error that says so |
| `scale = N` | `u8`, 0 to 28 | Fixes the decimal places of a `Decimal` or `Option<Decimal>` field (0.30). A write with more places is the field error `too_many_decimals`. A write with fewer is padded (`2.2` is stored as `2.20`). The rule runs on every write path, also for a `put` on a `readonly` or `private` field. The value serializes with exactly `N` places. Schema: `Constraint::Scale`, JSON Schema `pattern`, OpenAPI `x-scale`. A bound with more places than `N`, a `scale` above 28 and a `scale` on another type are compile errors. A `Decimal` field of an `ActionInput` takes it too |
| `default = <literal>` | `bool`, number or string literal | The value of the column when a create does not send it (0.30). It fits the written type: `true` for a `bool`, a whole number for an `i64` (also `datetime` and `decimal`), a number for an `f64`, `"text"` for a `String`, and a number or string for a `Decimal` (`default = "19.90"`, read as text and padded to `scale`). Every create path fills it: derived pages, JSON, MCP, `create`, `create_with` and a collection action. The rules and the hook see the filled value. An update never applies it. `required` still refuses a blank value, and a default fills an absent one. `rush db diff` adds an existing-row column with it as `DEFAULT`. Schema: `Constraint::Default`, JSON Schema `default`. Compile errors: a literal that does not fit the type, a value that `min`, `max`, `min_length`, `max_length`, `one_of` or `scale` refuses, a blank default on a `required` text field, and the combination with `#[key]`, `#[auto]`, `private`, `actor`, `skip`, `parent`, `attachment`, a timestamp or `soft_delete`. A `Uuid` has no default. Allowed with `readonly`. See [Resources & the ORM](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#column-defaults) |
| `textarea` | — | A long text field. `conn.form_for` renders a `<textarea>` |
| `label` | — | The text column that names a row in a `<select>`. One for each resource, a text column that is not `private`, `skip` or `attachment`. A derived form offers a select for a writable `belongs_to` key, and an action input with `#[rush(references = Target)]` does the same, only when the target has a label or a `label_with` function. Metadata: `Resource::label_field()`. See [Controllers](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md) |
| `title = "SKU"` | string literal | The display name of the column (0.31). It replaces the humanized name on every derived page (index header, show label, form label, the list of errors above a form), in `form_for`, on the admin pages, and as the JSON Schema `title` of the field in `/schema`, OpenAPI and the MCP input schemas. Without it the name is the humanized column name (`Unit price`). On a `belongs_to` key it replaces the name of the relation. Compile errors: a value that is not a string literal, an empty value, and the combination with `private` or a relation field. See [Display names and hidden columns](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#display-names-hidden-columns-and-pickers) |
| `hide(index, show, form)` | a list of pages | **Warning: `hide` is layout only. It does not hide the column from JSON, MCP, CSV or `/schema`. For a secret, use `read_if` or `private`.** Leaves the column out of the listed pages of the **derived HTML** (0.31). It is presentation only: JSON, MCP, `/schema` and `Serialize` still carry the column. Use `read_if` (a viewer rule) or `private` (never serialized) to keep a column off an edge. A JSON or MCP mount logs a warning at boot for a column that no read page shows (`hide(index, show)`) and that has no `read_if`. `rush gen resource` warns on `hide=index/show`. A column that one read page still shows gets no warning. Compile errors: an unknown page, an empty list, the combination with `private` or a relation field, and `hide(form)` on a `required` column that has no `default` or on a writable `Uuid` that is not an `Option` (no form could send it). A column that the form hides is still writable: use `readonly` for a server-set column. See [Display names and hidden columns](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#display-names-hidden-columns-and-pickers) |
| `read_if = path::fn` | a path to `fn(&Actor) -> bool` | Who may read the column (0.33, ADR 0042). `true` means this viewer reads it. Every onrush edge asks it for each row that it serves. A viewer who may not read the column gets no key for it (it is absent, never `null`): not in a derived page, the admin, a JSON row, the CSV file, an MCP result, or the audit trail (a change shows `redacted`, with no values). The column is also an unknown field for that viewer in `filter[..]` and `sort` (`400`, the same text as a column that does not exist), and a write of it is dropped, as a key outside `cast` is. `System` and the trusted `Repo` read every column. The rule reads the viewer: use `actor.has_role("manager")` or `actor.is_authenticated()`. `/schema`, OpenAPI and the MCP tool schemas are the same for every viewer: they mark the column (`x-read-restricted`, or a sentence in the MCP description). It is a data rule: `hide(..)` is presentation, `private` hides the column from everybody. A rule that asks for a role of an actor with unresolved claims hides the column. **The `Serialize` of the model ignores the rule:** a hand-written template gets `conn.view(&row).await` (`view_all(&rows)` for a list; `onrush::orm::project_for(&row, &actor)` off a request), never the model (ADR 0061). Compile errors: the key, a `private` column, a `label` column, a relation, the soft-delete marker, a second `read_if`, and a function that is not `fn(&Actor) -> bool`. See [Field read rules](authorization-actors.md#field-read-rules) |
| `choices = path::fn` | a path to `fn(&Actor) -> Filter<Target>` | On the key column of a `belongs_to` (0.31). It narrows the rows that the `<select>` of this key offers, as the viewer reads them. It is a UX filter: the write path does not apply it (use a `#[policy(read)]` on the target to enforce a rule). The filter must be a `Filter` of the target model, or the code does not compile. Compile errors: a column that is not the key of a `belongs_to`, and a `readonly`, `actor`, `private` or `skip` key |
| `skip` | — | Removes this non-key field from the writable set completely. The field is still serialized. Class: `Managed`. No `put`, `cast` or rule compiles with it. |
| `private` | — | Not mass-assignable. Omitted from serialized output (`Serialize`) and printed as `"[redacted]"` in `Debug`. You can set it on the server with `Changeset::put`. Class: `ServerSet`. `put` sets it, and `cast` does not compile with it. |
| `actor` | — | Marks the owner column (`Uuid`, or `i64`). Not mass-assignable (the server stamps it). The write paths drop it from a hand-built `Changeset::cast`. Kept in serialized output. It drives the generated ownership policy and the SQL-level owner scoping. Class: `ServerSet`. `put` sets it, and `cast` does not compile with it. |
| `created_at` | — | Marks an `i64` column that the server stamps once on `create` from the clock of the app (Unix epoch seconds; a test can set the clock). Not mass-assignable and not validated. Kept in serialized output, and queryable with its handle. Class: `Managed`. No `put`, `cast` or rule compiles with it. |
| `lock_version` | — | One managed `i64` column for [optimistic locking](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#optimistic-locking). Starts at 1. Parameter updates require the previously read version. A stale edit returns 409. |
| `updated_at` | — | Marks an `i64` column that the server stamps on every `create` **and** `update` from the clock of the app. The server manages it, like `created_at`. Class: `Managed`. No `put`, `cast` or rule compiles with it. |
| `attachment` | — | Marks an `Option<String>` column that holds the storage key of an uploaded file. It is not mass-assignable and not validated. The write paths drop it from a hand-built `Changeset::cast`. A `put` writes it on create and on update. `Doc::attachment_fields()` lists these columns and `doc.attachment_key(field)` reads one. The upload helpers are `onrush::web::attachments::*`. onrush never publishes docs on it. See [Uploads](uploads.md#first-class-attachments-rushattachment). Class: `ServerSet`. `put` sets it, and `cast` does not compile with it. |
| `sequence` / `sequence(scope = col)` | — / column | A human number that the server assigns on create: 1, 2, 3 (0.31). It counts for the whole table, or for each value of `col`. The numbers have no gap that a failed create caused (the counter is in the transaction of the create), and creates in one scope run one after the other. An `i64` column that implies `readonly`: no form shows it, no client sends it, a `put` on a create is replaced, and an update that writes the number or the scope is a `500`. It needs `#[unique]` (no scope) or the struct attribute `#[unique(col, number)]` (a scope). A destroyed row keeps its number. onrush owns the counter table `rush_sequences`. Compile errors: not an `i64`, a second `sequence`, a missing unique index, an unknown scope column, a scope that is the key, a relation, a lifecycle column, an `Option` or a column that a client can write (use `readonly`, `actor` or `parent`), and a combination with `#[key]`, `private`, `actor`, `skip`, `attachment`, `default`, `datetime`, `decimal`, `readonly`, `parent`, a timestamp or `soft_delete`. See [Resources & the ORM](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#sequences) |
| `soft_delete` | — | Marks a nullable `Option<i64>` marker column (for example `deleted_at`). `destroy` stamps it to hide the row, and does not issue a `DELETE`. Every default read excludes hidden rows. The server manages it (not writable, queryable). It is not in the output schema, OpenAPI or MCP, because no edge returns a hidden row. `Serialize` writes it only when it is set (a `with_trashed` read). A write of a hidden row needs `with_trashed()` on the handle, and the row stays hidden. A soft `destroy` skips the "still used by" `409`: only `purge` keeps it. Class: `Managed`. No `put`, `cast` or rule compiles with it. |

`email`, `url` and `one_of` skip **blank** input. An optional field that you leave empty is not a format error. A `required` field reports only "can't be blank". So a field that is not `required` accepts `""`, outside its `enum` or `format`.

A `JsonDoc<T>` column needs `private` or `readonly`. Use `put_json` for either class. A non-null document needs a value on create. A readonly document serializes as text and stays out of client filters and sorts. See [Typed JSON](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#typed-json-in-text-columns).

### Compile-time rules

The derive rejects constraints with the wrong type **at the attribute, at compile time**. It uses marker traits with `#[diagnostic::on_unimplemented]` messages. Without this, the constraints would fail at runtime in a confusing way:

| Rule | Why |
|---|---|
| Exactly one `#[key]`, named `id`, typed `Uuid` (needs `#[auto]`), or `i64` | The generated `find`/`update`/`destroy` bridges assume one key column named `id`. Its type becomes `Resource::Id`. A composite key made `destroy(id)` delete every row that shares the first key column. A separate non-key `id` column would be mass-assignable. If an `id` column already exists, make it the key |
| `min`/`max` require a numeric field (`i64`, `f64`, or `Option` of them) | On a `String`, they would reject every submit with "is not a valid integer". Use `min_length`/`max_length` for text |
| `min_length`/`max_length` (and `email`, `url`, `one_of`) require a text field (`String` or `Option<String>`) | On an `i64`, they would "validate" the number of digits. Use `min`/`max` for numbers |
| `min`/`max` (or `min_length`/`max_length`) with the lower bound above the upper bound is a compile error | No value satisfies both bounds, so every submit would fail with no clue why |
| `required` is a compile error on a bare `bool` | An unchecked checkbox submits `false`, never *blank*. So `required` can neither express "must be checked" nor fail in a useful way. `Option<bool>` (a tri-state "must answer" field) keeps `required` |
| `skip` is a compile error on a non-nullable, non-`#[auto]` field | The generated INSERT never sets a skipped field, so a column that the database requires would make **every** plain `create` fail. Make it `Option<…>`, mark it `#[auto]`, or set it with `Changeset::put` + `create_with` |
| `created_at`/`updated_at` require an `i64` field | They store a Unix epoch-second timestamp. Each resource has at most one of each. Neither can combine with `#[key]`, `#[rush(private)]`, `#[rush(actor)]` or `#[rush(skip)]` |
| `soft_delete` requires an `Option<i64>` field | The marker must be nullable (a live row is `NULL`). Each resource has at most one. It cannot combine with `#[key]`, `#[rush(private)]`, `#[rush(actor)]`, `#[rush(skip)]` or a timestamp attribute |
| `decimal` on a `Decimal` field is a compile error | The marker is for `i64` minor units. A `onrush::Decimal` field is already exact and needs no marker. The message says to drop it or to declare an `i64` |
| `datetime`/`decimal` require an `i64` (or `Option<i64>`) field | They reinterpret integer storage (epoch seconds / minor units). On a `String`, the convention cannot hold. `decimal` on `f64` is the float-for-money trap that it exists to prevent. The two are mutually exclusive. Each is a compile error on a column that the framework manages (`created_at`/`updated_at`/`soft_delete` are already epoch-seconds columns that the server stamps). One pass reports all marker misuses on a model |
| An unknown attribute is a compile error that lists the valid set | `#[rush(min_lenght = 3)]` reports ``unknown #[rush(...)] field attribute `min_lenght`; expected one of `required`, `min_length`, `max_length`, `min`, `max`, `email`, `url`, `one_of`, `readonly`, `parent`, `textarea`, `scale`, `default`, `label`, `title`, `hide`, `sequence`, `choices`, `read_if`, `references_unchecked`, `skip`, `private`, `actor`, `created_at`, `updated_at`, `soft_delete`, `datetime`, `decimal`, `attachment` — did you mean `min_length`?`` |
| A validation constraint on a field that is not validated is a compile error | `required`/`min_length`/`max_length`/`min`/`max`/`email`/`url`/`one_of` combined with `private`, `actor`, `parent`, `skip`, `readonly`, `created_at`/`updated_at` or `soft_delete` **validates nothing**. `readonly` is the exception: its value rules check the server `put`. The framework never casts or validates those fields as client input. The error points at the constraint, explains why for that marker, and names the fix (for `private`: enforce the rule where the value is set, before `Changeset::put`/`create_with`, or remove `private`). One pass reports all dead constraints on a model |
| A duplicate attribute is a compile error at the second occurrence | The derive rejects a second declaration of any `#[rush(...)]` field attribute, also across two stacked `#[rush]` attrs. Otherwise a repeated bound would keep only the last value without a warning |

Type checks use the *actual* type of the field, so type aliases resolve correctly.

### Struct-level attribute

| Attribute | Argument | Effect |
|---|---|---|
| `validate = path::to::fn` | a path to `fn(Changeset<Model>) -> Changeset<Model>` | The resource-level validation hook. It runs **once per write**, at the repo write path, after the per-field rules, with the record as it will be written. So every edge (HTML, JSON, MCP, `Actions::run`) enforces it. See [the hook](#the-validate-hook) |
| `operations(list, show, ..)` | a list of `list`, `show`, `create`, `update`, `destroy` | The CRUD operations that the generated edges expose (default: all five). An operation that you leave out has no derived page or control, no JSON route or OpenAPI entry, no MCP tool and no `/schema` entry. A request for it is a `404` (HTML) or a `405` (JSON). Rust code is not an edge: `repo.destroy` still runs. An empty list, an unknown name or a repeated name is a compile error. A typed action narrows itself with `#[action(edges(..))]`. See [Choose the operations that the edges expose](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#choose-the-operations-that-the-edges-expose) |
| `title = "Order line"` | string literal | The display name of the resource (0.31). The derived pages use it as the singular name: headings (`New order line`), the page title and flash text (`Order line created.`). It is also the `title` of the schema in `/schema` and of the OpenAPI component. Without it the name is the struct name, split into words (`Order line`). The plural still comes from the mount. A second `title`, an empty value or a value that is not a string literal is a compile error |
| `label_with = path::fn` | a path to `fn(&Model) -> String` | The text that names a row in a `<select>` option and in the link that an index or show page prints for a key (0.31). It reads the whole row, so it can join columns: `"SKU-1 — Widget (12 in stock)"`. A blank result falls back to the key. It replaces `#[rush(label)]`: use one of the two. Pair it with `picker_label_with` for a different text in the picker. The function sees the full row, so it must not print a `private` column. See [Pickers](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#display-names-hidden-columns-and-pickers) |
| `picker_label_with = path::fn` | a path to `fn(&Model) -> String` | The text of an option in a `<select>` only (0.32). The index and show pages, and the links, keep the text of `label` or `label_with`. Use it when the picker needs more than the page: a live price or a stock count next to the name. It needs `label` or `label_with` too. Without it, the picker prints the label text, as before. The function sees the full row, so it must not print a `private` column |
| `sign_in_required` | a flag, no value | An anonymous actor is refused with `401` on every actor-scoped path of the resource (list, count, show, create, writes, actions), before any read policy runs. `System` and signed-in users pass. A derived page sends an anonymous browser to the login page. JSON gives `401`. MCP gives the tool error `authentication required`. It needs an actor-aware resource (`#[rush(actor)]` or a `#[policy]`) or a `#[rush(parent)]` child: a derived, JSON, MCP or admin mount of any other resource panics at startup. See [Sign-in required](authorization-actors.md#sign-in-required) |
| `workspace` | flag | An owner-scoped root resource. Open it with `repo.workspace_for::<Publication>(user_id, id)`. Read children across visible parents with [across](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#read-children-across-a-workspace). |
| `history = draft` | name of a `JsonDoc` field | Enables auditing and retains full document versions, including private values, on creates and single-row updates. Refuses bulk updates. See [document history](audit-trail.md#keeping-document-versions). |
| `audited` | a flag, no value | Every write to the resource appends an audit row in the same transaction: who wrote, what operation, and the changed fields with their before and after values. A `private` or attachment field is recorded as changed and never with a value. `register_all()` registers the table `onrush_audit`. Read the rows with `repo.audit_log::<R>(id)` and `repo.audit_entries()`. See [The audit trail](audit-trail.md) |
| `describe = false` | `bool` | Suppresses every `///`-derived `description` on this resource: the one of the struct and the one of each field (default `true`). onrush publishes only the first paragraph of a doc comment. `#[doc(hidden)]` removes one struct or field. onrush never publishes docs on private, relation, `skip`, soft-delete and attachment fields. A second `describe`, or a non-bool value, is a compile error |

An unknown struct-level attribute is a compile error with an "expected one of …" hint. The key `actions(..)` was removed in 0.26: declare actions with [`#[onrush::actions]`](#typed-actions-onrushactions).

### Form attributes

Use `#[derive(FromParams)]` for a named request struct. Use `BusinessDate` for a day and `BusinessMonth` for a `YYYY-MM` control. See the [editor review exercise](tutorial/editor-review.md) and [typed forms](cli.md#typed-forms-and-saved-drafts).

| `#[form(...)]` | Where | Effect |
|---|---|---|
| `locale = "pl-PL"` | Struct | Fix the locale. Otherwise `parse_form_in` supplies it. |
| `validate = check` | Struct or field | Call a function taking a reference to the parsed value and returning `Result<()>`. |
| `trim` | Scalar | Remove surrounding spaces before parsing. |
| `required` | Scalar | Reject a missing or blank value. |
| `present` | Scalar | Require the control. An optional value can still be blank. |
| `default` | Scalar | Use the type's default for a missing control. |
| `rows` | Map | Read numbered rows such as `lines[3][price]` in index order. |
| `repeated` | Vector | Keep the order of repeated controls. |
| `prefix = "hours_"` | Map | Read controls such as `hours_42` by integer id. Check the ids against the actor's scope. |

### Typed actions (`#[onrush::actions]`)

This is an attribute on an `impl Post { .. }` block, not a `#[rush(..)]` option. Each fn marked `#[action]` is a member action on the stored record. It returns the `Changeset` to apply.

| Form | Meaning |
|---|---|
| `fn name(&self) -> Result<Changeset<Self>>` | sync action |
| `async fn name(&self, ctx: &ActionContext) -> Result<Changeset<Self>>` | async action. `ctx.actor()`, `ctx.arg(Post::TITLE)?`, `ctx.clock()`, `ctx.now()`, `ctx.today()`, `ctx.time_zone()` (the clock and the zone of the app, by value), `ctx.unscoped_tx().await` (the own transaction of the write, not scoped to the actor; it dereferences to `TxRepo`; use `fetch_locked` for a decision on another row), `ctx.tx().await` (the same transaction, scoped; both have `query`; `ctx.tx().await.under::<P>(id).await?.create_with(..)` adds a child row as the actor) |
| `fn name(&self, input: &Snooze) -> Result<Changeset<Self>>` | struct-form arguments. `Snooze` has `#[derive(ActionInput)]`. The async form is `(&self, input: &Snooze, ctx: &ActionContext)`. A collection action takes the same parameter. Field attributes: `min_length`, `max_length`, `min`, `max`, `email`, `url`, `one_of`, `textarea`, `datetime`, `decimal`, `references = Resource` (a `Uuid` or `i64` input that names a resource: the derived form shows a select). `Option<T>` is optional, and `required` is a compile error. A field must not have the name of a column. Types: `String`, `i64`, `f64`, `bool`, `Decimal`, `Uuid`, `Secret`, and a unit enum with `#[derive(InputEnum)]` (wire names in `snake_case`, `#[rush(rename = "..")]` per variant; the schema lists them as `one_of`). A `Secret` field with the `mcp` edge is a compile error. `ctx.input::<T>()` and `ctx.secret("name")` read the cast value |
| `#[action(args(Post::TITLE, "views"))]` | arguments: the own scalar fields of the resource, by typed handle or by name. The engine casts and validates them. They are required unless nullable (a blank value counts as missing) |
| `#[action(edges(json, mcp))]` | the edges that project the action: `html`, `json`, `mcp` (default: all). An unknown or repeated value, or an empty `edges()`, is a compile error. `html` gates `derived … { actions … }` of `routes!` |
| `#[action(edges(none))]` | no edge projects the action. Only Rust code runs it (`run`, `run_with`, `run_with_args`, `run_collection`, `run_many`). It has no JSON route, no OpenAPI operation, no MCP tool, no derived button and no admin form. `/schema` leaves it out. `none` beside another edge, or with `many`, is a compile error. Listing the action in `derived … { actions … }` is a compile error |
| `#[action(prepare = path)]` | an `async fn(&PrepareContext) -> Result<T>` (the path may carry a turbofish: `prepare = verify::<User>`) that the engine runs **before** it opens the transaction (`T: Send + Sync + 'static`). Use it for slow work, such as a password hash. The action must be `async`. The body reads the value with `ctx.prepared::<T>()?`. A missing or mistyped value is a `500` that names the action. The engine authorizes the call first, so a refused caller never reaches `prepare`. `PrepareContext` has `actor()`, `id()`, `args()` and `repo()` (reads only, scoped to the actor). A `422` from `prepare` ends the call before any write |
| `#[action(available = Self::is_open)]` | a `fn(&Self) -> bool` that the derived show page asks before it shows the button of the action (ADR 0017). It is cosmetic: it feeds `actions[].allowed` of the HTML pages only. The engine, the policies, JSON, MCP and Rust callers never read it. The body of the action must check the state itself. A collection action has no row: `available` on it is a compile error |
| `#[action(done = "Order closed.")]` | the flash text of a successful run on the derived pages. The default is `Done: {action}.` with the action name in lower case (`Done: close.`). A bulk run of more than one row adds the count (`Voided. (2 records)`). A catalogue can translate it (`onrush-resource-<name>-action-<action>-done`) |
| `#[action(many)]` | opts a member action in to the bulk form over selected ids. It adds JSON `POST {base}/{name}` with `{"ids": [..]}`, the MCP tool `{resource}_{name}_many`, and the checkboxes of the derived index (list it as `actions many {name}` in `routes!`). `run_many` in Rust needs no declaration. `many` on a collection action, or an action named `{name}_many` beside a `many` `{name}`, is a compile error |
| `fn name() -> Result<Changeset<Self>>` | **collection action**: no receiver. It creates one record through the create path, in one transaction. Async form: `async fn name(ctx: &ActionContext)`. JSON `POST {base}/{name}` answers `201`. Run it with `repo.as_actor(actor).run_collection(Post::ACTION_NAME)` |
| `#[policy(read)]`, `#[policy(create)]`, `#[policy(update)]`, `#[policy(destroy)]`, `#[policy(action = name)]` | a rule for one operation, as a fn in the same impl block. It takes `fn(&Actor) -> Filter<Post>`, `fn(&Actor, &Post) -> Access` (not for `read` or a collection action), or, on a `#[rush(parent)]` child, `fn(&Actor, &Comment, &Post) -> Access` with the locked parent row (not for `read` or a collection action; see [A policy that reads the parent](authorization-actors.md#a-policy-that-reads-the-parent)). Use at most one policy for each operation. A policy **replaces** the default for its operation. An action without a policy takes the `update` policy. A collection action's policy is `fn(&Actor) -> Access` and **adds to** the create rule. A policy for an undeclared action is a compile error |
| `#[invariant(create, update, destroy)]` | a data rule as a fn in the same impl block: `fn(&Post) -> Result<()>` or, on a `#[rush(parent)]` child, `fn(&Comment, &Post) -> Result<()>` with the locked parent row. Name one or more operations. It binds **every** writer, `Actor::System` and the trusted `Repo` included. A refusal is the `Error` that the fn returns (`Error::invalid(..)` is the `422` `_base`). Every invariant must pass, and none replaces a policy. A bulk write over the resource is refused. See [An invariant](authorization-actors.md#an-invariant-a-rule-that-binds-system-too) |
| `#[invariant(aggregate, touched_by(Line), scope = col)]` | an async data rule over sibling rows: `async fn(&Order, &mut InvariantCtx<'_>) -> Result<()>`. It runs once for each touched subject at the end of the transaction, with the subject locked. `touched_by` lists the `#[rush(parent)]` children whose writes touch it. `scope` serializes writers by a column value (an advisory lock on PostgreSQL). Both are optional. It binds every writer. A bulk write over the subject or a `touched_by` resource is refused. See [An aggregate invariant](authorization-actors.md#an-aggregate-invariant-a-rule-over-sibling-rows) |

The macro adds `Post::ACTION_<NAME>: ActionRef<Post>` for each action (`ActionRef<Post, Snooze>` when the action takes an input struct), and an `ActionSpec`.
The `ActionSpec` has kind `Custom`, member, mutating, `accepts` = the arguments, and `description` = the first `///` paragraph.
Run an action with `repo.as_actor(actor).run(Post::ACTION_NAME, id)`, `run_with(Post::ACTION_NAME, id, &input)` (a typed input struct) or `run_with_args`. `repo.run(..)` and `repo.run_with(..)` are the trusted forms.

These cases are compile errors:

- `&mut self`, `self`, or a missing receiver
- the wrong signature for the shape
- an unknown argument field
- an argument that is not a writable field of this resource (an actor, private, readonly, managed or key field, or the handle of another resource)
- a name that collides with an inherent method (the reserved names below)
- a built-in CRUD name (`create`, `list`, `show`, `update`, `destroy`), a relation, or the `ACTION_` handle of a field
- a repeated or unknown `#[action(..)]` option

**Reserved action names.** An action must not use one of these names:

- Toasty and onrush methods: `create`, `create_many`, `update`, `delete`, `all`, `filter`, `fields`, `changeset`, `resource_schema`, `authorize`, `permitted`, `run`, `run_as`, `custom`
- Toasty per-index method prefixes: `get_by_*`, `filter_by_*`, `update_by_*`, `delete_by_*`, `upsert_by_*`, `verify_pair_belongs_to_exists_for_*`
- Route segments of the resource: `new`, `edit`, `schema`, `live`. A collection action is `POST {base}/{name}`, so these names would read as the existing pages and streams
- the legacy flag with a hand-written `impl Actions`

### The `validate` hook

```rust
# use onrush::prelude::*;
fn event_rules(cs: Changeset<Event>) -> Changeset<Event> {
    // On an update, a side that the client did not send reads the stored value.
    let (Some(start), Some(end)) = (cs.get(Event::STARTS_AT), cs.get(Event::ENDS_AT)) else {
        return cs;
    };
    if end <= start { cs.add_error(Event::ENDS_AT, "must be after the start") } else { cs }
}

#[onrush::resource]
#[rush(validate = event_rules)]
struct Event {
    #[key] #[auto] id: Uuid,
    starts_at: i64,
    ends_at: i64,
}
```

- **When it runs.** It runs **once per write, at the write path**, after the per-field rules.
  The write path is `create`, `update`, `create_with` and `update_with`, through `Repo`, `TxRepo` and `ActorRepo`.
  It does not run inside `Resource::changeset(..)`, which does only the per-field rules.
  So `repo.create`/`update`, JSON, MCP and `Actions::run` all enforce it.
  The hook also judges a hand-built changeset, and a value that you `put` after `changeset(..)`. It does not run twice.

  The write path checks the declared per-field rules again on the values that it writes.
  It never does this twice, and never on a stored value that the write leaves alone.
  So a hand-built changeset cannot bypass them either.

  `Changeset::validated()` is a dry preview of the hook. It has no stored row, so on an update it judges only what the client sent.
  Do not call it before you give the changeset to a write path.
- **Partial updates.** On an update, the write path runs these steps in order:
  1. the mass-assignment guard
  2. the load of the stored row
  3. the relaxation of `required` for fields that the client did not send
  4. the hook
  5. apply

  `cs.get(F)` reads the record **as it will be written**.
  If the client sent `F`, it returns the received value. Otherwise it returns the **stored** value.
  The write path loads the row for a resource with a hook (`Repo`, `TxRepo` and `ActorRepo` alike). This is one extra read for each update of such a resource.
  So a client cannot break `ends_at > starts_at` if it sends only `starts_at`.
  On an update, the view also holds the key and the managed columns (`created_at`, `updated_at`, `soft_delete`, `skip`), read-only. A `private` column reads `None`. On a create, the key and the stamps read `None`.

  A blank input on a non-`Option` column keeps the stored value, and the hook sees the stored value for it.
  **Every built-in `validate_*` helper reads this same merged view in the hook.** This includes `validate_required`.
  So a conditional `validate_required(Booking::REASON)` judges a stored blank `reason` on an update that sends only `status`.

  `cs.change(F)`, `cs.has_change(F)` and `cs.changes()` report only what the client sent. The `cast_*` conversions touch only what the client sent.
  A `#[rush(private)]` column is not in the stored view. `Debug` of a changeset prints only the names of the stored columns.
- **Errors stay where they are recorded.** This includes a field that the update did not send. The user must change that field.
  A stored row that already breaks a rule that you added later is rejected on every update that does not fix it.
  To apply a rule only to edited values, write it over `cs.change(F)`.
- A hook that *writes* (`cs.put(Page::SLUG, …)` when `slug` is absent) sees a stored `slug` as present on `repo.update`/`update_with`.
- **`Query::update_all` is refused on a resource with a hook.** It returns an internal error that names the hook.
  This is a programmer error, not a validation failure.
  A bulk write has no single stored row, so the hook cannot judge a cross-field rule.

  `Query::update_all_skipping_hook(changeset)` is the deliberate bulk write on the server.
  The hook does **not** run.
  The per-field rules (`min_length`/`max_length`, `min`/`max`, `email`, `url`, `one_of`) are checked on the values that you set, including `put` values.
  The `readonly`, `private` and server-managed guards apply, and `updated_at` is stamped.
  Without a hook, `update_all` is unchanged.
- **Read and write are one transaction.** This applies to a resource with a hook.
  `Repo::update`, `update_with` and the `ActorRepo` equivalents read the stored row and write in one transaction.
  So two concurrent one-sided updates cannot both pass against the same stale row.
  - On PostgreSQL, the read is `SELECT … FOR UPDATE`. The second update waits, then sees the commit of the first.
  - On SQLite, the transaction takes the write lock first (`BEGIN IMMEDIATE`), so writers run one at a time.

  Inside an open `TxRepo`, the update reuses that transaction (no nesting) and takes the same row lock.
  A hooked update refuses a `transaction_with` that was opened with a deferred SQLite mode, because it would not serialize writers.
  Resources without a hook are not wrapped and cost nothing.
- Each resource has at most one `validate`. To use several rules, compose them in the function.

### Constraints on `#[rush(actor)]`

- It must be an `i64` or `uuid::Uuid` scalar column. The compiler checks this against `RecordId`, and an alias is accepted.
- Keep a `Uuid` owner in its default storage.
  `#[column(type = text)]` on it is refused at connect on PostgreSQL. On SQLite, it makes the own rows of the owner invisible to typed queries.
- The id of the actor must be of the same kind at run time. A mismatch is a 401 on create/list/count/query and a 404 on member actions.
- It must not be a Toasty relation field. It goes on the scalar owner column (`author_id: Uuid`).
- It cannot be the `#[key]` field.
- You cannot combine it with `#[rush(private)]`. The owner is kept in output and `private` hides it. If you combined them, the owner would silently disappear from responses.
- Each resource has at most one.
- `find_by` excludes it, even if it is `#[unique]`. The lookup is unscoped, so the owner column must not be a lookup key.

### Toasty field attributes read by `#[derive(Resource)]`

The model must be a concrete, `'static` struct with named fields. Generics or lifetimes on the type are a compile error. The generated `FieldRef` consts, `Changeset` and ownership impls have nowhere to carry the parameter.

| Attribute | Effect |
|---|---|
| `#[key]` | Marks the primary key. It is not a writable column. `derive(Resource)` requires exactly one, named `id` and typed `Uuid` (which also needs `#[auto]`), or `i64`. No `#[key]`, a composite key, another name or another type is a compile error. The type of the field is `Resource::Id`. Class: `Managed`. No `put`, `cast` or rule compiles with it. |
| `#[auto]` | Auto-increment or database-generated column |
| `#[unique]` | Becomes an `IdentitySpec`. Enables `repo.find_by(T::FIELD, value)` |
| `#[belongs_to(key = fk)]` | Becomes a `RelationshipSpec` with `kind: BelongsTo`. Not part of scalar writes |
| `#[many_to_many(through = Join, editable)]` | On a `#[onrush::resource]` field of type `ManyToMany<T>`. The optional `editable` enables [relationship editors](relationships.md#many-to-many). |
| `#[has_many]` | Becomes a `RelationshipSpec` with `kind: HasMany` |
| `#[has_one]` | Becomes a `RelationshipSpec` with `kind: HasOne` |

### What else the derive generates

- **Typed field handles.** One `pub const` for each scalar column, named in `SCREAMING_SNAKE_CASE` (`title` → `Post::TITLE: FieldRef<Post, String>`).
  Handles build `repo.query()` filters (the compiler checks that operation and type fit).
  `Changeset<R>::put` and `cast` take them (a handle of another model or a value of the wrong type does not compile), `repo.find_by(Post::SLUG, value)` takes a handle and a value of its type, and the name-based changeset rules take a handle wherever a `&str` is accepted.
  They deref to `str` for `errors.get(&Post::TITLE)`.
- **The query bridge** behind `repo.query::<Model>()`. See [Resources & the ORM](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#the-query-builder-repoquerypost).
- **`Debug` + `Serialize`** with structural `#[rush(private)]` redaction.
  `Serialize` omits private fields and relation fields completely. `Debug` prints private fields as `"[redacted]"`.
  The derive *owns* these impls. If you add `#[derive(Debug, serde::Serialize)]` yourself, you get a conflicting-impl error.
  Derive only `Clone` and `toasty::Model` with `Resource`.

## Prelude exports (`use onrush::prelude::*`)

The list follows `crates/onrush/src/lib.rs` (`pub mod prelude`) and the prelude of `onrush-web`.

**Core.** There is one `Result` and one `Error`. `Result<T>` is `Result<T, onrush::core::Error>`, and `Error` implements `IntoResponse`. So handlers write `Result<Response>`, `main` writes `Result<()>`, and `?` works in both.

- `Config`, `Context`, `Environment`, `Error`, `Result`
- `AnyId`, `IdKind`, `RecordId`, `Uuid`

**ORM:**

- `Changeset`, `Repo`, `TxRepo`, `Resource` (the trait *and* the derive macro), `ValidationErrors`, and the `resource` attribute (`#[onrush::resource]`)
- `FieldRef`, `Filter`, `SortDir`, `all_of`, `any_of`, `ManyRel`, `OneRel`, `RelationRef`: typed field handles, relation handles and the query builder
- `Page`, `PageMeta`: the result of `paginate(page, per_page)` and its serialized `meta`
- `Action`, `Actor`, `ActorRepo`, `Access`: actor authorization (`Access` is the answer of a record-level `#[policy]`)
- `ActionContext`, `ActionCall`, `ActionOutput`, `ActionRef`, `Actions`, `CollectionActionRef`: uniform action dispatch and typed actions
- `ActionInput` and `InputEnum` (each the trait *and* the derive macro), `Secret`: struct-form action arguments and the secret field type
- `BelongsTo`, `HasMany`, `HasOne`: relation field types (aliases of the Toasty types)
- `Changed`, `ChangeKind`: after-commit change notices
- `toasty` (re-export)

**Views:**

- `assets`, `Assets`, `HtmxChoice`, `Stylesheet`
- `Field`, `Fieldset`, `Form`, `SubmitRow`
- `SafeHtml`, `escape_html`, `htmx`, `layout`, `crate_dir!`, the `path` module
- `templating`, `safe`, `minijinja`, `context!`: the HTML-file template engine, the re-exported [minijinja](https://docs.rs/minijinja) crate, and its `context!` macro for template contexts
- `json!` (from `serde_json`)

**Web (via `onrush::web::prelude::*`):**

- `Onrush`, `Controller`, `AppRouter`, `RouterExt`, `AppState`, `PolicyRouter`, `StatusCode`
- `DefaultPages`, `ResourcePages`: the derived pages
- `Action`, `Actor`, `AllowAll`, `AuthzContext`, `ConnectionRecheckInterval`, `Policy`, `SharedPolicy`, `SessionAuthVerifier`, `SharedSessionAuthVerifier`, `actor_from_session_unchecked`, `actor_from_session_checked`, `notify_credential_revoked`
- `Result`, `ApiError` (errors render HTML or JSON per request; `ApiError` forces JSON)
- `Conn`, `MemoCache`, `Params`, `Session`, `parse_query`, and the `memoize` attribute
- `api_pipeline`, `browser_pipeline`, `mark_pipeline_covered`, `security_headers`, `OriginConfig`, `origin_verification`, `verify_origin`
- `Cache`, `add_cached_include`, `Cors`, `cors_layer`, `CspNonce`, `CspNonceApplied`, `CspPolicy`, `DevHosts`, `RateLimit`, `rate_limit`
- Cookies: `CookieStore`, `Committed`, `RemovedCookie`, `SameSite`, `UnparsedCookieStore`, `cookie_store`, `signed_cookie_store`, `raw_cookie`
- htmx request and response types (`HxRequest`, `HxTrigger`, `HxRedirect`, `htmx_only`, …)
- Responses: `Html`, `IfNoneMatch`, `fragment`, `fragment_with_flash`, `layout_template`, `page_template`, `page_template_status`, `render_template`, `redirect`, `redirect_for`, `redirect_with_flash`, `conditional`, `etag_of`
- `Flash`, `FlashKind`: typed flash kinds
- `StaticCache`, `StaticPage`, `static_cache`
- Storage and uploads: `LocalStorage`, `MemoryStorage`, `SharedStorage`, `Storage`, `StoreStream`, `FormData`, `UploadLimits`, `UploadedFile`
- The `routes!` macro
- From axum: `Extension`, `Path`, `Query`, `State`, `from_fn`, `from_fn_with_state`, `IntoResponse`, `Response`, `delete`, `get`, `patch`, `post`, `put`, `Json`, `Router`

**Live:**

- `Value` (`serde_json::Value`): the payload that live-view event handlers receive
- `EventResult`, `LiveRegistry`, `LiveSession`, `LiveView`, `Socket`, `StreamAt`, `StreamOp`, `UploadConfig`, `UploadEntry`
- `async_trait`, `live_container`, `live_container_with` (0.23 removed the older names `live_mount`/`live_mount_with`), `live_render`, `live_render_with_cache`, `live_render_with_repo`, `LiveConn` (`conn.live(..)`)

**Pub/Sub:**

- `PubSub`

### Not in the prelude (but re-exported)

The `axum` **crate** is *not* part of the prelude glob. Only the axum items that are listed above are.
`onrush_web` re-exports the full crate at its crate root.
`onrush_view` re-exports the [minijinja](https://docs.rs/minijinja) template engine at its crate root:

- `onrush::web::axum`, the full crate (`Extension` and `from_fn` are already in the prelude)
- `onrush::view::minijinja`: the engine behind the HTML-file templates (its `context!` macro is already in the prelude)

A `rush new` app has no direct `axum` dependency, so bare `axum::…` paths do not resolve there. Always use the `onrush::web::…` form.

## Error → HTTP status mapping

| `Error` variant | HTTP status | Public? |
|---|---|---|
| `Error::BadRequest(msg)` | 400 | Yes |
| `Error::Unauthorized(msg)` | 401 | Yes |
| `Error::Forbidden(msg)` | 403 | Yes |
| `Error::NotFound(msg)` | 404 | Yes |
| `Error::Conflict(msg)` | 409 | Yes |
| `Error::PayloadTooLarge(msg)` | 413 | Yes |
| `Error::Validation(errors)` | 422 | Yes |
| `Error::ServiceUnavailable(msg)` | 503 | Yes (bounded work admission is exhausted: retry later) |
| `Error::Internal(msg)` | 500 | No — message never shown to clients |

`Error::is_public()` returns `false` only for `Internal`. The web layer uses it to decide if the response includes the message or a generic fallback.

## Database error classification

The `map_toasty_err` boundary classifies Toasty database errors:

| Driver error message contains | Mapped to |
|---|---|
| `"unique"` or `"duplicate"` | `Error::Conflict(409)`: a generic message, and column names do not leak. A resource with exactly one single-column `#[unique]` gets `Error::Validation` instead, keyed `taken` ("has already been taken"), so the form re-renders. Several identities or a composite one stay 409 |
| `"foreign key"` | `Error::BadRequest(400)`: a generic message. On a delete it is `Error::Conflict(409)`: the delete counts the blocking rows first and names them (`Product is still used by 3 order lines`), else the generic `these rows are still used by other records` |
| `"no such table"`, `"no column named"`, `"does not exist"`, … (schema drift) | `Error::Internal(500)`: the message on the server has a `sync_schema` or migration hint |
| Anything else | `Error::Internal(500)`: the raw message goes to the server log, and a generic message goes to the client |

## CLI field types

| CLI argument | Rust field type |
|---|---|
| `string`, `text` | `String` |
| `int`, `integer`, `bigint` | `i64` |
| `bool`, `boolean` | `bool` |
| `float`, `real`, `double` | `f64` |
| `uuid` | `Uuid` |
| `datetime`, `date` | `i64` (epoch seconds, `#[rush(datetime)]`) |
| `decimal`, `money` | `i64` (minor units, `#[rush(decimal)]`) |
| `numeric` | `Decimal` (exact; `Option<Decimal>` when the block has no `required`). `{min=0.01,max=999.99}` bounds are exact text, never a float |
| `attachment` | `Option<String>` (`#[rush(attachment)]`) |
| `references`, `belongs_to` | the FK column of the parent key type, and a `#[belongs_to]` relation |

## `FieldType` values (introspection)

| `FieldType` variant | JSON `"type"` | Rust type |
|---|---|---|
| `FieldType::Text` | `"text"` | `String` |
| `FieldType::Integer` | `"integer"` | `i64` |
| `FieldType::Float` | `"float"` | `f64` |
| `FieldType::Bool` | `"bool"` | `bool` |
| `FieldType::DateTime` | `"datetime"` | `i64` marked `#[rush(datetime)]` |
| `FieldType::Decimal` | `"decimal"` | `i64` marked `#[rush(decimal)]` |
| `FieldType::Numeric` | `"numeric"` | `Decimal` (`onrush::Decimal`); JSON/OpenAPI/MCP `{"type":"string","format":"decimal","pattern":…}`. Native `numeric` on PostgreSQL, `TEXT` on SQLite |
| `FieldType::Uuid` | `"uuid"` | `Uuid` (`onrush::uuid::Uuid`); JSON/OpenAPI/MCP `{"type":"string","format":"uuid"}` |

`FieldType` (like `Value` and `ScalarKind`) is `#[non_exhaustive]`. Match it with a `_` arm.

`Option<T>` fields report the `FieldType` of the inner `T`. The absence of a `Required` constraint shows that the field is optional.
