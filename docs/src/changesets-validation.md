# Changesets & Validation

A `Changeset<R>` is the path that every write passes through. `R` is the model: a resource, or an action input struct. The idea comes from Ecto and Ash.
You **cast** external params into a known set of allowed fields.
Then you add **validations**.

`Repo` turns the changeset into an `INSERT` or `UPDATE` only if it is valid.

Errors collect per field. A form can show all of them at once, not one for each round trip.

The changeset is typed. Every method that names a column takes a **field handle** (`Post::TITLE`), not a string.
The compiler then rejects a typo, a column of another model, and a value of the wrong type.
This chapter has these parts:

1. the pipeline and the field handles;
2. writing (`cast`, `put`);
3. reading (`get`, `change`, `has_change`);
4. validators and errors;
5. hooks, for rules over several fields;
6. `RawChangeset`, the escape hatch for a name that exists only at run time;
7. the compile errors that you will see.

## The pipeline: cast → validate → apply

```rust
use onrush::prelude::*;
use std::collections::BTreeMap;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     body: String,
#     views: i64,
#     #[rush(readonly)] published: bool,
#     #[rush(actor)] author_id: Uuid,
# }
# fn main() {
let mut params = BTreeMap::new();
params.insert("title".to_string(), "Hello".to_string());
params.insert("evil_field".to_string(), "ignored".to_string());

let cs = Changeset::new()
    .cast(&params, (Post::TITLE, Post::BODY))   // mass-assignment boundary
    .validate_required(Post::TITLE)
    .validate_length(Post::TITLE, Some(3), Some(140));

assert!(cs.is_valid());
assert!(cs.changes().contains_key("title"));
assert!(!cs.changes().contains_key("evil_field")); // dropped by allowlist
# }
```

`Changeset` is a builder. Each method returns `Self`, so you can chain the whole pipeline.

### Field handles

`#[derive(Resource)]` generates one `FieldRef<Post, T, W>` const for each scalar column (`Post::TITLE`, `User::EMAIL`, …).
`T` is the type of the column. `W` is its writing class (see "Writing classes"). A `Writable` handle omits `W`: `FieldRef<Post, String>`.
Each method of the changeset takes a handle:

- A handle of another model does not compile. A value that does not fit the column does not compile (`put(Post::VIEWS, "ten")`).
- `cast` and `validate_required` take one handle, or a tuple of up to 16 handles.
  They also take an array, slice or `Vec` of `AnyField<R>` (`[Post::TITLE.any(), Post::VIEWS.any()]`).
  A slice such as `&[Post::TITLE, Post::BODY]` does not compile: write the tuple.
- The model comes from the handles, from the return type of an action, or from the write verb (`repo.create_with(cs)`). If nothing names it, write `Changeset::<Post>::new()`.
- A rule checks the type of the field. `validate_length(Post::VIEWS, ..)` does not compile, because `views` is not text.
- Do not write a column name as a string. A string is accepted only by `RawChangeset` (see "The escape hatch").

### Writing classes

Each column has one of three classes. The derive picks it from the attributes of the column and writes it into the handle.

| Class | Columns | `put` and rules | `cast` | Reads, filters, `order_by`, `add_error` |
|---|---|---|---|---|
| `Writable` | plain columns and plain `belongs_to` keys | yes | yes | yes |
| `ServerSet` | `readonly`, `parent`, `private`, `actor`, `attachment` | yes | no | yes |
| `Managed` | `#[key]`, `created_at`, `updated_at`, `soft_delete`, `skip` | no | no | yes |

- `put` and every `validate_*` rule need a `Writable` or `ServerSet` handle. A rule on a column that the server writes judges a value that the write never holds.
- `cast` needs `Writable` handles. A `ServerSet` column is set on the server with `put`.
- `get`, `change`, `has_change` and `add_error` take every class. So do filters, `order_by`, aggregates, `find_by` and `child_query`.
- `.any()` and `AnyField` exist for `Writable` handles only.
- The markers are `onrush::orm::{Writable, ServerSet, Managed}`. They are not in the prelude. You name them only to write the type of a non-writable handle. Inference covers the usual case.
- Generic code over a handle adds a parameter: `fn newest<R: Resource, T, W>(q: Query<'_, R>, f: FieldRef<R, T, W>)`.

