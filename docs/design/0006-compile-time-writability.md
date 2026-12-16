# ADR 0006 — Compile-time writability (`FieldRef<M, T, W>`)

- Status: **accepted** (2026-12-08). This ADR answers Q2 of ADR 0005. The maintainer approved it.
  Decisions W1 to W10 (section 4) and the open questions Q1 to Q9 (section 13) are decided as
  recommended there. "Implementation deviations" (the last section) records where the code differs.
- Snapshot: file and line references are for `main` at `4e75ef41` (release 0.28.0).
- Related: ADR 0005 (typed changesets) made the model and the value type of a handle a compile
  error. This ADR adds the third fact: whether the write path accepts the column at all.
- Verified behaviour: a probe test ran every verb on every column class on SQLite (section 1.3).
  It is not in the repo. The results are real output, cut to the important lines.
- Verified shapes: a throwaway crate models the traits of section 5. It compiles, and section 8
  quotes its real error messages (rustc 1.95). Location: `scratch-adr6/shapes` (not in
  the repo).

## 0. Recommendation in one paragraph

Give `FieldRef` a third type parameter, the writability class: `FieldRef<M, T, W = Writable>`.
There are three sealed markers. `Writable` is a mass-assignable column. `ServerSet` is a column
that only `put` sets (`readonly`, `private`, `actor`, `parent`, attachment). `Managed` is a
column that the framework writes and app code never sets (the key, `created_at`, `updated_at`,
`soft_delete`, `skip`). The derive writes the class into each handle const. `put` and the rules
need `W: Settable`. `cast` needs `W: MassAssignable`. Queries, reads and errors take every class.
The default `W = Writable` keeps every two-argument spelling valid, and it fails closed: a
signature that forgets `W` accepts fewer handles, never more. Before the type change, ship a
runtime slice (P0). The probe found four holes where a misuse **silently succeeds**: `update_all`
writes the key, the timestamps, the soft-delete marker and `skip` columns. A `cast` of the owner
column or of an attachment column writes it. The type change cannot close those holes alone,
because `RawChangeset` and hand-built handles stay. Ship P0 as 0.28.1, and the type as 0.29.0.

## 1. What exists

### 1.1 The handles and the write path

**Handles** (`crates/onrush-orm/src/field.rs`).
- `FieldRef<M, T>` (`:55`): a name and a type marker. `Copy`, `Deref<Target = str>`, `AsRef<str>`
  and `From<FieldRef> for String` (`:83`–`:126`).
- The filter methods live in four `impl` blocks (`:356`, `:415`, `:452`, `:485`).
- `AnyField<R>` (`:961`) erases the value type. `FieldList<R>` (`:1003`) is one handle, a tuple
  of 1 to 16 handles, or a list of `AnyField<R>`.

**The derive** (`crates/onrush-macros/src/lib.rs`).
- One `pub const` per scalar column, for **every** class: key, private, actor and `skip`
  included (`:1817`–`:1846`). The type is always `FieldRef<Model, FieldType>`. Relations get a
  `RelationRef` instead.
- `bridge_fields` (`:813`): every column except the key, `skip`, relations, timestamps and
  `soft_delete`. The bridges write only these.
- `public_fields` (`:821`): `bridge_fields` minus `private`, `actor`, attachment and `readonly`.
  These are `permitted()`, the columns that a derived changeset casts.
- The create bridge sets `public_fields` (`:1311`), `readonly` columns (`:1320`), and `private`
  and `actor` columns when present (`:1332`). It sets **no** attachment column.
- The update bridge sets every `bridge_fields` column that is present (`:1372`).
- The writable guard (`:1970`, `ensure_writable_fields` at `resource.rs:38`) refuses a key that
  is not in `bridge_fields`. It is a 500 that names the key. `rush_create` and `rush_update` call
  it (`:2347`, `:2376`).

**The changeset** (`crates/onrush-orm/src/changeset.rs`).
- Typed `put` (`:1239`) and typed `cast` (`:1438`) take any handle of `R`.
- `drop_external_guarded` (`:928`) drops a **cast** value of a `private` or `readonly` column.
  It does not drop the owner column or an attachment column.
- `finish_create`, `finish_update` and `finish_bulk` (`:997`–`:1028`) run that guard, the field
  rules and the hook.
- The merged view of an update hook holds the non-private `bridge_fields` only (`lib.rs:962`).

**The bulk write** (`crates/onrush-orm/src/query.rs`).
- `update_all` (`:1255`) and `update_all_inner` (`:1293`) call `finish_bulk`, refuse the owner
  and the parent on a scoped query, and stamp `updated_at` unless the changeset puts it (`:1325`,
  "deliberate backdating stays possible").
- `render_update_all` (`aggregate.rs:1379`) writes **any** column of the model. It checks only
  the value kind and `NULL`. It does not call the writable guard.

**Actions.**
- `#[action(args(Post::X))]` is checked at compile time against `__RUSH_WRITABLE`
  (`crates/onrush-macros/src/actions.rs:587`). The runtime check is `declared_args_as`
  (`crates/onrush-orm/src/action.rs:1590`).
- `ctx.arg(F)` and `PrepareContext::arg(F)` take `FieldRef<R, T>` (`action.rs:603`, `:801`).

### 1.2 Column classes

