# ADR 0005 — Typed changesets (`Changeset<R>`)

- Status: **accepted, implemented (P0 to P4).** The maintainer approved the goal ("compile-checked
  changesets") and this design. Decisions T1 to T16 (section 4) are accepted. The open questions Q1
  to Q10 (section 13) are decided as recommended there. P5 (collection actions that create another
  model) and Q2 stay deferred. "Implementation deviations" (the last section) records where the code
  differs.
- Snapshot: file and line references are for `main` at `5d2aab3a` (release 0.27.0). The decimal
  work is the local branch `feat/decimal-type` at `4f166b16` (worktree `wt-dec`).
- Related: ADR 0001 (resource schema and actions), ADR 0003 (auth as actions), ADR 0004 (action
  input). This ADR changes the `Changeset` that all three use.
- Verified shapes: a throwaway crate models the traits of section 5. It compiles, and section 8
  quotes its real error messages. Location: `scratch-tcs/shapes` (not in the repo).

## 0. Recommendation in one paragraph

Give `Changeset` a type parameter: `Changeset<R>`. The parameter is the model (a resource, or an
action input struct). The typed type is a thin, `#[repr(transparent)]` wrapper over the untyped
changeset of today. That untyped type gets the name `RawChangeset`. The engine, the bridges, the
derive internals and the edges keep the raw type, so their logic does not change. All app-facing
API takes field handles (`FieldRef<R, T>`), not strings: `put`, `cast`, the `validate_*` rules,
`add_error`, and the new typed reads `get` (merged view) and `change` (received only). A handle of
another model is a compile error. A value of the wrong type is a compile error with a message that
names the field type. Actions return `Result<Changeset<Self>>`. Hooks are
`fn(Changeset<R>) -> Changeset<R>`. `R::changeset(params)` returns `Changeset<R>`. The repo write
verbs take `Changeset<R>`, so `R` comes from the changeset and the turbofish is optional. The one
public escape hatch is `RawChangeset` with `into_raw` and `from_raw`. It is not in the prelude.
Ship it after the decimal branch, in five slices. Slice P1 is a scripted "flag day" for the
workspace. No release tag goes out between P1 and P2.

## 1. What exists

**The type** (`crates/onrush-orm/src/changeset.rs`).
- `pub struct Changeset` (`:41`) holds `changes: BTreeMap<String, Value>`, `errors`, the
  `external` set (mass-assigned keys), the stored row `current`, `keep_on_null`, `redact` and
  `skip_validate_hook`.
- `cast(params, allowed: &[impl AsRef<str>])` (`:123`) copies text values. It does no type cast.
  The `cast_int`/`cast_bool`/`cast_uuid`/`cast_datetime`/`cast_decimal`/`cast_float` calls
  (`:275`–`:446`) do that, one field at a time.
- `put(field: impl Into<String>, value: impl Into<Value>)` (`:158`) takes any name and any value.
  It clears the errors of the field.
- The validators take `impl AsRef<str>` (`:464`–`:786`). `add_error(impl Into<String>, ..)`
  (`:790`).
- Reads: `value`, `change`, `text`, `int`, `float`, `bool` (`:923`–`:974`). `value` is the merged
  view: the received change, else the stored value.
- `validated::<R>()` (`:863`) is the dry preview. `finish_create`, `finish_update` and
  `finish_bulk` (`:886`–`:917`) are the write-path finishers.
- `apply()` (`:1002`) gives the `Changes` map (`resource.rs:27`,
  `type Changes = BTreeMap<String, Value>`).

**Field handles** (`crates/onrush-orm/src/field.rs`).
- `FieldRef<M, T>` (`:55`): a `&'static str` name and a type marker. `Deref<Target = str>`,
  `AsRef<str>`, and `From<FieldRef> for String` (`:121`, "so `put` takes it").
- `IntoFieldValue<T>` (`:295`) types the query filters. Its blanket impl over `Option<T>` (`:339`)
  refuses `None`, so a filter uses `is_null`.
- Marker traits with `on_unimplemented` text: `TextConstraint`, `NumericConstraint`,
  `RequiredConstraint` (`:625`–`:662`).

**Where a changeset enters and leaves.**
- `Resource::changeset(params) -> Changeset` (`resource.rs:952`). The derive writes it
  (`crates/onrush-macros/src/lib.rs:2207`) and `rush_validate_fields` (`:2228`).
- The hook: `RushValidate = (&'static str, fn(Changeset) -> Changeset)` (`resource.rs:157`),
  `const RUSH_VALIDATE` (`:961`).
- Repo: `create_with` (`repo.rs:868`), `update_with` (`:986`); `ActorRepo::create_with`
  (`:1870`), `update_with` (`:1935`); `TxRepo::create_with` (`tx.rs:253`),
  `update_with_skipping_hook` (`:368`), `update_with` (`:382`); `Query::update_all` (`query.rs:1248`)
  and its `_skipping_hook` and `_by_key_skipping_hook` forms (`:1268`, `:1277`).
- Actions: the macro arm types the return as `Result<Changeset>`
  (`crates/onrush-macros/src/actions.rs:723`). Collection actions go through
  `CollectionOutcome<R>` (`action.rs:495`). Its one impl is `for Changeset` with `Output = R`
  (`:502`). So `O` in `CollectionActionRef<R, O, I>` is always `R` today.
- `ActionContext::args() -> &Changeset` (`action.rs:591`) and `PrepareContext::args()`.
- Action inputs: `InputSchema::validate: Option<fn(Changeset) -> Changeset>` (`input.rs:240`),
  `ActionInput::from_changeset(&Changeset)`, `InputType::read(&Changeset, name)`. The derive does
  not emit field handles for an input struct (`crates/onrush-macros/src/action_input.rs:443`).
- Edges: JSON, MCP, admin and the derived pages call `repo.create(params)`, `update` and
  `Actions::run_as`. They build no changeset. The two exceptions are
  `crates/onrush-web/src/attachments.rs:139` (a runtime field name) and one test in
  `crates/onrush-json/src/lib.rs:2290`.
- `onrush-auth` builds changesets for a generic user `U` by string name (`actions.rs:271`–`:453`)
  and through `&'static str` consts on its traits (`passkey.rs:585`–`:669`).

**The decimal branch** (`feat/decimal-type`, 53 files) adds `Value::Decimal`,
`FieldType::Numeric`, `cast_numeric`/`cast_numeric_if`, `validate_numeric(field, min: i64,
max: i64)`, the `decimal()` read, `IntoFieldValue<Decimal>` for `Decimal` and `i64`, and
`InputType for Decimal`. It touches `changeset.rs`, `field.rs` and `input.rs`: the same files as
this ADR.

**What goes wrong today** (each one compiles and fails at run time):
- `Changeset::new().put("titel", "x")`: a 500 at the write path (`ensure_writable_fields`).
- `cs.put(Post::VIEWS, "ten")`: a 400 or 500 from the bridge.
- `tx.create_with::<Post>(Changeset::new().put(Comment::BODY, "x"))`: a 500 at run time.
- `cs.int("starts_at")` on a column that the hook did not cast: always `None`, silently.
- An action of `Post` that returns a changeset with `Comment` fields: a 500.

## 2. Goals and non-goals

Goals:
- G-a. A wrong model or a wrong value type in app code is a compile error.
- G-b. One spelling of a field everywhere: the handle (`Post::TITLE`).
- G-c. Typed reads in hooks and actions: `cs.get(Event::STARTS_AT) -> Option<i64>`.
- G-d. No change to runtime semantics: the same casts, rules, guards, hook order and errors.
- G-e. Framework code that has only a runtime name keeps a clear, loud path.

Non-goals (each is an open question in section 13):
- Compile-time writability (a `put` on `created_at` or on the key).
- A typed `ValidationErrors<R>` inside `Error::Validation`.
- A datetime newtype. A `#[rush(datetime)]` column stays `i64`.

## 3. Proposed model in one picture

```text
 app code                         framework code
 ─────────                        ──────────────
 Changeset<R>  ── into_raw() ──▶  RawChangeset  ──▶ finish_create/finish_update ──▶ Changes ──▶ bridge
   ▲ put/get/cast(FieldRef<R,_>)    ▲ string API (today's Changeset, unchanged)
   └──────────── from_raw() ────────┘
```

`Changeset<R>` holds one `RawChangeset` and a `PhantomData<fn() -> R>`. It adds no runtime
state. The public API on `Changeset<R>` is typed. The string API stays on `RawChangeset`.

## 4. Decisions

**T1. The name.**
- Options: (a) `Changeset<R>` is the typed type, the untyped type is `RawChangeset`; (b) keep
  `Changeset` untyped and add `TypedChangeset<R>`; (c) a default parameter,
  `Changeset<R = Untyped>`, so a bare `Changeset` keeps the old API.
- Recommend: **(a)**. The typed type is the one that apps write, so it gets the short name.
  (b) leaves the unsafe spelling as the default. (c) is a shim in disguise. Defaults also do not
  take part in expression inference, so `Changeset::new()` would still need an annotation.

**T2. The representation.**
- Options: (a) a `#[repr(transparent)]` wrapper over `RawChangeset`; (b) make the engine generic
  over `R` all the way down; (c) a typed core with an erased trait object.
- Recommend: **(a)**. The engine already works on names and `Value`s, and the derive and the edges
  are untyped by nature. A wrapper keeps every runtime path byte-equal (G-d). `repr(transparent)`
  also lets the framework hand out a `&Changeset<R>` view of a `&RawChangeset` if a later need
  appears.

**T3. The escape hatch.**
- Options: (a) `RawChangeset` is public (re-exported as `onrush::orm::RawChangeset`, not in the
  prelude), with `Changeset::<R>::from_raw(raw)`, `into_raw(self)` and `as_raw(&self)`; (b) add
  `put_dynamic(name, value)` and `get_dynamic(name)` to `Changeset<R>`; (c) `RawChangeset` is
  `#[doc(hidden)]`.
- Recommend: **(a)**, and no `*_dynamic` methods. One escape hatch is easier to find in review.
  It is verbose on purpose: `Changeset::<Post>::from_raw(RawChangeset::new().put(name, v))`.
  (c) would leave extension crates and admin-like tools with no documented path.
- Second, smaller hatch, which exists today: a hand-built handle `FieldRef::<U, String>::new(name)`.
  It keeps the value typed and leaves only the name unchecked. Generic library code (the auth
  crate) uses it. The write path still refuses an unknown name with a 500 that names it.

**T4. What `put` accepts.**
- Options: (a) a new trait `PutValue<T>` with explicit impls; (b) `impl Into<T>`; (c) reuse
  `IntoFieldValue<T>`.
- Recommend: **(a)**. (b) refuses `put(Post::SUBTITLE, "x")` on an `Option<String>` column, and
  its error names `From<&str>`, not the field. (c) refuses `None` by design (filters use
  `is_null`), and a second blanket impl for `Option` conflicts with the first.
- The table (verified in the scratch crate):

| Field type `T` | `put` accepts |
|---|---|
| `String` | `String`, `&str` |
| `i64` (also `#[rush(datetime)]`, `#[rush(decimal)]` minor units) | `i64`, `i32` |
| `f64` | `f64` |
| `bool` | `bool` |
| `Uuid` | `Uuid` |
| `Decimal` (decimal branch) | `Decimal`, `i64` (exact) |
| `Option<X>` | everything `X` accepts, plus `Option<X>` and `None` |
| an `InputEnum` type `E` (input structs) | `E`; `Option<E>` as above |
| `Secret` | nothing: a compile error |

- Not accepted: `Option<&str>` for `Option<String>`. The scratch crate shows that the extra impl
  makes a bare `None` ambiguous (`E0283`). Write `maybe.map(str::to_owned)`.
- A `#[rush(decimal)] price: i64` field takes **minor units** in `put` and gives minor units in
  `get`, as the struct field does. The handle type is the Rust type, so no special case exists.

**T5. Typed reads.**
- `get(F) -> Option<T::Inner>` reads the merged view (as `value` does today). `change(F)` reads
  only what the server received. `has_change(F) -> bool` tells "sent" from "not sent".
- `T::Inner` removes one `Option`: `Option<String>` reads as `String`. `None` means "no value"
  (absent, or `NULL`).
- Options: (a) flatten as above; (b) `Option<Option<T>>`, which tells "absent" from "set to NULL".
- Recommend: **(a)**. A cross-field rule needs "is there a value". The rare rule that must tell a
  cleared value apart writes `cs.has_change(F) && cs.change(F).is_none()`.
- A read of a `Secret` is a compile error. A read of a value that is still text (a raw cast with no
  type cast) parses it, as `validate_number` does today. Unparseable text reads as `None`.

**T6. Lists of fields (`cast`, `validate_required`).**
- A Rust slice is homogeneous, so `&[Post::TITLE, Post::PUBLISHED]` does not compile today.
- Options: (a) a trait `FieldList<R>` for one handle, tuples of handles (arity 1 to 16), and
  arrays, slices and `Vec`s of `AnyField<R>`; (b) only `&[AnyField<R>]` with `.into()` on each
  item; (c) a `fields![..]` macro.
- Recommend: **(a)**. `cast(params, (Post::TITLE, Post::PUBLISHED))` needs no `.into()`. A handle
  of another model is a compile error (section 8, case E6). `AnyField<R>` is for lists longer than
  16 and for lists that code builds at run time.

**T7. Typed `cast` also casts the type.**
- Options: (a) `cast` copies the text (as today), and the app calls the `cast_*` methods; (b)
  `cast` copies the text and then applies the type cast that the schema of `R` declares for each
  field (`Int`, `Datetime`, `Decimal`, `Numeric`, `Uuid`, `Bool`, `Float`).
- Recommend: **(b)**. With (a), `get` on a hand-built changeset would read text, and the typed
  reads would lie. (b) uses the same per-type function as the input cast (`input.rs:427`), so the
  messages are equal. `cast` needs `R: Resource` (it reads the schema). It still applies no
  `required` and no rule: the derived `R::changeset` does that, and the write path re-runs the
  rules.
- The `cast_*` methods leave the typed surface. They stay on `RawChangeset` for the derive.

**T8. Typed validators.**
- Each rule takes a handle and a marker bound: `validate_length`, `validate_byte_length`,
  `validate_email`, `validate_url` and `validate_one_of` need a text field (`TextLike`: `String`,
  `Option<String>`, `Secret`, `Option<Secret>`).
- Merge `validate_number`, `validate_number_f64` and the branch's `validate_numeric` into one
  typed `validate_number<T: Ranged>(F, min: Option<T::Bound>, max: Option<T::Bound>)`. The bound
  has the type of the field: `i64`, `f64` or `Decimal`.
- `validate_confirmation(a, b)` takes two handles of the same type.
- `validate_with(F, message, |v: Option<T::Inner>| -> bool)` gives the predicate a typed value.
- Recommend: as above. The raw names stay on `RawChangeset` for the derive.

**T9. Errors.**
- Options: (a) keep `ValidationErrors` keyed by string, inside `Error::Validation`, and add typed
  helpers; (b) a typed `ValidationErrors<R>`.
- Recommend: **(a)**. `onrush-core` owns `Error` and cannot know `FieldRef`. An error leaves the
  changeset and crosses edges, forms and i18n that are untyped. `errors.get(&Post::TITLE)` already
  works through `Deref`.
- Typed helpers on `Changeset<R>`: `add_error(F, msg)`, `errors_on(F) -> &[String]`. Two named
  helpers for keys that are not columns: `add_form_error(key: &str, msg)` (a form-only input,
  such as `password_confirmation` in a hand-written handler) and `add_base_error(msg)`.

**T10. Actions.**
- A member action returns `Result<Changeset<Self>>`. The macro arm types the value as
  `Result<Changeset<Self>>`, spanned at the return type, then calls `into_raw`. A changeset of
  another model is `E0308` at the return type (section 8, case E3).
- A bare `Result<Changeset>` is `E0107` with the help "add missing generic argument". The macro
  can add a better message, because it sees the signature: "write `Result<Changeset<Self>>`".
  Recommend: add it in P1; it costs one check in `check_shape`.
- A collection action returns `Result<Changeset<Self>>` too. `CollectionOutcome<R>` is implemented
  for `Changeset<R>` with `Output = R`. A changeset of another model `O` is a compile error for
  now. P5 (optional) lifts that (T16).

**T11. Validation hooks.**
- The user writes `fn rules(cs: Changeset<Event>) -> Changeset<Event>`.
- The derive checks the path with `const __HOOK: fn(Changeset<Self>) -> Changeset<Self> = path;`
  (spanned at the path, as today) and stores a shim
  `fn(RawChangeset) -> RawChangeset { __HOOK(Changeset::from_raw(raw)).into_raw() }`. So
  `RushValidate`, `RUSH_VALIDATE` and the finishers stay untyped.

**T12. Action input structs.**
- `#[derive(ActionInput)]` also emits one handle per field: `NewPassword::PASSWORD:
  FieldRef<NewPassword, Secret>`. The visibility is `pub`, as on a resource.
- The struct hook becomes `fn(Changeset<NewPassword>) -> Changeset<NewPassword>`, with the same
  shim as T11. `InputSchema::validate` keeps the raw function type.
- `Changeset<R>` has no bound on `R`. So the same type serves an input. `cast` and `validated`
  need `R: Resource` and are not available on an input changeset. An input hook does not need them.
- A `Secret` field takes `validate_length` and `validate_confirmation`. It refuses `get`, `change`
  and `put` at compile time.
- `#[derive(InputEnum)]` emits `ReadValue` and `PutValue` impls for the enum, so
  `cs.get(Rewrite::LEVEL) -> Option<Level>` works in an input hook.
- `ActionInput::from_changeset(&RawChangeset)` and `InputType::read(&RawChangeset, name)` stay
  raw. They are derive internals.

**T13. Arguments in the action context.**
- Options: (a) `ctx.arg(Post::TITLE) -> Option<String>`; (b) `ctx.args::<Post>() -> &Changeset<Post>`
  through the `repr(transparent)` view; (c) make `ActionContext<R>` generic.
- Recommend: **(a)**, and remove `ctx.args()`. (c) changes every async action signature. (b) is
  longer at every call. `ActionContext` records the `TypeId` of its resource. A handle of another
  model is a 500 that names both models. `PrepareContext` gets the same `arg`.

**T14. Write verbs.**
- `Repo`, `ActorRepo` and `TxRepo`: `create_with<R: Resource>(&self, cs: Changeset<R>)` and
  `update_with<R: Resource>(&self, id: R::Id, cs: Changeset<R>)`. `TxRepo::update_with_skipping_hook`
  likewise. `Query<R>::update_all(self, Changeset<R>)` and its two skipping forms.
- `R` comes from the changeset. `create_with::<User>(cs)` still compiles. A mismatch between the
  turbofish and the changeset is `E0308`.
- `create(params)` and `update(id, params)` do not change.

**T15. Library code (`onrush-auth`).**
- The bodies become generic over the user: `pub fn register<U: AuthUser>(ctx) -> Result<Changeset<U>>`.
  The app's call `auth::register(ctx)` does not change: `U` comes from the return type of the
  app's action.
- The bodies use hand-built handles: `FieldRef::<U, String>::new("password_hash")`. The filters in
  `reset_password` do this already (`actions.rs:250`–`:256`).
- The record traits (`PasskeyRecord`, `PasskeyUser`, `TotpUser`) keep their `&'static str` consts
  in P1. Q3 proposes typed consts.

**T16. Collection actions that create another model.**
- Options: (a) only `Changeset<Self>` (as today, `O = R`); (b) also `Changeset<O>`: the action of
  `R` creates an `O`.
- Recommend: **(a) in P1, (b) as the optional slice P5.** The type is ready for (b): one impl
  `impl<R, O: Resource> CollectionOutcome<R> for Changeset<O> { type Output = O; }`. The scratch
  crate compiles it. The engine and the edges are not ready. Section 12, P5, lists the work.

## 5. Exact signatures

### 5.1 The types (`onrush_orm::changeset`)

```rust
/// Today's `Changeset`, renamed. The string API, unchanged. Public, re-exported as
/// `onrush::orm::RawChangeset`. Not in the prelude.
#[derive(Clone, Default)]
pub struct RawChangeset { /* the fields of today */ }

/// A changeset for the model `R`: a resource, or an action input struct.
#[repr(transparent)]
pub struct Changeset<R> {
    raw: RawChangeset,
    _model: PhantomData<fn() -> R>, // `Send + Sync` for every `R`; no `R: Clone` needed
}

impl<R> Clone for Changeset<R> { .. }   // manual: no bound on R
impl<R> Default for Changeset<R> { .. }
impl<R> Debug for Changeset<R> { .. }   // "Changeset<Post> { .. }", same redaction as today

impl<R> Changeset<R> {
    pub fn new() -> Self;

    // writes
    pub fn put<T, V: PutValue<T>>(self, field: FieldRef<R, T>, value: V) -> Self;

    // reads
    pub fn get<T: ReadValue>(&self, field: FieldRef<R, T>) -> Option<T::Inner>;
    pub fn change<T: ReadValue>(&self, field: FieldRef<R, T>) -> Option<T::Inner>;
    pub fn has_change<T>(&self, field: FieldRef<R, T>) -> bool;

    // rules
    pub fn validate_required(self, fields: impl FieldList<R>) -> Self;
    pub fn validate_length<T: TextLike>(self, field: FieldRef<R, T>, min: Option<usize>, max: Option<usize>) -> Self;
    pub fn validate_byte_length<T: TextLike>(self, field: FieldRef<R, T>, min: Option<usize>, max: Option<usize>) -> Self;
    pub fn validate_number<T: Ranged>(self, field: FieldRef<R, T>, min: Option<T::Bound>, max: Option<T::Bound>) -> Self;
    pub fn validate_email<T: TextLike>(self, field: FieldRef<R, T>) -> Self;
    pub fn validate_url<T: TextLike>(self, field: FieldRef<R, T>) -> Self;
    pub fn validate_one_of<T: TextLike>(self, field: FieldRef<R, T>, allowed: &[&str]) -> Self;
    pub fn validate_confirmation<T>(self, field: FieldRef<R, T>, confirmation: FieldRef<R, T>) -> Self;
    pub fn validate_with<T: ReadValue>(
        self,
        field: FieldRef<R, T>,
        message: &str,
        predicate: impl FnOnce(Option<T::Inner>) -> bool,
    ) -> Self;

    // errors
    pub fn add_error<T>(self, field: FieldRef<R, T>, message: impl Into<String>) -> Self;
    pub fn add_form_error(self, key: &str, message: impl Into<String>) -> Self;
    pub fn add_base_error(self, message: impl Into<String>) -> Self;
    pub fn is_valid(&self) -> bool;
    pub fn errors(&self) -> &ValidationErrors;
    pub fn errors_on<T>(&self, field: FieldRef<R, T>) -> &[String];

    // inspection (tests, logs)
    pub fn changes(&self) -> &Changes;

    // the escape hatch (T3)
    pub fn from_raw(raw: RawChangeset) -> Self;
    pub fn into_raw(self) -> RawChangeset;
    pub fn as_raw(&self) -> &RawChangeset;

    #[doc(hidden)]
    pub fn skipping_validate_hook(self) -> Self; // unchanged meaning (auth library only)
}

impl<R: Resource> Changeset<R> {
    /// The mass-assignment boundary, plus the type cast that `R` declares for each field (T7).
    pub fn cast(self, params: &BTreeMap<String, String>, fields: impl FieldList<R>) -> Self;
    /// The dry preview: field rules and hook. No turbofish any more.
    pub fn validated(self) -> Self;
}
```

`apply()` leaves the typed surface. The write path applies the changeset. A test that wants the
map writes `cs.into_raw().apply()`.

### 5.2 The traits (`onrush_orm::field`)

```rust
/// A field type that a changeset can read. `Inner` drops one `Option`.
#[diagnostic::on_unimplemented(message = "a changeset cannot read a `{Self}` field", note = "..")]
pub trait ReadValue { type Inner; #[doc(hidden)] fn read(value: &Value) -> Option<Self::Inner>; }
// String, i64, f64, bool, Uuid, Decimal; Option<T> where T: ReadValue<Inner = T>; InputEnum types.

/// A value that `put` accepts for a field of type `T` (table in T4).
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be put into a field of type `{T}`",
    label = "this value does not fit the field",
    note = "..")]
pub trait PutValue<T> { #[doc(hidden)] fn into_value(self) -> Value; }

#[diagnostic::on_unimplemented(message = "`{Self}` is not a text field", note = "..")]
pub trait TextLike {}                       // String, Option<String>, Secret, Option<Secret>

#[diagnostic::on_unimplemented(message = "`{Self}` is not a numeric field", note = "..")]
pub trait Ranged { type Bound; }            // i64, f64, Decimal (Bound = itself), Option<T>

#[diagnostic::on_unimplemented(message = "`{Self}` is not a list of fields of `{R}`", note = "..")]
pub trait FieldList<R> { #[doc(hidden)] fn names(&self) -> Vec<&'static str>; }
// FieldRef<R, T>; tuples of FieldRef<R, _> with 1 to 16 items; [AnyField<R>; N];
// &[AnyField<R>]; Vec<AnyField<R>>.

/// A handle with its value type erased, for long or runtime-built field lists.
pub struct AnyField<R> { /* name */ }
impl<R, T> From<FieldRef<R, T>> for AnyField<R> { .. }
impl<M, T> FieldRef<M, T> { pub const fn any(self) -> AnyField<M>; }
```

`TextConstraint`, `NumericConstraint` and `RequiredConstraint` stay. The derive uses them for
attribute checks. `TextLike` and `Ranged` are separate because they also cover `Secret` and give
the bound type. `From<FieldRef<M, T>> for String` stays: `RawChangeset::put` takes it.

### 5.3 Other public signatures that change

```rust
// Resource
fn changeset(params: &BTreeMap<String, String>) -> Changeset<Self>;
#[doc(hidden)] const RUSH_VALIDATE: Option<RushValidate>;           // RushValidate keeps the raw fn
#[doc(hidden)] fn rush_validate_fields(cs: RawChangeset) -> RawChangeset;

// Repo / ActorRepo (and TxRepo with &mut self)
pub async fn create_with<R: Resource>(&self, changeset: Changeset<R>) -> Result<R>;
pub async fn update_with<R: Resource>(&self, id: R::Id, changeset: Changeset<R>) -> Result<R>;
// TxRepo
pub async fn update_with_skipping_hook<R: Resource>(&mut self, id: R::Id, changeset: Changeset<R>) -> Result<R>;
// Query<R>
pub async fn update_all(self, changeset: Changeset<R>) -> Result<u64>;
pub async fn update_all_skipping_hook(self, changeset: Changeset<R>) -> Result<u64>;
#[doc(hidden)] pub async fn update_all_by_key_skipping_hook(self, id: R::Id, changeset: Changeset<R>) -> Result<u64>;

// Actions (hidden; the macro implements them)
fn __typed_build<'a>(..) -> impl Future<Output = Option<Result<RawChangeset>>> + Send + 'a;
fn __typed_build_collection<'a>(..) -> impl Future<Output = Option<Result<RawChangeset>>> + Send + 'a;
pub trait CollectionOutcome<R> { type Output; fn into_raw(self) -> RawChangeset; }
impl<R: Resource> CollectionOutcome<R> for Changeset<R> { type Output = R; .. }

// Action context
impl ActionContext<'_, '_> {
    pub fn arg<R: Resource, T: ReadValue>(&self, field: FieldRef<R, T>) -> Option<T::Inner>;
    // `args()` is removed
}
impl PrepareContext<'_> {
    pub fn arg<R: Resource, T: ReadValue>(&self, field: FieldRef<R, T>) -> Option<T::Inner>;
}

// ActionInput (hidden parts stay raw)
fn from_changeset(cs: &RawChangeset) -> Self;
pub validate: Option<fn(RawChangeset) -> RawChangeset>; // InputSchema, filled by the derive shim
```

Prelude: add `AnyField`. Keep `Changeset`. Do not add `RawChangeset`, `ReadValue`, `PutValue`,
`TextLike`, `Ranged` or `FieldList`. A user never names them; the bounds do.

## 6. Inference examples

All of these infer `R`. None needs a turbofish.

**A member action.**

```rust
#[onrush::actions]
impl Post {
    /// Publish a draft.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        if self.published {
            // `R` comes from the handle; the changeset is invalid, so the engine answers 422.
            return Ok(Changeset::new().add_error(Post::PUBLISHED, "is already published"));
        }
        Ok(Changeset::new().put(Post::PUBLISHED, true))
    }

    /// Archive with a reason. The log row is another model in the same transaction.
    #[action(edges(html, json))]
    async fn archive(&self, input: &ArchiveInput, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.unscoped_tx().await;
        tx.create_with(                               // R = ArchiveLog, from the handles
            Changeset::new()
                .put(ArchiveLog::POST_ID, self.id)
                .put(ArchiveLog::REASON, input.reason.clone()),
        )
        .await?;
        Ok(Changeset::new().put(Post::PUBLISHED, false))
    }

    /// Bump the views by a declared argument.
    #[action(args(Post::VIEWS))]
    async fn bump(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let by = ctx.arg(Post::VIEWS).unwrap_or(1);  // Option<i64>
        Ok(Changeset::new().put(Post::VIEWS, self.views + by))
    }
}
```

**A collection action.**

```rust
/// Start a draft with a title and a placeholder body.
#[action(args(Post::TITLE))]
fn draft() -> Result<Changeset<Self>> {
    Ok(Changeset::new().put(Post::BODY, "Write something here."))
}
```

**A validation hook.**

```rust
/// `ends_at` must be after `starts_at`. Partial-update safe: `get` reads the stored value
/// of a field that the client did not send.
fn event_rules(cs: Changeset<Event>) -> Changeset<Event> {
    let (Some(start), Some(end)) = (cs.get(Event::STARTS_AT), cs.get(Event::ENDS_AT)) else {
        return cs;
    };
    if end <= start {
        return cs.add_error(Event::ENDS_AT, "must be after the start");
    }
    cs
}

/// Judge only an edit: a stored row that breaks the rule does not block other updates.
fn slug_rules(cs: Changeset<Page>) -> Changeset<Page> {
    match cs.change(Page::SLUG) {
        Some(slug) if slug.contains(' ') => cs.add_error(Page::SLUG, "must not contain spaces"),
        _ => cs,
    }
}

#[onrush::resource]
#[rush(validate = event_rules)]
struct Event { /* .. */ }
```

**An action input hook.**

```rust
fn passwords_match(cs: Changeset<NewPassword>) -> Changeset<NewPassword> {
    cs.validate_confirmation(NewPassword::PASSWORD, NewPassword::PASSWORD_CONFIRMATION)
}

#[derive(ActionInput)]
#[rush(validate = passwords_match)]
pub struct NewPassword {
    #[rush(min_length = 12, max_length = 128)]
    password: Secret,
    password_confirmation: Secret,
}
```

**A controller: create with re-render.**

```rust
async fn create(conn: Conn) -> Result<Response> {
    let changeset = Post::changeset(conn.input());          // Changeset<Post>
    match conn.as_actor().await.create_with(changeset).await {
        Ok(post) => Ok(conn.flash(Flash::Success, "Created!").redirect(&path!("/posts/{id}", post.id))),
        Err(Error::Validation(errors)) => {
            let form = conn.form_for::<Post>("/posts").errors(&errors);
            Ok(conn.render_invalid("posts_form.html", context! { title => "New", form => form }))
        }
        Err(other) => Err(other),
    }
}
```

**A nested child: stamp the parent key, then update.**

```rust
async fn create(conn: Conn) -> Result<Response> {
    let post: Post = conn.parent().await?;
    let changeset = Comment::changeset(conn.input()).put(Comment::POST_ID, post.id);
    match conn.repo().create_with(changeset).await { /* as above */ }
}

async fn update(conn: Conn) -> Result<Response> {
    let id = conn.id_for::<Post>()?;
    let changeset = Post::changeset(conn.input());
    match conn.as_actor().await.update_with(id, changeset).await { /* as above */ }
}
```

**A hand-built changeset, typed end to end.**

```rust
let cs = Changeset::new()
    .cast(&params, (Post::TITLE, Post::VIEWS))   // copies, then casts views to i64
    .validate_required(Post::TITLE)
    .validate_number(Post::VIEWS, Some(0), None)
    .put(Post::SUBTITLE, None);                  // Option<String> column
repo.create_with(cs).await?;                     // R = Post
```

**A bulk write.**

```rust
repo.query::<Post>()
    .filter(Post::AUTHOR_ID.eq(user_id))
    .update_all(Changeset::new().put(Post::PUBLISHED, false))   // must be Changeset<Post>
    .await?;
```

**The auth library and the app.**

```rust
// onrush-auth (library): generic over the user. Hand-built handles; the names are the contract.
pub fn register<U: AuthUser>(ctx: &ActionContext<'_, '_>) -> Result<Changeset<U>> {
    require_system(ctx, REGISTER)?;
    let hash = ctx.prepared::<NewPasswordHash>()?;
    Ok(Changeset::new().put(FieldRef::<U, String>::new("password_hash"), hash.hash.clone()))
}

pub async fn reset_password<U: AuthUser + Actions>(
    user: &U,
    ctx: &ActionContext<'_, '_>,
    ttl: Duration,
) -> Result<Changeset<U>> {
    // .. the token check, unchanged ..
    Ok(Changeset::new()
        .put(FieldRef::<U, String>::new("password_hash"), hash.hash.clone())
        .put(FieldRef::<U, Option<String>>::new("password_reset_token_digest"), None)
        .put(FieldRef::<U, Option<i64>>::new("password_reset_sent_at"), None)
        .put(FieldRef::<U, Option<i64>>::new("auth_version"), next)
        .skipping_validate_hook())
}

// The app (the `rush gen auth` template): only the return types change.
#[onrush::actions]
impl User {
    #[action(edges(none), args(User::EMAIL), prepare = auth::hash_new_password)]
    async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = input;
        auth::register(ctx)            // U = User, from the return type
    }

    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn reset_password(&self, input: &input::ResetPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = input;
        auth::reset_password(self, ctx, onrush::auth::router::RESET_TOKEN_TTL).await
    }
}
```

## 7. The escape hatch

Three levels. Use the first that works.

1. **A handle that the derive made** (`Post::TITLE`). Everything in app code.
2. **A hand-built handle**, `FieldRef::<U, T>::new("name")`. For generic library code over a model
   that it does not own. The value stays typed. The name is checked at the write path: an unknown
   name is a 500 that names it (`ensure_writable_fields`).
3. **`RawChangeset`** with `Changeset::<R>::from_raw` and `into_raw`. For a name that exists only
   at run time (the attachment column in `onrush-web/src/attachments.rs:139`), and for derive
   internals. It has today's full string API. A write still goes through the same guards, rules
   and hook, so the raw type bypasses only the compile-time checks.

```rust
// attachments.rs: the column name comes from the request.
let cs = Changeset::<R>::from_raw(RawChangeset::new().put(field.to_string(), stored.clone()));
repo.query::<R>().filter(..).update_all_by_key_skipping_hook(id, cs).await?;
```

Review rule for the docs and AGENTS.md: "`RawChangeset` in app code is a smell. Say why in a
comment."

## 8. Error messages users will see

Cases E1 to E10 compile in the scratch crate (`scratch-tcs/shapes/examples/`) with
rustc 1.95. The text is the real output, cut to the important lines. Paths are those of the
scratch crate; in onrush they are `onrush_orm::…`.

**E1. A handle of another model.**
```text
error[E0308]: mismatched types
  | Changeset::<Post>::new().put(Comment::BODY, "x");
  |                          --- ^^^^^^^^^^^^^ expected `FieldRef<Post, _>`, found `FieldRef<Comment, String>`
```

**E2. A value of the wrong type.**
```text
error[E0277]: `&str` cannot be put into a field of type `i64`
  | Changeset::<Post>::new().put(Post::VIEWS, "ten");
  |                                           ^^^^^ this value does not fit the field
  = note: `put` takes the field's own type (or `&str` for text, `i32` for `i64`, `i64` for
          `Decimal`, a bare value or `None` for an `Option` field)
```

**E3. An action of `Post` that returns a changeset of `Comment`** (the macro arm, spanned at the
return type).
```text
error[E0308]: mismatched types
  | let __out: Result<Changeset<Post>> = P2.publish();
  |            ----------------------- expected `Result<Changeset<Post>, String>`,
  |                                    found `Result<Changeset<Comment>, String>`
```
The `__out` line is generated. The macro spans it at the return type, so the caret points at the
user's `-> Result<Changeset<Comment>>`.

**E4. Old code: a bare `Changeset`.**
```text
error[E0107]: missing generics for struct `Changeset`
  | fn publish() -> Result<Changeset> { .. }
  |                        ^^^^^^^^^ expected 1 generic argument
help: add missing generic argument
  | fn publish() -> Result<Changeset<R>> { .. }
```
Inside `#[onrush::actions]` the macro answers first: "action `publish` must return
`Result<Changeset<Self>>` (the changeset is typed since 0.28; see upgrading-0.28.md)".

**E5. A hook of another model.**
```text
error[E0308]: mismatched types
  | const __HOOK: fn(Changeset<Post>) -> Changeset<Post> = rules;
  |                                                        ^^^^^ expected fn pointer, found fn item
  = note: expected fn pointer `fn(Changeset<Post>) -> Changeset<Post>`
             found fn item `fn(Changeset<Comment>) -> Changeset<Comment> {rules}`
```

**E6. A field list with a handle of another model.**
```text
error[E0277]: `(FieldRef<Post, String>, FieldRef<Comment, String>)` is not a list of fields of `Post`
  = note: pass one handle (`Post::TITLE`), a tuple of handles (`(Post::TITLE, Post::BODY)`),
          or `&[AnyField<Post>]`; every handle must belong to the changeset's model
```

**E7. A read of a secret.**
```text
error[E0277]: a changeset cannot read a `Secret` field
  | cs.get(NewPassword::PASSWORD)
  = note: `get`/`change` read `String`, `i64`, `f64`, `bool`, `Uuid`, `Decimal` and their
          `Option`s; a `Secret` is never read from a changeset: use `validate_confirmation`,
          or read it in the action through `input`
```

**E8. A text rule on a number.**
```text
error[E0277]: `i64` is not a text field
  | .validate_length(Post::VIEWS, None, Some(3))
  = note: length, email, url and one_of rules apply to `String`, `Option<String>` and `Secret` fields
```

**E9. A changeset with no model.**
```text
error[E0283]: type annotations needed
  | repo.create_with(Changeset::new())
  |                  ^^^^^^^^^^^^^^ cannot infer type of the type parameter `R` declared on the struct `Changeset`
help: consider specifying the generic argument
  | repo.create_with(Changeset::<R>::new())
```

**E10. Old code: a string name.**
```text
error[E0308]: mismatched types
  | Changeset::<Post>::new().put("title", "x");
  |                              ^^^^^^^ expected `FieldRef<Post, _>`, found `&str`
```
`#[diagnostic::on_unimplemented]` cannot help here: this is a type mismatch, not a missing impl. The upgrade guide shows the rewrite.

P1 and P2 turn these ten cases into `trybuild` cases in `crates/onrush-macros/tests/ui` (E3, E4, E5 go
through the real macros) and pins the stderr.

## 9. Interactions

| Item | Effect |
|---|---|
| `skipping_validate_hook` | Stays on `Changeset<R>`, `#[doc(hidden)]`, same meaning. |
| `validated::<R>()` | Becomes `validated()` on `Changeset<R: Resource>`. Same preview. |
| `put` clears the errors of the field | Same: the typed `put` delegates to `RawChangeset::put`. |
| `create_with` / `update_with` / `update_all` | Take `Changeset<R>` (T14). Same finishers. |
| `ActorRepo` | Same signatures as `Repo`. The owner guard and the 403 on a `put` of the owner column do not change. |
| `TxRepo` | Same as `Repo`, with `&mut self`. |
| `form_for(..).errors(&errors)` | No change: it takes `&ValidationErrors`. |
| `Error::Validation(errors)` | No change. `errors.get(&Post::TITLE)` keeps working. |
| `Changes` alias | No change. It is what `RawChangeset::apply` gives and what the bridges take. |
| ActionInput struct hooks | Typed (T12). The derive emits field handles. |
| Change notices, live views | No change. |
| Edges (JSON, MCP, admin, derived HTML) | No change. They build no changeset. |
| `onrush-web` attachments | One `from_raw` (section 7). |
| Typed `run_with` (0.27) | No change. It sends params. |
| Policies (`#[policy]`) | No change. They read rows, not changesets. |

## 10. The decimal branch

- Merge `feat/decimal-type` **before** P1. P1 renames the type that the branch extends. A rebase of
  the branch over P1 would conflict in every method that it adds. P1 over the branch is a rename
  of a few more methods.
- In the typed layer:
  - `ReadValue for Decimal` (`Inner = Decimal`). `cs.get(Product::PRICE) -> Option<Decimal>`.
    The branch's `decimal()` read stays on `RawChangeset` only.
  - `PutValue<Decimal>` for `Decimal` and `i64`, as `IntoFieldValue<Decimal>` on the branch.
  - `Ranged for Decimal` with `Bound = Decimal`. The typed `validate_number(Product::PRICE,
    Some(Decimal::ZERO), None)` replaces `validate_numeric` on the typed surface. The raw
    `validate_numeric(name, i64, i64)` stays for the derive, which has `i64` bounds from
    `#[rush(min = 0)]`.
  - The typed `cast` (T7) maps `FieldType::Numeric` to `cast_numeric`.
- Two decimal spellings stay distinct: `#[rush(decimal)] price: i64` is minor units (`i64` in
  `put` and `get`), and `price: Decimal` is exact (`Decimal` in `put` and `get`). The handle type
  makes the difference visible at each call.

## 11. Migration impact

Counts are from a script over the workspace at `5d2aab3a` (`scratch-tcs/count_put.py`,
`count.sh`). The patterns are heuristic: they skip `session.put` and similar, and they include
comments and doc text. Read them as sizes, not as exact numbers.

| Call site | src | tests | CLI templates | examples | docs | AGENTS + CHANGELOG | total |
|---|---|---|---|---|---|---|---|
| `-> Result<Changeset>` (actions, auth bodies) | 43 | 304 | 5 | 7 | 40 | 5 | 404 |
| hook `fn(Changeset) -> Changeset` | 9 | 27 | 0 | 0 | 6 | 2 | 44 |
| `#[rush(validate = ..)]` (resources and inputs) | 31 | 37 | 0 | 0 | 10 | 8 | 86 |
| `Changeset::new()` | 140 | 613 | 2 | 12 | 25 | 2 | 794 |
| `.put("string", ..)` | 113 | 242 | 5 | 0 | 10 | 0 | 370 |
| `.put(U::X_FIELD, ..)` (auth traits) | 48 | 0 | 0 | 0 | 0 | 0 | 48 |
| `.put(Type::CONST, ..)` (already typed) | 6 | 532 | 0 | 12 | 21 | 2 | 573 |
| `.cast(..)` | 65 | 12 | 0 | 1 | 7 | 1 | 86 |
| `cs.int/text/float/bool/value/change("f")` | 15 | 39 | 0 | 0 | 20 | 2 | 76 |
| `validate_*(..)` calls | 40 | 10 | 0 | 2 | 5 | 0 | 57 |
| `add_error(..)` | 3 | 18 | 0 | 3 | 3 | 0 | 27 |
| `ctx.args()` | 6 | 8 | 0 | 0 | 8 | 0 | 22 |
| `R::changeset(..)` | 18 | 43 | 1 | 0 | 13 | 1 | 76 |
| `create_with` | 81 | 283 | 2 | 4 | 29 | 16 | 415 |
| `update_with` | 50 | 76 | 0 | 3 | 24 | 13 | 166 |
| `update_all*` | 60 | 87 | 1 | 0 | 32 | 20 | 200 |
| `validated::<R>()` | 1 | 4 | 0 | 0 | 2 | 2 | 9 |

What these numbers mean:
- **No change needed** for most sites: the 573 typed puts, most `Changeset::new()`, `create_with`,
  `update_with`, `update_all` and `R::changeset` calls. Inference gives them the model.
- **Mechanical** (a codemod in P1): the 404 return types (`Result<Changeset>` to
  `Result<Changeset<Self>>` inside `#[onrush::actions]` blocks), the 44 hooks (the model comes
  from the `#[rush(validate = ..)]` that names the fn), and the 9 `validated::<R>()`.
- **By hand, guided by `E0308`**: the 370 string puts. About 160 are in `onrush-auth` (mostly its
  in-file tests in `passkey.rs`), 18 are in the changeset unit tests, about 240 are in tests of the
  other crates. The rest of the reads, validators and `add_error` calls (about 180).
- **trybuild**: 90 of the 387 files in `crates/onrush-macros/tests/ui` name `Changeset`. Their
  `.rs` files take the codemod. Regenerate the `.stderr` files and review each diff.
- **CLI templates**: 5 action signatures in `auth_resource.rs.in`, 5 string puts in
  `auth_tests.rs.in:249`–`:255`. `auth_handlers.rs.in` and `resource_nested_controller.rs.in`
  compile with no change (the handles infer the model). The app `AGENTS.md.in` template needs
  the new spelling.
- **Examples**: `blog` (7 action returns, 3 `add_error` in the register handler, one of them a
  form-only key: `add_form_error`), `bench-resources` (2), `site` (2).
- **Docs**: the doctested guides (`crates/onrush-orm/docs/resources-orm.md`,
  `crates/onrush-web/docs/controllers-routing.md`) must change in P1, or CI fails. Then
  `docs/src/changesets-validation.md` (the main chapter: a rewrite), `attribute-reference.md`,
  `authentication.md`, `json-api.md`, `ai-mcp.md`, `uploads.md`, `i18n.md`,
  `sessions-csrf-security.md`, AGENTS.md ("Changeset gotchas", "Typed actions", "Validation lives
  on the resource"), a new `upgrading-0.28.md`, and a `changelog.d/` fragment under `### Breaking`.
  The old `upgrading-0.*.md` guides stay as they are: they describe their release.

Breaking changes for an app (each gets a Breaking entry and an upgrade-guide section):
1. `Changeset` has a model parameter. Actions return `Result<Changeset<Self>>`.
2. Hooks are `fn(Changeset<R>) -> Changeset<R>`, for resources and input structs.
3. `put`, `cast`, the validators and `add_error` take handles. A form-only error key uses
   `add_form_error`.
4. `cs.int/text/float/bool/value/change("f")` become `cs.get(F)` and `cs.change(F)`.
5. `validate_number_f64` and `validate_numeric` merge into `validate_number`. The `cast_*` methods
   leave the typed type (the typed `cast` does it).
6. `ctx.args()` becomes `ctx.arg(F)`.
7. `validated::<R>()` becomes `validated()`. `apply()` moves to `RawChangeset`.
8. The untyped type is `RawChangeset` (for code that needs runtime names).

## 12. Phased plan

Each slice compiles, passes `cargo test --workspace`, clippy and the doctested guides, on SQLite
and PostgreSQL. **Do not tag a release between P1 and P4.** (The project ships by git tag; a tag
between them pins a half-migrated API in every new scaffold.)

**P0. Traits and messages, additive (S). Done.**
- Add `ReadValue`, `PutValue<T>`, `TextLike`, `Ranged`, `FieldList<R>`, `AnyField<R>` and
  `FieldRef::any` to `field.rs`, with `Decimal` impls (the decimal branch is merged first).
- Unit tests for the T4 table and for each `FieldList` form. The trybuild cases come with the
  real type: E1, E2, E6 in P1; the rest in P2.
- No user-visible change. Conflicts: none (new items only).

**P1. The flag day (L). Done.** One PR, scripted, on a quiet `main`.
- `changeset.rs`: rename the struct to `RawChangeset`. Add `Changeset<R>` with `new`, `put`, the
  typed `cast`, `from_raw`/`into_raw`/`as_raw`, `validated`, `is_valid`, `errors`, `changes`,
  `skipping_validate_hook`.
- **Transitional, removed in P2:** the string reads, validators and `add_error(&str)` also exist
  on `Changeset<R>`, `#[doc(hidden)]`. This keeps P1 to the write side and the signatures.
- Signatures of T14 in `repo.rs`, `tx.rs`, `query.rs`, `parent.rs`. `Resource::changeset` returns
  `Changeset<Self>`. Engine internals (`action.rs`, `input.rs`) take `RawChangeset`.
- Macros: `#[derive(Resource)]` emits the typed `changeset()`, the hook check and the shim
  (T11). `#[onrush::actions]` types the arms as `Changeset<Self>` and adds the E4 message.
  `#[derive(ActionInput)]` emits field handles and the hook shim. `#[derive(InputEnum)]` emits
  `ReadValue`/`PutValue`.
- `CollectionOutcome<R>` for `Changeset<R>` only.
- `onrush-auth`: bodies generic over `U` (T15). Its in-file tests take typed handles.
- `onrush-web` attachments: `from_raw` (section 7).
- The codemod (commit it under `scripts/` for the PR, delete it after): action return types inside
  `#[onrush::actions]`, hooks named by `#[rush(validate = ..)]`, `validated::<X>()`. Fix the rest
  by the compiler errors.
- Tests, examples, CLI templates, trybuild `.rs` and `.stderr`, and the two doctested guides.
- Conflicts: very wide. Announce a short freeze for PRs that touch changesets. On a conflict, rerun
  the codemod on the rebased branch; do not merge by hand.

**P2. The typed read and rule surface (M). Done.**
- Add `get`, `change`, `has_change`, the typed validators (T8, with the merged
  `validate_number`), `validate_with`, `add_error(F)`, `add_form_error`, `add_base_error`,
  `errors_on`. Add `ctx.arg(F)` and `PrepareContext::arg(F)` with the runtime model check.
- Remove the transitional string methods from `Changeset<R>` and `ctx.args()`.
- Migrate the about 180 read, rule and error call sites, mostly in tests and docs.
- trybuild: E3, E4, E5 through the real macros, plus E9 and E10.

**P3. `onrush-auth` record traits (S–M; Q3). Done.**
- If Q3 is accepted: the `*_FIELD: &'static str` consts of `PasskeyUser`, `PasskeyRecord` and
  `TotpUser` become `FieldRef<Self, T>` with the same default names. The 48 `put(U::X_FIELD, ..)`
  sites and the filters lose their `FieldRef::new(..)` wrappers.
- `rush gen auth --upgrade` prints the template diff (the five return types).

**P4. Docs sweep (M). Done.**
- Rewrite `changesets-validation.md` around handles. Update the chapters of section 11,
  AGENTS.md, the CLI `AGENTS.md.in`, `upgrading-0.28.md` (one section per breaking change in
  section 11), and the `changelog.d/` fragment. All in STE.
- Then the release can go out.

**P5. Optional: collection actions that create another model (M–L; Q1). Deferred.**
- `impl<R: Actions, O: Resource> CollectionOutcome<R> for Changeset<O>`.
- The engine: `run_collection::<R, O>` runs the gate of `R` (its action policy), then the create
  path of `O` (`create_in_tx_as::<O>`: parent stamp, guards, rules, hook, owner stamp, the create
  policy of `O`). It returns `O`. `Repo::run_collection` returns `Result<O>`; today `O = R`, so
  current callers do not change.
- `args(..)` on such an action is a compile error: column arguments are columns of `R`, and the
  changeset is for `O`. Use an input struct.
- `ActionSpec` records the output schema of `O`. JSON answers `201` with the `show` row of `O`, and
  OpenAPI and `/schema` name `O`. MCP gives `O` as the tool output. The derived page and the admin
  redirect to the index of `R` with a flash, because they do not know a mount of `O`.
- Tests: the edge matrix of ADR 0004 for one cross-model action; a create policy of `O` that
  refuses rolls back the body.

**Test plan (all slices).**
- The trybuild cases of section 8.
- A parity test: for each type of the T4 table, a typed `put` and the old raw `put` give the same
  `Changes` and the same row.
- A hook test: the typed `get` reads the merged view on an update where the client sends one side
  only (the `event_rules` case of `resource_validation.rs:19`).
- The typed `cast` gives the same values and errors as the derived `R::changeset` for each
  `FieldType`, including `Datetime`, `Decimal` and `Numeric`.
- `ctx.arg` with a handle of another model is a 500 that names both models.
- The secret-leak test of ADR 0004 still passes: `Debug` of `Changeset<R>` redacts as before.

**Risks.**
- **Size of P1.** About 800 edited lines across the workspace. Mitigation: the codemod, the
  transitional methods (P1 is the write side only), and the freeze.
- **Inference gaps.** A `Changeset::new()` whose model nothing names is `E0283` (E9). Seen only in
  code that builds an empty changeset and passes it to a generic function. The fix is a
  turbofish.
- **Library code over a generic model.** Hand-built handles fix the value type, not the column
  type of the app. A library type that differs from the app's column (`String` against
  `Option<String>`) still works, because the bridge converts by value. Document the contract
  types in the trait docs.
- **Compile time.** `FieldList` tuple impls (16 arities) and the shims are small. Measure the
  `bench-resources` build before and after P1.

## 13. Open questions

**Q1. Ship P5 (another model from a collection action)?** Recommend: **not now.** No example and
no issue asks for it. The type is ready, so P5 adds no breaking change later. Build it with the
first real use case.

**Q2. Compile-time writability.** A `put` on the key, on `created_at`, on `deleted_at` or on an
`#[auto]` column compiles and fails at run time. Options: a third type parameter on `FieldRef`
(`FieldRef<M, T, W = Writable>`), or a different const type for managed columns. Recommend:
**a separate ADR after P4.** It changes every handle type and the query API, which this ADR does
not need.

**Q3. Typed consts on the auth traits.** Recommend: **yes, in P3.** The names are already part of
the trait contract. A typed const also documents the column type. It breaks only an app that
overrides a const, and the compiler points at each one.

**Q4. Tuple arity of `FieldList`.** Recommend: **16.** A longer list uses `&[AnyField<R>]`. The
derived changeset does not use tuples (it is raw).

**Q5. Tolerant reads.** Should `get` parse text that no cast typed? Recommend: **yes**, as
`validate_number` does today. Only a raw changeset reaches that case. Unparseable text is `None`,
never a panic.

**Q6. Keep `changes()` on the typed type?** Recommend: **yes**, read-only, for tests and logs. It
shows names and `Value`s, which is acceptable for inspection. Remove `apply()` from the typed type.

**Q7. A datetime type.** `put(Event::STARTS_AT, 1_767_225_600)` takes epoch seconds. Recommend:
**out of scope.** A `Timestamp` newtype changes the column type, the bridges and the JSON format.
It needs its own ADR.

**Q8. Make `ActionContext` generic (`ActionContext<R>`)?** Recommend: **no** (T13). The runtime
model check in `ctx.arg` covers the one risk, and every async action signature stays the same.

**Q9. Order against the decimal branch.** Recommend: **merge the decimal branch first**, then P0
to P4 in order (section 10).

**Q10. Version.** The change is breaking for every app with an action or a hook. Recommend:
**ship it as 0.28.0**, with the decimal type in the same release, so apps migrate once.

## 14. Implementation deviations

This section records where the code differs from the text above. It grows with each slice.

_P0 and P1 (as built):_

- **D1. (P1; removed in P3.) Auth column consts went through `put_col`.** `onrush-auth` names its columns by `&'static str` trait consts (`NICKNAME_FIELD`, `PASSWORD_HASH_FIELD`, and so on), and a few values are `&str` or the generic `R::Id`. These do not fit `PutValue<T>`. The crate has a crate-private trait `PutColumn<R>` with `put_col(name, impl Into<Value>)` that wraps the raw `put`. P3 (typed consts, Q3) removes it.
- **D2. `ctx.args()` returns `&RawChangeset` in P1.** P2 replaces it with `ctx.arg(F)`.
- **D3. `CollectionOutcome` has the method `into_raw`.** The `__typed_build*` fns and `build` return `Result<RawChangeset>`.
- **D4. `ActionInput` handle consts are `pub` and carry `#[allow(dead_code)]`.** A struct that never names a handle would warn.
- **D5. A hook that serves several models is generic.** The hook shim needs a concrete model, so the codemod writes `fn rules<M>(cs: Changeset<M>) -> Changeset<M>` when a test shares one hook between models.
- **D6. Tests with runtime column names or deliberately wrong values use `Changeset::from_raw(RawChangeset::new()...)`.** Examples: a typo-field test, a float put into a `Decimal` column, an enum name that the enum lacks.
- **D7. `#[derive(InputEnum)]` emits `ReadValue` and `PutValue<E>`.** `Option<E>` is covered by the blanket impls.


_P2 (as built):_

- **D8. `ctx.arg(F)` returns `Result<Option<T>>`.** A handle of another model is a 500 that names both models, so the call needs an error channel. A panic would be worse. The action writes `ctx.arg(Post::VIEWS)?.unwrap_or(0)`. `PrepareContext::arg` is the same. `CastArgs` records the `TypeId` and the name of the model for the check, so `ActionContext` stays non-generic (Q8).
- **D9. `Ranged` has a hidden `check` method, and `RawChangeset` has `validate_decimal_range`.** The typed `validate_number` calls `T::check`, which picks `validate_number`, `validate_number_f64` or the new exact-decimal rule. `RawChangeset::validate_numeric(i64, i64)` stays for the derive and calls `validate_decimal_range`. The messages did not change. Update: a later change gave the derive exact decimal bounds. The derive now calls `validate_decimal_range`, and `validate_numeric` is gone (it never shipped).
- **D10. A hook that serves several models builds its handles by hand.** `FieldRef::<M, i64>::new("starts_at")` (T3, second hatch). Typed reads need a handle, and a generic hook has no model const (extends D5).
- **D11. Trybuild cases.** E5 is `typed_changeset_hook_other_model`, E7 `typed_changeset_read_secret`, E8 `typed_changeset_text_rule_on_number`, E9 `typed_changeset_no_model`, E10 `typed_changeset_string_name`. The stderr files were reviewed by hand. `validate_hook_wrong_shape` (a hook with the wrong shape) stays.
- **D12. `validate_required` takes `impl FieldList<R>`.** A `&[Post::TITLE]` slice of one handle type does not fit (it is not a list of `AnyField`). Write one handle, a tuple, or `[A.any(), B.any()]`.

_P3 (as built):_

- **D13. `AuthUser::IDENTITY_FIELD` stays `&'static str`.** It names a form input and a params key (the router, the ejected handlers and the `rush gen auth` template read it as text), and the library never writes through it. The other column consts are typed: `ApiTokenRecord`, `OAuthUser`, `TotpUser`, `RecoveryCodeRecord`, `PasskeyUser`, `PasskeyRecord`.
- **D14. The type of a const follows its getter.** `Option<&str>` gives `Option<String>`, `&str` gives `String`, and a key or an owner id gives `<Self as Resource>::Id`. The write path converts by value, so an app column that differs (a `String` where the const says `Option<String>`) still works.
- **D15. `ResourceId` gains the bound `PutValue<Self>`.** A generic `put(FieldRef<R, R::Id>, id)` needs it. `i64` and `Uuid` already implement it.
- **D16. `put_col` is gone.** Library code that has only a runtime name builds `FieldRef::<U, T>::new("password_reset_sent_at")` (T3, second hatch). `claim_ceremony_state` and `claim_step` take handles, not names. Tests use the derived consts.

_Validation (as built):_

- **D17. `#[onrush::actions]` checks `ctx.arg(Path)` at compile time.** The macro scans each action body for `<ctx>.arg(P)`, where `<ctx>` is the `&ActionContext` parameter and `P` a plain path. It emits `arg_name::<Self, _>(P)` (a handle of another model is `E0308` at the handle) inside a `const` assert that `P` is a declared argument (an undeclared one would always read `None`). A handle in a variable, and `PrepareContext::arg`, keep the runtime check of D8.
- **D18. `ReadValue` parses text with the parsers of the casts.** `Decimal` uses `parse_decimal_exact` (the parser of `cast_numeric`) and `bool` uses `parse_bool` (the parser of `cast_bool`). Before, `Decimal::from_str` read `1_000`, which the cast refuses, as `1000`. So a hook judged a refused value as a value. `tests/typed_reads_parity.rs` compares the typed reads with the `RawChangeset` reads.

_P4 (as built):_

- **D19. The chapter `changesets-validation.md` is not a doctest.** It is uncompiled prose, like the other chapters outside the four converted guides. Its snippets follow the real API and the real compile errors (the trybuild `.stderr` files). The P4 validation compiled each snippet in a temporary test and ran the claims about blank input, the merged view and `put`. To convert the chapter, `onrush-orm` needs a second embed point, because `resources-orm.md` is its only crate doc.
- **D20. The CLI `AGENTS.md.in` has no changeset text.** The scaffold text never named the string API, so the sweep changed no template, and the generated output is byte-identical.