## Writing: `cast` and `put`

### `cast` — the mass-assignment boundary

```rust
# use onrush::prelude::*;
# use std::collections::BTreeMap;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     body: String,
#     views: i64,
#     #[rush(readonly)] published: bool,
#     #[rush(actor)] author_id: Uuid,
# }
# fn main() {
# let (cs, params) = (Changeset::<Post>::new(), BTreeMap::new());
cs.cast(&params, (Post::TITLE, Post::BODY))
# ;
# }
```

- `cast` accepts only the fields in the second argument. It drops all other keys without an error.
- Values arrive as strings. `cast` converts each value to the type that the resource declares for the column (see "Type coercions"). A value that does not parse is a field error.
- `cast` applies no `required` and no other rule. The derived `Post::changeset(&params)` does that. The write path checks the declared rules again.
- Never widen the allowlist to please a form.
- `cast` takes `Writable` handles only. `cast(params, Post::PUBLISHED)` does not compile when `published` is `readonly`.
- The write paths also drop a cast `private`, `readonly`, owner (`#[rush(actor)]`) or attachment column. This covers a hand-built handle and a `RawChangeset`. Only `put` sets these columns.
- A bulk write (`update_all`) refuses a `put` or `cast` of the key, a `created_at`, `updated_at` or `soft_delete` column, or a `skip` column. A derived handle does not compile. A hand-built handle gets a 500 that names the column and its class.

### `put` — server-set fields

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct User {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] email: String,
#     #[rush(private)] password_hash: Option<String>,
# }
# fn main() {
# let (cs, hash) = (Changeset::<User>::new(), "hash".to_string());
cs.put(User::PASSWORD_HASH, hash)
# ;
# }
```

Use `put` for values that the server controls, for example timestamps, derived values, and a hashed password.
The value must fit the column. `put(Post::TITLE, "x")` takes a `&str` for a text column.
`put(Post::VIEWS, 3)` takes an `i32` literal for an `i64` column, and a bare value or `None` fits an `Option` field.

The data layer does not treat a `put` value as external, so it bypasses the `drop_external_private` guard. This is the way to set a `#[rush(private)]` field.

`put` also **clears every error that was recorded earlier against that field**. Errors that you add *after* the `put` stay.
The server supplied the value, so a "can't be blank" error from the eager validations no longer applies.
This is why the nested-create pattern works as written: `Comment::changeset(&params).put(Comment::POST_ID, post.id)` creates the row correctly, even when `post_id` has `#[rush(required)]`.

The same rule has a sharp edge. A `put` also clears a **cast error** on the field, for example `views=abc`.
Thus a hook that does `put(Post::VIEWS, 0)` hides the error "is not a valid integer" when the client can send `views`.
Chain a `validate_*` rule or an `add_error` after the `put`. Do not `put` a field that the client can send, unless you mean to replace it.

The write paths (`create_with`, `update_with`, `update_all`) check the value again against the declared per-field rules of the resource.
These rules are `min_length`/`max_length`, `min`/`max`, `email`, `url` and `one_of`. A `put` value cannot bypass them.
The check runs again **after** the `#[rush(validate)]` hook. Thus a value that the hook `put`s is also held to the rules. A hook cannot erase a field-rule error with a `put` of the same invalid value. A failure is an error keyed by the field. A hook that `put`s a valid value in place of an invalid one still succeeds.
`required` is not one of these rules: it is a rule about presence. The create paths judge a `put` and an absent key for it.

**A create refuses an absent `required` column.** Every create path (`create`, `create_with`, on `Repo`, `TxRepo`, `ActorRepo` and `trusted_as`) checks that each `#[rush(required)]` column has a value, after the `default = ..` fill and again after the `#[rush(validate)]` hook. A hook can fill a `required` column with a `put`. A blank `put` does not pass. A column that the changeset leaves out, or sets to `null` or blank text, is the field error `can't be blank` (`422`). Before 0.32, a hand-built changeset skipped the rule, and a missing text column took the zero of its type, `""`. For a column with `one_of`, this wrote a value that the rule refuses. Now the write fails and names the column. A column with a `default` is never missing. An `Option` column is never required, and an update is not affected: it keeps the stored value of a column that it does not send. If a server `create_with` builds a row, `put` each `required` column, or give the column a `default`.