| Class | Handle const | `permitted` | Bridge sets it | Client `queryable` |
|---|---|---|---|---|
| `#[key] #[auto]` (`Uuid` or `i64`) | yes | no | no | yes |
| `#[auto]` on a non-key column | — (toasty 0.12 derive panics: "TODO: better error handling") | — | — | — |
| `created_at`, `updated_at` | yes | no | no (stamped) | yes |
| `soft_delete` | yes | no | no (`destroy` stamps it) | no |
| `skip` | yes | no | no | no |
| `readonly` | yes | no | yes | yes |
| `parent` (implies `readonly`) | yes | no | yes | yes |
| `private` | yes | no | yes | no |
| `actor` | yes | no | yes | yes |
| attachment | yes | no | update only | no |
| `belongs_to` FK (plain) | yes | yes | yes | yes |
| plain writable | yes | yes | yes | yes |

### 1.3 Runtime behaviour per verb (probe, SQLite)

The probe model has one column of each class. "500" is the `ensure_writable_fields` error:
`` `created_at` is not a writable column on `PbPost` (writable: [..]) — a `Changeset::put`/`cast`
key doesn't match any declared field; this is a bug in the calling code (check for a typo, a
relation field, or a #[rush(skip)] column) ``.

| Class | `put` on create/update | `cast` on create/update | `update_all` `put`/`cast` | Hook `get` on update |
|---|---|---|---|---|
| key | 500 | 500 | **writes the key** | always `None` |
| `created_at`/`updated_at` | 500 | 500 | **writes** (both) | always `None` |
| `soft_delete` | 500 | 500 | **writes** (hides or restores the row) | always `None` |
| `skip` | 500 | 500 | **writes** | always `None` |
| `readonly` | writes | dropped, silent | `put` writes, `cast` dropped | stored value |
| `private` | writes | dropped, silent | `put` writes, `cast` dropped | always `None` (by design) |
| `actor`, trusted `Repo` | writes (reassign) | **writes** | **writes** | stored value |
| `actor`, `ActorRepo` | own id ok, other 403 | 403 | 403 (scoped) | stored value |
| `parent`, trusted `Repo` | writes (reparent) | dropped, then 400 "`pb_post_id` is required" | writes | stored value |
| attachment | create: **dropped, silent**; update: writes | create: dropped; update: **writes** (`Repo` and `ActorRepo`) | writes | stored value |
| `belongs_to` FK | writes | writes | writes | stored value |
| plain writable | writes | writes | writes | merged value |

The other verbs:
- `validate_*`, `validate_required`, `add_error`, `errors_on`, `get`, `change`: compile for every
  class. `validate_required(Post::CREATED_AT)` on create is always "can't be blank", a 422 that no
  client can fix. `add_error(Post::ID, ..)` is a 422 keyed `id`.
- Query filters, `order_by` and aggregates: every class works in Rust code, the scoped
  `ActorRepo::query` included (a filter on a `private` column works). The client-facing lists
  (JSON `filter[..]`, `sort`) use `queryable_fields` and stay closed.
- `find_by`: takes `impl AsRef<str>`. A column that is not `#[unique]` (the key too) is a 500:
  "no unique-field lookup for `id` on `PbPost` — find_by is restricted to `#[unique]` scalar
  fields". This ADR does not change it (Q7).
- An action that puts a managed column: the same 500. An action that puts the owner: 403 for a
  user, a write for `System`.
- `#[action(args(..))]` with a non-writable column: a compile error today (`actions.rs:587`).
  `ctx.arg` of an undeclared argument: a compile error for a plain path (ADR 0005, D17).

### 1.4 Bugs that the probe found

Each one compiles, runs, and changes data without an error.

- **B1. `update_all` rewrites the key.** `query().filter(..).update_all_skipping_hook(
  Changeset::new().put(Post::ID, new))` changes the primary key, on a `Uuid` and on an `i64`
  key. The children keep the old key. A later `purge` of the parent does not reach them: the probe
  shows the orphan child after the purge. A scoped `ActorRepo::query` does the same on a resource
  without a hook.
- **B2. `update_all` writes `created_at`, `soft_delete` and `skip` columns.** `put` and `cast` both
  write. `put(Post::DELETED_AT, now)` hides rows with no `Destroyed` notice and no destroy policy.
  `with_trashed().update_all(put(DELETED_AT, None))` restores rows past `restore`. The rustdoc of
  `update_all_skipping_hook` (`query.rs:1272`) says that server-managed columns "cannot be
  mass-assigned". The probe shows that a `cast` of `created_at` writes it.
- **B3. A `cast` of the owner column writes it on the trusted `Repo`.** `drop_external_guarded`
  drops only `private` and `readonly`. AGENTS.md says that the owner column "is not
  mass-assignable". `ActorRepo` refuses it (403), so the hole is in trusted code only.
- **B4. An attachment column.** A `put` on create is dropped with no error. A `cast` on update
  writes a client value into the storage key (`"../evil"` in the probe), on `Repo` and on
  `ActorRepo`. The upload helper (`crates/onrush-web/src/attachments.rs:144`) is the intended
  writer.

Stale text found on the way (fix in P0):
- `field.rs:1`–`:18` says that `put`, `cast` and `validate_*` "accept a handle anywhere they accept
  a `&str`" and that "all existing `&str` call sites keep compiling". Since 0.28 they take handles
  only. The `FieldRef` rustdoc (`:50`–`:53`) still recommends `&[A.name(), B.name()]` for `cast`.
- The private-column error (`lib.rs:1355`–`:1358`) tells the user to write
  `Changeset::put("{name}", ..)`, the string form that 0.28 removed.
- The writable-guard message says "doesn't match any declared field" for `id` and `created_at`,
  which are declared fields. It does not name the class.

## 2. Goals and non-goals

Goals:
- G-a. A `put` on a column that the write path always refuses is a compile error.
- G-b. A `cast` of a column that is never mass-assignable is a compile error.
- G-c. The runtime guards agree with the types on every write path, `update_all` included (P0).
- G-d. No change to reads, filters, ordering, aggregates, errors or `PutValue`.
- G-e. Library code over a generic model keeps a clear path (hand-built handles, `RawChangeset`).

