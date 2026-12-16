# ADR 0004 — Struct-form action arguments (`#[derive(ActionInput)]`, B1b v2)

- Status: **accepted; P0, P1 and P2 are done.** P2 (docs and examples) added the edge zeroing of
  secret params (`ActionSpec::scrub_secrets`, section 6) and the `archive` action of
  `examples/blog`. The auth input structs of ADR 0003 are the next item.
  P1 deviations: (1) a blank text input counts as missing (a text column argument keeps the empty
  string), so a required `reason` must say something; (2) the MCP edge also refuses a hand-built
  spec with a secret at boot, beside the compile error; (3) `ActionCall`'s old name `ActionInput`
  is now the trait and the derive, with no alias; (4) the cast is data-driven in `onrush-orm`
  (`InputSchema::cast`) and the derive emits only const data, so there is one cast path; (5) the
  auth input structs of ADR 0003 are not part of P1.
- Original status line:
  **accepted, not started.** The maintainer accepted the recommendation of every
  decision G1 to G11 (section 9) on 2026-12-07. G1 amends ADR 0003 F3: secrets are `Secret`
  fields of input structs, not a `secrets(..)` attribute.
- Roadmap item: B1b v2 (`onrush-roadmap-2026-12.md`, row B1b and section 4, "Action arguments are
  a separate, costed piece"). Text: "v2 `#[derive(ActionInput)]` on an onrush-owned schema trait
  (JSON Schema + form fields), no schemars".
- Related: ADR 0001 (`docs/design/0001-resource-schema-and-actions.md`), ADR 0003
  (`docs/design/0003-auth-as-actions.md`, accepted). ADR 0003 F3 and F14 need a decided B1b v2
  shape before auth slices 1 to 3 start.
- Snapshot: file and line references are for `main` at `2eb9ca1a`.

## 0. Recommendation in one paragraph

Add a second argument kind next to the v1 column arguments. Do not replace them. A
`#[derive(onrush::ActionInput)]` struct holds the values that an action **reads** but does not
write as columns: a reason, a count, a date, a token, a password. The action names the struct as a
typed parameter (`fn snooze(&self, input: &Snooze)`), so the macro reads the type from the
signature and no attribute is necessary. The field attributes reuse the `#[rush(..)]` validation
words (`min_length`, `max`, `one_of`, `email`, `datetime`, `decimal`, …). The **type** decides
requiredness (`Option<T>` is optional) and secrecy (`Secret` is a secret). The derive emits one
const `InputSchema` (plain data, no `serde_json`, no `schemars`) and one cast function that goes
through the same `Changeset` casts and validators as a resource. So the messages and error keys
are the same. Every edge reads one merged list of action inputs (the column arguments plus the
struct fields), so JSON, OpenAPI, MCP, the derived pages and the admin each get one code path.
Secrets are the `Secret` field type. There is **no separate `secrets(..)` attribute**: the auth
library ships small input structs (`onrush::auth::input::NewPassword`, …), and `ctx.secret("password")`
reads a secret by name from any input. A `Secret` field together with the `mcp` edge is a compile
error. The dispatch struct that has the name `ActionInput` today becomes `ActionCall` (a breaking
rename, allowed pre-1.0). Ship it in three phases: (P0) one shared input model across the edges, with
no visible change; (P1) the derive, `Secret`, and the engine; (P2) docs and examples. Leave `Vec`,
enum derives and typed `run_with` for later decisions.

## 1. What exists (v1)

**Declaration (macro).**
- `#[action(args(Post::TITLE))]` takes a field handle or a string name
  (`crates/onrush-macros/src/actions.rs:47-61`, `ActionAttr` at `:63-70`).
- The parser knows `args`, `edges` and `many` only (`actions.rs:74-140`). The "unknown option"
  error lists them (`:136-138`). `edges()` with no edge is an error (`:120-124`).
- Each argument must be a writable field of `Self`: a `FieldRef<Self, _>` type check
  (`typed::arg_name`, `crates/onrush-orm/src/action.rs:612`) and a const assert against
  `__RUSH_WRITABLE` (`actions.rs:439-472`).
- The spec stores the names in `ActionSpec::accepts` (`actions.rs:554-574`,
  `crates/onrush-orm/src/resource.rs:382-460`).
- `check_shape` allows four signatures: `fn(&self)`, `async fn(&self, ctx)`, `fn()` and
  `async fn(ctx)` (`actions.rs:792-875`). There is no other parameter.

**Engine.**
- `declared_args_as` casts only the declared names through `R::changeset`. An absent or blank
  non-nullable argument is `missing_argument` "is required" (`action.rs:1089-1172`).
- The cast runs before the transaction, in `prepare_member` (`action.rs:845-885`) and in
  `run_collection` (`action.rs:1020-1069`).
- The cast arguments are **layered into the written changeset** (`action.rs:913`, `:1063`). A
  column argument is therefore a write, not only an input.
- `ActionContext::args()` gives the cast `Changeset` (`action.rs:471-531`, `args` at `:494`).
- The dispatch struct `ActionInput { id, params: BTreeMap<String, String> }` derives `Debug`
  (`action.rs:31-37`). It is in the prelude (`crates/onrush/src/lib.rs:271`).

**Schema types.**
- `FieldType` (`resource.rs:56-80`, `#[non_exhaustive]`), `FieldTypeOf` for `String`, `i64`,
  `f64`, `bool`, `Uuid` and `Option<T>` (`resource.rs:85-118`).
- `Constraint` (`resource.rs:123-160`, `#[non_exhaustive]`). `FieldSpec` (`resource.rs:164`).
- Requiredness of an argument comes from `R::nullable_input_fields()` (`resource.rs:823`), not
  from the `Required` constraint.
- `ResourceSchema::action_args` maps `accepts` to `FieldSpec`s (`resource.rs:598-606`).
- `ScalarKind` (`crates/onrush-orm/src/aggregate.rs:62`) is for aggregates only. Not relevant here.

**Edges.** Each edge rebuilds the argument list from `action_args` plus `nullable_input_fields`:
- JSON: `to_params` flattens scalars to strings and refuses arrays and objects
  (`crates/onrush-json/src/lib.rs:1706-1727`). `run_action` / `run_collection_action`
  (`:833`, `:796`). `/schema` (`:895`). OpenAPI request body (`action_operation`, `:1207`,
  argument loop `:1241-1257`) through `field_property` (`:1509`).
- MCP: `build_input` (`crates/onrush-mcp/src/crud.rs:612-660`) and a **second**, separate
  field-to-JSON-Schema mapper (`input_schema`, `crud.rs:706`, loop `:830-915`).
- Derived HTML: collection forms (`crates/onrush-web/src/crud.rs:1798`, args at `:1828`), member
  forms with a prefill from the record (`show_page`, `:1881`, args at `:1909`), and the submitted
  args filter (`action_args`, `:2444`). Inputs come from `form_for::field_for`
  (`crates/onrush-web/src/form_for.rs:127`).
- Admin: `onrush_admin` mounts the same engine (`crates/onrush-admin/src/lib.rs:139`), so it gets
  what the derived pages get.

**Prior art that is not connected.** `onrush-mcp` has its own `ArgSchema` trait
(`crates/onrush-mcp/src/schema.rs:41`) and `#[derive(ArgSchema)]`
(`crates/onrush-macros/src/lib.rs:3806`) for `#[mcp_tool]`. It is serde-driven, MCP-only, and has
no validation and no form fields.

**Uses of v1 `args(..)`:** `examples/blog/src/lib.rs:237` (`draft`),
`examples/bench-resources/src/models.rs:412` (`draft`), tests in `onrush-orm`, `onrush-json`,
`onrush-mcp`, `onrush-web`, `onrush-admin`, five trybuild cases, and the docs
(`resources-orm.md`, `attribute-reference.md`, `json-api.md`, AGENTS.md, CHANGELOG).

## 2. Use cases that v1 cannot serve

| # | Use case | Example | v2 |
|---|---|---|---|
| U1 | A free-text reason that goes to an audit row, not a column | `archive(reason)` | yes: `String`, `max_length` |
| U2 | A count | `extend_trial(days: 1..=90)` | yes: `i64`, `min`/`max` |
| U3 | A closed choice | `set_priority(level)` | yes: `String` + `one_of` |
| U4 | An optional date | `snooze(until)` | yes: `Option<i64>` + `datetime` |
| U5 | An amount | `refund(amount)` | yes: `i64` + `decimal` |
| U6 | A reference to another row | `reassign(to: Uuid)` | yes: `Uuid`; the body checks it through `ctx.tx()` |
| U7 | A flag | `close(notify: bool)` | yes: `bool` |
| U8 | A password, a token | `reset_password(token, password)` | yes: `Secret` |
| U9 | A password and its confirmation | `change_password(password, password_confirmation)` | yes: `Secret` + struct-level `validate` hook |
| U10 | A list of ids or tags | `tag(tags: Vec<String>)` | **not in v2.0** (G6) |
| U11 | A nested object | `ship(address: Address)` | **refuse** |
| U12 | A file | `import(csv)` | **refuse**: attachments stay a separate path |
| U13 | Free JSON | `configure(settings: Value)` | **refuse**: no schema, no form |

Why refuse U11 to U13:
- The params are a flat `BTreeMap<String, String>` on every edge (JSON `to_params`, MCP
  `build_input`, HTML forms). Nested shapes need a second wire format.
- An HTML form cannot show a nested object or free JSON in a useful way.
- `#[mcp_tool]` with `ArgSchema` already covers tool-only shapes.

## 3. Proposed surface

### 3.1 The input struct

```rust
use onrush::prelude::*;

/// Why the post is archived.
#[derive(onrush::ActionInput)]
pub struct ArchiveInput {
    /// Shown in the audit log.
    #[rush(max_length = 500)]
    reason: String,
    /// Tell the author by mail.
    notify: bool,
    /// Bring the post back on this date.
    #[rush(datetime)]
    until: Option<i64>,
}
```

Rules:
- The struct is concrete and `'static`, with named fields. No generics, no lifetimes, no tuple
  struct, no enum (compile errors).
- The derive emits `impl ActionInput for ArchiveInput`. The fields stay private. The body reads
  them as plain fields, because the impl is in the same module.
- The first `///` paragraph of the struct and of each field is the public description, as on a
  resource. `#[doc(hidden)]` on a field and `#[rush(describe = false)]` on the struct opt out.
- Field attributes: `min_length`, `max_length`, `min`, `max`, `email`, `url`, `one_of`,
  `textarea`, `datetime`, `decimal`. The same type checks as on a resource apply (for example
  `one_of` on text only, `min > max` is an error).
- Struct attribute: `#[rush(validate = path::fn)]`, a `fn(Changeset) -> Changeset` hook. It runs
  after the field rules. Use it for cross-field rules (`validate_confirmation`,
  `changeset.rs:704`).
- Refused with a targeted error: `required` ("the type decides: a non-`Option` field is
  required"), `readonly`, `private`, `actor`, `skip`, `parent`, `created_at`, `updated_at`,
  `soft_delete`, `attachment`, and Toasty attributes (`#[key]`, `#[unique]`, …). The message says
  "an input field is not a column".
- Refused field names: `id`, `ids`, any name that starts with `_` (`_method`, the CSRF field).
  These names are taken on the edges.

### 3.2 How the action names it

The input is a typed **parameter**. The macro reads its type from the signature.

```rust
#[onrush::actions]
impl Post {
    /// Archive the post with a reason.
    #[action]
    fn archive(&self, input: &ArchiveInput) -> Result<Changeset> {
        Ok(Changeset::new().put(Post::ARCHIVED, true))
    }

    /// Archive, and write an audit row.
    #[action(edges(html, json))]
    async fn archive_logged(&self, input: &ArchiveInput, ctx: &ActionContext) -> Result<Changeset> {
        let mut tx = ctx.unscoped_tx().await;
        tx.create_with::<AuditLog>(Changeset::new().put(AuditLog::NOTE, input.reason.clone())).await?;
        Ok(Changeset::new().put(Post::ARCHIVED, true))
    }

    /// Start a draft from a title and a template name.
    #[action(args(Post::TITLE))]
    fn draft(input: &DraftInput) -> Result<Changeset> { /* collection action */ }
}
```

The allowed shapes (`check_shape` grows from four to eight):

| Kind | Without input | With input |
|---|---|---|
| member, sync | `fn x(&self)` | `fn x(&self, input: &T)` |
| member, async | `async fn x(&self, ctx: &ActionContext)` | `async fn x(&self, input: &T, ctx: &ActionContext)` |
| collection, sync | `fn x()` | `fn x(input: &T)` |
| collection, async | `async fn x(ctx: &ActionContext)` | `async fn x(input: &T, ctx: &ActionContext)` |

- The input is by reference. `run_many` runs the body once for each id with one cast value.
- A wrong type gives the `on_unimplemented` error of `ActionInput`, with a hint to derive it.
- Code that has only the context (a `prepare` function, a library helper) uses
  `ctx.input::<T>() -> Result<&T>` or `ctx.secret("name") -> Option<&Secret>`. A wrong `T` is a
  500 that names both types.
- Why not `#[action(input = T)]` with `ctx.input::<T>()` only: the body would repeat the type, and
  a mismatch would be a runtime error. Why not a by-value `T`: `run_many` would need `T: Clone`,
  and a `Secret` must not be cloned without need.

### 3.3 How v1 `args(Post::TITLE)` relates

Keep `args(..)`. It is a different thing, not older syntax:

| | Column argument `args(Post::TITLE)` | Input field |
|---|---|---|
| What it is | a writable column of the resource | a value the body reads |
| Written to the row | yes, layered into the changeset | never |
| Rules | the resource's own field rules | the struct's own rules |
| Read in the body | `ctx.args().text("title")` | `input.reason` |
| In a change notice | the column name | never |

- One action can have both (U9 with `register`: `args(User::EMAIL)` plus a password input).
- A name must not be both. An input field whose name is a field of the resource (writable or
  queryable) is a compile error: "`title` is a column of Post; use `args(Post::TITLE)`". This also
  stops the derived show page from pre-filling an input from the record.
- G2 asks whether to rename `args(..)` to say "columns". The recommendation is no.

### 3.4 Secrets: the `Secret` type, and `secrets(..)` as a subset

- `onrush::Secret` (in `onrush-core`, re-exported in the prelude) is the only secret type. A field
  of type `Secret` or `Option<Secret>` is a secret. There is no `#[rush(secret)]` attribute: a
  `String` with a flag could still print, so the type is the flag (G4).
- A `Secret` field takes `min_length` and `max_length` only. Other attributes are errors.
- The names that ADR 0003 section 4.2 fixed stay: `Secret`, `ctx.secret(name)`,
  `Secret::expose()`, the JSON schema `{"type":"string","format":"password","writeOnly":true}`, and
  the compile error with `mcp`.
- `secrets(..)` is the special case "an input struct with `Secret` fields only". G1 decides if it
  has its own attribute spelling.

**ADR 0003 actions, way A (recommended): input structs from the library.**

```rust
// In onrush-auth (library-owned, so a fix ships with `cargo update`):
pub mod input {
    /// A new password.
    #[derive(onrush::ActionInput)]
    pub struct NewPassword {
        /// The new password.
        #[rush(min_length = 12, max_length = 128)]
        pub password: Secret,
    }
    /// A token from a mail link and a new password.
    #[derive(onrush::ActionInput)]
    pub struct ResetPassword {
        /// The token from the reset link.
        #[rush(max_length = 256)]
        pub token: Secret,
        /// The new password.
        #[rush(min_length = 12, max_length = 128)]
        pub password: Secret,
    }
    // ConfirmEmail { token }, ChangePassword { current_password, password }
}

// In the app (the scaffold writes this):
use onrush::auth::{actions as auth, input};

#[onrush::actions]
impl User {
    /// Create an account.
    #[action(edges(none), args(User::EMAIL), prepare = auth::hash_new_password)]
    async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset> {
        auth::register::<User>(ctx).await
    }

    /// Set a new password with a reset link.
    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn reset_password(&self, input: &input::ResetPassword, ctx: &ActionContext) -> Result<Changeset> {
        auth::reset_password(self, ctx, RESET_TOKEN_TTL).await
    }
}
```

- An app with other bounds writes its own struct. The library helpers read `ctx.secret("password")`
  and `ctx.secret("token")`, so they work with any struct that has these field names.
- The `prepare` functions read the same names.
- The unused `input` parameter is allowed. A body may also read `input.password.expose()`.

**Way B (only if G1 keeps the ADR 0003 F3 spelling): `secrets(..)` as attribute sugar.**

```rust
#[action(edges(none), args(User::EMAIL),
         secrets(password(min_length = 12, max_length = 128)),
         prepare = auth::hash_new_password)]
async fn register(ctx: &ActionContext) -> Result<Changeset> {
    auth::register::<User>(ctx).await
}

#[action(edges(none), secrets(token(max_length = 256), password(min_length = 12, max_length = 128)),
         prepare = auth::hash_new_password)]
async fn reset_password(&self, ctx: &ActionContext) -> Result<Changeset> {
    auth::reset_password(self, ctx, RESET_TOKEN_TTL).await
}
```

- `#[onrush::actions]` expands `secrets(a, b(min_length = n))` to a hidden
  `#[derive(onrush::ActionInput)] struct __UserRegisterInput { #[rush(..)] a: Secret, .. }` and
  sets it as the input of the action.
- So the schema, the cast, the 422 keys, the JSON schema and the `mcp` compile error are those of
  way A, byte for byte. `secrets(..)` together with a typed input parameter is a compile error.

## 4. The onrush-owned schema trait

### 4.1 What it exposes (in `onrush-orm`, plain data)

```rust
pub trait ActionInput: Sized + Send + Sync + 'static {
    /// The fields, in declaration order. Const, so the spec stays `&'static`.
    const SCHEMA: InputSchema;
    /// Cast and validate the raw params. Errors are keyed on field names.
    fn from_params(params: &BTreeMap<String, String>) -> Result<Self>;
    /// A secret field by name (the derive writes this; `None` for every other name).
    fn secret(&self, name: &str) -> Option<&Secret>;
}

#[non_exhaustive]
pub struct InputSchema {
    pub name: &'static str,                 // "ArchiveInput"
    pub description: Option<&'static str>,
    pub fields: &'static [InputFieldSpec],
    pub has_secret: bool,                   // for the const asserts
    #[doc(hidden)] pub cast: fn(&BTreeMap<String, String>) -> Result<Box<dyn ErasedInput>>,
}

#[non_exhaustive]
pub struct InputFieldSpec {
    pub field: FieldSpec,                   // name, FieldType, constraints, description
    pub nullable: bool,                     // `Option<T>`
    pub secret: bool,                       // `Secret`
}
```

- `ActionSpec` gets `input: Option<&'static InputSchema>` and a `const fn with_input`. It is
  `#[non_exhaustive]` with const builders already, so this is additive.
- **One merged list for the edges:** `ResourceSchema::action_inputs(&ActionSpec)` yields
  `ActionInputField { field, nullable, secret, source: Column | Input }`: the column arguments
  first (from `accepts`, `fields` and `nullable_input_fields`), then the struct fields. It replaces
  `action_args` (`resource.rs:598-606`). Every edge iterates this list only.
- **One JSON Schema mapper:** `onrush_orm::schema::json_property(&ActionInputField)`. It replaces
  `field_property` (`onrush-json/src/lib.rs:1509`) for arguments and the loop in
  `onrush-mcp/src/crud.rs:830-915`. It checks `secret` **first**, before the `FieldType` match.
  - As built in P0, it takes a second argument, `JsonDialect` (`OpenApi` or `Mcp`). The two edges
    word the decimal and datetime hints differently, and only MCP adds the decimal `pattern`. One
    wording for both is a visible change, so it needs its own decision.
  - As built in P0, `ResourceSchema` holds the nullable columns (`nullable_inputs`, filled by the
    derive). So `action_inputs` takes only the spec, and an edge cannot pass a wrong list.
- The JSON Schema and the form fields are **not** methods on the trait. The edges build them from
  the data. So `onrush-orm` needs no view types, and a new edge needs no change to the trait.
- `/schema` serializes `input` as a list of `{name, type, nullable, secret, constraints,
  description}`. Secrets show the flag only.

### 4.2 Type mapping

| Rust type | `FieldType` | JSON Schema | Form field | Absent or blank |
|---|---|---|---|---|
| `String` | `Text` | `{"type":"string"}` + `minLength`/`maxLength`/`format`/`enum` | text; `textarea`; email; url; select for `one_of` | `missing_argument` |
| `i64` | `Integer` | `{"type":"integer"}` + `minimum`/`maximum` | number | `missing_argument` |
| `i64` + `datetime` | `DateTime` | `{"type":"string","format":"date-time"}` | `datetime-local` | `missing_argument` |
| `i64` + `decimal` | `Decimal` | string with the decimal `pattern` | number, `step=0.01` | `missing_argument` |
| `f64` | `Float` | `{"type":"number"}` | decimal | `missing_argument` |
| `bool` | `Bool` | `{"type":"boolean"}` | checkbox (the hidden `false` input) | `missing_argument` |
| `Uuid` | `Uuid` | `{"type":"string","format":"uuid"}` | text | `missing_argument` |
| `Secret` | `Text` + `secret` | `{"type":"string","format":"password","writeOnly":true}`, no `example` | `Field::password` (never echoes) | `missing_argument` |
| `Option<T>` | as `T`, `nullable` | `"type": [t, "null"]`; `enum` gets `null`; not in `required` | as `T`, not `required` | `None` |
| `i32`, `u32`, … | refused (G7) | | | |
| `Vec<T>`, maps, nested structs, `Value` | refused (G6) | | | |
| `enum` | refused in v2.0; use `String` + `one_of` (G5) | | | |

- The requiredness rule is v1's rule: a non-`Option` field is required, and a blank value counts
  as missing (`action.rs:1129-1140`). This includes `bool`, as for v1 column arguments.
- The derive uses `FieldTypeOf` (`resource.rs:85-118`) plus `Secret`, so a type alias of `Uuid`
  works as on a resource.

### 4.3 How each edge uses it

- **JSON.** Body unchanged: one flat object. Column arguments and input fields share it. Undeclared
  keys are dropped. OpenAPI and `/schema` list every `action_inputs` entry with one mapper.
- **MCP.** `inputSchema` from the same mapper. The macro emits a const assert:
  `!(<T as ActionInput>::SCHEMA.has_secret && edges.contains(Edges::MCP))`, with the message
  "`register` reads a `Secret`, so it cannot be on the `mcp` edge; add `edges(html, json)` or
  `edges(none)`". The default edges are all edges, so a secret input forces an explicit
  `edges(..)`. A second runtime check in `Mcp::resource` refuses a hand-built spec.
- **Derived HTML and admin.** `collection_views` and `show_page` (`crud.rs:1798`, `:1881`) build
  one field per `action_inputs` entry. A `Secret` is `Field::password`. Only a `Column` field gets
  the prefill from the record. `crud.rs:2444` keeps the declared names of both sources.
- **422.** One `Error::Validation` with the errors of both sources (see section 5). The re-render
  passes the submitted params through `value_from`. `Field::password` never echoes
  (`crates/onrush-view/src/form.rs:743`).

## 5. Validation and casting

- **One path.** The derive emits, for each field, the same calls that the resource derive emits
  (`crates/onrush-macros/src/lib.rs:1052-1135`): `cast_int`, `cast_float`, `cast_bool`,
  `cast_datetime`, `cast_decimal`, `cast_uuid_if`, then `validate_length`, `validate_number`, and
  `unless_blank(validate_email | validate_url | validate_one_of)`. Then the struct hook. Then the
  `missing_argument` check. Then the typed read into `T`.
  - Factor the emitter out of the resource derive into one function over a field list. Both
    derives call it. This makes the messages and keys equal by construction.
- **Order in the engine** (`prepare_member`, `run_collection`):
  1. Cast the column arguments (`declared_args_as`, unchanged).
  2. Cast the input (`InputSchema::cast`).
  3. Merge the two error sets. If either has an error, refuse with one 422. The caller sees every
     error at once.
  4. Run `prepare` (ADR 0003 F4), outside the transaction.
  5. Open the transaction, lock, authorize, run the body.
- In a collection action, an input error always refuses before the body. Only column errors on
  undeclared fields wait for the body (`action.rs:1150-1170`), because the body may `put` them.
- **Blank handling.** As v1: a blank numeric is no value. A blank text is no value. No value on a
  non-`Option` field is `missing_argument` "is required". On an `Option` field it is `None`.
- **The cast value** goes into an internal bundle, `CastArgs { columns: Changeset, input:
  Option<Box<dyn ErasedInput>> }`. `ActionContext` and the prepare context hold a `&CastArgs`.
  - `ctx.args()` stays the column `Changeset`.
  - `ctx.input::<T>()` downcasts. `ctx.secret(name)` calls `ErasedInput::secret`.
- **Interface for the ADR 0003 slice 0 work, which is in progress now.** Ask that branch to:
  - pass a `&CastArgs` (today with `columns` only) into the prepare context, not a bare
    `&Changeset`, so `input` and `secret` plug in later with no signature change;
  - name the prepare context accessors `actor()`, `args()`, and later `input::<T>()` and
    `secret(name)`, the same as `ActionContext`;
  - keep `edges(none)` as `Edges::NONE` in the spec. The `mcp` assert above then passes for it.
  `Filter::is_actor` does not touch this design.
- **Rust callers.** `run_with_args(ACTION, id, &params)` takes the input fields in the same map.
  A typed `run_with(ACTION, id, &ArchiveInput { .. })` is G8.

## 6. Secret handling

- **Type.** `pub struct Secret(Zeroizing<String>)` in `onrush-core`. `zeroize` is already in
  `Cargo.lock` (through the crypto dependencies), so it adds no new crate.
  - No `Clone`, `Display`, `Serialize`, `Deserialize`, `PartialEq` or `Hash`.
  - `Debug` prints `[secret]`. `expose(&self) -> &str` is the only way in.
  - `Secret::new(String)` for tests and for Rust callers.
  - Zeroing is best effort. The cast makes the `Secret`. Then the engine and each edge zero the
    secret values in every params map that they own (`ActionSpec::scrub_secrets`, P2), on success
    and on error. The JSON edge also tries to zero its body (`Bytes::try_into_mut`). This rarely
    works behind a real hyper server: a single-frame body is usually a slice of the shared read
    buffer, and only a uniquely owned buffer is zeroed. Treat the body as not zeroed. Also not
    zeroed, and named in the rustdoc: the bytes that a proxy, the server or the form parser kept,
    and any copy that app code made with `expose()`.
- **Where the plaintext lives, and the fix for each place:**

| Place | Today | Fix |
|---|---|---|
| `ActionCall` (the old `ActionInput`) `Debug` | derived, prints `params` (`action.rs:31`) | manual `Debug`: keys only |
| The written changeset and change notices | not reached: an input is never layered | test that it stays so |
| `ctx.args()` | column arguments only | unchanged |
| 422 body | messages only, no values | test with a long secret that fails `max_length` |
| HTML re-render | `Field::password` never echoes | test both derived forms and the admin |
| Old input in the session | the derived pages keep none | test that no session key has the value |
| OpenAPI, `/schema` | no values, no `example` | test that the documents contain no example for a secret |
| MCP | compile error | trybuild case |
| `tracing` | no span records params today | capture test over a full JSON and HTML run |
| Error text from a cast | a cast error says "is not a valid integer", never the value | test |

- **Tests** (one file, `crates/onrush/tests/secret_leak.rs`): send a marker secret through the
  JSON, HTML and admin edges and through `run_with_args`, with a valid call and with a 422. Assert
  that the marker is in no response body, no captured `tracing` event, no change notice, no
  `Debug` of the `ActionCall`, of `ctx` or of the changeset, and not in the OpenAPI or `/schema`
  documents.

## 7. Migration and what breaks

| Change | Breaks | Who |
|---|---|---|
| `ActionInput` (dispatch struct) renamed to `ActionCall` | yes: a hand-written `Actions::custom` or a direct `Actions::run` call | apps with string actions, `onrush-json`, `onrush-mcp`, the tests listed by `grep -rl ActionInput`, `docs/src/ai-mcp.md`, `attribute-reference.md`, `migrations.md` |
| `ActionInput` is now a trait and a derive in the prelude | yes, but only where the old name was used; the compiler points at each use | same |
| `ResourceSchema::action_args` replaced by `action_inputs` | yes, for code that reads specs (rare outside the workspace) | the three edges |
| `ActionSpec` gets `input` | no (non-exhaustive, const builders) | |
| `check_shape` accepts more shapes | no | |
| `args(..)` | no change | blog, bench-resources, docs keep working |

- Examples: add one input action to `examples/blog` (`archive` with a reason, on `html` and
  `json`) so every edge has a living example. `bench-resources` needs no change.
- Docs: `resources-orm.md` (a doctested guide: the derive example compiles there),
  `attribute-reference.md`, `json-api.md`, `mcp.md` (say when to use `ArgSchema` and when to use
  `ActionInput`), AGENTS.md ("Typed actions"), `upgrading-0.25.md` (the rename), CHANGELOG.
- ADR 0003: amend F3 to point at this design, and section 3.1 to way A (if G1 = A).
- `rush gen`: no change in P1. A later `rush gen action` is out of scope.

## 8. Phasing, effort, tests, risks

**P0. One input model, no visible change (M).**
- `ActionInputField`, `ResourceSchema::action_inputs`, and `schema::json_property` in `onrush-orm`.
- Move JSON, OpenAPI, MCP, derived pages and admin to them. Delete the second MCP mapper.
- Gate: the OpenAPI document, `/schema` and every MCP `tools/list` in the tests are byte-equal
  before and after (snapshot them first).

**P1. The derive, `Secret`, the engine (L).**
- `Secret`, the `ActionInput` trait, `InputSchema`, `#[derive(ActionInput)]` with the shared
  emitter, the eight signature shapes, `CastArgs`, `ctx.input`, `ctx.secret`, the const asserts
  (name collisions, reserved names, `Secret` with `mcp`), the `ActionCall` rename, the manual
  `Debug`.
- ADR 0003 slice 1 waits for P1.

**P2. Docs and examples (S).** As in section 7.

**Later, each its own decision:** G5 (enum derive), G6 (`Vec`), G8 (typed `run_with`), G9
(`ArgSchema` bridge).

**Test plan.**
- trybuild, one case each: every refused attribute; `required`; a refused type (`Vec`, `i32`,
  nested struct, enum, generic); reserved names; an input field that names a column; `Secret` with
  `mcp`; `Secret` with `one_of`; a wrong parameter type; two input parameters; way B with a typed
  parameter (if G1 = B).
- Parity: one table of cases (absent, blank, bad cast, too long, out of range, bad email, not in
  `one_of`) runs as a column argument and as an input field. The status, the error keys and the
  messages must be equal.
- Edge matrix: each type of section 4.2 times JSON, MCP, derived HTML, admin; a member, a
  collection and a `many` action.
- Engine: a prepare function sees the input; one 422 carries column and input errors together;
  `run_many` with one input over three ids.
- The secret-leak test of section 6, on SQLite and PostgreSQL.

**Risks.**
- **Const asserts across crates** (`<T as ActionInput>::SCHEMA.has_secret` in a const item). The
  v1 `has_action` asserts use the same mechanism, so the risk is low. Spike it first in P1.
- **A missed edge.** A new edge that reads `FieldSpec` and ignores `secret` would render a text
  input that echoes. Mitigation: `secret` is checked inside the one shared mapper, and no edge
  reads `InputFieldSpec` directly.
- **Two derives for "a struct of arguments"** (`ArgSchema` and `ActionInput`). This can confuse
  users. Mitigation: one paragraph in `mcp.md`, and G9.
- **Compile time.** One more derive per input struct. The emitter is shared, so the cost is small.
  Measure it under the A10 budget.

## 9. Decisions (accepted 2026-12-07)

**Status note (0.27).** G5 (b) and G8 are built. `#[derive(InputEnum)]` makes a fieldless enum a
field type: the wire name is the snake_case variant name (`#[rush(rename = "..")]` per variant),
the type adds a `one_of` rule to the field schema, and so JSON Schema, MCP, the derived form and
the admin need no new code. `ActionRef<R, I>` and `CollectionActionRef<R, O, I>` carry the input
type (`()` for none). `run_with`, `run_many_with` and `run_collection_with` take `&I` on `Repo` and
`ActorRepo`; they turn the value into the raw params of `run_with_args`, which stays for the edges,
and a guard zeroes the secret values when the call ends. The recommendations below are as accepted
on 2026-12-07.

The maintainer accepted the recommendation of each decision.

- **G1. Spelling of secrets.** Options: (A) the `Secret` field type in an `ActionInput` struct
  only, with library-owned input structs for auth; (B) also the `secrets(..)` attribute of ADR
  0003, as sugar for a hidden input struct; (C) `secrets(..)` only, and struct inputs later.
  Recommend: **(A)**. It meets the intent of F3 ("a subset, not a second design") more strictly
  than B: there is one spelling. It needs a one-line amendment to F3. If F3 stays as written, take
  (B) exactly as section 3.4 specifies it. (C) is the second design that F3 forbids.
- **G2. Keep the name `args(..)` for column arguments.** Options: keep; rename to `columns(..)`
  or `accepts(..)`. Recommend: **keep**. It is shipped in the examples, docs and AGENTS.md. Section
  3.3 defines the two words "column argument" and "input".
- **G3. How the body gets the input.** Options: (a) a typed `&T` parameter, plus `ctx.input::<T>()`
  for code with only a context; (b) `#[action(input = T)]` and `ctx.input::<T>()` only; (c) a
  by-value `T`. Recommend: **(a)**. The type is written once and checked by the compiler.
- **G4. Secrecy by type or by attribute.** Options: the `Secret` type; `#[rush(secret)]` on a
  `String`. Recommend: **the type**. A flagged `String` can still print through `Debug`,
  `Display` and `format!`.
- **G5. Enums.** Options: (a) `String` + `one_of` only in v2.0; (b) a `#[derive(InputEnum)]` on
  unit enums now. Recommend: **(a)** now, (b) as a later item. `one_of` already gives the JSON
  `enum` and the select.
- **G6. Lists (`Vec<T>`).** Options: refuse in v2.0; support `Vec` of scalars now. Recommend:
  **refuse now**. The edges flatten to one string per key; lists need a second wire format and a
  form control. Revisit with a real use case.
- **G7. Integer widths.** Options: `i64` only (as resources); also `i32`/`u32`/`usize` with the
  type range as implied `min`/`max`. Recommend: **`i64` only**, with an error that suggests
  `min`/`max`. Same rule as resources.
- **G8. Typed Rust calls (`run_with(ACTION, id, &input)`).** Options: now (it adds an input type
  parameter to `ActionRef`); later. Recommend: **later**. Rust callers use `run_with_args` with
  string params. The auth router has form params anyway.
- **G9. Relation to MCP `ArgSchema`.** Options: keep both; have `#[derive(ActionInput)]` also
  emit `ArgSchema`; merge. Recommend: **keep both now**. They serve different callers (serde-driven
  tool functions, compared with validated actions). Merge only if users ask for it.
- **G10. The rename of the dispatch struct.** Options: rename `ActionInput` (struct) to
  `ActionCall` and use `ActionInput` for the derive; keep the struct and name the derive
  `ActionArgs`. Recommend: **rename to `ActionCall`**. The roadmap, ADR 0003 and the docs already
  say `ActionInput` for the derive. `ActionArgs` would clash in meaning with `args(..)` and
  `ctx.args()`. Breaking changes are allowed pre-1.0.
- **G11. Input field names that match a column.** Options: a compile error; allowed, with the
  input taking the name. Recommend: **a compile error**. One flat params map serves both sources,
  and the show page would pre-fill an input from the record.