The compiler stops a typo, a relation field and a `Managed` column: `put(Post::CREATED_AT, 0)` does not compile.
A hand-built handle skips that check. The write path then refuses a name that is not writable, for example a `#[rush(skip)]` column.
`create_with` and `update_with` fail with an internal error. The error names the key and its class, or the writable set for an unknown name.
The diagnostic goes to the logs, not to the client.
To write a managed column on purpose, for example in a data repair, use `repo.db()` and say why in a comment.

## Type coercions

`cast` applies these conversions for you, from the type of each column. The methods are on `RawChangeset` (the derive uses them).

| Method | What it does |
|---|---|
| `cast_int("field")` | Convert a text value to `i64`. Records a validation error if the text does not parse |
| `cast_bool("field")` | Three results: a known true or false token → `Bool`; blank → `Null`; anything else → validation error |
| `cast_float("field")` | Convert to `f64`. Records a validation error if the text does not parse |
| `cast_datetime("field")` | Convert to Unix epoch **seconds** (the `#[rush(datetime)]` cast): `YYYY-MM-DD` → UTC midnight, `YYYY-MM-DDTHH:MM[:SS]` → read as UTC (the changeset never reads the app zone: the derived pages and `conn.local_input::<R>()` convert a form value to epoch seconds first), a plain integer → epoch value unchanged. An impossible date is an error. It does not roll over |
| `cast_numeric("field")` | Convert to an exact `Decimal` (the cast of a `price: Decimal` column). It parses digit by digit, never through `f64`, and keeps the scale (`"1.50"` stays `1.50`). An exponent, a separator, `NaN` or more than 28 places is `not_a_decimal`. `validate_number` checks `Decimal` bounds exactly |
| `cast_decimal("field")` | Convert to fixed-point **hundredths** (the `#[rush(decimal)]` money cast): `"12.34"` → `1234`, `"12"` → `1200`. More than two decimal places is a separate error ("has more than two decimal places"). It never rounds without an error |

All casts follow the same rule with three results:

- Text that parses → the typed value.
- Blank → `Null`. This means "no value": the type default on create, keep the current value on update.
- Other text → a keyed field error. The submitted text stays in the changeset for the form re-render.

`onrush::orm::format_datetime_local` and `format_decimal` convert the stored `i64` from `cast_datetime` or `cast_decimal` back to the shape of a form input.

## Reading: `get`, `change` and `has_change`

A hook or an action reads values through the handle. The result has the type of the column, without its `Option`.
A nullable column is already flattened: `note: Option<String>` gives `Option<String>`, not `Option<Option<String>>`. `None` means "no value" (the column is `NULL`, or a create left it out). Match `Some(text)` and do not unwrap twice.

| Method | What it gives |
|---|---|
| `cs.get(Event::STARTS_AT)` | `Option<i64>`: the received value, else the stored value (the **merged view**). `None` means "no value" |
| `cs.change(Event::STARTS_AT)` | `Option<i64>`: only what the server received. Use it to judge only an edit |
| `cs.has_change(Event::STARTS_AT)` | `bool`: the changeset holds a change for the field, even one that clears it |
| `ctx.arg(Post::VIEWS)?` | `Option<i64>`: a declared action argument (see "Typed actions" below) |
| `ctx.required_arg(Post::VIEWS)?` | `i64`: the same, and a missing value is a `500` (use it for a non-`Option` column) |

**The merged-view rule.** On an update, the write path loads the stored row before a hook runs.
`get` returns the received value when the client sent the field. Otherwise it returns the stored value.
So `ends_at > starts_at` holds when a client sends only one side.
The built-in `validate_*` rules read the same merged view.
The stored row also gives the key and the managed columns: `created_at`, `updated_at`, `soft_delete` and `skip`.
`cs.get(Post::ID)` and `cs.get(Post::CREATED_AT)` read the row's values. These columns are read-only.
`change` and `has_change` stay empty for them, and the write never touches them.
A `private` column reads `None`, because a secret never reaches a hook.
A `soft_delete` column also reads `None`, because an update never reaches a deleted row.
On a create, there is no stored row, so `get` gives only what the client sent.
The key and the stamps do not exist before the insert, so `get` of them is `None`.