Non-goals:
- Value-dependent rules stay at run time: "the owner may put its own id", "a child of another
  parent is 403". A type cannot see a value.
- `find_by` on a column that is not unique (Q7).
- A redesign of the changeset, the merged view or the bridges.

## 3. Proposed model in one picture

```text
             put   cast  rules  get/change  filter/order/agg  add_error
 Writable     ✓     ✓     ✓        ✓              ✓              ✓
 ServerSet    ✓     ✗     ✓        ✓              ✓              ✓
 Managed      ✗     ✗     ✗        ✓              ✓              ✓
```

`Settable` = `Writable` or `ServerSet`. `MassAssignable` = `Writable`. A `✗` is a compile error
with a message that names the class. The runtime guard (P0) gives the same answer for code that
the types cannot see: `RawChangeset`, hand-built handles and the edges.

## 4. Decisions

**W1. Where the class lives.**
- Options: (A) a third type parameter, `FieldRef<M, T, W = Writable>`; (B) a separate const type
  for managed columns (`ColumnRef<M, T>`); (C) one zero-sized type per column, and a marker trait
  per (model, column) that the derive implements; (D) no type change: a lint, or a scan in
  `#[onrush::actions]` like D17 of ADR 0005.
- Recommend: **(A).**
  - (B) splits the filter API. Every filter method, `order_by`, the aggregates and `child_query`
    must exist on both types, or move to a trait. Its error is a bare `E0308` ("expected
    `FieldRef<Post, Uuid>`, found `ColumnRef<Post, Uuid>`", section 8, B1) with no reason. It has
    two classes only, so it cannot refuse a `cast` of a `readonly` column.
  - (C) gives the best message ("`id` cannot be set by a changeset", section 8, C1). It can also
    carry other per-column facts later (`Unique` for `find_by`). But the derive emits one type and
    several impls per column, in a hidden module per model. Rustdoc shows
    `FieldRef<Post, String, __rush_post::title>` on every handle. The message cannot say *why*
    (key, timestamp, skip) unless the derive writes a trait per reason.
  - (D) covers action bodies only. Hooks, controllers, jobs and seeds stay unchecked.
  - (A) keeps the rustdoc of a writable handle unchanged (`FieldRef<Post, String>`). The message
    names the class and the reason. A missing `W` in a signature narrows it to `Writable`, so a
    mistake fails closed.

**W2. The markers.**
- Three sealed unit structs: `Writable`, `ServerSet`, `Managed`. A sealed trait `Writability` is
  implemented for all three. `Settable` is implemented for `Writable` and `ServerSet`.
  `MassAssignable` is implemented for `Writable`.
- `Settable` and `MassAssignable` carry the `#[diagnostic::on_unimplemented]` text of section 8.
- Recommend: three markers, not one per reason (Q2).

**W3. The class of each column.**

| Column | Class | Why |
|---|---|---|
| plain writable, `belongs_to` FK (not `parent`, not `readonly`) | `Writable` | in `permitted()` |
| `readonly` | `ServerSet` | bridge sets it, `cast` drops it |
| `parent` | `ServerSet` | implies `readonly`; `under` checks the value |
| `private` | `ServerSet` | `put` and `create_with` set it |
| `actor` | `ServerSet` | trusted `put` reassigns; `ActorRepo` checks the value |
| attachment | `ServerSet` | after P0, `put` writes on create too (Q3) |
| `#[key]` (`Uuid` or `i64`) | `Managed` | the database mints it; no bridge sets it |
| `created_at`, `updated_at` | `Managed` | the write paths stamp them |
| `soft_delete` | `Managed` | `destroy` and `restore` own it |
| `skip` | `Managed` | no bridge sets it |

- The derive computes the class from the same flags that build `bridge_fields` and
  `public_fields` (`lib.rs:813`, `:821`). So the class and the runtime lists cannot drift. A
  derive-time `const` assert checks that the `Writable` names equal `__RUSH_WRITABLE`.
- `#[auto]` on a non-key column has no class. Toasty 0.12 does not accept it.

**W4. What each verb accepts.**
- `put`, `validate_length`, `validate_byte_length`, `validate_number`, `validate_email`,
  `validate_url`, `validate_one_of`, `validate_confirmation`, `validate_with`: `W: Settable`.
  A rule on a managed column judges a value that the write never holds.
- `validate_required(impl FieldList<R>)`: each handle `W: Settable`. On a managed column it is
  always "can't be blank" today (section 1.3).
- `cast(params, impl CastList<R>)`: each handle `W: MassAssignable`.
- `get`, `change`, `has_change`, `add_error`, `errors_on`: every `W`.
- Filters, `order_by`, `sum`, `avg`, `min`, `max`, `group_count`: every `W`.
- `ctx.arg(F)` and `PrepareContext::arg(F)`: keep the two-argument spelling, so `W = Writable`.
  An argument is always a writable column, so a non-writable handle is now a type error before
  the D17 assert.

**W5. Lists.**
- Options: (a) one `FieldList<R, Need>` with a capability parameter; (b) two traits:
  `FieldList<R>` (settable handles, for `validate_required`) and `CastList<R>` (writable
  handles, for `cast`).
- Recommend: **(b).** Each trait gets its own `on_unimplemented` text. The tuple macro emits both
  impls (2 × 16 arities). (a) puts a marker type in every bound that the user reads.
- `AnyField<R>` is made only from a writable handle (`From<FieldRef<R, T, Writable>>` and
  `.any()` on `Writable` only). So it fits both traits. No call site outside the docs uses
  `AnyField` today (grep at `4e75ef41`).

**W6. The runtime guard (P0, before the type).**
- `finish_bulk` refuses a key that the bridges do not set (`ensure_writable_fields` with the
  `bridge_fields` list). This closes B1 and B2. The error names the class (W9).
- `drop_external_guarded` also drops a cast value of the owner column and of an attachment
  column. This closes B3 and B4 for code that the types cannot see.
- The create bridge writes an attachment column that a `put` sets, as the update bridge does
  (Q3).
- `updated_at` backdating in `update_all` ends (Q4). The bulk path refuses `updated_at` like the
  per-row paths.

**W7. The escape hatches.**
- `RawChangeset` stays. It bypasses the compile check only. The runtime guard of W6 still
  applies, so it cannot write a managed column either.
- A hand-built handle `FieldRef::<U, T>::new(name)` takes the default `Writable`. It keeps its
  meaning of ADR 0005 T3: the value is typed, the name and the class are checked at run time.
- A deliberate write of a managed column (a data repair) uses `repo.db()` or raw SQL. Document it
  in the upgrade guide.

**W8. Library code (`onrush-auth`).**
- The trait consts (`ApiTokenRecord`, `OAuthUser`, `TotpUser`, `RecoveryCodeRecord`,
  `PasskeyUser`, `PasskeyRecord`) keep the two-argument type, so `W = Writable`. An app overrides
  them with `FieldRef::new(..)` (`docs/src/authentication.md:1220`), and a third argument on the
  trait would break each override.
- The library puts them and filters on them. It never casts them. So `Writable` is not a lie
  for a write. `ID_FIELD` is a lie (the key is `Managed`), but the library only filters on it
  (Q5).

**W9. Error text.**
- The compile messages are in section 8.
- The runtime guard names the class: "`created_at` is a managed column of `Post`
  (`#[rush(created_at)]`): the server stamps it, and no changeset may set it". The same for the
  key, `soft_delete` and `skip`. An unknown name keeps today's typo text.

**W10. Version.**
- P0 is a bug fix with one behaviour change (Q4). Ship it as 0.28.1.
- P1 changes a public type. Ship it as 0.29.0, with `upgrading-0.29.md`.

## 5. Exact signatures

### 5.1 Markers and traits (`onrush_orm::field`)

```rust
pub struct Writable;    // mass-assignable: cast and put
pub struct ServerSet;   // put only
pub struct Managed;     // neither

pub trait Writability: sealed::Sealed {}            // all three
#[diagnostic::on_unimplemented(message = "this column is managed by the framework: a changeset cannot set it", ..)]
pub trait Settable: Writability {}                  // Writable, ServerSet
#[diagnostic::on_unimplemented(message = "this column is not mass-assignable: `cast` cannot copy it from params", ..)]
pub trait MassAssignable: Settable {}               // Writable

pub struct FieldRef<M, T, W = Writable> { /* name, PhantomData<fn() -> (M, T, W)> */ }
impl<M, T, W> FieldRef<M, T, W> {
    pub const fn new(name: &'static str) -> Self;
    pub const fn name(&self) -> &'static str;
}
// Copy, Clone, Debug, Display, Deref<Target = str>, AsRef<str>, From<FieldRef> for String:
// all `impl<M, T, W>`. The four filter blocks: `impl<M, T, W>` with today's bounds on `T`.
impl<R, T> FieldRef<R, T, Writable> { pub const fn any(self) -> AnyField<R>; }
impl<R, T> From<FieldRef<R, T, Writable>> for AnyField<R>;

pub trait FieldList<R> { #[doc(hidden)] fn names(&self) -> Vec<&'static str>; }
// FieldRef<R, T, W: Settable>; tuples of those (1 to 16); [AnyField<R>; N]; &[AnyField<R>]; Vec<AnyField<R>>.
pub trait CastList<R> { #[doc(hidden)] fn names(&self) -> Vec<&'static str>; }
// FieldRef<R, T, W: MassAssignable>; tuples of those (1 to 16); the same AnyField lists.
```

### 5.2 Signatures that change

```rust
// Changeset<R> (changeset.rs)
pub fn put<T, W: Settable, V: PutValue<T>>(self, field: FieldRef<R, T, W>, value: V) -> Self;
pub fn cast(self, params: &BTreeMap<String, String>, fields: impl CastList<R>) -> Self; // R: Resource
pub fn validate_required(self, fields: impl FieldList<R>) -> Self;
pub fn validate_length<T: TextLike, W: Settable>(self, field: FieldRef<R, T, W>, ..) -> Self;
// validate_byte_length, validate_number, validate_email, validate_url, validate_one_of,
// validate_with: the same `W: Settable`.
pub fn validate_confirmation<T, W1: Settable, W2: Settable>(
    self, field: FieldRef<R, T, W1>, confirmation: FieldRef<R, T, W2>) -> Self;
pub fn get<T: ReadValue, W>(&self, field: FieldRef<R, T, W>) -> Option<T::Inner>;
pub fn change<T: ReadValue, W>(&self, field: FieldRef<R, T, W>) -> Option<T::Inner>;
pub fn has_change<T, W>(&self, field: FieldRef<R, T, W>) -> bool;
pub fn add_error<T, W>(self, field: FieldRef<R, T, W>, message: impl Into<String>) -> Self;
pub fn errors_on<T, W>(&self, field: FieldRef<R, T, W>) -> &[String];

// Query<R> (query.rs:767, :1358–:1424) and the TxRepo query (tx.rs:599)
pub fn order_by<T, W>(self, field: FieldRef<R, T, W>, dir: SortDir) -> Self;
pub async fn sum<T: SummableField, W>(self, field: FieldRef<R, T, W>) -> Result<Option<T::Sum>>;
// avg, min, max, group_count: the same `W`.

// onrush-web Conn (extract.rs:808, :869): the FK of a child is `ServerSet` when it is readonly.
pub async fn child_query<R, T, W, P>(&self, fk: FieldRef<R, T, W>, parent: &P) -> Result<Query<'_, R>, Error>;
pub async fn child_record<R, T, W, P>(&self, fk: FieldRef<R, T, W>, parent: &P) -> Result<R, Error>;

// Hidden: `typed::arg_name<M, T, W>` (action.rs:947).
// Unchanged on purpose: ActionContext::arg, PrepareContext::arg (W = Writable, W4).
```

Prelude: no change. The markers are in `onrush::orm` only (Q6). A user names them only to write
the type of a non-writable handle. Inference covers the usual case.

### 5.3 The derive

```rust
// For each scalar column, in `impl Post` (lib.rs:1831):
pub const TITLE: FieldRef<Post, String> = FieldRef::new("title");                       // Writable
pub const PUBLISHED: FieldRef<Post, bool, ::onrush_orm::ServerSet> = FieldRef::new("published");
pub const ID: FieldRef<Post, Uuid, ::onrush_orm::Managed> = FieldRef::new("id");
// A Writable handle omits the third argument, so its rustdoc does not change.
```

`#[derive(ActionInput)]` handles stay two-argument (`Writable`). An input field is always input.

## 6. Examples

```rust
// A member action: server-set columns, as today.
#[action]
fn publish(&self) -> Result<Changeset<Self>> {
    Ok(Changeset::new().put(Post::PUBLISHED, true))       // ServerSet: ok
}

// A controller: the mass-assignment boundary is now checked by the compiler.
let cs = Changeset::new()
    .cast(conn.input(), (Post::TITLE, Post::BODY))           // Writable: ok
    .put(Post::AUTHOR_ID, author);                           // ServerSet: ok (trusted Repo)
// .cast(conn.input(), Post::PUBLISHED)                       // E0277: not mass-assignable
// .put(Post::CREATED_AT, 0)                                  // E0277: managed column

// A hook: reads and errors take every class.
fn rules(cs: Changeset<Event>) -> Changeset<Event> {
    match (cs.get(Event::STARTS_AT), cs.get(Event::ENDS_AT)) {
        (Some(s), Some(e)) if e <= s => cs.add_error(Event::ENDS_AT, "must be after the start"),
        _ => cs,
    }
}

// A query: every class.
repo.query::<Post>()
    .filter(Post::CREATED_AT.gt(since))                      // Managed: ok
    .order_by(Post::ID, SortDir::Desc)                       // Managed: ok
    .all()
    .await?;

// Generic code over a handle: add `W`.
fn newest<R: Resource, T, W>(q: Query<'_, R>, f: FieldRef<R, T, W>) -> Query<'_, R> {
    q.order_by(f, SortDir::Desc)
}
```

## 7. The escape hatch

Use the first level that works.

1. **A derived handle.** Everything in app code.
2. **A hand-built handle**, `FieldRef::<U, T>::new("name")`. Generic library code. It is
   `Writable` by default. The write path checks the name and the class at run time (W6).
3. **`RawChangeset`** with `Changeset::<R>::from_raw`. A name that exists only at run time (the
   attachment helper). The runtime guard of W6 still applies.
4. **`repo.db()` or raw SQL.** A deliberate write of a managed column (a data repair, a
   migration). Say why in a comment.

## 8. Error messages users will see

The shapes crate compiles these cases with rustc 1.95
(`scratch-adr6/shapes/examples/`, the output in `errors.txt`). The text is the real
output, cut to the important lines. Paths are those of the scratch crate; in onrush they are
`onrush_orm::…`.

**A1. A `put` on the key.**
```text
error[E0277]: this column is managed by the framework: a changeset cannot set it
  |     Changeset::<Post>::new().put(Post::ID, Uuid);
  |                              --- ^^^^^^^^ a managed column (`#[key]`, `created_at`, `updated_at`, `soft_delete` or `skip`)
  = help: the trait `Settable` is not implemented for `Managed`
  = note: the server writes this column itself, so a changeset cannot set, cast or validate it;
          for a deliberate server-side write use `RawChangeset` and say why in a comment
help: the following other types implement trait `Settable`
  | impl Settable for Writable {}
  | impl Settable for ServerSet {}
```
In onrush the note says "use `repo.db()`" (W7), because the runtime guard refuses a raw write too.

**A2. A `put` on `created_at`.**
```text
error[E0277]: this column is managed by the framework: a changeset cannot set it
  |     Changeset::<Post>::new().put(Post::CREATED_AT, 5);
  |                              --- ^^^^^^^^^^^^^^^^ a managed column (`#[key]`, `created_at`, `updated_at`, `soft_delete` or `skip`)
  = help: the trait `Settable` is not implemented for `Managed`
```
A `put` on a `skip` column (`Post::NOTE`) and on `soft_delete` give the same text.

**A3. A `cast` of a `readonly` column.**
```text
error[E0277]: this column is not mass-assignable: `cast` cannot copy it from params
  |     Changeset::<Post>::new().cast(&BTreeMap::new(), Post::PUBLISHED);
  |                              ----                   ^^^^^^^^^^^^^^^ not a writable input column
  = help: the trait `MassAssignable` is not implemented for `ServerSet`
  = note: `cast` copies only the writable columns; set a `readonly`, `private`, `actor`, `parent`
          or attachment column server-side with `put`
  = note: required for `FieldRef<shapes::Post, bool, ServerSet>` to implement `CastList<shapes::Post>`
```

**A4. A `cast` tuple with one bad handle.** The caret points at the bad handle.
```text
error[E0277]: this column is not mass-assignable: `cast` cannot copy it from params
  |     Changeset::<Post>::new().cast(&BTreeMap::new(), (Post::TITLE, Post::AUTHOR_ID));
  |                                                                   ^^^^^^^^^^^^^^^ not a writable input column
  = note: required for `(FieldRef<shapes::Post, String>, FieldRef<shapes::Post, Uuid, ServerSet>)`
          to implement `CastList<shapes::Post>`
```

**A5. A rule on a managed column.**
```text
error[E0277]: this column is managed by the framework: a changeset cannot set it
  |     Changeset::<Post>::new().validate_required(Post::CREATED_AT);
  |                              ----------------- ^^^^^^^^^^^^^^^^ a managed column (..)
  = note: required for `FieldRef<shapes::Post, i64, Managed>` to implement `FieldList<shapes::Post>`
```
`validate_length(Post::NOTE, ..)` gives the same message without the `FieldList` note.

**A6. `.any()` on a non-writable handle.**
```text
error[E0599]: no method named `any` found for struct `FieldRef<shapes::Post, bool, ServerSet>` in the current scope
  = note: the method was found for
          - `FieldRef<R, T>`
```

**A7. A handle of another model** (ADR 0005, E1, with the new parameter).
```text
error[E0308]: mismatched types
  |     Changeset::<Post>::new().put(Comment::BODY, "x");
  |                              --- ^^^^^^^^^^^^^ expected `FieldRef<Post, _, _>`, found `FieldRef<Comment, String>`
  = note: expected struct `FieldRef<shapes::Post, _, _>`
             found struct `FieldRef<shapes::Comment, String, Writable>`
```
The `note` line now shows `Writable`. The label keeps the short form.

**A8. A hand-built handle with two arguments.** `FieldRef::<U, String>::new("password_hash")`
in a generic fn compiles: the default fills `W` (`library` in `src/lib.rs`). A bare
`FieldRef::new("x")` with no annotation is `E0282`, as today.

**For comparison, the rejected options.**

B1 (a separate const type):
```text
error[E0308]: mismatched types
  |     Changeset::<Post>::new().put(Post::ID, Uuid);
  |                              --- ^^^^^^^^ expected `FieldRef<Post, Uuid>`, found `ColumnRef<Post, Uuid>`
```

C1 (one type per column):
```text
error[E0277]: `id` cannot be set by a changeset
  |     ...put(Post::ID, Uuid);
  |        --- ^^^^^^^^ unsatisfied trait bound
help: the trait `Settable<Post>` is not implemented for `id`
help: the trait `Settable<Post>` is implemented for `title`
```

P1 turns A1 to A7 into `trybuild` cases in `crates/onrush-macros/tests/ui` (through the real
derive) and pins the stderr.

## 9. Interactions

| Item | Effect |
|---|---|
| `PutValue<T>` | No change. `W` is independent of the value type. |
| `ReadValue`, `TextLike`, `Ranged` | No change. |
| Query builder (filters, `order_by`, aggregates, `preload`) | Every class. The impls gain `W`. |
| `IntoFieldValue<T>` | No change. |
| `RelationRef` | No change. Relations have no class. |
| `ActorRepo` owner and parent checks | No change. They judge values (own id, the parent of `under`). |
| `update_all` | P0 refuses managed columns at run time (W6). Typed: the same bounds as `put`. |
| `RawChangeset` | Unchecked at compile time. The runtime guard applies (W6). |
| `ActionInput` handles | Two-argument, `Writable`. No change. |
| `#[action(args(..))]`, `ctx.arg` | The D17 assert stays. `ctx.arg` refuses a non-writable handle by type. |
| `onrush-auth` trait consts | No change (W8). |
| `onrush-web` `child_query`, `child_record`, attachments | `child_*` gain `W`. Attachments keep `RawChangeset`. |
| JSON, MCP, admin, derived HTML | No change. They send params, not handles. |
| `ValidationErrors::get(&Post::X)` | No change (`Deref` for every `W`). |
| Rustdoc | Writable consts unchanged. Others show the class: `FieldRef<Post, bool, ServerSet>`. |
| Compile time | One more generic parameter. 32 tuple impls instead of 16. Measure `bench-resources`. |

## 10. Why the runtime slice comes first

The types cover typed handles only. Four paths stay outside them: `RawChangeset`, hand-built
handles, the edges, and `update_all` with a `put` that the type allows (a `ServerSet` owner on a
trusted query). B1 to B4 are reachable through those paths today. So P0 fixes the guards, and P1
makes the compiler say the same thing earlier. If P1 never ships, P0 still closes every silent
write.

## 11. Migration impact

Counts are from `grep` over the workspace at `4e75ef41`. Read them as sizes.

| Call site | Count | Change |
|---|---|---|
| Typed `put` of a `Writable` or `ServerSet` handle | most of about 600 | none |
| Typed `put` of a `Managed` handle | 1 (`crates/onrush-orm/tests/bulk_writes.rs:223`, `updated_at` backdating) | remove (Q4) |
| Typed `cast` of a `ServerSet` handle | 3 (`crates/onrush-orm/tests/resource_validation.rs:520`, `:533`, `:598`, attack tests) | move to `RawChangeset`; add the A3 trybuild case |
| Typed `cast` of a `Writable` handle | about 30 | none |
| A written two-argument type of a non-writable derived const | 8 lines in `crates/onrush-macros/tests/ui/pass/derive_{full,uuid,relations}.rs` | add the class |
| Generic helpers over `FieldRef` | `typed_reads_parity.rs:100`, `lifecycle.rs:13`, `onrush-auth/src/actions.rs:439`–`:447` | add `W` where the handle is not writable |
| Framework signatures | section 5.2 | add `W` |
| Tests that assert the writable-guard 500 | 0 | — |
| CLI templates | 0 (they name writable handles only) | — |
| Examples (`blog`, `site`, `bench-resources`) | verify in P1 | expected none |

Docs: `docs/src/changesets-validation.md`, `attribute-reference.md` (one class line per
attribute), `crates/onrush-orm/docs/resources-orm.md` (doctested), `docs/src/uploads.md` (the
attachment column), AGENTS.md ("Changeset gotchas", "Bulk writes", the `readonly` and `private`
bullets), a new `upgrading-0.29.md`, and `changelog.d/` fragments. All in STE.

Breaking changes for an app (each gets a Breaking entry and an upgrade-guide section):
1. (P0) `update_all` refuses the key, `created_at`, `updated_at`, `soft_delete` and `skip`
   columns with a 500 that names the class. Before, it wrote them. This ends `updated_at`
   backdating in a bulk write.
2. (P0) A `cast` of the owner column or of an attachment column is dropped, as a `cast` of a
   `readonly` column is. Before, the trusted `Repo` wrote it.
3. (P0) A `put` of an attachment column on create writes it. Before, the create dropped it.
4. (P1) `FieldRef` has a third type parameter `W`, default `Writable`. A written two-argument type
   of a non-writable handle is `E0308`: add the class, or let inference give it.
5. (P1) A `put` on a managed column is a compile error. It was a 500.
6. (P1) A `cast` of a column that is not writable is a compile error. It was a silent drop (or,
   before P0, a write).
7. (P1) A rule (`validate_*`, `validate_required`) on a managed column is a compile error.
8. (P1) `AnyField` and `.any()` take writable handles only.
9. (P1) Generic code that passes a handle to `order_by`, the aggregates or `child_query` adds a
   `W` parameter.

## 12. Phased plan

Each slice compiles, passes `cargo test --workspace`, clippy and the doctested guides, on SQLite
and PostgreSQL.

**P0. Runtime guards (S). Release 0.28.1.**
- `finish_bulk` (`changeset.rs:1024`) or `update_all_inner` (`query.rs:1293`) refuses every key
  outside the bridge set, with the W9 text. Remove the backdating branch (`query.rs:1324`–`:1329`).
- `drop_external_guarded` (`changeset.rs:928`) also drops the owner column and the attachment
  columns. `Resource::attachment_fields()` already lists the attachment names.
- The create bridge (`lib.rs:1332`) sets an attachment column when `changes` has it.
- `ensure_writable_fields` (`resource.rs:38`) names the class. Fix the stale text of section 1.4.
- Tests: one per bug (B1 to B4), on both backends (the `common/*_cases.rs` pattern). The key
  rewrite test asserts the 500 and that the children keep their parent.
- Docs: AGENTS.md "Bulk writes", `query.rs:1272`, the CHANGELOG under `### Fixed` and
  `### Breaking` (item 1).
- Before the tag: bump the version, so new scaffolds pin 0.28.1.

**P1. The class parameter (M). Release 0.29.0.**
- `field.rs`: the markers, `Settable`, `MassAssignable`, `CastList`, `FieldRef<M, T, W>`, all
  impls generic in `W`, `AnyField` from `Writable` only.
- `changeset.rs`: the bounds of section 5.2.
- `query.rs`, `tx.rs`, `action.rs` (`arg_name`), `onrush-web/src/extract.rs`: add `W`.
- The derive: the class per column (W3), and the `const` assert that the `Writable` names equal
  `__RUSH_WRITABLE`.
- `onrush` facade: re-export the markers in `onrush::orm`.
- trybuild: A1 to A7. Update the three `ui/pass` files.
- Migrate the call sites of section 11.

**P2. Docs sweep (S–M).** In the same release as P1.
- The chapters and AGENTS.md of section 11. `upgrading-0.29.md` with one section per item 4 to 9.
  `rush gen` templates need no change; check the CLI `AGENTS.md.in`.

**P3. A truthful merged view (S; Q8). Done (branch `feat/hook-merged-managed`).** The update
hook's merged view also holds the key and the managed columns, read-only. Then `cs.get(Post::ID)`
in a hook reads the row's key instead of `None`.

**Test plan.**
- The B1 to B4 regression tests (P0).
- trybuild A1 to A7 (P1), and a pass case: every class in a filter, `order_by`, `get` and
  `add_error`; `put` of every `ServerSet` class; `cast` of a tuple of `Writable` handles.
- A derive test: for a model with one column of each class, the class of each const (a typed
  `let` per const), and the `__RUSH_WRITABLE` assert.

**Risks.**
- **A forgotten `W` in a framework signature.** It narrows the signature to `Writable`. The
  workspace tests and the pass case catch it, because every class is used in a filter and an
  `order_by`.
- **Noise in rustdoc and errors.** A `note: expected struct FieldRef<Post, _, _>` now shows three
  arguments. The labels keep the short form (A7).
- **Library authors.** A generic helper over handles must add `W`. The compiler points at each.

## 13. Open questions

**Q1. Marker names.** `Writable` / `ServerSet` / `Managed`, or `Input` / `Server` / `Framework`?
Recommend: **`Writable`, `ServerSet`, `Managed`.** They match the words of AGENTS.md
("writable", "server-only", "framework-managed").

**Q2. One marker per reason** (`Key`, `Timestamp`, `SoftDelete`, `Skipped`)? The message could
then name the reason through `{Self}`. Recommend: **no.** Three markers keep rustdoc and the
bounds short. The label already lists the reasons, and the runtime text (W9) names the one.

**Q3. The class of an attachment column.** (a) `ServerSet`, and the create bridge honours a
`put` (P0); (b) `Managed`, and only the upload helper (`RawChangeset`) writes it. Recommend:
**(a).** App code may clear or copy a storage key on purpose. Today a `put` on create is silently
dropped, which is worse than either answer.

**Q4. `updated_at` backdating in `update_all`.** It is undocumented (only a code comment and
`bulk_writes.rs:223`). Recommend: **remove it in P0.** One rule for every write path is easier to
document than one exception. A data repair uses `repo.db()`.

**Q5. `ID_FIELD` on the auth traits.** It is `Writable` by default, but the key is `Managed`.
Recommend: **leave it in this ADR.** The library only filters on it. A third argument on the trait
const breaks every app override. Revisit when a trait const needs `cast`.

**Q6. Markers in the prelude?** Recommend: **no.** `Managed` and `Writable` are common words and
could clash with app types. A user names them rarely; inference covers the usual case. Re-export
them in `onrush::orm`.

**Q7. `find_by` on a column that is not unique** (a 500 today). Option C would carry a `Unique`
fact. Recommend: **out of scope.** A typed `find_by(F: FieldRef<R, T, W>)` with a separate
`Unique` marker needs its own decision. It is not a writability question.

**Q8. Hook reads of managed columns.** `cs.get(Post::ID)` and `cs.get(Post::CREATED_AT)` in an
update hook are always `None` (section 1.3). Options: refuse `get` on `Managed` at compile time,
or put the columns in the merged view. Recommend: **put them in the merged view (P3).** A hook
that checks uniqueness against other rows needs the row's own key. A refusal would hide a value
that exists.

**Q9. Version.** Recommend: **P0 as 0.28.1, P1 and P2 as 0.29.0.** P0 fixes silent data changes
and should not wait for a breaking type change.

## 14. Implementation deviations

This section records where the code differs from the text above. It grows with each slice.

P1 and P2 (branch `feat/writability-types`):

- **The `__RUSH_WRITABLE` assert checks both directions with the real handles.** The derive
  computes the class from the field flags (`class_of`), not from `public_fields`. One `const _`
  block asserts that every `Writable` name is in `__RUSH_WRITABLE`. A second block calls a
  `fn(FieldRef<M, T, Writable>)` with the const of each `__RUSH_WRITABLE` name. The ADR names
  only a "const assert".
- **`FieldList` and `CastList` have a hidden `names()` method on both traits.** The ADR shows it
  once. `AnyField` lists implement both traits, as W5 says. The tuple macro now takes one class
  parameter for each tuple member (32 impls).
- **The runtime-guard tests use hand-built handles, not `RawChangeset`.** Section 11 says to move
  the three `cast` attack tests to `RawChangeset`. A `RawChangeset` cast does not type the values
  (`"11"` stays text), so those tests would test less. A hand-built `FieldRef::<M, T>::new("col")`
  is `Writable`, keeps the typed cast, and reaches the same run-time guard (W7). The P0 cases in
  `common/writability_cases.rs` and the `updated_at` case in `bulk_writes.rs` do the same, because
  their derived handles no longer compile. One unit test in `onrush-orm/src/lib.rs` uses
  `RawChangeset::cast`, as it needs no typed value.
- **The `Settable` note says `repo.db()`.** The shapes crate says `RawChangeset`. Section 8, A1
  already asks for the change (W7: the run-time guard refuses a raw write too).
- **Trybuild case names.** A1 to A7 are `writability_put_key`, `writability_put_created_at`,
  `writability_put_skip_soft_delete` (A2, `skip` and `soft_delete`), `writability_cast_server_set`
  (A3), `writability_cast_tuple` (A4), `writability_rule_managed` (A5) and
  `writability_any_server_set` (A6). A7 is the existing `typed_changeset_other_model_handle`, with
  its stderr updated. One pass case, `pass/writability_all_classes.rs`, is also the derive test
  with a typed `let` for each class.
- **`ctx.arg` keeps two arguments (W4), `typed::arg_name` gets `W`.** As in section 5.2. The macro
  now writes `arg_name::<Self, _, _>`.
- **`AnyField` is in the `onrush::orm` namespace only through the existing re-export.** The new
  re-exports are `Writable`, `ServerSet`, `Managed`, `Writability`, `Settable`, `MassAssignable`
  and `CastList`. None is in the prelude (Q6).
- **`find_by` typing and the auth trait consts are untouched** (Q5, Q7).

P3 (branch `feat/hook-merged-managed`):

- **The derive builds the merged view, not the runtime.** `rush_current_values` now lists every
  non-relation, non-`private` column: the bridge set plus the key, the timestamps, `soft_delete`
  and `skip`. `Changeset::value` reads it, so `get` sees them. They never enter `changes`, so
  `change`, `has_change`, `apply()` (the no-change 422) and the write ignore them. No runtime
  code changed.
- **`private` stays `None`.** The table of section 1.3 says "always `None` (by design)" and the
  stored view still omits secrets. The table rows for the key, the stamps, `soft_delete` and
  `skip` ("always `None`") describe the probe before P3.
- **A create reads `None`.** The key and the stamps do not exist before the insert.
- **`soft_delete` reads `None` in practice.** Every update path loads the row without the
  trashed ones, so the stored marker is always `None`. The entry is there for completeness.
- **Bulk `update_all` has no hook** (a hooked resource is refused), so it needs no change.
- **Tests.** `tests/hook_merged_managed.rs` (SQLite) and `postgres_hook_merged_managed` run
  `common/hook_merged_cases.rs`: `update`, `update_with`, a typed action, a transaction update,
  the no-change 422, a rule over `created_at`, and `private`.