Use `change` when the rule must judge only an edit. A stored row that breaks a new rule then stays valid until someone edits that field.
Use `has_change` to tell "not sent" from "sent empty".

When no cast has typed a text value yet, the read parses it with the same parsers as the casts. Text that does not parse reads as `None`.
So `get` never judges a value that the cast refused.

Blank input reads differently for text and for other types:

- A blank text field reads as `Some("")`. `cast` keeps blank text as text.
- A blank number, `bool`, uuid or `Decimal` reads as `None`. The cast changes it to `Null`.
- In the hook of an update, a blank non-text value of a non-`Option` column reads as the stored value. The write keeps the stored value.

A `Secret` field has no read. The compiler refuses `cs.get(NewPassword::PASSWORD)`. Use `validate_confirmation`, or read the secret in the action through its input.

## Validators and errors

| Method | What it checks |
|---|---|
| `validate_required((Post::TITLE, Post::BODY))` | The fields must be present and not blank. Takes one handle, a tuple, or a list of `AnyField` |
| `validate_length(Post::TITLE, min, max)` | The character count is within the inclusive bounds (each bound can be `None`). Text fields only |
| `validate_byte_length(Post::TITLE, min, max)` | The same, in bytes |
| `validate_number(Post::VIEWS, min, max)` | The number is in range. One method for `i64`, `f64` and `Decimal`: the bounds have the type of the field. For a `#[rush(decimal)]` or `datetime` `i64` field, the bounds are in the stored units (cents, epoch seconds) |
| `validate_email(User::EMAIL)`, `validate_url(..)`, `validate_one_of(.., &[..])` | Text format rules |
| `validate_confirmation(User::PASSWORD, User::PASSWORD_CONFIRMATION)` | The two fields of the same type must match |
| `validate_with(Post::TITLE, "message", \|v\| …)` | Any predicate. `v` is the typed value (`Option<String>` here) |
| `add_error(Post::TITLE, "message")` | Record a custom error with no predicate |
| `add_form_error("password_confirmation", "message")` | Record an error against a form-only key that is not a column |
| `add_base_error("message")` | Record a form-wide error |
| `add_error_key(Post::TITLE, msg)`, `add_form_error_key("key", msg)`, `add_base_error_key(msg)` | The same three, with a translatable `MessageKey` ([Your own messages](i18n.md#your-own-messages)) |
| `errors_on(Post::TITLE)` | The messages recorded against the field (`&[String]`) |

`#[derive(Resource)]` generates all of these calls from the `#[rush(...)]` attributes.
Call them directly in a hook, in an action, or when you build a changeset by hand.

## Hooks: rules over several fields

A struct-level `#[rush(validate = f)]` names a `fn(Changeset<Model>) -> Changeset<Model>`.
The write path runs it once for each write, after the field rules, on the row as it will be written.
`create`, `update`, JSON, MCP and `Actions::run` all enforce it.

```rust
use onrush::prelude::*;

fn event_rules(cs: Changeset<Event>) -> Changeset<Event> {
    // `get` reads the merged view: a side that the client did not send is the stored value.
    let (Some(start), Some(end)) = (cs.get(Event::STARTS_AT), cs.get(Event::ENDS_AT)) else {
        return cs; // a create that left out one end: nothing to compare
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
# fn main() {}
```

- A hook for model `Event` takes `Changeset<Event>`. A hook for another model does not compile.
- A hook that serves several models is generic: `fn rules<M>(cs: Changeset<M>) -> Changeset<M>`. It has no model const, so it builds its handles by hand: `FieldRef::<M, i64>::new("starts_at")`.
- `Changeset::validated()` is a dry preview of the hook for a form. It has no stored row. Do not call it before a write path.
- `update_all` on a hooked resource is refused. See the [attribute reference](attribute-reference.md#the-validate-hook) for the full update order.
- The per-field rules run again after the hook, on the values that the write will store. A value that the hook `put`s must satisfy `min`, `max_length`, `email` and the other declared rules.
- Keep the hook deterministic.

### Hooks on action inputs

A `#[derive(ActionInput)]` struct takes the same hook. The derive makes one handle for each field (`Snooze::DAYS`).
The model is the input struct.

```rust
use onrush::prelude::*;

fn snooze_rules(cs: Changeset<Snooze>) -> Changeset<Snooze> {
    match (cs.get(Snooze::DAYS), cs.get(Snooze::NOTE)) {
        (Some(days), None) if days > 7 => {
            cs.add_error(Snooze::NOTE, "explain a long snooze")
        }
        _ => cs,
    }
}

#[derive(ActionInput)]
#[rush(validate = snooze_rules)]
struct Snooze {
    #[rush(min = 1)]
    days: i64,
    note: Option<String>,
}
# fn main() {}
```

An associated item of the struct with the same name as a handle does not compile: rename it.
A `Secret` field has a handle, but a hook cannot read it.

### Typed actions

An action returns the changeset of its own resource: `Result<Changeset<Self>>`.
`ctx.arg(F)?` reads a declared argument. It gives `Option<T>` with the type of the column.
`ctx.required_arg(F)?` gives `T`. Use it for an argument that the action cannot run without. The engine refuses an absent or blank argument of a non-`Option` column with a `422` before the body runs. An `Option` column can be absent, also with `required`: then `required_arg` is a `500` that names the action and the field. Read an `Option` column with `arg`.

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     body: String,
#     views: i64,
#     #[rush(readonly)] published: bool,
#     #[rush(actor)] author_id: Uuid,
# }
#[onrush::actions]
impl Post {
    /// Add views.
    #[action(args(Post::VIEWS))]
    async fn bump(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let by = ctx.arg(Post::VIEWS)?.unwrap_or(0);
        Ok(Changeset::new().put(Post::VIEWS, self.views + by))
    }
}
# fn main() {}
```

The macro checks `ctx.arg(Post::VIEWS)` when it compiles the action.
A handle of another model is a compile error. A handle that `args(..)` does not declare is a compile error too, because it would always read `None`.
The engine checks a handle in a variable, and a handle in a `prepare` fn (`PrepareContext::arg`), when the action runs. A handle of another model is then a 500 that names both models.

## The escape hatch: `RawChangeset`

`onrush::orm::RawChangeset` is the untyped core of `Changeset<R>`. It is not in the prelude.
It has the string API of earlier releases: `put("name", value)`, `cast(&params, &["a", "b"])`, the `cast_*` conversions, `apply()`.
The engine, the derive and the edges use it. Convert with `Changeset::from_raw(raw)` and `cs.into_raw()`.

Use the handle in this order, and stop at the first that works:

1. **A handle that the derive made** (`Post::TITLE`). Use this in all app code.
2. **A hand-built handle**: `FieldRef::<M, String>::new("title")`. Use it in generic code over a model that you do not own. The value stays typed. A hand-built handle is `Writable`, so the compiler does not check its class. The write path checks the name and the class: an unknown or managed name is a 500 that names it.
3. **`RawChangeset`**. Use it only when the column name exists only at run time. An example is an attachment column that a request chose.

A write from a `RawChangeset` still passes every guard, rule and hook. The raw type bypasses only the compile-time checks.
`RawChangeset` in app code is a smell. Say why in a comment.

```rust
# use onrush::prelude::*;
use onrush::orm::RawChangeset;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     body: String,
#     views: i64,
#     #[rush(readonly)] published: bool,
#     #[rush(actor)] author_id: Uuid,
# }
# fn main() {
# let (column_name, stored_key) = ("body", "key");
// The column name comes from the request, so no handle can name it.
let cs = Changeset::<Post>::from_raw(RawChangeset::new().put(column_name, stored_key));
# let _ = cs;
# }
```

## `apply` — finalize the changeset

`RawChangeset::apply()` consumes the changeset and returns `Result<Changes>`:
- `Ok(changes)` if there are no errors and at least one change.
- `Err(Error::Validation(errors))` if there are validation errors.
- `Err(Error::Validation(errors))` also if the changeset is valid but empty. This happens when a form submits nothing new.

The "no changes to apply" message goes to `ValidationErrors::BASE`.
It renders like every other changeset failure (422, form re-render), not as a generic 400 page.

An empty changeset is an error only on a plain write. A typed action that finds nothing to do returns `Changeset::unchanged()` and succeeds with the stored row (see [Typed actions](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#typed-actions)).

`Repo` calls `apply()` internally. `Changeset<R>` has no `apply()`. In a test, write `cs.into_raw().apply()`.

## Handling validation failures in controllers

Use this pattern. It shows the form again with the input of the user and the errors:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     body: String,
#     views: i64,
#     #[rush(readonly)] published: bool,
#     #[rush(actor)] author_id: Uuid,
# }
async fn create(conn: Conn) -> Result<Response> {
    match conn.repo().create::<Post>(conn.input()).await {
        Ok(post) => Ok(conn
            .flash(Flash::Success, "Post created!")
            .redirect(&format!("/posts/{}", post.id))),
        Err(Error::Validation(errors)) => {
            // `form_for` derives the inputs from `Post` (the same allowlist that the changeset
            // casts) and fills them again from the request. `.errors` puts each message next
            // to its input. `templates/posts/new.html` prints it with plain `{{ form }}`.
            let form = conn.form_for::<Post>("/posts").errors(&errors);
            Ok(conn.render_invalid("posts/new.html", context! { title => "New post", form => form }))
        }
        Err(other) => Err(other),
    }
}
# fn main() {}
```

Key points:
- Match on `Error::Validation` first. The last arm is only `Err(other) => Err(other)`. There is one `Error` type, so you need no conversion.
- `conn.render_invalid` is a 422 render. htmx 4 swaps it, and browsers show the form.
- `Form::errors(&errors)` places every message. It puts a message under its input. It puts the messages for `_base`, and for fields that have no visible input in the form, in a list above the fields.
  See [Views & Templating](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-view/docs/views-templating.md) for `form_for`, `form_for_record` and the field kinds.
- A hand-built form works the same way. `conn.form("/posts").field(Field::text("title").value_from(conn.input()))` keeps what the user typed.
  Give `errors.get(&Post::TITLE)` (`Option<&[String]>`; a typo is not possible with the typed handle) to `Field::errors(…)`, or give the whole bag to `Form::errors`.
- `Flash::Success` is the typed flash kind (`Flash::Info`, `Success`, `Warning`, `Error`). Plain string kinds still work. But with the enum, a typo cannot cause an unstyled flash.

## `ValidationErrors`

`ValidationErrors` holds the errors for each field:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     body: String,
#     views: i64,
#     #[rush(readonly)] published: bool,
#     #[rush(actor)] author_id: Uuid,
# }
# fn main() -> onrush::Result<()> {
// Build one by hand (rare; it usually comes from Error::Validation)
let mut errs = ValidationErrors::new();
errs.add("title", "can't be blank");
errs.add("title", "is too short");
errs.add_base("something went wrong overall");

// Query it
let _: Option<&[String]> = errs.get("title");
let _ = errs.get(&Post::TITLE);   // same, via the typed handle (derefs to &str)
let _: bool = errs.is_empty();
let _: usize = errs.len();        // number of fields with errors
let _: Vec<(&String, &Vec<String>)> = errs.iter().collect();

// Convert: `Ok(())` if empty, `Err(Error::Validation(errs))` if not
assert!(errs.into_result().is_err());
# Ok(())
# }
```

`ValidationErrors::BASE` (`"_base"`) is the pseudo-field for form-wide errors. These errors do not belong to one attribute.

To refuse a row for a reason that belongs to no field, return `Error::invalid("message")`.
It is an `Error::Validation` with one `_base` message, so it is a `422` on every edge.
A derived page shows it above the form. JSON lists it under `_base`. MCP puts it in the tool error.
Use it in an action, a hook or a controller. Do not write your own helper for it.
`Error::invalid_key(MessageKey::new("key", "English text"))` is the same error with a
translatable message ([Your own messages](i18n.md#your-own-messages)).

```rust
# use onrush::prelude::*;
fn close(already_paid: bool) -> Result<()> {
    if already_paid {
        return Err(Error::invalid("The order is already paid."));
    }
    Ok(())
}
# assert_eq!(close(true).unwrap_err().status_code(), 422);
```

## Private fields and mass-assignment

`cast` cannot set a `#[rush(private)]` field, even if the client sends it in the request params.
`Repo` calls `drop_external_private` before every write. This call removes each private field that `cast` mass-assigned.
The only way to set a private field is `Changeset::put`:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct User {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] email: String,
#     #[rush(private)] password_hash: Option<String>,
# }
# fn hash_password(password: &str) -> Result<String> { Ok(format!("hashed:{password}")) }
# fn main() -> onrush::Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<User>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let params = std::collections::BTreeMap::from([("email".to_string(), "a@example.com".to_string())]);
# let password = "secret";
// Sign-up: set the hash server-side
let cs = Changeset::new()
    .cast(&params, User::EMAIL)
    .put(User::PASSWORD_HASH, hash_password(&password)?);
let user: User = repo.create_with::<User>(cs).await?;
# assert_eq!(user.email, "a@example.com");
# Ok(())
# })
# }
```

## Compile errors that you will see

The typed changeset moves mistakes from run time to compile time. These are the common ones, with the real messages.

| Mistake | Message |
|---|---|
| A column name as a string: `put("title", "x")` | ``error[E0308]: mismatched types``: ``expected `FieldRef<Post, _>`, found `&str` `` |
| A handle of another model: `put(Comment::BODY, "x")` on a `Changeset<Post>` | ``expected `FieldRef<Post, _, _>`, found `FieldRef<Comment, String>` `` |
| A `put` on a managed column: `put(Post::ID, id)` or `put(Post::CREATED_AT, 0)` | ``error[E0277]: this column is managed by the framework: a changeset cannot set it``. The label lists the managed columns. The help says: ``the trait `Settable` is not implemented for `Managed` `` |
| A `cast` of a server-set column: `cast(&params, Post::PUBLISHED)` | ``error[E0277]: this column is not mass-assignable: `cast` cannot copy it from params``. The note says: set a `readonly`, `private`, `actor`, `parent` or attachment column on the server with `put` |
| One server-set handle in a `cast` tuple: `cast(&params, (Post::TITLE, Post::AUTHOR_ID))` | The same message. The caret points at the bad handle |
| A rule on a managed column: `validate_required(Post::CREATED_AT)` | ``error[E0277]: this column is managed by the framework: a changeset cannot set it`` |
| `.any()` on a server-set handle | ``error[E0599]: no method named `any` found for struct `FieldRef<Post, bool, ServerSet>` `` |
| A value that does not fit: `put(Post::VIEWS, "ten")` | ``error[E0277]: `&str` cannot be put into a field of type `i64` ``. The note lists what `put` takes: `&str` for text, `i32` for `i64`, `i64` for `Decimal`, a bare value or `None` for an `Option` field |
| A handle of another model in a list: `cast(&params, (Post::TITLE, Comment::BODY))` | ``` `(FieldRef<Post, String>, FieldRef<Comment, String>)` is not a list of writable fields of `Post` ```. The note says: every handle must be a writable column of the model of the changeset |
| A text rule on a number: `validate_length(Post::VIEWS, ..)` | ``error[E0277]: `i64` is not a text field``. The note says: length, email, url and one_of rules apply to `String`, `Option<String>` and `Secret` fields |
| A read of a `Secret`: `cs.get(NewPassword::PASSWORD)` | ``error[E0277]: a changeset cannot read a `Secret` field``. Use `validate_confirmation`, or read it in the action through `input` |
| A bare return type: `Result<Changeset>` in an action | ``action `publish` must return `Result<Changeset<Self>>` ``: the changeset is typed since 0.28 |
| An action that returns the changeset of another model | ``expected `Result<Changeset<Post>, Error>`, found `Result<Changeset<Comment>, Error>` `` at the return type |
| A hook for another model: `#[rush(validate = comment_rules)]` on `Post` | ``expected fn pointer, found fn item``: ``expected fn pointer `fn(Changeset<Post>) -> Changeset<Post>` `` |
| An empty `Changeset::new()` that nothing names: `repo.create_with(Changeset::new())` | ``error[E0283]: type annotations needed``: write `Changeset::<Post>::new()` |
| `ctx.arg(Comment::BODY)?` in a `Post` action | ``expected `FieldRef<Post, _>`, found `FieldRef<Comment, String>` `` |
| `ctx.arg(Post::BODY)?` when `args(..)` does not declare `body` | ``error[E0080]: evaluation panicked: `ctx.arg(Post::BODY)` in action `retitle` reads an argument that the action does not declare, so it is always `None`: add it to `#[action(args(..))]` `` |
