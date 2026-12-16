//! Procedural macros for rush.
//!
//! [`Resource`](macro@Resource) derives the rush `Resource` impl directly from a Toasty
//! model, turning per-field `#[rush(...)]` attributes into **one** declaration that
//! feeds both the changeset (validation) and the resource schema (introspection) — the
//! single source of truth from ADR 0001.

use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{format_ident, quote, quote_spanned};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    Attribute, Data, DeriveInput, Fields, FnArg, Ident, ItemFn, LitInt, Meta, Pat, PatType,
    ReturnType, Token, Type, parse_macro_input,
};

/// Derive the rush `Resource` impl for a Toasty model.
///
/// Reads the struct's fields (the `#[key]` field is the primary key, excluded from the
/// writable set) and their `#[rush(...)]` attributes, then generates the permitted
/// allowlist, the validating changeset, the introspectable `ResourceSchema` (fields +
/// constraints + the standard CRUD actions), the Toasty create/read/update/delete
/// bridge, and process-wide registration — the whole `Resource` impl, with validations
/// declared *once*.
///
/// **Field** attributes (`#[rush(...)]`): `required`, `min_length = N`, `max_length = N`
/// (the 0.21 spellings `min_len`/`max_len` were removed in 0.23 and name their replacement in the error), `min = N`, `max = N`,
/// `email`, `url`, `one_of = ["a", "b"]` (text rules), `textarea` (a long-form text
/// field: `conn.form_for` renders a `<textarea>`), `label` (the text column that names a row
/// in a reference `<select>`, one for each resource), `title = "SKU"` (the display name of the
/// column: derived pages, forms, JSON Schema `title`), `hide(index, show, form)` (leave the
/// column out of derived HTML pages. **Layout only: JSON, MCP and CSV still serve it.** For a
/// secret use `private` or `read_if`),
/// `read_if = path::fn` (`fn(&Actor) -> bool`: who may read the column; every edge drops it for
/// any other viewer, ADR 0042),
/// `choices = path::fn` (on a `belongs_to` key: `fn(&Actor) -> Filter<Target>`, the rows of its
/// `<select>`; never applied on write), `readonly` (settable only with
/// `Changeset::put`, never mass-assigned, still serialized), `skip` (exclude a non-key
/// field from the writable set),
/// `private` (settable internally but not mass-assignable, and stripped from serialized
/// output — for secrets like a password hash), and `actor` (mark the owner column, e.g.
/// `#[rush(actor)] author_id: Uuid`).
///
/// **Constraints are type-checked at compile time.** `min`/`max` only fit numeric
/// (`i64`/`f64`, or `Option` of them) fields, `min_length`/`max_length`/`email`/`url`/`one_of`
/// only text (`String`/`Option<String>`) fields, and `required` is rejected on bare `bool` (an
/// unchecked checkbox submits `false`, never *blank*, so `required` can't express
/// "must be checked"). `skip` on a non-nullable, non-`#[auto]` field is also a compile
/// error — the generated INSERT would omit a column the database requires, failing
/// every `create`. Each violation is reported at the offending attribute with a
/// message naming the constraint to use instead.
///
/// **Constraints must be checkable.** A validation constraint on a field that is
/// excluded from the validated input surface — `private`, `actor`, `skip`, or a
/// framework-managed `created_at`/`updated_at`/`soft_delete` column — would compile
/// clean and validate nothing, so it is rejected at the constraint attribute with the
/// fix. Re-declaring any `#[rush(...)]` attribute on the same field is likewise an
/// error at the second occurrence (a repeated bound would otherwise silently keep
/// only the last value).
///
/// **Typed field handles.** One `pub const` per scalar column —
/// `Post::TITLE: FieldRef<Post, String>`, named after the field in
/// `SCREAMING_SNAKE_CASE`. The third type parameter is the writing class of the column
/// (ADR 0006): a plain column is `Writable` (the default, so the type stays two-argument);
/// `readonly`, `parent`, `private`, `actor` and attachment columns are `ServerSet`
/// (`FieldRef<Post, bool, ServerSet>`: `put` sets them, `cast` does not compile); the key,
/// `created_at`, `updated_at`, `soft_delete` and `skip` columns are `Managed` (no `put`,
/// `cast` or rule compiles). Handles build `repo.query()` filters
/// (`Post::TITLE.eq("Hello")` — op/type compatibility checked at compile time; every
/// class), slot into the `Changeset` methods that name a column (a handle of another model,
/// or of the wrong class, does not compile there) and into `repo.find_by` (which takes any
/// name), and deref to `str` for `ValidationErrors::get` (`errors.get(&Post::TITLE)`).
///
/// **Query bridge.** The derive generates the `repo.query::<Model>()` support:
/// equality/comparison/`like`/`is_in`/`is_null` filters (composable with `or`/`and` and
/// the `any_of`/`all_of` combinators), relation predicates over `has_many` children
/// (`Post::COMMENTS.any(…)`/`.none(…)`), ordering, limit/offset, and relation
/// preloading, all compiled to SQL by Toasty — see `onrush_orm::query` for the
/// precise op set. The typed aggregates (`sum`/`avg`/`min`/`max`/`group_count`) ride
/// on the same derive (they resolve the model's table through its Toasty schema id and
/// run as parameterized SQL). (A hand-written `impl Resource` gets none of this and
/// reports an explicit error.)
///
/// **Typed relation handles.** One `pub const` per Toasty relation field —
/// `Post::COMMENTS: RelationRef<Post, Comment, ManyRel>` for `#[has_many] comments: …`,
/// `Comment::POST: RelationRef<Comment, Post, OneRel>` for the `#[belongs_to]` side —
/// feeding `repo.query::<Post>().preload(Post::COMMENTS)`, which eager-loads the
/// relation in the same query execution (no N+1). `ManyRel` handles additionally carry
/// the relation predicates `.any(…)`/`.none(…)` ("parents having (no) children
/// matching a child filter", pushed to SQL as a subquery); the kind marker is what
/// makes `.any()` on the `belongs_to` side a compile error.
///
/// **Actor authorization (`#[rush(actor)]`).** Marking the owner column (`i64` or
/// `uuid::Uuid`; it must match the kind of the actor's id, else the actor is refused with a
/// 401 on create/list/count/query and sees a 404 on member actions) opts the
/// resource into data-layer authorization via `Repo::as_actor`: the column is excluded from
/// mass-assignment (the server stamps it from the actor on create, never the client) but kept
/// in serialized output; the derive generates an ownership rule (`Resource::rush_authorize`) (create
/// → any authenticated actor; show/update/destroy → the owner only) and SQL-level
/// owner-scoped reads. At most one owner column per resource.
///
/// **Generated `Serialize` + `Debug`.** To make `#[rush(private)]` a real boundary rather
/// than advice, the derive *owns* the model's `Serialize` and `Debug` impls: `Serialize`
/// omits private fields (and relation fields), so `Json(model)` and any value the model is
/// embedded in can never carry a secret; `Debug` prints private fields as `"[redacted]"`,
/// so `{model:?}` in a log, span, or panic can't leak one. Consequently a model with
/// `#[derive(Resource)]` must **not** also derive `Debug` or `serde::Serialize` — doing so
/// is a conflicting-impl error. (`Clone` and the rest are unaffected.)
///
/// **Relationships are read from Toasty's own attributes** — a field with
/// `#[belongs_to(key = …)]`, `#[has_many]`, or `#[has_one]` is recorded as a
/// relationship (and excluded from the writable scalar columns), so they're declared
/// once, to Toasty.
///
/// **Struct** attribute: `#[rush(validate = path::to::fn)]` names a `fn(Changeset<Model>) -> Changeset<Model>` hook the repo
/// write paths run once per write, after the per-field checks and over the record as it
/// will be written, so a cross-field rule holds on every edge.
///
/// **Struct** attributes `#[rush(title = "Order line")]` (the singular name in derived headings and
/// flash text, and the schema `title`) and `#[rush(label_with = path::fn)]`
/// (`fn(&Model) -> String`: the text of a `<select>` option and of the link that a page prints
/// for a key; use it instead of `#[rush(label)]`). `#[rush(picker_label_with = path::fn)]`
/// gives the option its own text and leaves the pages with the label (it needs `label` or
/// `label_with` too).
///
/// **Struct** attribute: `#[rush(sign_in_required)]` refuses an anonymous actor with `401` on
/// every actor-scoped path of the resource, before any read policy can answer with an empty
/// list.
///
/// **Struct** attribute: `#[rush(audited)]` appends an audit row for every write to the
/// resource, in the same transaction (ADR 0033).
///
/// `#[rush(history = payload)]` keeps full versions of one `JsonDoc` field on create
/// and update, even when private. It enables auditing and refuses bulk updates.
/// Private copies remain in the audit table after the resource is deleted.
///
/// `#[rush(workspace)]` marks an owner-scoped root. A scoped transaction can read
/// its descendants across visible parents with `across`.
///
/// **Struct** attribute: `#[rush(describe = false)]` keeps every `///` on the struct and its
/// fields out of the schema. Otherwise the first paragraph of the struct's and each
/// writable/queryable field's doc comment is published as its `description` (JSON
/// `/schema`, OpenAPI, MCP): public text, so audit `///` and use `//` for maintainer notes;
/// `#[doc(hidden)]` opts a single item out. Docs on private, relation, `skip`, soft-delete
/// and attachment fields are never published.
#[proc_macro_derive(Resource, attributes(rush, onrush_join))]
pub fn derive_resource(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand(input.clone()) {
        Ok(ts) => ts.into(),
        Err(e) => {
            // Report the error, and still emit the model's generated items from a copy of the
            // struct with every field-level `#[rush(..)]` removed. Without them, one typo in an
            // attribute removes the typed handles (`Post::TITLE`) and the `Debug`/`Serialize`
            // impls, and each use of the model adds an error of its own that hides the real one.
            // If the stripped copy fails too, the original error stands alone.
            let mut out = e.to_compile_error();
            if let Ok(recovered) = expand(strip_field_rush_attrs(input)) {
                out.extend(recovered);
            }
            out.into()
        }
    }
}

/// `input` with the `#[rush(..)]` attributes of its fields removed: the error-recovery copy of
/// [`derive_resource`]. The struct-level attributes stay (they name a hook and the operations).
fn strip_field_rush_attrs(mut input: DeriveInput) -> DeriveInput {
    if let Data::Struct(data) = &mut input.data {
        for field in &mut data.fields {
            field.attrs.retain(|a| !a.path().is_ident("rush"));
        }
    }
    input
}

/// `#[derive(ActionInput)]` — a struct of action arguments: values an action reads but does not
/// write as columns (a reason, a count, a date, a password).
///
/// ```ignore
/// /// Why a post is archived.
/// #[derive(onrush::ActionInput)]
/// pub struct ArchiveInput {
///     /// Shown in the audit log.
///     #[rush(max_length = 500)]
///     reason: String,
///     #[rush(datetime)]
///     until: Option<i64>,
///     #[rush(min_length = 12)]
///     password: Secret,
/// }
/// ```
///
/// The field attributes are `min_length`, `max_length`, `min`, `max`, `email`, `url`,
/// `one_of`, `textarea`, `datetime`, `decimal` and `references = Resource` (a `Uuid` or `i64`
/// input that names a resource: the derived action form shows a `<select>` of its rows; a
/// `Secret` takes the two length bounds only). The **type** decides the rest: `Option<T>` is optional, `Secret` is a secret, and a
/// `String` with `one_of` (or a fieldless enum with [`InputEnum`]) is a closed choice. The struct attribute is
/// `#[rush(validate = path::to::fn)]`, a `fn(Changeset<Model>) -> Changeset<Model>` hook for cross-field rules.
///
/// An action names the struct as a typed parameter: `fn snooze(&self, input: &Snooze)`.
#[proc_macro_derive(ActionInput, attributes(rush))]
pub fn derive_action_input(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let result =
        orm_path("#[derive(ActionInput)]").and_then(|orm| action_input::expand(input, orm));
    match result {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// `#[derive(InputEnum)]` — a fieldless enum as one field of an [`ActionInput`] struct: a closed
/// choice with a type, not a `String` with `one_of`.
///
/// ```ignore
/// #[derive(onrush::InputEnum)]
/// pub enum Priority {
///     Low,
///     #[rush(rename = "urgent")]
///     High,
/// }
/// ```
///
/// The wire name of a variant is its name in `snake_case`; `#[rush(rename = "..")]` sets another.
/// The derive adds `as_str()` and `Display`, both the wire name. An enum with its own `as_str` or
/// `Display` impl needs that code removed. A variant that carries data is a compile error. The edges list the names as `one_of`: JSON
/// Schema gets an `enum`, a form gets a `<select>`, and an unknown name is a 422.
#[proc_macro_derive(InputEnum, attributes(rush))]
pub fn derive_input_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let result = orm_path("#[derive(InputEnum)]").and_then(|orm| input_enum::expand(input, orm));
    match result {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// `#[onrush::actions]` — declare a resource's typed actions on an `impl` block. See the
/// "Typed actions" section of the resources guide.
///
/// ```ignore
/// #[onrush::actions]
/// impl Post {
///     /// Publish a draft so readers can see it.
///     #[action]
///     fn publish(&self) -> Result<Changeset<Self>> {
///         Ok(Changeset::new().put(Post::PUBLISHED, true))
///     }
///
///     /// Retitle; `title` is cast and validated like any write.
///     #[action(args(Post::TITLE))]
///     async fn retitle(&self, ctx: &ActionContext) -> Result<Changeset<Self>> { /* … */ }
/// }
/// ```
#[proc_macro_attribute]
pub fn actions(args: TokenStream, item: TokenStream) -> TokenStream {
    let result = orm_path("#[onrush::actions]")
        .and_then(|orm| actions::expand(args.into(), item.into(), orm));
    match result {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// `#[onrush::resource]` — the short form of `#[derive(Clone, toasty::Model, Resource)]`,
/// plus an inserted `#[key] #[auto] id: Uuid` when the struct declares no key (`id = i64`
/// for the legacy integer key). The derive stays the documented long form; see
/// `resource_attr` for exactly what it does.
#[proc_macro_attribute]
pub fn resource(args: TokenStream, item: TokenStream) -> TokenStream {
    let result = orm_path("#[onrush::resource]")
        .and_then(|orm| resource_attr::expand(args.into(), item.into(), orm));
    match result {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// The kind of a Toasty relation field (read from Toasty's own attributes).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RelTag {
    BelongsTo,
    HasMany,
    HasOne,
}

/// One parsed field of the model. The constraint attributes carry the [`Span`] of the
/// attribute token, so type-compatibility violations (e.g. `min` on a `String`) can be
/// reported *at the attribute* rather than somewhere inside generated code.
struct Field {
    ident: Ident,
    name: String,
    ty: Type,
    is_key: bool,
    /// Toasty's `#[auto]` — a database-generated column (relevant to the `skip` check).
    auto: bool,
    skip: Option<Span>,
    required: Option<Span>,
    min_len: Option<(usize, Span)>,
    max_len: Option<(usize, Span)>,
    min: Option<(i64, Span)>,
    max: Option<(i64, Span)>,
    /// The bounds of a `Decimal` field, as exact decimal text (`min = 0.01`). A `Decimal`
    /// field fills these and never `min`/`max`.
    min_dec: Option<(String, Span)>,
    max_dec: Option<(String, Span)>,
    /// `#[rush(email)]` — text must look like an email address.
    email: Option<Span>,
    /// `#[rush(url)]` — text must be an absolute http(s) URL.
    url: Option<Span>,
    /// `#[rush(one_of = ["a", "b"])]` — text must be one of the listed values.
    one_of: Option<(Vec<String>, Span)>,
    /// `#[rush(readonly)]` — settable only server-side (`Changeset::put`), never from
    /// client input; still serialized and queryable, defaulted on create.
    readonly: Option<Span>,
    /// `#[rush(parent)]` — the foreign key to the parent resource of a nested resource:
    /// stamped server-side (`put`) from the parent the request is nested under, never
    /// mass-assignable. Implies the `readonly` write surface (the parser sets both).
    parent: Option<Span>,
    /// `#[rush(textarea)]` — a long-form text field: `conn.form_for` renders a `<textarea>`.
    textarea: Option<Span>,
    /// `#[rush(scale = N)]` on a `Decimal` field: exactly `N` decimal places. A write with
    /// more places is a validation error, a write with fewer is padded with zeros, and the
    /// serialized value always has `N`. Applies to every write of the column, also a server
    /// `put` on a `readonly` or `private` one.
    scale: Option<(u32, Span)>,
    /// `#[rush(default = ..)]`: the value that a create writes when the request does not send
    /// the column (and, on `rush db diff`, the `DEFAULT` of an added column). The literal is
    /// already checked against the written type.
    default: Option<(default_value::Literal, Span)>,
    /// `#[rush(label)]` — the text column that names a row in a `<select>` of this resource
    /// (see ADR 0011). At most one; a text column that is not private.
    label: Option<Span>,
    /// `#[rush(title = "SKU")]` — the display name of the column in derived pages, forms and
    /// the JSON Schema `title` (ADR 0028).
    title: Option<(String, Span)>,
    /// `#[rush(hide(index, show, form))]` — the pages of the derived HTML that leave the column
    /// out (ADR 0028). Layout only: JSON, MCP and CSV still serve the column (`private` and
    /// `read_if` are the access knobs).
    hide: Option<(Vec<String>, Span)>,
    /// `#[rush(sequence)]` / `#[rush(sequence(scope = col))]` — the server numbers each new row
    /// 1, 2, 3, ... for each value of `col` (ADR 0034). Implies `readonly`.
    sequence: Option<(Option<String>, Span)>,
    /// `#[rush(choices = path::fn)]` on a `belongs_to` key: `fn(&Actor) -> Filter<Target>`, the
    /// rows that its `<select>` offers (ADR 0028). UX only.
    choices: Option<(syn::Path, Span)>,
    /// `#[rush(read_if = path::fn)]`: `fn(&Actor) -> bool`, whether a viewer may read the column.
    /// Every edge drops the column from what it serializes, filters and writes for a viewer
    /// who may not (ADR 0042).
    read_if: Option<(syn::Path, Span)>,
    /// `#[rush(references_unchecked)]` on a `belongs_to` key column: a client write of the key is
    /// not checked against the read scope of the target (ADR 0015).
    references_unchecked: Option<Span>,
    /// Set when the field is a Toasty relation (`#[belongs_to]`/`#[has_many]`/
    /// `#[has_one]`). Such fields are *not* writable scalar columns — they're excluded
    /// from `permitted`/the bridge and surfaced as relationships instead.
    rel: Option<RelTag>,
    /// The foreign-key column from `#[belongs_to(key = …)]`, best-effort.
    rel_fk: Option<String>,
    join: Option<(syn::Path, bool)>,
    /// Toasty's `#[unique]` — surfaced as an identity.
    unique: bool,
    /// `#[rush(private)]` — settable internally (kept in the bridge) but excluded from
    /// the public input surface (`permitted`/schema fields) *and* from serialized output.
    private: bool,
    /// `#[rush(actor)]` — the owner column relating a record to its actor. Excluded from
    /// the public input surface (the server stamps it, clients can't), but — unlike
    /// `private` — *kept* in serialized output (ownership is not a secret). Drives the
    /// generated ownership policy and actor-scoped reads.
    actor: bool,
    /// `#[rush(created_at)]` — an `i64` epoch-seconds column the server stamps **once**,
    /// on create. Framework-managed: excluded from the writable surface (not mass-assignable,
    /// not validated) but kept in serialized output.
    created_at: Option<Span>,
    /// `#[rush(updated_at)]` — an `i64` epoch-seconds column the server stamps on **every**
    /// create and update. Framework-managed like [`created_at`](Self::created_at).
    updated_at: Option<Span>,
    /// A managed optimistic concurrency token.
    lock_version: Option<Span>,
    /// `#[rush(soft_delete)]` — a nullable `Option<i64>` epoch column. When present,
    /// `destroy` stamps it (hiding the row) instead of issuing a `DELETE`, and every
    /// default read filters `deleted_at IS NULL`. Server-managed: off the writable surface.
    soft_delete: Option<Span>,
    /// `#[rush(datetime)]` — an `i64` column holding Unix epoch **seconds** (UTC). A
    /// writable, client-facing value (unlike the managed timestamps): the changeset
    /// casts `YYYY-MM-DD` / datetime-local input via `cast_datetime`, and the schema
    /// reports `FieldType::DateTime`.
    datetime: Option<Span>,
    /// `#[rush(decimal)]` — an `i64` column holding a fixed-point amount in
    /// **hundredths** (minor units — cents), the exact-money convention. The changeset
    /// casts `"12.34"` via `cast_decimal`; the schema reports `FieldType::Decimal`.
    decimal: Option<Span>,
    /// `#[rush(attachment)]` — an `Option<String>` column holding a blob storage key.
    /// Server-managed: the upload helper fills it in after streaming the file to
    /// storage, so — like `actor` — it's excluded from the client-writable surface
    /// (but, unlike `private`, is *not* hidden from serialized output — the key is
    /// how a client resolves a download URL).
    attachment: Option<Span>,
}

impl Field {
    /// A framework-managed column the server stamps and that is excluded from the
    /// writable surface, including timestamps, the lock version and the soft-delete marker.
    fn is_managed(&self) -> bool {
        self.is_timestamp() || self.soft_delete.is_some() || self.lock_version.is_some()
    }

    /// A framework-managed timestamp column (`#[rush(created_at)]`/`#[rush(updated_at)]`):
    /// stamped by the server, excluded from the writable surface.
    fn is_timestamp(&self) -> bool {
        self.created_at.is_some() || self.updated_at.is_some()
    }

    /// Every validation constraint declared on the field, as (attribute name,
    /// span-at-the-attribute) — where a constraint-on-a-non-validated-field error
    /// is reported.
    fn constraint_attrs(&self) -> Vec<(&'static str, Span)> {
        let mut out = Vec::new();
        if let Some(s) = self.required {
            out.push(("required", s));
        }
        if let Some((_, s)) = self.min_len {
            out.push(("min_length", s));
        }
        if let Some((_, s)) = self.max_len {
            out.push(("max_length", s));
        }
        if let Some(s) = self
            .min
            .map(|(_, s)| s)
            .or(self.min_dec.as_ref().map(|(_, s)| *s))
        {
            out.push(("min", s));
        }
        if let Some(s) = self
            .max
            .map(|(_, s)| s)
            .or(self.max_dec.as_ref().map(|(_, s)| *s))
        {
            out.push(("max", s));
        }
        if let Some(s) = self.email {
            out.push(("email", s));
        }
        if let Some(s) = self.url {
            out.push(("url", s));
        }
        if let Some((_, s)) = self.one_of {
            out.push(("one_of", s));
        }
        if let Some(s) = self.textarea {
            out.push(("textarea", s));
        }
        out
    }

    /// If the field is excluded from the validated (mass-assignable) input surface,
    /// the reason — as (what the field is, why a constraint there is dead + the fix).
    /// `None` for an ordinary public field.
    fn non_validated_reason(&self) -> Option<(&'static str, &'static str)> {
        if self.parent.is_some() {
            Some((
                "the #[rush(parent)] foreign key",
                "the server stamps the parent key from the parent the request is nested under, \
                 so it is never cast or validated as client input — drop the constraint",
            ))
        } else if self.private {
            Some((
                "a #[rush(private)] field",
                "validations run over the mass-assignable inputs, and `private` removes \
                 this field from that surface — enforce the rule where the value is set \
                 (before `Changeset::put`/`create_with`), or drop `private` to accept the \
                 field as validated client input",
            ))
        } else if self.actor {
            Some((
                "the #[rush(actor)] owner column",
                "the server stamps the owner from the signed-in actor, so it is never \
                 cast or validated as client input — drop the constraint (the stamp is \
                 always present and typed)",
            ))
        } else if self.attachment.is_some() {
            Some((
                "a #[rush(attachment)] storage-key column",
                "the upload helper sets the storage key after streaming the file to \
                 storage, so the column is never validated as client input — drop the \
                 constraint",
            ))
        } else if self.readonly.is_some() {
            Some((
                "a #[rush(readonly)] field",
                "`readonly` removes the field from the client-writable surface, so a client \
                 never sends it: `required` and `textarea` describe client input — drop the \
                 constraint (the other rules, such as `one_of`, check the server `put`)",
            ))
        } else if self.skip.is_some() {
            Some((
                "a #[rush(skip)] field",
                "`skip` removes the field from the writable surface, so it is never cast \
                 or validated — drop `skip` to accept the field as validated client \
                 input, or drop the constraint",
            ))
        } else if self.is_timestamp() {
            Some((
                "a framework-managed timestamp column",
                "the server stamps #[rush(created_at)]/#[rush(updated_at)] from its own \
                 clock, so the column is never cast or validated as client input — drop \
                 the constraint",
            ))
        } else if self.soft_delete.is_some() {
            Some((
                "the #[rush(soft_delete)] marker column",
                "the server stamps it on `destroy`/`restore`, so it is never cast or \
                 validated as client input — drop the constraint",
            ))
        } else {
            None
        }
    }
}

fn is_document(ty: &Type) -> bool {
    is_written_as(ty, "Json") || is_written_as(ty, "JsonDoc")
}

fn expand(input: DeriveInput) -> syn::Result<TokenStream2> {
    let model = &input.ident;

    // Generics/lifetimes would need every generated item (FieldRef consts, the
    // Changeset, the ownership/authorize impls, …) to carry the same parameters —
    // none of it does, since a resource is meant to be a concrete, 'static row type.
    // Left unchecked, a generic model doesn't fail cleanly here; it fails deep inside
    // the generated code with a confusing "missing generic parameter" error pointing
    // at machinery the user never wrote. Reject it up front instead, at the type
    // itself (mirrors #[mcp_tool]'s identical guard on generic functions).
    if input.generics.params.iter().next().is_some() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "#[derive(Resource)] does not support generic types or lifetimes — a resource is \
             a concrete, 'static row type",
        ));
    }

    let fields = match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(named) => &named.named,
            _ => {
                return Err(syn::Error::new_spanned(
                    model,
                    "#[derive(Resource)] requires a struct with named fields",
                ));
            }
        },
        _ => {
            return Err(syn::Error::new_spanned(
                model,
                "#[derive(Resource)] can only be applied to a struct",
            ));
        }
    };

    let parsed = fields
        .iter()
        .map(parse_field)
        .collect::<syn::Result<Vec<_>>>()?;

    for field in &parsed {
        if is_document(&field.ty)
            && (!field.private && field.readonly.is_none() || field.unique || field.is_key)
        {
            return Err(syn::Error::new_spanned(
                &field.ty,
                "a JSON document needs #[rush(private)] or #[rush(readonly)] and cannot be a key",
            ));
        }
    }

    // Require a primary key. Without one, the key field would land in `writable` and
    // become mass-assignable via `cast` — exactly the safety boundary this is meant to
    // hold.
    if !parsed.iter().any(|f| f.is_key) {
        return Err(syn::Error::new_spanned(
            model,
            "#[derive(Resource)] requires a `#[key]` field — the primary key, which is \
             excluded from the writable (mass-assignable) attributes",
        ));
    }
    // The generated bridges (`find`, `destroy`, the JSON `id` handling) all assume a
    // single key named `id`, so reject anything else here with a clear message instead of
    // an opaque error from the generated code. Its type is checked further down (it must
    // be a `RecordId`: `i64` or `uuid::Uuid`).
    {
        let keys: Vec<&Field> = parsed.iter().filter(|f| f.is_key).collect();
        if keys.len() > 1 {
            return Err(syn::Error::new_spanned(
                keys[1].ident.clone(),
                "#[derive(Resource)] supports exactly one `#[key]` field (composite keys are \
                 not supported) — it must be named `id`",
            ));
        }
        if keys[0].name != "id" {
            // A separate non-key `id` column already exists: renaming the key would give a
            // duplicate field, so the fix is to make that `id` the key instead.
            let msg = if parsed.iter().any(|f| !f.is_key && f.name == "id") {
                "#[derive(Resource)] requires the `#[key]` field to be named `id` — this \
                 model already has a separate `id` field: make that field the `#[key]` (and \
                 rename or drop this one) instead of renaming this field"
            } else {
                "#[derive(Resource)] requires the `#[key]` field to be named `id` — rename \
                 this field"
            };
            return Err(syn::Error::new_spanned(keys[0].ident.clone(), msg));
        }
        // onrush never writes the key (the generated create bridge has no setter for it),
        // so a Uuid key must be minted by toasty. Matched by written name, like the other
        // type-keyed checks here.
        if is_written_as(&keys[0].ty, "Uuid") && !keys[0].auto {
            return Err(syn::Error::new_spanned(
                keys[0].ident.clone(),
                "#[derive(Resource)] needs `#[auto]` on a `Uuid` `#[key]` — onrush never \
                 writes the key, so toasty must mint it (`#[auto]` gives a v7 uuid): \
                 `#[key] #[auto] id: Uuid`",
            ));
        }
    }

    // A validation constraint on a field that is *excluded* from the validated
    // (mass-assignable) input surface — `private`, `actor`, `skip`, or a
    // framework-managed column — would compile clean and validate nothing. Reject it
    // here, one error per dead constraint (all reported at once), each spanned at the
    // constraint attribute and naming the fix.
    let mut dead_constraint_errors: Option<syn::Error> = None;
    for f in &parsed {
        let Some((what, why)) = f.non_validated_reason() else {
            continue;
        };
        for (name, span) in f.constraint_attrs() {
            // A `readonly` column takes every rule that checks a value, because the server
            // `put` is checked. `required` and `textarea` describe client input only.
            if f.readonly.is_some()
                && what == "a #[rush(readonly)] field"
                && !matches!(name, "required" | "textarea")
            {
                continue;
            }
            let err = syn::Error::new(
                span,
                format!("#[rush({name})] on {what} validates nothing: {why}"),
            );
            match &mut dead_constraint_errors {
                Some(existing) => existing.combine(err),
                None => dead_constraint_errors = Some(err),
            }
        }
    }
    if let Some(err) = dead_constraint_errors {
        return Err(err);
    }

    // `#[rush(parent)]`: the foreign key a nested resource stamps from its parent. Exactly
    // one per resource, a plain (non-nullable) column that is not otherwise managed, and
    // backed by a `#[belongs_to(key = <it>, …)] x: BelongsTo<Parent>` relation, which is how
    // the derive names the parent model (and checks the key types agree).
    let mut parent_target: Option<(&Field, Type)> = None;
    {
        let parents: Vec<&Field> = parsed.iter().filter(|f| f.parent.is_some()).collect();
        if let Some(second) = parents.get(1) {
            return Err(syn::Error::new(
                second.parent.unwrap(),
                "a resource has at most one #[rush(parent)] column — it names the one parent the \
                 resource is nested under (a second parent would make the URL, the stamped key \
                 and the scope check ambiguous)",
            ));
        }
        if let Some(f) = parents.first() {
            let span = f.parent.unwrap();
            let clash = if f.is_key {
                Some("the #[key] field")
            } else if f.rel.is_some() {
                Some("a relation field (put it on the foreign-key column, e.g. `post_id: Uuid`)")
            } else if f.private {
                Some("#[rush(private)]")
            } else if f.actor {
                Some("#[rush(actor)] (the owner column and the parent key are different columns)")
            } else if f.skip.is_some() {
                Some(
                    "#[rush(skip)] (skip drops the column from the write bridge, so `put` could not stamp it)",
                )
            } else if f.attachment.is_some() {
                Some("#[rush(attachment)]")
            } else if f.is_managed() {
                Some("a timestamp or #[rush(soft_delete)] column")
            } else if f.datetime.is_some() || f.decimal.is_some() {
                Some("#[rush(datetime)]/#[rush(decimal)]")
            } else {
                None
            };
            if let Some(clash) = clash {
                return Err(syn::Error::new(
                    span,
                    format!("#[rush(parent)] cannot combine with {clash}; drop one of them"),
                ));
            }
            if is_option_type(&f.ty) {
                return Err(syn::Error::new(
                    f.ty.span(),
                    "a #[rush(parent)] column must not be an `Option`: a nested resource always \
                     has a parent (declare the key as the parent's key type, e.g. `post_id: Uuid`)",
                ));
            }
            let target = parsed
                .iter()
                .find(|r| r.rel == Some(RelTag::BelongsTo) && r.rel_fk.as_deref() == Some(&f.name))
                .and_then(|r| deferred_inner(&r.ty));
            match target {
                Some(t) if !is_option_type(&t) => parent_target = Some((f, t)),
                _ => {
                    return Err(syn::Error::new(
                        span,
                        format!(
                            "#[rush(parent)] on `{0}` needs the relation that names the parent \
                             model: add `#[belongs_to(key = {0}, references = id)] parent: \
                             BelongsTo<Parent>` (not nullable) next to it",
                            f.name
                        ),
                    ));
                }
            }
        }
    }

    // `#[rush(readonly)]`: a column only server code writes (`Changeset::put`), serialized
    // and queryable, defaulted on create. It can't also be a column the framework already
    // manages some other way (`private`/`actor`/`skip`/timestamps/soft-delete/attachment/
    // key/relation). `datetime` and `decimal` combine with it: they only choose how the
    // column reads and shows (`<time>`, an amount), and `put` writes the `i64` as before.
    {
        let mut readonly_errors: Option<syn::Error> = None;
        for f in &parsed {
            let Some(span) = f.readonly else { continue };
            if f.parent.is_some() {
                continue; // `parent` implies readonly and was checked above
            }
            let clash = if f.is_key {
                Some("the #[key] field")
            } else if f.rel.is_some() {
                Some("a relation field")
            } else if f.private {
                Some(
                    "#[rush(private)] (private hides the column from output; readonly keeps it serialized)",
                )
            } else if f.actor {
                Some("#[rush(actor)] (the owner column is already server-stamped)")
            } else if f.skip.is_some() {
                Some(
                    "#[rush(skip)] (skip drops the column from the write bridge, so `put` could not set it)",
                )
            } else if f.attachment.is_some() {
                Some("#[rush(attachment)] (already server-managed)")
            } else if f.is_timestamp() {
                Some("#[rush(created_at)]/#[rush(updated_at)] (already server-stamped)")
            } else if f.soft_delete.is_some() {
                Some("#[rush(soft_delete)] (already server-managed)")
            } else {
                None
            };
            if let Some(clash) = clash {
                let err = syn::Error::new(
                    span,
                    format!("#[rush(readonly)] cannot combine with {clash}; drop one of them"),
                );
                match &mut readonly_errors {
                    Some(existing) => existing.combine(err),
                    None => readonly_errors = Some(err),
                }
            }
        }
        if let Some(err) = readonly_errors {
            return Err(err);
        }
    }

    // `#[rush(scale = N)]` fixes the decimal places of a `Decimal` column. It needs the exact
    // type, a column that a write can set, and bounds that a value with `N` places can reach.
    {
        let mut scale_errors: Option<syn::Error> = None;
        let mut add = |err: syn::Error| match &mut scale_errors {
            Some(existing) => existing.combine(err),
            None => scale_errors = Some(err),
        };
        for f in &parsed {
            let Some((places, span)) = f.scale else {
                continue;
            };
            if !is_written_as(&f.ty, "Decimal") {
                add(syn::Error::new(
                    span,
                    "#[rush(scale = N)] fixes the decimal places of a `Decimal` field: declare \
                     the field as `Decimal` or `Option<Decimal>`. For an `i64` of minor units \
                     (cents), `#[rush(decimal)]` already means two places",
                ));
            } else if f.skip.is_some() || f.parent.is_some() || f.actor || f.attachment.is_some() {
                add(syn::Error::new(
                    span,
                    "#[rush(scale = N)] cannot combine with `skip`, `parent`, `actor` or \
                     `attachment`: no write sets that column to a decimal",
                ));
            }
            for (bound, what) in [(&f.min_dec, "min"), (&f.max_dec, "max")] {
                let Some((text, bspan)) = bound else { continue };
                let places_used = text
                    .split_once('.')
                    .map_or(0, |(_, frac)| frac.trim_end_matches('0').len());
                if places_used as u32 > places {
                    add(syn::Error::new(
                        *bspan,
                        format!(
                            "`{what} = {text}` has more decimal places than `scale = {places}`: \
                             no value of this field can equal it"
                        ),
                    ));
                }
            }
        }
        if let Some(err) = scale_errors {
            return Err(err);
        }
    }

    // `#[rush(default = ..)]`: the value of a column when a create does not send it. Only a
    // column that a create writes from the request or from the type default can have one, and
    // the literal must satisfy the column's own rules, or every create that relies on it fails.
    {
        let mut default_errors: Option<syn::Error> = None;
        let mut add = |err: syn::Error| match &mut default_errors {
            Some(existing) => existing.combine(err),
            None => default_errors = Some(err),
        };
        for f in &parsed {
            let Some((literal, span)) = &f.default else {
                continue;
            };
            let clash = if f.is_key {
                Some("the #[key] field")
            } else if f.rel.is_some() {
                Some("a relation field")
            } else if f.private {
                Some("#[rush(private)] (a secret has no default value; set it with `create_with`)")
            } else if f.actor {
                Some("#[rush(actor)] (the server stamps the owner)")
            } else if f.skip.is_some() {
                Some("#[rush(skip)] (no write sets that column)")
            } else if f.parent.is_some() {
                Some("#[rush(parent)] (the server stamps the parent key)")
            } else if f.attachment.is_some() {
                Some("#[rush(attachment)] (the upload helper sets it)")
            } else if f.is_timestamp() {
                Some("#[rush(created_at)]/#[rush(updated_at)] (the server stamps the time)")
            } else if f.soft_delete.is_some() {
                Some("#[rush(soft_delete)] (the server manages it)")
            } else if f.auto {
                Some("#[auto] (the database fills it)")
            } else {
                None
            };
            if let Some(clash) = clash {
                add(syn::Error::new(
                    *span,
                    format!("#[rush(default = ..)] cannot combine with {clash}; drop one of them"),
                ));
                continue;
            }
            match literal {
                default_value::Literal::Text(text) => {
                    let len = text.chars().count();
                    if let Some((min, _)) = f.min_len
                        && len < min
                    {
                        add(syn::Error::new(
                            *span,
                            format!(
                                "the default has {len} character(s), but `min_length = {min}` \
                                 refuses it: every create that relies on the default would fail"
                            ),
                        ));
                    }
                    if let Some((max, _)) = f.max_len
                        && len > max
                    {
                        add(syn::Error::new(
                            *span,
                            format!(
                                "the default has {len} character(s), but `max_length = {max}` \
                                 refuses it: every create that relies on the default would fail"
                            ),
                        ));
                    }
                    if let Some((values, _)) = &f.one_of
                        && !values.contains(text)
                    {
                        add(syn::Error::new(
                            *span,
                            format!(
                                "the default {text:?} is not in `one_of = [{}]`",
                                values
                                    .iter()
                                    .map(|v| format!("{v:?}"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        ));
                    }
                    if f.required.is_some() && text.trim().is_empty() {
                        add(syn::Error::new(
                            *span,
                            "the default is blank, but the field is `required`: a blank value is \
                             refused, so the default would never create a row",
                        ));
                    }
                }
                default_value::Literal::Int(n) => {
                    if let Some((min, _)) = f.min
                        && *n < min
                    {
                        add(syn::Error::new(
                            *span,
                            format!("the default {n} is below `min = {min}`"),
                        ));
                    }
                    if let Some((max, _)) = f.max
                        && *n > max
                    {
                        add(syn::Error::new(
                            *span,
                            format!("the default {n} is above `max = {max}`"),
                        ));
                    }
                }
                default_value::Literal::Number(text) => {
                    let n: f64 = text.parse().unwrap_or_default();
                    if let Some((min, _)) = f.min
                        && n < min as f64
                    {
                        add(syn::Error::new(
                            *span,
                            format!("the default {text} is below `min = {min}`"),
                        ));
                    }
                    if let Some((max, _)) = f.max
                        && n > max as f64
                    {
                        add(syn::Error::new(
                            *span,
                            format!("the default {text} is above `max = {max}`"),
                        ));
                    }
                }
                default_value::Literal::Decimal(text) => {
                    if let Some((min, _)) = &f.min_dec
                        && bound::compare(text, min).is_lt()
                    {
                        add(syn::Error::new(
                            *span,
                            format!("the default {text} is below `min = {min}`"),
                        ));
                    }
                    if let Some((max, _)) = &f.max_dec
                        && bound::compare(text, max).is_gt()
                    {
                        add(syn::Error::new(
                            *span,
                            format!("the default {text} is above `max = {max}`"),
                        ));
                    }
                    if let Some((places, _)) = f.scale
                        && default_value::pad_to_scale(text, places).is_none()
                    {
                        add(syn::Error::new(
                            *span,
                            format!(
                                "the default {text} has more decimal places than `scale = {places}`: \
                                 a create would refuse it"
                            ),
                        ));
                    }
                }
                default_value::Literal::Bool(_) => {}
            }
        }
        if let Some(err) = default_errors {
            return Err(err);
        }
    }

    // The typed-column markers: `#[rush(datetime)]`/`#[rush(decimal)]` reinterpret an
    // i64 column (epoch seconds / minor units). Anything else is a shape error worth
    // naming at the attribute, not a runtime surprise — and, like the dead-constraint
    // pass above, every misuse is reported at once, each at its attribute.
    let mut typed_marker_errors: Option<syn::Error> = None;
    let mut add_typed_marker_error = |err: syn::Error| match &mut typed_marker_errors {
        Some(existing) => existing.combine(err),
        None => typed_marker_errors = Some(err),
    };
    for f in &parsed {
        if let (Some(dt), Some(_)) = (f.datetime, f.decimal) {
            add_typed_marker_error(syn::Error::new(
                dt,
                "#[rush(datetime)] and #[rush(decimal)] are mutually exclusive — a column \
                 holds epoch seconds or a money amount, not both",
            ));
            continue;
        }
        for (name, span) in [("datetime", f.datetime), ("decimal", f.decimal)] {
            let Some(span) = span else { continue };
            if name == "decimal" && is_written_as(&f.ty, "Decimal") {
                add_typed_marker_error(syn::Error::new(
                    span,
                    "#[rush(decimal)] marks an `i64` column of minor units (cents). A `Decimal` \
                     field is already exact and needs no marker: drop `#[rush(decimal)]`, or \
                     declare the field as `i64` to keep cents",
                ));
            } else if !is_written_as(&f.ty, "i64") {
                add_typed_marker_error(syn::Error::new(
                    span,
                    format!(
                        "#[rush({name})] marks an `i64` column ({}), so it can't apply to \
                         this field's type — declare the column as `i64` (or `Option<i64>`)",
                        if name == "datetime" {
                            "Unix epoch seconds"
                        } else {
                            "a fixed-point amount in hundredths"
                        }
                    ),
                ));
            } else if f.is_managed() {
                add_typed_marker_error(syn::Error::new(
                    span,
                    format!(
                        "#[rush({name})] doesn't combine with a framework-managed column — \
                         created_at/updated_at/soft_delete are already epoch-seconds columns \
                         the server stamps; drop `{name}`"
                    ),
                ));
            }
        }
    }
    if let Some(err) = typed_marker_errors {
        return Err(err);
    }

    // A contradictory range (`min > max` / `min_len > max_len`) would compile clean
    // and then reject every input, since no value can satisfy both bounds — the same
    // silent-golden-path-trap shape the numeric/text type-constraint asserts this
    // derive generates exist to catch, just for the bounds' own arithmetic rather
    // than the field's type. Caught here, at the attribute, instead of surfacing as
    // "every submission fails validation" with no clue why.
    let mut range_errors: Option<syn::Error> = None;
    let mut add_range_error = |err: syn::Error| match &mut range_errors {
        Some(existing) => existing.combine(err),
        None => range_errors = Some(err),
    };
    for f in &parsed {
        if let (Some((min, min_span)), Some((max, _))) = (f.min, f.max)
            && min > max
        {
            add_range_error(syn::Error::new(
                min_span,
                format!(
                    "#[rush(min = {min}, max = {max})] is contradictory — min must be <= max, \
                     or no value could ever pass validation"
                ),
            ));
        }
        if let (Some((min, min_span)), Some((max, _))) = (&f.min_dec, &f.max_dec)
            && bound::compare(min, max).is_gt()
        {
            add_range_error(syn::Error::new(
                *min_span,
                format!(
                    "#[rush(min = {min}, max = {max})] is contradictory — min must be <= max, \
                     or no value could ever pass validation"
                ),
            ));
        }
        if let (Some((min_len, min_len_span)), Some((max_len, _))) = (f.min_len, f.max_len)
            && min_len > max_len
        {
            add_range_error(syn::Error::new(
                min_len_span,
                format!(
                    "#[rush(min_length = {min_len}, max_length = {max_len})] is contradictory — \
                     min_length must be <= max_length, or no value could ever pass validation"
                ),
            ));
        }
    }
    if let Some(err) = range_errors {
        return Err(err);
    }

    // `#[rush(attachment)]` marks an `Option<String>` storage-key column. It is
    // server-managed (set by the upload helpers, excluded from client params) and
    // cannot combine with the key or other typed/ownership markers.
    let mut attach_errors: Option<syn::Error> = None;
    let mut add_attach_error = |err: syn::Error| match &mut attach_errors {
        Some(existing) => existing.combine(err),
        None => attach_errors = Some(err),
    };
    for f in &parsed {
        let Some(span) = f.attachment else { continue };
        if !(is_written_as(&f.ty, "String") && is_option_type(&f.ty)) {
            add_attach_error(syn::Error::new(
                span,
                "#[rush(attachment)] marks an `Option<String>` storage-key column — \
                 declare the field as `Option<String>` (it starts unset and the upload \
                 helper fills in the key)",
            ));
        }
        if f.is_key || f.actor || f.private || f.datetime.is_some() || f.decimal.is_some() {
            add_attach_error(syn::Error::new(
                span,
                "#[rush(attachment)] cannot combine with #[key], #[rush(actor)], \
                 #[rush(private)], #[rush(datetime)], or #[rush(decimal)]",
            ));
        }
    }
    if let Some(err) = attach_errors {
        return Err(err);
    }

    // The bridge sets every non-key, non-relation, non-`skip` column — *including*
    // `#[rush(private)]` ones (so they're settable internally, e.g. via `create_with`).
    // Framework-managed columns are excluded from the writable surface.
    // they're never client- or `put`-settable; the server stamps them (see below).
    let bridge_fields: Vec<&Field> = parsed
        .iter()
        .filter(|f| !f.is_key && f.skip.is_none() && f.rel.is_none() && !f.is_managed())
        .collect();
    // The *public* input surface: bridge fields minus the private and actor-owner ones.
    // These are the mass-assignable (`permitted`) attributes that appear in the schema and
    // get validated. The owner column (`#[rush(actor)]`) is excluded so a client can't set
    // it — the server stamps it from the actor on create.
    let public_fields: Vec<&Field> = bridge_fields
        .iter()
        .filter(|f| !f.private && !f.actor && f.attachment.is_none() && f.readonly.is_none())
        .copied()
        .collect();
    // The fields whose rules run on every write: the public fields plus the `readonly` ones.
    // A readonly column is not cast from client input, but a server `put` can write it, and
    // its `one_of`, length, format and number rules check that value (ADR 0019).
    let checked_fields: Vec<&Field> = bridge_fields
        .iter()
        .filter(|f| !f.private && !f.actor && f.attachment.is_none())
        .copied()
        .collect();
    // Private field names — excluded from the public surface and stripped from output.
    // Deliberately filtered from the *full* `parsed` list, not `bridge_fields`: a field
    // marked both `#[rush(private)]` and `#[rush(skip)]` is already excluded from
    // `bridge_fields` (skip fields never appear there), but it must still show up here —
    // `ResourceSchema::private` feeds `Changeset::drop_external_private`'s runtime
    // defense-in-depth check and the introspection/migrations dumps, all of which treat
    // this as the complete secret-field list. Deriving from `bridge_fields` would have
    // silently omitted a skip+private field from that list even though the Debug/Serialize
    // redaction above (which reads `f.private` off the full `parsed` list) already hides it.
    let private_names: Vec<&String> = parsed
        .iter()
        .filter(|f| f.private)
        .map(|f| &f.name)
        .collect();

    // --- soft delete (`#[rush(soft_delete)]`) --------------------------------------
    // A nullable `Option<i64>` epoch column. With it, `destroy` stamps the column
    // (hiding the row) instead of `DELETE`, and every default read filters
    // `deleted_at IS NULL`. The escape hatches — `repo.restore`, `repo.purge` (hard
    // delete), and `query().with_trashed()` — reach the hidden rows on purpose.
    // Computed here (before the read bridges) so `find_by` excludes trashed rows too.
    let soft_delete_fields: Vec<&Field> =
        parsed.iter().filter(|f| f.soft_delete.is_some()).collect();
    if soft_delete_fields.len() > 1 {
        return Err(syn::Error::new_spanned(
            &soft_delete_fields[1].ident,
            "a resource may declare at most one #[rush(soft_delete)] column",
        ));
    }
    let mut soft_delete_assert = quote! {};
    let soft_delete_name: Option<&String> = soft_delete_fields.first().map(|f| &f.name);
    let soft_delete_ident = soft_delete_fields.first().map(|f| &f.ident);
    if let Some(f) = soft_delete_fields.first() {
        let span = f.soft_delete.unwrap();
        if f.is_key || f.private || f.actor || f.skip.is_some() || f.is_timestamp() {
            return Err(syn::Error::new(
                span,
                "#[rush(soft_delete)] is a framework-managed marker column; it cannot also \
                 be #[key], #[rush(private)], #[rush(actor)], #[rush(skip)], or a timestamp",
            ));
        }
        // Must be `Option<i64>` (nullable epoch): the bridge sets `Some(now)` to hide a
        // row and `None` to restore it, and filters `IS NULL` for live rows. A type that is
        // not an `Option` at all stops here, with one error, before the generated bridges
        // and `Serialize` (which call `is_some`/`is_none` on it) add a cascade of their own.
        let ty = &f.ty;
        if !is_option_type(ty) {
            return Err(syn::Error::new_spanned(
                ty,
                "#[rush(soft_delete)] marks a nullable `Option<i64>` column (Unix seconds when \
                 the row was hidden, `None` while it is live): declare it as `Option<i64>`",
            ));
        }
        soft_delete_assert = quote_spanned! { span =>
            const _: () = {
                fn __rush_soft_delete_must_be_opt_i64(v: #ty) -> ::std::option::Option<i64> { v }
            };
        };
    }
    // Chains onto a Toasty query to keep only live rows; empty for a hard-delete resource.
    // Used by the spec-less read bridges (get/list/count/find_by/scoped). The
    // spec-based bridges (`rush_query`/aggregates) instead receive a `deleted_at IS NULL`
    // FilterNode injected by `Query` itself, so rows and aggregates agree and honor
    // `.with_trashed()` uniformly.
    let sd_read_filter = match soft_delete_ident {
        Some(ident) => quote!(.filter(#model::fields().#ident().is_none())),
        None => quote! {},
    };

    let orm = orm_path("#[derive(Resource)]")?;

    // --- sequence (`#[rush(sequence)]`, ADR 0034) ------------------------------------
    // A server-assigned `i64` number, for each value of an optional scope column.
    let sequence_fields: Vec<&Field> = parsed.iter().filter(|f| f.sequence.is_some()).collect();
    if sequence_fields.len() > 1 {
        return Err(syn::Error::new_spanned(
            &sequence_fields[1].ident,
            "a resource may declare at most one #[rush(sequence)] column",
        ));
    }
    let mut sequence_assert = quote! {};
    let mut sequence_method = quote! {};
    if let Some(f) = sequence_fields.first() {
        let (scope, span) = f.sequence.clone().unwrap();
        let clash = if f.is_key {
            Some("the #[key] field")
        } else if f.rel.is_some() {
            Some("a relation field")
        } else if f.private {
            Some("#[rush(private)]")
        } else if f.actor {
            Some("#[rush(actor)]")
        } else if f.skip.is_some() {
            Some("#[rush(skip)]")
        } else if f.attachment.is_some() {
            Some("#[rush(attachment)]")
        } else if f.is_managed() {
            Some("a timestamp or #[rush(soft_delete)] column")
        } else if f.datetime.is_some() || f.decimal.is_some() {
            Some("#[rush(datetime)]/#[rush(decimal)]")
        } else if f.default.is_some() {
            Some("#[rush(default = ..)]")
        } else if f.unique {
            // A scoped number is unique only with its scope: write the pair (see the guide).
            if scope.is_some() {
                Some("a single-column #[unique] (the number repeats in every scope)")
            } else {
                None
            }
        } else {
            None
        };
        if let Some(clash) = clash {
            return Err(syn::Error::new(
                span,
                format!("#[rush(sequence)] cannot combine with {clash}; drop one of them"),
            ));
        }
        // The counter hands out each number once. A unique index makes the database refuse a
        // repeat from any other writer too (a raw `INSERT`, a restored backup).
        if let Some(name) = &scope
            && !parsed.iter().any(|c| &c.name == name)
        {
            return Err(syn::Error::new(
                span,
                format!("`scope = {name}` names no field of this struct"),
            ));
        }
        match &scope {
            None if !f.unique => {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "#[rush(sequence)] needs `#[unique]` on `{}`: the database must refuse a \
                         repeated number",
                        f.name
                    ),
                ));
            }
            Some(scope) if !struct_has_unique(&input.attrs, &[scope, &f.name]) => {
                return Err(syn::Error::new(
                    span,
                    format!(
                        "#[rush(sequence(scope = {scope}))] needs `#[unique({scope}, {})]` on the \
                         struct: the database must refuse a repeated number in one scope",
                        f.name
                    ),
                ));
            }
            _ => {}
        }
        let ty = &f.ty;
        sequence_assert = quote_spanned! { span =>
            const _: () = {
                fn __rush_sequence_must_be_i64(v: #ty) -> i64 { v }
            };
        };
        let scope_tokens = match &scope {
            Some(name) => {
                let Some(col) = parsed.iter().find(|c| &c.name == name) else {
                    return Err(syn::Error::new(
                        span,
                        format!("`scope = {name}` names no field of this struct"),
                    ));
                };
                if col.is_key
                    || col.rel.is_some()
                    || col.skip.is_some()
                    || col.is_managed()
                    || col.sequence.is_some()
                    || is_option_type(&col.ty)
                {
                    return Err(syn::Error::new(
                        span,
                        format!(
                            "`scope = {name}` must be a plain column that every create sets \
                             (not the key, a relation, `skip`, a lifecycle column or an \
                             `Option`): use the owner, the parent key or a shop id"
                        ),
                    ));
                }
                // A client must not move a row to another scope: the moved number could equal
                // one the counter hands out later (see `refuse_sequence_change` in the ORM).
                if col.readonly.is_none() && !col.actor && col.parent.is_none() {
                    return Err(syn::Error::new(
                        span,
                        format!(
                            "`scope = {name}` must be a column that the server sets: mark \
                             `{name}` `#[rush(readonly)]` (and `put` it), or use the \
                             `#[rush(actor)]` or `#[rush(parent)]` column"
                        ),
                    ));
                }
                quote!(::std::option::Option::Some(#name))
            }
            None => quote!(::std::option::Option::None),
        };
        let field_name = &f.name;
        sequence_method = quote! {
            fn rush_sequence() -> ::std::option::Option<#orm::sequence::SequenceSpec> {
                ::std::option::Option::Some(#orm::sequence::SequenceSpec {
                    field: #field_name,
                    scope: #scope_tokens,
                })
            }
        };
    }

    // --- references (`belongs_to` key columns, ADR 0015) ----------------------------
    // `references_unchecked` belongs on the key column of a `belongs_to` and nowhere else.
    for f in &parsed {
        let Some(span) = f.references_unchecked else {
            continue;
        };
        let is_key_of_relation = parsed
            .iter()
            .any(|r| r.rel == Some(RelTag::BelongsTo) && r.rel_fk.as_deref() == Some(&f.name));
        if !is_key_of_relation {
            return Err(syn::Error::new(
                span,
                "#[rush(references_unchecked)] belongs on the foreign-key column of a \
                 `#[belongs_to(key = ..)]` relation: it turns off the check that a key sent by a \
                 client names a row the actor can read",
            ));
        }
    }
    let mut reference_links: Vec<TokenStream2> = Vec::new();
    let mut reference_arms: Vec<TokenStream2> = Vec::new();
    for rel in parsed
        .iter()
        .filter(|f| f.rel == Some(RelTag::BelongsTo) && f.rel_fk.is_some())
    {
        let key = rel.rel_fk.as_deref().unwrap_or_default();
        let Some(col) = parsed.iter().find(|c| c.rel.is_none() && c.name == key) else {
            continue;
        };
        // Only a column that client input can reach is checked: the others are set by server
        // code (`put`), which is trusted.
        if col.references_unchecked.is_some()
            || col.parent.is_some()
            || col.actor
            || col.private
            || col.readonly.is_some()
            || col.skip.is_some()
            || col.attachment.is_some()
        {
            continue;
        }
        let (Some(target_name), Some(target)) =
            (relation_target(&rel.ty), relation_target_type(&rel.ty))
        else {
            continue;
        };
        let col_ident = &col.ident;
        reference_arms.push(quote! {
            #key => ::std::option::Option::Some(#orm::Value::from(
                ::std::clone::Clone::clone(&self.#col_ident),
            ))
        });
        reference_links.push(quote! {
            #orm::ReferenceLink {
                field: #key,
                target: #target_name,
                readable: || {
                    use #orm::rel_probe::{Aware as _, Unaware as _};
                    (&#orm::rel_probe::Probe::<#target>::new()).rel_readable()
                },
                ops: || {
                    use #orm::rel_probe::{Aware as _, Unaware as _};
                    (&#orm::rel_probe::Probe::<#target>::new()).rel_target_ops()
                },
            }
        });
    }
    let references_const = if reference_links.is_empty() {
        quote! {}
    } else {
        quote! {
            const RUSH_REFERENCES: &'static [#orm::ReferenceLink] = &[#(#reference_links),*];

            fn rush_reference_value(&self, __field: &str) -> ::std::option::Option<#orm::Value> {
                match __field {
                    #(#reference_arms,)*
                    _ => ::std::option::Option::None,
                }
            }
        }
    };

    // --- label (`#[rush(label)]`, ADR 0011) ---------------------------------------
    let label_fields: Vec<&Field> = parsed.iter().filter(|f| f.label.is_some()).collect();
    if label_fields.len() > 1 {
        return Err(syn::Error::new(
            label_fields[1].label.unwrap(),
            "a resource has one #[rush(label)] column: it names a row in a `<select>`",
        ));
    }
    let mut label_assert = quote! {};
    let mut label_field_method = quote! {};
    if let Some(f) = label_fields.first() {
        let span = f.label.unwrap();
        if f.is_key || f.private || f.skip.is_some() || f.attachment.is_some() || f.rel.is_some() {
            return Err(syn::Error::new(
                span,
                "#[rush(label)] names a row for everyone who can read it: it cannot be the \
                 #[key], a #[rush(private)], #[rush(skip)] or #[rush(attachment)] column, or a \
                 relation",
            ));
        }
        let ty = &f.ty;
        let name = &f.name;
        label_assert = quote_spanned! { span =>
            const _: () = {
                fn __rush_assert_label_is_text<T: #orm::TextConstraint>() {}
                fn __rush_check() { __rush_assert_label_is_text::<#ty>(); }
            };
        };
        label_field_method = quote! {
            fn label_field() -> ::std::option::Option<&'static str> {
                ::std::option::Option::Some(#name)
            }
        };
    }
    // `#[rush(describe = false)]` on the struct suppresses every description (its own and
    // each field's); `#[doc(hidden)]` opts a single item out. Read once, up front.
    let StructAttrs {
        validate: validate_hook,
        describe: describe_docs,
        operations: exposed_operations,
        title: struct_title,
        label_with,
        picker_label_with,
        sign_in_required,
        audited,
        history,
        workspace,
    } = parse_struct_attrs(&input)?;
    let audited = audited || history.is_some();
    let history_method = if let Some(ident) = history {
        if !parsed
            .iter()
            .any(|f| f.ident == ident && is_document(&f.ty))
        {
            return Err(syn::Error::new(
                ident.span(),
                "history needs the name of a JsonDoc field",
            ));
        }
        quote! {
            const RUSH_HISTORY: bool=true;
            fn rush_snapshot(&self)->#orm::Result<Option<#orm::audit::Snapshot>> {
                #orm::audit::snapshot(&self.#ident, <Self as #orm::Resource>::rush_lock_version(self)).map(Some)
            }
        }
    } else {
        quote! {}
    };
    if workspace && (parent_target.is_some() || !parsed.iter().any(|f| f.actor)) {
        return Err(syn::Error::new(
            input.ident.span(),
            "#[rush(workspace)] requires a root resource with an #[rush(actor)] owner column",
        ));
    }
    let sign_in_required = sign_in_required || workspace;

    // --- display (`title`, `hide`, `choices`, `label_with`; ADR 0028) --------------------
    if let (Some((_, span)), Some(_)) = (&label_with, label_fields.first()) {
        return Err(syn::Error::new(
            *span,
            "`label_with` and `#[rush(label)]` both name a row: keep one (`label_with` builds \
             the text from the whole row, `label` reads one text column)",
        ));
    }
    if let Some((_, span)) = &picker_label_with
        && label_with.is_none()
        && label_fields.is_empty()
    {
        return Err(syn::Error::new(
            *span,
            "`picker_label_with` needs a row label: add `label_with` or `#[rush(label)]`. The \
             page prints that label, and the picker prints this one",
        ));
    }
    let picker_label_fn_method = match &picker_label_with {
        Some((path, _)) => quote_spanned! { path.span() =>
            fn picker_label_fn() -> ::std::option::Option<fn(&Self) -> ::std::string::String> {
                ::std::option::Option::Some(#path)
            }
        },
        None => quote!(),
    };
    let label_fn_method = match &label_with {
        Some((path, _)) => quote_spanned! { path.span() =>
            fn label_fn() -> ::std::option::Option<fn(&Self) -> ::std::string::String> {
                ::std::option::Option::Some(#path)
            }
        },
        None => quote!(),
    };
    let mut choices_calls: std::collections::HashMap<String, TokenStream2> = Default::default();
    for f in &parsed {
        let display_span = f
            .title
            .as_ref()
            .map(|t| t.1)
            .or(f.hide.as_ref().map(|h| h.1));
        if let Some(span) = display_span {
            let why = if f.private {
                Some("a #[rush(private)] column: it is never shown")
            } else if f.rel.is_some() {
                Some("a relation: it has no column. Put it on the foreign-key column")
            } else {
                None
            };
            if let Some(why) = why {
                return Err(syn::Error::new(
                    span,
                    format!("#[rush(title)] and #[rush(hide(..))] cannot go on {why}"),
                ));
            }
        }
        if let Some((pages, span)) = &f.hide
            && pages.iter().any(|p| p == "form")
            && f.required.is_some()
            && f.default.is_none()
        {
            return Err(syn::Error::new(
                *span,
                "#[rush(hide(form))] on a `required` column with no `default`: no form could \
                 send it, so every create would fail. Add `default = ..`, make the column \
                 `readonly` and `put` it, or keep it in the form",
            ));
        }
        // A writable `Uuid` that is not an `Option` has no value on create: an absent one is a
        // `400` (it has no `Default` that a create may use).
        if let Some((pages, span)) = &f.hide
            && pages.iter().any(|p| p == "form")
            && is_written_as(&f.ty, "Uuid")
            && !is_option_type(&f.ty)
            && f.default.is_none()
            && f.readonly.is_none()
            && f.parent.is_none()
            && f.skip.is_none()
            && !f.actor
            && !f.private
            && !f.is_key
        {
            return Err(syn::Error::new(
                *span,
                "#[rush(hide(form))] on a writable `Uuid` column: no form could send it, and a \
                 create with no `Uuid` is refused. Make the column `Option<Uuid>`, make it \
                 `readonly` and `put` it, or keep it in the form",
            ));
        }
        if let Some((path, span)) = &f.choices {
            let fk = parsed
                .iter()
                .find(|r| r.rel == Some(RelTag::BelongsTo) && r.rel_fk.as_deref() == Some(&f.name));
            let Some(rel) = fk else {
                return Err(syn::Error::new(
                    *span,
                    "#[rush(choices = ..)] goes on the key column of a `belongs_to` relation \
                     (`#[belongs_to(key = product_id, ..)] product: BelongsTo<Product>`)",
                ));
            };
            if f.readonly.is_some() || f.private || f.actor || f.skip.is_some() {
                return Err(syn::Error::new(
                    *span,
                    "#[rush(choices = ..)] feeds the `<select>` of a writable key: this column \
                     is never in a form",
                ));
            }
            let target = relation_target_type(&rel.ty).cloned();
            let check = target.map(|t| {
                quote_spanned! { path.span() =>
                    let _: #orm::Filter<#t> = __filter;
                }
            });
            choices_calls.insert(
                f.name.clone(),
                quote_spanned! { path.span() => {
                    fn __rush_choices(__actor: &#orm::Actor) -> #orm::FilterNode {
                        let __filter = #path(__actor);
                        #check
                        #orm::choices::erase_filter(__filter)
                    }
                    __rush_choices
                }},
            );
        }
    }
    // --- read rules (`read_if`; ADR 0042) ---------------------------------------------------
    let mut read_rule_entries: Vec<TokenStream2> = Vec::new();
    for f in &parsed {
        let Some((path, span)) = &f.read_if else {
            continue;
        };
        let why = if f.is_key {
            Some("the key: every edge needs it to name the row")
        } else if f.private {
            Some("a #[rush(private)] column: nobody reads it")
        } else if f.rel.is_some() {
            Some("a relation: it has no column. Put it on the foreign-key column")
        } else if f.soft_delete.is_some() {
            Some("the soft-delete marker: it is never serialized")
        } else if f.label.is_some() {
            Some(
                "a #[rush(label)] column: its text names the row in every reference and \
                 picker, for every viewer. Label the row with another column",
            )
        } else {
            None
        };
        if let Some(why) = why {
            return Err(syn::Error::new(
                *span,
                format!("#[rush(read_if = ..)] cannot go on {why}"),
            ));
        }
        let name = &f.name;
        read_rule_entries.push(quote_spanned! { path.span() =>
            #orm::ReadRule::new(#name, #path)
        });
    }
    let display_entries: Vec<TokenStream2> = parsed
        .iter()
        .filter(|f| !f.private && f.rel.is_none() && (f.title.is_some() || f.hide.is_some()))
        .map(|f| {
            let name = &f.name;
            let title = f.title.as_ref().map(|(t, _)| quote!(.with_title(#t)));
            let has = |page: &str| {
                f.hide
                    .as_ref()
                    .is_some_and(|(pages, _)| pages.iter().any(|p| p == page))
            };
            let (index, show, form) = (has("index"), has("show"), has("form"));
            quote!(#orm::FieldDisplay::new(#name) #title .hidden_in(#index, #show, #form))
        })
        .collect();
    let struct_title_tokens = struct_title
        .as_ref()
        .map(|(t, _)| quote!(.with_title(#t)))
        .unwrap_or_default();
    let field_docs = if describe_docs {
        describe::field_docs(&input)
    } else {
        Default::default()
    };
    let struct_doc = if describe_docs {
        describe::doc_text(&input.attrs)
    } else {
        None
    };

    // --- structural redaction: generated `Serialize` + `Debug` ----------------
    // `#[rush(private)]` is enforced *structurally*, not by a `redact()` call you have to
    // remember. The generated `Serialize` omits private fields (and relation fields, which
    // are lazy-loaded handles, not data), so `Json(model)` / `serde_json::to_value(&model)`
    // — and any value the model is embedded in — can never carry a secret. The generated
    // `Debug` prints private fields as `"[redacted]"`, so `{model:?}` in a log line, span,
    // or panic can't disclose one either. Because the derive owns these impls, the model
    // must *not* also `#[derive(Debug, serde::Serialize)]` (that would be a conflicting impl).
    let serialize_fields: Vec<&Field> = parsed
        .iter()
        .filter(|f| f.rel.is_none() && !f.private)
        .collect();
    // The soft-delete marker is `None` on every row that a default read returns, and no
    // edge (JSON, MCP, derived pages) reads with `with_trashed`. So it is not in the output
    // specs, and `Serialize` writes it only when it is set: a trusted `with_trashed` read
    // (a trash page, a test, a log) still tells a deleted row from a live one.
    let output_specs = serialize_fields.iter().filter(|f| f.soft_delete.is_none()).map(|f| {
        let name = &f.name;
        let ty = &f.ty;
        let nullable = is_option_type(ty);
        quote!(#orm::OutputFieldSpec::new(#name, <#ty as #orm::FieldTypeOf>::FIELD_TYPE, #nullable))
    });
    let nullable_inputs = parsed
        .iter()
        .filter(|f| is_option_type(&f.ty))
        .map(|f| &f.name)
        .collect::<Vec<_>>();
    let serialize_count = serialize_fields.len();
    // `len` of the struct, less the soft-delete marker when it is unset.
    let serialize_len = match serialize_fields.iter().find(|f| f.soft_delete.is_some()) {
        Some(f) => {
            let ident = &f.ident;
            quote!(#serialize_count - (self.#ident.is_none() as usize))
        }
        None => quote!(#serialize_count),
    };
    let serialize_entries = serialize_fields.iter().map(|f| {
        let ident = &f.ident;
        let name = &f.name;
        if f.soft_delete.is_some() {
            quote! {
                if self.#ident.is_some() {
                    #orm::serde::ser::SerializeStruct::serialize_field(&mut __state, #name, &self.#ident)?;
                } else {
                    #orm::serde::ser::SerializeStruct::skip_field(&mut __state, #name)?;
                }
            }
        } else if is_document(&f.ty) {
            quote!{
                #orm::serde::ser::SerializeStruct::serialize_field(
                    &mut __state,#name, &#orm::json_column::wire(&self.#ident).map_err(#orm::serde::ser::Error::custom)?,
                )?;
            }
        } else if let Some((places, _)) = f.scale {
            // A scaled decimal always reads with its places: `2.2` is `2.20`.
            quote! {
                #orm::serde::ser::SerializeStruct::serialize_field(
                    &mut __state,
                    #name,
                    &#orm::ScaleDecimal::with_scale(&self.#ident, #places),
                )?;
            }
        } else {
            quote! {
                #orm::serde::ser::SerializeStruct::serialize_field(&mut __state, #name, &self.#ident)?;
            }
        }
    });
    let debug_entries = parsed.iter().map(|f| {
        let ident = &f.ident;
        let name = &f.name;
        if f.private {
            quote!(.field(#name, &"[redacted]"))
        } else {
            quote!(.field(#name, &self.#ident))
        }
    });

    // --- permitted + the per-field pieces, computed once ----------------------
    let perm_names: Vec<&String> = public_fields.iter().map(|f| &f.name).collect();
    let req_names: Vec<&String> = public_fields
        .iter()
        .filter(|f| f.required.is_some())
        .map(|f| &f.name)
        .collect();

    // Relationships are read from Toasty's own relation fields (one source of truth):
    // name = the field name, target = the related model's type, kind/fk from the
    // Toasty attribute. (Descriptive metadata for extensions; loading is Toasty's job.)
    // The struct-level `#[rush(validate = path)]` hook: exposed as `Resource::RUSH_VALIDATE`
    // and run exactly once per write, by the repo write paths (never by `changeset`).
    // With a hook, the update paths also need the stored row (the hook's merged view —
    // see `Changeset::get`): every non-private bridge column's value (a private column
    // never reaches a hook, a `Debug` print or a log), and which of them are non-nullable
    // (a blank change on one keeps the stored value).
    // The key and the framework-managed columns (timestamps, soft delete, `skip`) join the
    // merged view read-only (ADR 0006, P3): they feed `Changeset::get` only. They never
    // enter `changes`, so nothing writes them.
    // (Every non-relation, non-private column: the bridge set plus key, managed and skip.)
    let current_value_entries = parsed
        .iter()
        .filter(|f| f.rel.is_none() && !f.private)
        .map(|f| {
            let ident = &f.ident;
            let name = &f.name;
            quote! {
                __m.insert(
                    ::std::string::String::from(#name),
                    #orm::Value::from(::std::clone::Clone::clone(&self.#ident)),
                );
            }
        });
    let keep_on_null_names: Vec<&String> = bridge_fields
        .iter()
        .filter(|f| !f.private && !is_option_type(&f.ty))
        .map(|f| &f.name)
        .collect();
    let validate_method = match &validate_hook {
        Some(path) => {
            let hook_name = quote!(#path).to_string().replace(' ', "");
            // The hook is `fn(Changeset<Model>) -> Changeset<Model>`; the engine keeps the untyped
            // `fn(RawChangeset) -> RawChangeset`, so a shim converts around the call. The typed
            // const is spanned at the path, so a hook of another model points at it.
            let hook = quote_spanned! { path.span() =>
                const RUSH_VALIDATE: ::std::option::Option<#orm::RushValidate> =
                    ::std::option::Option::Some((#hook_name, {
                        const __HOOK: fn(#orm::Changeset<#model>) -> #orm::Changeset<#model> = #path;
                        fn __shim(__cs: #orm::RawChangeset) -> #orm::RawChangeset {
                            __HOOK(#orm::Changeset::from_raw(__cs)).into_raw()
                        }
                        __shim
                    }));
            };
            quote! {
                #hook

                fn rush_current_values(&self) -> #orm::Changes {
                    let mut __m = #orm::Changes::new();
                    #(#current_value_entries)*
                    __m
                }

                fn rush_keep_on_null() -> &'static [&'static str] {
                    &[#(#keep_on_null_names),*]
                }
            }
        }
        // An audited resource reads the stored row for the before values of its audit row.
        None if audited => quote! {
            fn rush_current_values(&self) -> #orm::Changes {
                let mut __m = #orm::Changes::new();
                #(#current_value_entries)*
                __m
            }
        },
        None => quote!(),
    };
    // A link is a set membership. Require the database to enforce the pair
    // even for writes outside the relation helpers. Accept either index order.
    let mut join_pairs = Vec::new();
    if !parsed.iter().any(|f| f.soft_delete.is_some()) {
        let ends: Vec<_> = parsed
            .iter()
            .filter_map(|field| {
                let fk = field.rel_fk.as_deref()?;
                let ty = relation_target_type(&field.ty)?;
                let name = input_enum::snake_case(&relation_target(&field.ty)?);
                (field.name == name && fk == format!("{name}_id")).then_some((ty, fk))
            })
            .collect();
        for &(from, fk) in &ends {
            for &(to, other) in &ends {
                if fk != other && struct_has_unique(&input.attrs, &[fk, other]) {
                    join_pairs.push(quote! { impl #orm::JoinPair<#from, #to> for #model {} });
                }
            }
        }
    }

    let mut association_specs = Vec::new();
    let mut relationship_specs: Vec<TokenStream2> = Vec::new();
    for f in &parsed {
        let Some(tag) = f.rel else { continue };
        let name = &f.name;
        let target = relation_target(&f.ty).ok_or_else(|| {
            syn::Error::new_spanned(&f.ident, "could not read the related model type")
        })?;
        if let Some((join, editable)) = &f.join {
            let through = join.segments.last().unwrap().ident.to_string();
            relationship_specs.push(quote! {
                #orm::RelationshipSpec::new(#name, #orm::RelKind::ManyToMany, #target, ::std::option::Option::None).through(#through)
            });
            if *editable {
                let handle = Ident::new(&name.to_uppercase(), f.ident.span());
                let endpoint = relation_target_type(&f.ty).unwrap();
                association_specs.push(quote! {
                    #orm::Association {
                        name: #name,
                        target: #target,
                        target_kind: <<#endpoint as #orm::Resource>::Id as #orm::RecordId>::KIND,
                        run: |repo, actor, id, input| ::std::boxed::Box::pin(
                            Self::#handle.selection(repo, actor, id, input)
                        ),
                    }
                });
            }
            continue;
        }
        let (kind, fk) = match tag {
            RelTag::BelongsTo => {
                let fk = match &f.rel_fk {
                    Some(k) => quote!(::std::option::Option::Some(#k)),
                    None => quote!(::std::option::Option::None),
                };
                (quote!(#orm::RelKind::BelongsTo), fk)
            }
            RelTag::HasMany => (
                quote!(#orm::RelKind::HasMany),
                quote!(::std::option::Option::None),
            ),
            RelTag::HasOne => (
                quote!(#orm::RelKind::HasOne),
                quote!(::std::option::Option::None),
            ),
        };
        relationship_specs.push(quote! {
            #orm::RelationshipSpec::new(#name, #kind, #target, #fk)
        });
    }

    // Identities, read from Toasty's `#[unique]` fields (one source of truth). An owner
    // column (`#[rush(actor)]`) is excluded even if unique — `find_by` is unscoped, so
    // advertising the owner as a lookup key would let the trusted path read across owners.
    let identity_specs = parsed.iter().filter(|f| f.unique && !f.actor).map(|f| {
        let name = &f.name;
        quote! { #orm::IdentitySpec::new(#name, &[#name]) }
    });

    // Unique-field lookups: a `rush_find_unique` match arm per `#[unique]` field, calling
    // Toasty's generated `filter_by_<field>`. The lookup string is parsed into the field's
    // key type via `FindKey` — which is keyed on the *actual* type, so it works through
    // type aliases (a syntactic check on the written name would not). A value that can't
    // be that type simply matches nothing (`Ok(None)`).
    let find_arms = parsed
        .iter()
        .filter(|f| f.unique && f.rel.is_none() && !f.actor)
        .map(|f| {
            let name = &f.name;
            let ty = &f.ty;
            let filter = quote::format_ident!("filter_by_{}", f.ident);
            quote! {
                #name => match <#ty as #orm::FindKey>::parse_find_key(value) {
                    ::std::option::Option::Some(parsed) => #model::#filter(parsed)
                        #sd_read_filter
                        .first()
                        .exec(exec)
                        .await
                        .map_err(#orm::map_toasty_err),
                    // The value can't be this column's type, so nothing matches.
                    ::std::option::Option::None => ::std::result::Result::Ok(::std::option::Option::None),
                },
            }
        })
        .collect::<Vec<_>>();

    // The columns of the model and the owner column, so the refusal can tell "no such column"
    // and "the owner column" from "a column that is not unique".
    let column_names: Vec<&str> = parsed
        .iter()
        .filter(|f| f.rel.is_none())
        .map(|f| f.name.as_str())
        .collect();
    let owner_refusal = match parsed.iter().find(|f| f.actor) {
        Some(owner) => {
            let owner_name = owner.name.as_str();
            let model_name = model.to_string();
            quote! {
                if field == #owner_name {
                    ::std::format!(
                        "`{field}` is the owner column: find_by is unscoped, so it would read \
                         across owners. Read the rows of one owner with \
                         `repo.as_actor(actor).query::<{model}>()?`",
                        model = #model_name,
                    )
                } else
            }
        }
        None => quote! {},
    };
    // The columns `find_by` accepts, named in its refusal.
    let unique_list = {
        let names: Vec<&str> = parsed
            .iter()
            .filter(|f| f.unique && f.rel.is_none() && !f.actor)
            .map(|f| f.name.as_str())
            .collect();
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    };

    // Uniform action dispatch: give the resource the CRUD default, plus the typed actions
    // declared by `#[onrush::actions]`, found through an autoref probe. So there is no flag to
    // forget: with an `impl __OnrushActions` the probe resolves to it, without one to an
    // empty fallback.
    let actions_impl = {
        quote! {
            impl #orm::Actions for #model {
                fn __typed_specs() -> &'static [#orm::ActionSpec] {
                    use #orm::typed::{ViaNone as _, ViaTyped as _};
                    (&#orm::typed::Probe::<#model>::new()).typed_specs()
                }

                #[allow(clippy::manual_async_fn)]
                fn __typed_build<'__a>(
                    record: &'__a Self,
                    name: &'__a str,
                    ctx: &'__a #orm::ActionContext<'_, '_>,
                ) -> impl ::std::future::Future<
                    Output = ::std::option::Option<#orm::Result<#orm::RawChangeset>>,
                > + ::std::marker::Send + '__a {
                    use #orm::typed::{ViaNone as _, ViaTyped as _};
                    async move {
                        (&#orm::typed::Probe::<#model>::new())
                            .typed_build(record, name, ctx)
                            .await
                    }
                }

                #[allow(clippy::manual_async_fn)]
                fn __typed_prepare<'__a>(
                    name: &'__a str,
                    ctx: &'__a #orm::PrepareContext<'_>,
                ) -> impl ::std::future::Future<
                    Output = #orm::Result<::std::option::Option<#orm::Prepared>>,
                > + ::std::marker::Send + '__a {
                    use #orm::typed::{ViaNone as _, ViaTyped as _};
                    async move {
                        (&#orm::typed::Probe::<#model>::new())
                            .typed_prepare(name, ctx)
                            .await
                    }
                }

                #[allow(clippy::manual_async_fn)]
                fn __typed_build_collection<'__a>(
                    name: &'__a str,
                    ctx: &'__a #orm::ActionContext<'_, '_>,
                ) -> impl ::std::future::Future<
                    Output = ::std::option::Option<#orm::Result<#orm::RawChangeset>>,
                > + ::std::marker::Send + '__a {
                    use #orm::typed::{ViaNone as _, ViaTyped as _};
                    async move {
                        (&#orm::typed::Probe::<#model>::new())
                            .typed_build_collection(name, ctx)
                            .await
                    }
                }
            }
        }
    };

    // changeset: every non-text public field gets its type-appropriate cast, so bad
    // input ("abc" into an i64 column) is a *field validation error* that re-renders
    // the form — never a raw 400 from the write bridge's FromValue conversion. This is
    // the ONLY place casts are emitted: a failed cast leaves the submitted text in the
    // changeset (the form re-render needs it back), so a repeated cast would record
    // the same error twice — and for a `#[rush(datetime)]`/`#[rush(decimal)]` column a
    // repeated *integer* cast would pile a contradictory "not a valid integer" on top.
    let type_casts = public_fields.iter().filter_map(|f| {
        let name = &f.name;
        if f.datetime.is_some() {
            Some(quote!(.cast_datetime(#name)))
        } else if f.decimal.is_some() {
            Some(quote!(.cast_decimal(#name)))
        } else if is_written_as(&f.ty, "i64") {
            Some(quote!(.cast_int(#name)))
        } else if is_f64_type(&f.ty) {
            Some(quote!(.cast_float(#name)))
        } else if is_written_as(&f.ty, "bool") {
            Some(quote!(.cast_bool(#name)))
        } else if is_written_as(&f.ty, "String") {
            None
        } else {
            // Keyed on the field's `FieldType`, not its spelling, so an aliased uuid type
            // (`type ExtId = Uuid;`) is cast too. A no-op for every other type.
            let ty = &f.ty;
            Some(quote!(
                .cast_uuid_if(
                    <#ty as #orm::FieldTypeOf>::FIELD_TYPE == #orm::FieldType::Uuid,
                    #name
                )
                .cast_numeric_if(
                    <#ty as #orm::FieldTypeOf>::FIELD_TYPE == #orm::FieldType::Numeric,
                    #name
                )
            ))
        }
    });

    // `#[rush(scale = N)]`: every write of the column, a server `put` on a `readonly` or
    // `private` one too, is padded to `N` places or refused when it needs more.
    let scale_rule = |f: &&Field| {
        f.scale.map(|(places, _)| {
            let name = &f.name;
            quote!(.validate_decimal_scale(#name, #places))
        })
    };
    let scale_validations = public_fields
        .iter()
        .filter_map(scale_rule)
        .collect::<Vec<_>>();
    let scale_validations_all = parsed
        .iter()
        .filter(|f| f.rel.is_none() && f.skip.is_none())
        .filter_map(|f| scale_rule(&f))
        .collect::<Vec<_>>();

    // changeset: .validate_length / .validate_number only for fields that declare them.
    let len_validations = checked_fields
        .iter()
        .filter_map(|f| {
            if f.min_len.is_some() || f.max_len.is_some() {
                let name = &f.name;
                let min = opt_usize(f.min_len.map(|(v, _)| v));
                let max = opt_usize(f.max_len.map(|(v, _)| v));
                Some(quote!(.validate_length(#name, #min, #max)))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    let text_validations = checked_fields
        .iter()
        .map(|f| {
            let name = &f.name;
            // Blank input skips the format rules: an optional field left empty is not "an
            // invalid email", and a required one is already "can't be blank".
            let email = f
                .email
                .map(|_| quote!(.unless_blank(#name, |__c| __c.validate_email(#name))));
            let url = f
                .url
                .map(|_| quote!(.unless_blank(#name, |__c| __c.validate_url(#name))));
            let one_of = f.one_of.as_ref().map(|(vals, _)| {
            quote!(.unless_blank(#name, |__c| __c.validate_one_of(#name, &[#(#vals),*])))
        });
            quote!(#email #url #one_of)
        })
        .collect::<Vec<_>>();
    let num_validations = checked_fields
        .iter()
        .filter_map(|f| {
            if f.min_dec.is_some() || f.max_dec.is_some() {
                // An exact decimal compares exactly, against exact bounds.
                let name = &f.name;
                let bound = |b: &Option<(String, Span)>| match b {
                    Some((t, _)) => quote!(::std::option::Option::Some(#orm::decimal_bound(#t))),
                    None => quote!(::std::option::Option::None),
                };
                let (min, max) = (bound(&f.min_dec), bound(&f.max_dec));
                Some(quote!(.validate_decimal_range(#name, #min, #max)))
            } else if f.min.is_some() || f.max.is_some() {
                let name = &f.name;
                // The type cast above already coerced the field (so non-numeric input is a
                // *validation* error there, never a later FromValue conversion error); the
                // validators skip a value the cast rejected. A `f64` field is checked as a
                // float (so `"4.5"` validates), everything else as an integer — for a
                // `#[rush(decimal)]` column that means bounds are in **minor units** (cents),
                // matching what the cast stored.
                if is_f64_type(&f.ty) {
                    let min = opt_i64_as_f64(f.min.map(|(v, _)| v));
                    let max = opt_i64_as_f64(f.max.map(|(v, _)| v));
                    Some(quote!(.validate_number_f64(#name, #min, #max)))
                } else {
                    let min = opt_i64(f.min.map(|(v, _)| v));
                    let max = opt_i64(f.max.map(|(v, _)| v));
                    Some(quote!(.validate_number(#name, #min, #max)))
                }
            } else {
                None
            }
        })
        .collect::<Vec<_>>();

    // schema fields, each with its declared constraints.
    let field_specs = public_fields.iter().map(|f| {
        let name = &f.name;
        let ty = &f.ty;
        let cons = constraint_tokens(f, &orm);
        // The typed-column markers override the Rust-type-derived kind: an
        // `#[rush(datetime)]`/`#[rush(decimal)]` column is an i64 in Rust but a
        // DateTime/Decimal to every schema consumer (JSON APIs, MCP tools, forms).
        let field_type = if f.datetime.is_some() {
            quote!(#orm::FieldType::DateTime)
        } else if f.decimal.is_some() {
            quote!(#orm::FieldType::Decimal)
        } else {
            quote!(<#ty as #orm::FieldTypeOf>::FIELD_TYPE)
        };
        let spec = describe::field_spec(
            &orm,
            name,
            field_type,
            &cons,
            field_docs.get(name.as_str()).map(String::as_str),
            f.title.as_ref().map(|(t, _)| t.as_str()),
            choices_calls.get(name.as_str()),
        );
        // `#[rush(read_if = ..)]`: the schema documents are not per viewer, so they mark the column.
        if f.read_if.is_some() {
            quote!(#spec.with_read_restricted())
        } else {
            spec
        }
    });

    // The columns `repo.query()` can sort/filter on — a **superset** of the writable
    // `public_fields` above. `order_arms`/`filter_arms` (further down) are generated
    // for every scalar column, including the key and framework-managed ones (a client
    // can't set `#[key]`/`#[rush(actor)]`/a timestamp, but "sort by id/created_at
    // descending" — the most common orderings a paginated list needs — must still be
    // expressible). `private`/`skip`/`attachment` columns are excluded: exposing
    // *those* as sortable/filterable would leak information about a secret column
    // through response ordering even without ever serializing its value. The
    // soft-delete marker is excluded too, but for a different reason: every
    // spec-based read auto-injects `deleted_at IS NULL` unless the caller opts into
    // `.with_trashed()` (which a generic JSON `list` never does), so
    // `filter[deleted_at]=…` would validate cleanly and then always return zero
    // rows — a confusing dead end, not a security concern, but no less worth
    // keeping off this list.
    let queryable_fields: Vec<&Field> = parsed
        .iter()
        .filter(|f| {
            f.rel.is_none()
                && !f.private
                && f.skip.is_none()
                && f.attachment.is_none()
                && f.soft_delete.is_none()
                && !is_document(&f.ty)
        })
        .collect();
    let queryable_field_specs = queryable_fields.iter().map(|f| {
        let name = &f.name;
        let ty = &f.ty;
        let cons = constraint_tokens(f, &orm);
        let field_type = if f.datetime.is_some() {
            quote!(#orm::FieldType::DateTime)
        } else if f.decimal.is_some() {
            quote!(#orm::FieldType::Decimal)
        } else {
            quote!(<#ty as #orm::FieldTypeOf>::FIELD_TYPE)
        };
        let spec = describe::field_spec(
            &orm,
            name,
            field_type,
            &cons,
            field_docs.get(name.as_str()).map(String::as_str),
            f.title.as_ref().map(|(t, _)| t.as_str()),
            choices_calls.get(name.as_str()),
        );
        // `#[rush(read_if = ..)]`: the schema documents are not per viewer, so they mark the column.
        if f.read_if.is_some() {
            quote!(#spec.with_read_restricted())
        } else {
            spec
        }
    });

    // create bridge: public fields are set unconditionally (with `from_changes`
    // defaulting, e.g. an unchecked checkbox → false); private fields are set *only* when
    // explicitly present in `changes` (e.g. via `create_with`) — never defaulted, so a
    // plain `create` can't silently write `""` into a `password_hash`/token column.
    let create_setters = public_fields.iter().map(|f| {
        let ident = &f.ident;
        let name = &f.name;
        let ty = &f.ty;
        // (an absent bare `Uuid` is refused inside `from_changes`, keyed on the type)
        quote!(.#ident(#orm::from_changes::<#ty>(changes, #name)?))
    });
    // `#[rush(readonly)]` columns: never client input (they are outside `permitted`), but
    // server code may `put` them; absent, a create writes the type's default.
    let readonly_create_setters = bridge_fields
        .iter()
        .filter(|f| f.readonly.is_some())
        .map(|f| {
            let ident = &f.ident;
            let name = &f.name;
            let ty = &f.ty;
            if is_document(ty) && !is_option_type(ty) {
                quote!(.#ident(<#ty as #orm::FromValue>::from_value(changes.get(#name).ok_or_else(||#orm::Error::internal(concat!("Missing JSON document for ",#name)))?)?))
            } else {
                quote!(.#ident(#orm::from_changes::<#ty>(changes, #name)?))
            }
        });
    // Private and actor-owner fields are set only when present in `changes` — never
    // defaulted. For a private field that's `create_with`/`Changeset::put`; for the owner
    // column it's `Repo::as_actor`, which injects `owner_field → actor id` before create.
    let private_create_setters = bridge_fields
        .iter()
        .filter(|f| f.private || f.actor)
        .map(|f| {
            let ident = &f.ident;
            let name = &f.name;
            let ty = &f.ty;
            quote! {
                if let Some(v) = changes.get(#name) {
                    builder = builder.#ident(<#ty as #orm::FromValue>::from_value(v)?);
                }
            }
        });
    // Attachment columns are never client input, but a server `put` (the upload helper, or a
    // `create_with`) writes the storage key on create as the update bridge does. Absent, the
    // column keeps its default (`None`).
    let attachment_create_setters =
        bridge_fields
            .iter()
            .filter(|f| f.attachment.is_some())
            .map(|f| {
                let ident = &f.ident;
                let name = &f.name;
                let ty = &f.ty;
                quote! {
                    if let Some(v) = changes.get(#name) {
                        builder = builder.#ident(<#ty as #orm::FromValue>::from_value(v)?);
                    }
                }
            });
    // A non-`Option` private column has no value to fall back on (it is never defaulted, see
    // above), so a create that leaves it unset is refused here, naming the column and the fix,
    // before the database's NOT NULL check fails with a driver message. A programmer error,
    // never client input: `Error::internal` (500, logged, not shown).
    let model_name_for_private = input.ident.to_string();
    let private_required_guards = bridge_fields
        .iter()
        .filter(|f| f.private && !f.actor && !is_option_type(&f.ty))
        .map(|f| {
            let name = &f.name;
            let msg = format!(
                "`{model_name_for_private}` was created without its private column `{name}`: \
                 a `#[rush(private)]` column is never cast from input nor defaulted, so set it \
                 server-side with `Changeset::new().put({model_name_for_private}::{const_name}, ..)` \
                 and `create_with` (for derived pages, override `ResourcePages::create`), or \
                 make it an `Option`",
                const_name = name.to_uppercase(),
            );
            quote! {
                if !changes.contains_key(#name) {
                    return ::std::result::Result::Err(#orm::Error::internal(#msg));
                }
            }
        });
    // update bridge: every field is set only when present in `changes` (partial update).
    // A `Null` change on a non-`Option` column is skipped — a blank form input casts
    // to `Null`, and "clear a non-nullable column" is not a writable state; the field
    // keeps its current value (a blank *required* field was already rejected by
    // `validate_required` before this runs). `Option` columns write the NULL.
    let update_setters = bridge_fields
        .iter()
        .map(|f| {
            let ident = &f.ident;
            let name = &f.name;
            let ty = &f.ty;
            if is_option_type(ty) {
                quote! {
                    if let Some(v) = changes.get(#name) {
                        update = update.#ident(<#ty as #orm::FromValue>::from_value(v)?);
                        fired = true;
                    }
                }
            } else {
                quote! {
                    if let Some(v) = changes.get(#name)
                        && !matches!(v, #orm::Value::Null)
                    {
                        update = update.#ident(<#ty as #orm::FromValue>::from_value(v)?);
                        fired = true;
                    }
                }
            }
        })
        .collect::<Vec<_>>();

    // --- actor authorization (`#[rush(actor)]`) ------------------------------
    // The owner column drives a generated ownership policy + actor-scoped reads. At most one
    // per resource, and it must be a scalar column (not a Toasty relation).
    let actor_owner: Vec<&Field> = parsed.iter().filter(|f| f.actor).collect();
    if actor_owner.len() > 1 {
        return Err(syn::Error::new_spanned(
            &actor_owner[1].ident,
            "a resource may declare at most one #[rush(actor)] owner field",
        ));
    }
    if let Some(owner) = actor_owner.first() {
        if owner.rel.is_some() {
            return Err(syn::Error::new_spanned(
                &owner.ident,
                "#[rush(actor)] goes on the scalar owner column (e.g. `author_id: i64`), \
                 not on a relation field",
            ));
        }
        if owner.is_key {
            return Err(syn::Error::new_spanned(
                &owner.ident,
                "#[rush(actor)] cannot go on the #[key] field — the owner is a separate column \
                 the server stamps from the actor; the key is excluded from writable columns, \
                 so the stamp would be silently dropped",
            ));
        }
        if owner.private {
            return Err(syn::Error::new_spanned(
                &owner.ident,
                "#[rush(actor)] and #[rush(private)] are mutually exclusive: the owner column is \
                 excluded from input but *kept* in serialized output, whereas `private` hides it \
                 from output — combining them would silently drop the owner from responses",
            ));
        }
    }
    // `#[rush(parent)]`: the `Resource::RUSH_PARENT` link (the field, the parent's name and a
    // loader typed on the parent model), and a compile-time check that the foreign key is the
    // parent's key type (spanned at the field's type).
    let parent_model = match &parent_target {
        Some((_, target)) => quote! { <#target as #orm::Resource>::rush_model_id },
        None => quote! { || ::std::option::Option::None },
    };
    let (parent_const, parent_assert) = match &parent_target {
        Some((f, target)) => {
            let name = &f.name;
            let ident = &f.ident;
            let fk_ty = &f.ty;
            let parent_name = relation_target(&f.ty).unwrap_or_default();
            let parent_name = relation_target(target).unwrap_or(parent_name);
            let assert = quote_spanned! { f.ty.span() =>
                const _: () = {
                    fn __rush_parent_key_matches<P: #orm::Resource<Id = #fk_ty>>() {}
                    fn __rush_parent_key_check() { __rush_parent_key_matches::<#target>() }
                };
            };
            // A pair identifies a row only when the matching parent is fixed.
            let lookups = queryable_fields
                .iter()
                .filter(|col| {
                    !col.actor
                        && col.read_if.is_none()
                        && col.name != *name
                        && struct_has_unique(&input.attrs, &[name, &col.name])
                })
                .map(|col| &col.name);
            let konst = quote! {
                fn rush_workspace_parent() -> ::std::option::Option<&'static str> {
                    <#target as #orm::Resource>::RUSH_WORKSPACE.then(#orm::changes::table_key::<#target>)
                }
                const RUSH_PARENT_UNIQUE: &'static [&'static str] = &[#(#lookups),*];
                const RUSH_PARENT: ::std::option::Option<#orm::ParentLink> =
                    ::std::option::Option::Some(#orm::ParentLink {
                        field: #name,
                        parent: #parent_name,
                        load: #orm::load_parent::<#target>,
                        load_at: #orm::load_parent_at::<#target>,
                        load_in_tx: #orm::load_parent_in_tx_at::<#target>,
                        parent_type: ::std::any::TypeId::of::<#target>,
                        readable: #orm::readable_by::<#target>,
                        parent_gated: <#target as #orm::Resource>::rush_data_layer_gates_reads,
                        parent_reads_all: <#target as #orm::Resource>::rush_reads_all,
                    });

                fn rush_parent_key(&self) -> ::std::option::Option<#orm::Value> {
                    ::std::option::Option::Some(#orm::Value::from(
                        ::std::clone::Clone::clone(&self.#ident),
                    ))
                }
            };
            // The child knows its foreign key. Keep the parent policy inside the
            // subquery so across() never loads parent documents to collect ids.
            // This impl also checks the parent type of a parent-aware policy.
            let marker = quote! {
                #assert
                impl #orm::__ChildOf<#target> for #model {
                    fn parent_filter(app:&#orm::toasty::schema::app::Schema,filters:&[#orm::query::FilterNode])->#orm::Result<#orm::toasty::stmt::Expr<bool>>{
                        let mut parents=#orm::toasty::stmt::Query::<#orm::toasty::stmt::List<#target>>::all();
                        for node in filters {
                            parents=parents.filter(<#target as #orm::Resource>::rush_filter_expr(app,node)?);
                        }
                        ::std::result::Result::Ok(#model::fields().#ident().in_query(parents.select(<#target>::fields().id())))
                    }
                }
            };
            (konst, marker)
        }
        None => (quote! {}, quote! {}),
    };
    // Compile-time guard: the `#[key]` field's type must be a `RecordId` (`i64` or
    // `uuid::Uuid`). Spanned at the key's type, so e.g. `id: String` underlines the type
    // and shows the trait's on_unimplemented note.
    let key_assert = {
        let key = parsed.iter().find(|f| f.is_key).expect("key checked above");
        let key_ty = &key.ty;
        quote_spanned! { key.ty.span() =>
            const _: () = {
                fn __rush_assert_key<K: #orm::RecordId>() {}
                fn __rush_key_check() { __rush_assert_key::<#key_ty>() }
            };
        }
    };
    // Compile-time guard: the owner column must implement `RecordId` (`i64`, `uuid::Uuid`
    // or an app id type) — the repo stamps it from the actor's `AnyId` and the generated
    // ownership check compares in `AnyId` space. Spanned to the field so a wrong type
    // underlines the user's column with the trait's on_unimplemented note, rather than
    // surfacing as a cryptic error deep in the generated code. Keyed on the actual type, so
    // an alias is accepted (matching how the key check treats key types).
    let actor_assert = if let Some(owner) = actor_owner.first() {
        let owner_ty = &owner.ty;
        quote_spanned! { owner.ty.span() =>
            const _: () = {
                fn __rush_assert_owner<K: #orm::RecordId>() {}
                fn __rush_owner_check() { __rush_assert_owner::<#owner_ty>() }
            };
        }
    } else {
        quote! {}
    };
    let has_owner = !actor_owner.is_empty();
    let key_ident_for_policy = parsed
        .iter()
        .find(|f| f.is_key)
        .map(|f| f.ident.clone())
        .expect("key checked above");
    let actor_methods = if let Some(owner) = actor_owner.first() {
        let owner_name = &owner.name;
        let owner_ident = &owner.ident;
        let owner_ty = &owner.ty;
        quote! {
            fn owner_field() -> ::std::option::Option<&'static str> {
                ::std::option::Option::Some(#owner_name)
            }

            fn rush_owner_value(owner: #orm::AnyId) -> #orm::Result<#orm::Value> {
                #orm::owner_value::<#owner_ty>(owner)
            }

            fn rush_authorize(
                actor: &#orm::Actor,
                action: #orm::Action,
                record: ::std::option::Option<&Self>,
            ) -> #orm::Result<()> {
                match action {
                    // Anyone signed in may create (the owner gets stamped from the actor). An
                    // anonymous caller isn't *forbidden* — it's *unauthenticated*, so this is a
                    // 401 ("sign in"), not a 403 ("you may not"). Member-action denials below
                    // stay 403, which the repo then hides behind each method's "absent" signal
                    // (fetch → None, modify → 404, destroy → Ok(false)) so existence can't leak.
                    #orm::Action::Create => {
                        if actor.is_authenticated() {
                            ::std::result::Result::Ok(())
                        } else {
                            ::std::result::Result::Err(#orm::Error::unauthorized(
                                "must be signed in",
                            ))
                        }
                    }
                    // Listing is gated by row scoping (`rush_list_scoped`), not here.
                    #orm::Action::List => ::std::result::Result::Ok(()),
                    // Member actions: only the record's owner.
                    #orm::Action::Show
                    | #orm::Action::Update
                    | #orm::Action::Destroy
                    | #orm::Action::Custom(_) => match record {
                        ::std::option::Option::Some(r) => {
                            if actor.user_any_id()
                                == ::std::option::Option::Some(
                                    <#owner_ty as ::std::convert::Into<#orm::AnyId>>::into(
                                        r.#owner_ident,
                                    ),
                                )
                            {
                                ::std::result::Result::Ok(())
                            } else {
                                ::std::result::Result::Err(#orm::Error::forbidden("not the owner"))
                            }
                        }
                        ::std::option::Option::None => {
                            ::std::result::Result::Err(#orm::Error::forbidden("not permitted"))
                        }
                    },
                }
            }

            async fn rush_list_scoped(
                exec: &mut dyn #orm::toasty::Executor,
                owner: #orm::AnyId,
            ) -> #orm::Result<::std::vec::Vec<Self>> {
                let owner = #orm::owner_as::<#owner_ty>(owner)?;
                #model::filter(#model::fields().#owner_ident().eq(owner))
                    #sd_read_filter
                    .exec(exec)
                    .await
                    .map_err(#orm::map_toasty_err)
            }

            async fn rush_count_scoped(
                exec: &mut dyn #orm::toasty::Executor,
                owner: #orm::AnyId,
            ) -> #orm::Result<u64> {
                let owner = #orm::owner_as::<#owner_ty>(owner)?;
                #model::filter(#model::fields().#owner_ident().eq(owner))
                    #sd_read_filter
                    .count()
                    .exec(exec)
                    .await
                    .map_err(#orm::map_toasty_err)
            }
        }
    } else {
        quote! {}
    };

    // A version is always public, server-managed and available to every editor.
    let mut versions = parsed.iter().filter(|f| f.lock_version.is_some());
    let version = versions.next();
    if let Some(extra) = versions.next() {
        return Err(syn::Error::new(
            extra.ident.span(),
            "a resource may declare at most one #[rush(lock_version)] column",
        ));
    }
    let (version_method, version_create, version_update) = if let Some(f) = version {
        if f.is_key
            || f.auto
            || f.actor
            || f.private
            || f.unique
            || f.rel.is_some()
            || f.is_timestamp()
            || f.soft_delete.is_some()
            || f.skip.is_some()
            || f.readonly.is_some()
            || f.read_if.is_some()
            || f.default.is_some()
            || f.attachment.is_some()
            || f.decimal.is_some()
            || f.datetime.is_some()
            || parsed
                .iter()
                .any(|rel| rel.rel_fk.as_ref() == Some(&f.name))
            || !f.constraint_attrs().is_empty()
        {
            return Err(syn::Error::new(
                f.ident.span(),
                "#[rush(lock_version)] needs a dedicated, public, unconstrained i64 column",
            ));
        }
        let name = &f.name;
        let ident = &f.ident;
        (
            quote! {
                const RUSH_LOCK_VERSION: ::std::option::Option<&'static str> = ::std::option::Option::Some(#name);
                fn rush_lock_version(&self) -> ::std::option::Option<i64> {
                    ::std::option::Option::Some(self.#ident)
                }
            },
            quote!(.#ident(1i64)),
            quote!(.#ident(#orm::toasty::stmt::increment::<i64>())),
        )
    } else {
        (quote!(), quote!(), quote!())
    };

    // --- framework-managed timestamps (`#[rush(created_at)]`/`#[rush(updated_at)]`) ---
    // Stamped from the clock, never from input: `created_at` once on create, `updated_at`
    // on every create and update. Each must be a non-nullable `i64` (epoch seconds) — the
    // bridge calls `Model::created_at(i64)`, so a wrong type underlines the field with a
    // clear message instead of erroring deep in generated code. At most one of each.
    let created_fields: Vec<&Field> = parsed.iter().filter(|f| f.created_at.is_some()).collect();
    let updated_fields: Vec<&Field> = parsed.iter().filter(|f| f.updated_at.is_some()).collect();
    for (fields, which) in [
        (&created_fields, "created_at"),
        (&updated_fields, "updated_at"),
    ] {
        if fields.len() > 1 {
            return Err(syn::Error::new_spanned(
                &fields[1].ident,
                format!("a resource may declare at most one #[rush({which})] column"),
            ));
        }
    }
    let mut timestamp_asserts: Vec<TokenStream2> = Vec::new();
    for f in parsed.iter().filter(|f| f.is_timestamp()) {
        let span = f.created_at.or(f.updated_at).unwrap();
        if f.is_key || f.private || f.actor || f.skip.is_some() {
            return Err(syn::Error::new(
                span,
                "#[rush(created_at)]/#[rush(updated_at)] is a framework-managed timestamp \
                 column; it cannot also be #[key], #[rush(private)], #[rush(actor)], or \
                 #[rush(skip)]",
            ));
        }
        let ty = &f.ty;
        timestamp_asserts.push(quote_spanned! { span =>
            const _: () = {
                fn __rush_timestamp_must_be_i64(v: #ty) -> i64 { v }
            };
        });
    }
    // The stamping value, computed once per write so created_at == updated_at on insert.
    // Only emitted when there's a timestamp to set, so `__rush_now` is never unused.
    let ts_create_now = if created_fields.is_empty() && updated_fields.is_empty() {
        quote! {}
    } else {
        quote! { let __rush_now = #orm::current_timestamp(); }
    };
    let ts_update_now = if updated_fields.is_empty() {
        quote! {}
    } else {
        quote! { let __rush_now = #orm::current_timestamp(); }
    };
    // Create stamps both kinds; update stamps only `updated_at` (created_at is immutable).
    let ts_create_setters = created_fields.iter().chain(updated_fields.iter()).map(|f| {
        let ident = &f.ident;
        quote!(.#ident(__rush_now))
    });
    let ts_always_assigns = !updated_fields.is_empty();
    let ts_update_setters = updated_fields
        .iter()
        .map(|f| {
            let ident = &f.ident;
            quote!(update = update.#ident(__rush_now);)
        })
        .collect::<Vec<_>>();
    let created_at_field_method = if let Some(f) = created_fields.first() {
        let name = &f.name;
        quote! {
            fn created_at_field() -> ::std::option::Option<&'static str> {
                ::std::option::Option::Some(#name)
            }
        }
    } else {
        quote! {}
    };
    // Expose the updated_at column names so `Query::update_all` can stamp them on
    // bulk updates too (the bridges above only cover the per-row paths).
    let updated_at_fields_method = if updated_fields.is_empty() {
        quote! {}
    } else {
        let names = updated_fields.iter().map(|f| &f.name);
        quote! {
            fn updated_at_fields() -> &'static [&'static str] {
                &[#(#names),*]
            }
        }
    };

    // The columns that no changeset may set, with their class: read by the bulk-write
    // guard (`Query::update_all`), which has no bridge to refuse them.
    let managed_column_entries: Vec<TokenStream2> = parsed
        .iter()
        .filter_map(|f| {
            let name = &f.name;
            let class = if f.is_key {
                "primary key"
            } else if f.created_at.is_some() {
                "created_at"
            } else if f.updated_at.is_some() {
                "updated_at"
            } else if f.lock_version.is_some() {
                "lock_version"
            } else if f.soft_delete.is_some() {
                "soft_delete"
            } else if f.skip.is_some() {
                "skip"
            } else {
                return None;
            };
            Some(quote!((#name, #class)))
        })
        .collect();
    // `#[rush(default = ..)]` columns, with the literal padded to its `scale`. Every create path
    // fills them (`RawChangeset::finish_create`); `rush db diff` adds a column with them.
    let default_entries: Vec<TokenStream2> = parsed
        .iter()
        .filter_map(|f| {
            let (literal, _) = f.default.as_ref()?;
            let name = &f.name;
            let nullable = is_option_type(&f.ty);
            let lit = default_lit_tokens(&orm, f, literal);
            Some(quote! {
                #orm::ColumnDefault { field: #name, literal: #lit, nullable: #nullable }
            })
        })
        .collect();
    let defaults_method = if default_entries.is_empty() {
        quote! {}
    } else {
        quote! {
            fn rush_defaults() -> &'static [#orm::ColumnDefault] {
                &[#(#default_entries),*]
            }
        }
    };
    let managed_columns_method = quote! {
        #[doc(hidden)]
        fn rush_managed_columns() -> &'static [(&'static str, &'static str)] {
            &[#(#managed_column_entries),*]
        }
    };

    let model_str = model.to_string();
    let not_found = format!("{model_str} not found");

    // --- delete / purge / restore bodies (soft-delete aware) -----------------------
    // The hard delete (a real `DELETE`) — `rush_purge` always, and `rush_delete` for a
    // resource without a soft-delete column.
    let hard_delete_body = quote! {
        let existed = #model::filter_by_id(&id)
            .first()
            .exec(exec)
            .await
            .map_err(#orm::map_toasty_err)?
            .is_some();
        if existed {
            #model::filter_by_id(&id).delete().exec(exec).await.map_err(#orm::map_toasty_err)?;
        }
        ::std::result::Result::Ok(existed)
    };
    let (rush_delete_body, rush_restore_body, soft_delete_field_method) =
        if let Some(ident) = soft_delete_ident {
            let name = soft_delete_name.unwrap();
            // Soft delete: hide a *live* row by stamping the marker. A missing or
            // already-hidden row is a no-op (`Ok(false)`) — destroy stays idempotent.
            let delete = quote! {
                let live = #model::filter_by_id(&id)
                    #sd_read_filter
                    .first()
                    .exec(exec)
                    .await
                    .map_err(#orm::map_toasty_err)?
                    .is_some();
                if live {
                    let __rush_now = #orm::current_timestamp();
                    #model::filter_by_id(&id)
                        .update()#version_update
                        .#ident(::std::option::Option::Some(__rush_now))
                        .exec(exec)
                        .await
                        .map_err(#orm::map_toasty_err)?;
                }
                ::std::result::Result::Ok(live)
            };
            // Restore: clear the marker on a *hidden* row; a missing or live row is a
            // no-op (`Ok(false)`).
            let restore = quote! {
                let hidden = #model::filter_by_id(&id)
                    .filter(#model::fields().#ident().is_some())
                    .first()
                    .exec(exec)
                    .await
                    .map_err(#orm::map_toasty_err)?
                    .is_some();
                if hidden {
                    #model::filter_by_id(&id)
                        .update()#version_update
                        .#ident(::std::option::Option::None)
                        .exec(exec)
                        .await
                        .map_err(#orm::map_toasty_err)?;
                }
                ::std::result::Result::Ok(hidden)
            };
            let method = quote! {
                fn soft_delete_field() -> ::std::option::Option<&'static str> {
                    ::std::option::Option::Some(#name)
                }
            };
            (delete, restore, method)
        } else {
            // No soft-delete column: destroy hard-deletes, and restore is a loud error.
            let restore = quote! {
                ::std::result::Result::Err(#orm::Error::internal(::std::concat!(
                    "`", #model_str, "` is not a soft-delete resource — add a nullable \
                     `#[rush(soft_delete)] deleted_at: Option<i64>` column to enable \
                     restore (and soft `destroy`)"
                )))
            };
            (hard_delete_body.clone(), restore, quote! {})
        };

    // --- compile-time constraint/type compatibility ---------------------------
    // Each `#[rush(...)]` constraint asserts a marker trait *keyed on the field's
    // actual type* (so type aliases resolve correctly), spanned to the attribute. The
    // traits carry `#[diagnostic::on_unimplemented]` messages, so e.g. `min = 3` on a
    // `String` reports "`min`/`max` is a numeric range constraint … use
    // `min_length`/`max_length` instead" — at the attribute, at compile time — instead of
    // rejecting every submit at runtime with "is not a valid integer".
    let mut constraint_asserts: Vec<TokenStream2> = Vec::new();
    for f in &parsed {
        let ty = &f.ty;
        let numeric_span = f
            .min
            .map(|(_, s)| s)
            .or(f.max.map(|(_, s)| s))
            .or(f.min_dec.as_ref().map(|(_, s)| *s))
            .or(f.max_dec.as_ref().map(|(_, s)| *s));
        if let Some(span) = numeric_span {
            constraint_asserts.push(quote_spanned! { span =>
                const _: () = {
                    fn __rush_assert_numeric_constraint<T: #orm::NumericConstraint>() {}
                    fn __rush_check() { __rush_assert_numeric_constraint::<#ty>(); }
                };
            });
        }
        for span in [
            f.min_len.map(|(_, s)| s),
            f.max_len.map(|(_, s)| s),
            f.email,
            f.url,
            f.textarea,
            f.one_of.as_ref().map(|(_, s)| *s),
        ]
        .into_iter()
        .flatten()
        {
            constraint_asserts.push(quote_spanned! { span =>
                const _: () = {
                    fn __rush_assert_text_constraint<T: #orm::TextConstraint>() {}
                    fn __rush_check() { __rush_assert_text_constraint::<#ty>(); }
                };
            });
        }
        if let Some(span) = f.required {
            constraint_asserts.push(quote_spanned! { span =>
                const _: () = {
                    fn __rush_assert_required_constraint<T: #orm::RequiredConstraint>() {}
                    fn __rush_check() { __rush_assert_required_constraint::<#ty>(); }
                };
            });
        }
        // `#[rush(skip)]` on a column the INSERT can't omit (not `Option`, not
        // `#[auto]`) would make every plain `create` fail at the database — reject it
        // here, where the field type and the fix are both visible.
        if let Some(span) = f.skip
            && !f.is_key
            && !f.auto
        {
            constraint_asserts.push(quote_spanned! { span =>
                const _: () = {
                    fn __rush_assert_skippable<T: #orm::SkippableField>() {}
                    fn __rush_check() { __rush_assert_skippable::<#ty>(); }
                };
            });
        }
    }

    // --- typed field handles (FieldRef consts) --------------------------------
    // One `pub const` per scalar column — `Post::TITLE`, `Post::PUBLISHED`, … — typed
    // as `FieldRef<Model, FieldType, Class>` (`class_of` below). These feed `repo.query()` filters/ordering,
    // `Changeset` methods, `repo.find_by`, and (via `&`) `ValidationErrors::get`.
    // Generated for *every* scalar column (key, private, actor, and `skip` included):
    // server-side code legitimately names all of them.
    let scalar_fields: Vec<&Field> = parsed.iter().filter(|f| f.rel.is_none()).collect();
    let scalar_names: Vec<&String> = scalar_fields.iter().map(|f| &f.name).collect();
    // The cursor of a streamed export (ADR 0034): a public scalar column's value, by name,
    // and which of them are nullable (an `Option`).
    let column_value_arms: Vec<TokenStream2> = scalar_fields
        .iter()
        .filter(|f| !f.private)
        .map(|f| {
            let name = &f.name;
            let ident = &f.ident;
            quote! {
                #name => ::std::option::Option::Some(
                    #orm::Value::from(::std::clone::Clone::clone(&self.#ident)),
                ),
            }
        })
        .collect();
    let nullable_names: Vec<&String> = scalar_fields
        .iter()
        .filter(|f| is_option_type(&f.ty))
        .map(|f| &f.name)
        .collect();
    let column_value_methods = quote! {
        fn rush_column_value(&self, __field: &str) -> ::std::option::Option<#orm::Value> {
            match __field {
                #(#column_value_arms)*
                _ => ::std::option::Option::None,
            }
        }

        fn rush_nullable_columns() -> &'static [&'static str] {
            &[#(#nullable_names),*]
        }
    };
    let key_names: Vec<&String> = parsed
        .iter()
        .filter(|f| f.is_key && f.rel.is_none())
        .map(|f| &f.name)
        .collect();
    // The writability class of each scalar column (ADR 0006, W3). Computed from the flags
    // directly, not from `public_fields`: a const assert below checks that the `Writable`
    // handles are exactly the `__RUSH_WRITABLE` names, so the class and the runtime lists
    // cannot drift.
    //   Managed:   the key, `skip`, and the lifecycle columns (the bridges never set them);
    //   ServerSet: `readonly` (`parent` implies it), `private`, `actor`, attachment;
    //   Writable:  every other column.
    let class_of = |f: &Field| -> &'static str {
        if f.is_key || f.skip.is_some() || f.is_managed() {
            "Managed"
        } else if f.private || f.actor || f.attachment.is_some() || f.readonly.is_some() {
            "ServerSet"
        } else {
            "Writable"
        }
    };
    let field_consts = scalar_fields.iter().map(|f| {
        let name = &f.name;
        let ty = &f.ty;
        let const_ident = Ident::new(&f.name.to_uppercase(), f.ident.span());
        let class = class_of(f);
        let mut doc = format!(
            "Typed `FieldRef` handle for the `{name}` column. Use it to build \
             `repo.query()` filters (`{model_str}::{const_name}.eq(…)`), in `Changeset` \
             methods, in `repo.find_by`, and — via `&` — in `ValidationErrors::get`.",
            const_name = f.name.to_uppercase(),
        );
        match class {
            "ServerSet" => doc.push_str(
                "\n\nWriting class `ServerSet`: `Changeset::put` sets this column and \
                 `cast` never copies it from client input.",
            ),
            "Managed" => doc.push_str(
                "\n\nWriting class `Managed`: the framework writes this column, so no \
                 changeset sets it. Reads, filters, ordering and errors accept it.",
            ),
            _ => {}
        }
        // A `Writable` handle omits the class, so its type (and rustdoc) stay two-argument.
        let handle_ty = match class {
            "ServerSet" => quote! { #orm::FieldRef<#model, #ty, #orm::ServerSet> },
            "Managed" => quote! { #orm::FieldRef<#model, #ty, #orm::Managed> },
            _ => quote! { #orm::FieldRef<#model, #ty> },
        };
        quote! {
            #[doc = #doc]
            pub const #const_ident: #handle_ty = #orm::FieldRef::new(#name);
        }
    });
    // Both directions of the W3 invariant, at compile time: a `Writable` handle is in
    // `__RUSH_WRITABLE`, and every `__RUSH_WRITABLE` name is a `Writable` handle.
    let writable_assert_in = scalar_fields
        .iter()
        .filter(|f| class_of(f) == "Writable")
        .map(|f| {
            let name = &f.name;
            quote! {
                assert!(
                    #orm::has_action(<#model>::__RUSH_WRITABLE, #name),
                    "a `Writable` handle is missing from `__RUSH_WRITABLE`"
                );
            }
        });
    let writable_assert_out = public_fields.iter().map(|f| {
        let const_ident = Ident::new(&f.name.to_uppercase(), f.ident.span());
        quote! {
            __rush_assert_writable(<#model>::#const_ident);
        }
    });

    let all_const_names: Vec<String> = parsed.iter().map(|f| f.name.to_uppercase()).collect();
    let relation_names: Vec<&String> = parsed
        .iter()
        .filter(|f| f.rel.is_some())
        .map(|f| &f.name)
        .collect();

    // --- typed relation handles (RelationRef consts) ---------------------------
    // One `pub const` per Toasty relation field — `Post::COMMENTS: RelationRef<Post,
    // Comment, ManyRel>`, `Comment::POST: RelationRef<Comment, Post, OneRel>` —
    // feeding the typed `.preload(...)` on `repo.query()` and (for `has_many`
    // handles, whose `ManyRel` kind is what carries the methods) the relation
    // predicates `.any(...)`/`.none(...)`. The target type is the relation field's
    // written type unwrapped from `Deferred<…>`/`Vec<…>`/`Option<…>`.
    let relation_consts = parsed
        .iter()
        .filter(|f| f.rel.is_some())
        .map(|f| {
            let name = &f.name;
            let target = relation_target_type(&f.ty).ok_or_else(|| {
                syn::Error::new_spanned(&f.ident, "could not read the related model type")
            })?;
            let const_ident = Ident::new(&f.name.to_uppercase(), f.ident.span());
            if let Some((join, _)) = &f.join {
                let column = |model: &str| {
                    quote::format_ident!("{}_ID", input_enum::snake_case(model).to_uppercase())
                };
                let from = column(&model_str);
                let to = column(&relation_target(&f.ty).unwrap());
                return Ok(quote! {
                    /// Preload, filter or edit the links to the opposite endpoint.
                    pub const #const_ident: #orm::ManyToManyRef<#model, #target, #join> =
                        #orm::ManyToManyRef::<#model, #target, #join>::new(#name, #join::#from, #join::#to);
                });
            }
            let many = matches!(f.rel, Some(RelTag::HasMany));
            let kind = if many {
                quote!(#orm::ManyRel)
            } else {
                quote!(#orm::OneRel)
            };
            let doc = if many {
                format!(
                    "Typed `RelationRef` handle for the `{name}` relation. Use it to \
                     eager-load the relation in a query \
                     (`repo.query::<{model_str}>().preload({model_str}::{const_name})`) \
                     or to filter by the children with the relation predicates \
                     (`{model_str}::{const_name}.any(…)` / `.none(…)`).",
                    const_name = f.name.to_uppercase(),
                )
            } else {
                format!(
                    "Typed `RelationRef` handle for the `{name}` relation. Use it to \
                     eager-load the relation in a query: \
                     `repo.query::<{model_str}>().preload({model_str}::{const_name})`.",
                    const_name = f.name.to_uppercase(),
                )
            };
            Ok(quote! {
                #[doc = #doc]
                pub const #const_ident: #orm::RelationRef<#model, #target, #kind> =
                    #orm::RelationRef::new(#name).with_target_actor_checks(
                        || {
                            use #orm::rel_probe::{Aware as _, Unaware as _};
                            (&#orm::rel_probe::Probe::<#target>::new()).rel_actor_aware()
                        },
                        || {
                            use #orm::rel_probe::{Aware as _, Unaware as _};
                            (&#orm::rel_probe::Probe::<#target>::new()).rel_exposes_actor()
                        },
                    );
            })
        })
        .collect::<syn::Result<Vec<TokenStream2>>>()?;

    // --- eager-relation exposure -------------------------------------------------
    // A relation field that is NOT written `Deferred<…>` is loaded by every query of this
    // model, so an actor-aware model reachable through one (transitively) would bypass
    // owner scoping on `ActorRepo` reads. `eager_actor_exposure` names the first such field
    // path; `ActorRepo` refuses the read. (toasty rejects an eager cycle when the repo
    // connects; until then the walk through the targets' own `eager_actor_exposure` is
    // bounded by `rel_probe::MAX_EAGER_DEPTH` and reports a cycle as an exposure.)
    let eager_probes = parsed
        .iter()
        .filter(|f| f.rel.is_some() && !is_deferred_relation(&f.ty))
        .filter_map(|f| {
            let name = &f.name;
            let target = relation_target_type(&f.ty)?;
            Some(quote! {
                if let ::std::option::Option::Some(path) =
                    (&#orm::rel_probe::Probe::<#target>::new()).rel_eager_exposure(#name)
                {
                    return ::std::option::Option::Some(path);
                }
            })
        })
        .collect::<Vec<_>>();
    // `is_deferred_relation` reads the *written* name (`Deferred`/`HasMany`/`BelongsTo`/
    // `HasOne`), so a user's own `type HasMany<T> = Vec<T>` (or a struct of that name) would
    // be skipped above while Toasty loads it eagerly: an owner-scoping bypass. Fail closed:
    // every field classified deferred by name must really be `toasty::Deferred<…>`, or the
    // build stops on the field's own type.
    let deferred_asserts = parsed
        .iter()
        .filter(|f| f.rel.is_some() && is_deferred_relation(&f.ty))
        .map(|f| {
            let ty = &f.ty;
            quote_spanned! { ty.span() =>
                const _: fn() = || {
                    fn __rush_relation_named_deferred_must_be_deferred<
                        T: ?::std::marker::Sized + #orm::rel_probe::IsDeferred,
                    >() {}
                    __rush_relation_named_deferred_must_be_deferred::<#ty>();
                };
            }
        })
        .collect::<Vec<_>>();
    let eager_exposure_method = if eager_probes.is_empty() {
        quote! {}
    } else {
        quote! {
            fn eager_actor_exposure() -> ::std::option::Option<::std::string::String> {
                use #orm::rel_probe::{Aware as _, Unaware as _};
                #(#eager_probes)*
                ::std::option::Option::None
            }
        }
    };

    // --- writable-key guard for the bridges -----------------------------------
    // Everything `rush_create`/`rush_update` would *silently drop* is instead a loud
    // internal error: keys reach `changes` from `cast` (already allowlisted) or from
    // `Changeset::put` — so an unknown key is a server-side typo, not client input.
    let writable_names: Vec<&String> = bridge_fields.iter().map(|f| &f.name).collect();
    let writable_guard = quote! {
        #orm::ensure_writable_fields(
            changes,
            &[#(#writable_names),*],
            <Self as #orm::Resource>::rush_managed_columns(),
            #model_str,
        )?;
    };

    // --- query bridge (`repo.query::<Model>()`) -------------------------------
    // A match arm per scalar column translating a type-erased FilterSpec into Toasty's
    // typed `Expr<bool>` via the model's generated `fields()` paths. Text columns
    // (`String` / `Option<String>`, judged from the written type) additionally accept
    // `LIKE`. The `_` arm is unreachable through the derived FieldRef consts; it
    // guards hand-built `FieldRef::new("typo")`.
    let filter_arms: Vec<TokenStream2> = scalar_fields
        .iter()
        .filter(|f| !is_document(&f.ty))
        .map(|f| {
            let name = &f.name;
            let ident = &f.ident;
            let helper = if is_text_type(&f.ty) {
                quote!(#orm::query::text_filter_expr)
            } else {
                quote!(#orm::query::cmp_filter_expr)
            };
            quote! {
                #name => #helper(
                    #model::fields().#ident(),
                    __spec.op,
                    &__spec.value,
                    #name,
                    #model_str,
                ),
            }
        })
        .collect();
    // IS NULL / IS NOT NULL: only nullable (`Option`-written) columns get a real arm —
    // Toasty's `is_none()/is_some()` exist only on `Option` paths. A non-nullable
    // column reports an explicit error (unreachable through the typed FieldRef ops,
    // which define `is_null` on `Option`-typed handles only; this guards hand-built
    // refs and `Option` hidden behind a type alias).
    let null_arms: Vec<TokenStream2> = scalar_fields
        .iter()
        .map(|f| {
            let name = &f.name;
            let ident = &f.ident;
            if is_option_type(&f.ty) {
                quote! {
                    #name => ::std::result::Result::Ok(if *__not {
                        #model::fields().#ident().is_some()
                    } else {
                        #model::fields().#ident().is_none()
                    }),
                }
            } else {
                quote! {
                    #name => ::std::result::Result::Err(
                        #orm::query::not_nullable::<Self>(#name),
                    ),
                }
            }
        })
        .collect();
    // IN lists: every scalar column. Values are converted to the column's Rust type;
    // an empty list matches nothing (Toasty defines `in_list(x, [])` as false).
    let in_arms: Vec<TokenStream2> = scalar_fields
        .iter()
        .filter(|f| !is_document(&f.ty))
        .map(|f| {
            let name = &f.name;
            let ident = &f.ident;
            quote! {
                #name => #orm::query::in_filter_expr(
                    #model::fields().#ident(),
                    __values,
                    #name,
                    #model_str,
                )
                .map(|__e| if *__not { __e.not() } else { __e }),
            }
        })
        .collect();
    // Relation predicates: one arm per collection, including paths through joins. Translate
    // `FilterNode::Rel` into Toasty's typed subquery exprs — `.any(child)` becomes
    // `Path::any` (an `IN (SELECT fk …)`), `.none(child)` its negation. The child
    // subtree is translated by the *child model's own* `rush_filter_expr` (which is
    // why the method lives on the `Resource` trait), so predicates nest. For `none`
    // over a *nullable* FK, the bridge ANDs in the `fk IS NOT NULL` guard resolved
    // from Toasty's runtime schema — without it, one orphaned child row matching the
    // filter would make SQL's `NOT IN` return NULL for every parent (silently empty
    // results). The typed `RelationRef` kinds make
    // `.any()` on a `belongs_to` a compile error, and the fallthrough guards
    // hand-built specs.
    let rel_arms: Vec<TokenStream2> = parsed
        .iter()
        .filter(|f| matches!(f.rel, Some(RelTag::HasMany)))
        .map(|f| {
            let name = &f.name;
            let ident = &f.ident;
            let target = relation_target_type(&f.ty).ok_or_else(|| {
                syn::Error::new_spanned(&f.ident, "could not read the related model type")
            })?;
            if f.join.is_some() {
                // Both join columns are non-null, checked by ManyToManyRef::new.
                return Ok(quote! {
                    #name => {
                        let child = <#target as #orm::Resource>::rush_filter_expr(__app, __child_node)?;
                        let any = #model::fields().#ident().any(child);
                        ::std::result::Result::Ok(match __mode {
                            #orm::query::RelMode::Any => any,
                            #orm::query::RelMode::None => any.not(),
                        })
                    }
                });
            }
            Ok(quote! {
                #name => {
                    let mut __child =
                        <#target as #orm::Resource>::rush_filter_expr(__app, __child_node)?;
                    match __mode {
                        #orm::query::RelMode::Any => ::std::result::Result::Ok(
                            #model::fields().#ident().any(__child),
                        ),
                        #orm::query::RelMode::None => {
                            for __guard in #orm::query::nullable_fk_guards::<Self, #target>(
                                __app, #name,
                            )? {
                                __child = __child.and(__guard);
                            }
                            ::std::result::Result::Ok(
                                #model::fields().#ident().any(__child).not(),
                            )
                        }
                    }
                }
            })
        })
        .collect::<syn::Result<Vec<TokenStream2>>>()?;
    // A relation predicate's child tree: the child model says whether it compares a `Decimal`.
    let rel_check_arms: Vec<TokenStream2> = parsed
        .iter()
        .filter(|f| matches!(f.rel, Some(RelTag::HasMany)))
        .filter_map(|f| {
            let name = &f.name;
            let target = relation_target_type(&f.ty)?;
            Some(quote! {
                #name => <#target as #orm::Resource>::rush_decimal_filter(__child),
            })
        })
        .collect();
    // Preloads: a match arm per declared relation, mapping the relation's field name
    // to Toasty's `.include(path)` — the eager load happens inside the same query
    // execution, so iterating the parents never issues one query per row. The `_` arm
    // guards hand-built `RelationRef::new("typo")`.
    let preload_arms: Vec<TokenStream2> = parsed
        .iter()
        .filter(|f| f.rel.is_some())
        .map(|f| {
            let name = &f.name;
            let ident = &f.ident;
            quote! {
                #name => {
                    __q = __q.include(#model::fields().#ident());
                }
            }
        })
        .collect();
    let order_arms: Vec<TokenStream2> = scalar_fields
        .iter()
        .filter(|f| !is_document(&f.ty))
        .map(|f| {
            let name = &f.name;
            let ident = &f.ident;
            quote! {
                #name => {
                    __q = __q.order_by(match __dir {
                        #orm::query::SortDir::Asc => #model::fields().#ident().asc(),
                        #orm::query::SortDir::Desc => #model::fields().#ident().desc(),
                    });
                }
            }
        })
        .collect();
    // The filter loop is shared between `rush_query` and `rush_query_count`.
    // (`Model::all()` is Toasty's generated per-model query struct, whose chaining
    // methods — `filter`, `order_by`, `limit`, `offset`, `include` — consume and
    // return self.) Each top-level node is one (possibly nested) filter tree, walked
    // by the generated `rush_filter_expr` trait bridge; the trees are AND-combined.
    // The executor's schema Arc is cloned up front (relation predicates resolve
    // their FK linkage from it); no filters, no clone.
    let apply_filters = quote! {
        if !spec.filters.is_empty() {
            let __schema = #orm::toasty::Executor::schema(exec).clone();
            for __node in &spec.filters {
                __q = __q.filter(
                    <Self as #orm::Resource>::rush_filter_expr(&__schema.app, __node)?,
                );
            }
        }
    };

    // --- attachment metadata (`#[rush(attachment)]`) -------------------------------
    // Overrides the `Resource` trait's defaulted `attachment_fields`/`attachment_key`
    // so upload helpers, the generator, and controllers can discover storage-key
    // columns at runtime without hand-written bookkeeping.
    let attachment_fields: Vec<&Field> = parsed.iter().filter(|f| f.attachment.is_some()).collect();
    let attachment_methods = if attachment_fields.is_empty() {
        quote! {}
    } else {
        let names = attachment_fields.iter().map(|f| &f.name);
        let key_arms = attachment_fields.iter().map(|f| {
            let name = &f.name;
            let ident = &f.ident;
            quote!(#name => self.#ident.as_deref())
        });
        quote! {
            fn attachment_fields() -> &'static [&'static str] {
                &[#(#names),*]
            }
            fn attachment_key(&self, field: &str) -> ::std::option::Option<&str> {
                match field {
                    #(#key_arms,)*
                    _ => ::std::option::Option::None,
                }
            }
        }
    };

    let key_ty = &parsed
        .iter()
        .find(|f| f.is_key)
        .expect("key checked above")
        .ty;

    let struct_desc = describe::with_description(struct_doc.as_deref());
    let no_names: [&String; 0] = [];
    // `#[rush(operations(..))]`: a CRUD operation that is not listed stays in the schema but no
    // edge projects it (`ActionSpec::not_exposed`).
    let hide = |name: &str| -> TokenStream2 {
        match &exposed_operations {
            Some(listed) if !listed.iter().any(|l| l == name) => quote!(.not_exposed()),
            _ => quote!(),
        }
    };
    let (hide_create, hide_list, hide_show, hide_update, hide_destroy) = (
        hide("create"),
        hide("list"),
        hide("show"),
        hide("update"),
        hide("destroy"),
    );
    let mut update_names = perm_names.clone();
    if let Some(f) = version {
        update_names.push(&f.name);
    }
    let builtin_action_specs: Vec<TokenStream2> = [
        describe::action_spec(
            &orm,
            "create",
            quote!(Create),
            &perm_names,
            false,
            quote!(Record),
            true,
        ),
        describe::action_spec(
            &orm,
            "list",
            quote!(Read),
            &no_names,
            false,
            quote!(Collection),
            false,
        ),
        describe::action_spec(
            &orm,
            "show",
            quote!(Read),
            &no_names,
            true,
            quote!(Record),
            false,
        ),
        describe::action_spec(
            &orm,
            "update",
            quote!(Update),
            &update_names,
            true,
            quote!(Record),
            true,
        ),
        describe::action_spec(
            &orm,
            "destroy",
            quote!(Destroy),
            &no_names,
            true,
            quote!(Unit),
            true,
        ),
    ]
    .into_iter()
    .zip([hide_create, hide_list, hide_show, hide_update, hide_destroy])
    .map(|(spec, hidden)| quote!(#spec #hidden))
    .collect();

    Ok(quote! {
        impl #orm::Resource for #model {
            type Id = #key_ty;

            fn output_fields() -> &'static [#orm::OutputFieldSpec] {
                // A `const` item: `const fn` constructor calls are not promoted to `'static`
                // inside a `&[..]` returned directly.
                const __RUSH_OUTPUT: &[#orm::OutputFieldSpec] = &[#(#output_specs),*];
                __RUSH_OUTPUT
            }

            fn permitted() -> &'static [&'static str] {
                &[#(#perm_names),*]
            }

            fn associations() -> &'static [#orm::Association<Self>] {
                &[#(#association_specs),*]
            }

            fn resource_schema() -> &'static #orm::ResourceSchema {
                // A `const` item (not a `&Struct { .. }` literal) so the `const fn`
                // constructors still yield a `'static` reference.
                const __RUSH_SCHEMA: &#orm::ResourceSchema = &#orm::ResourceSchema::new(#model_str)
                    .with_fields(&[#(#field_specs),*])
                    .with_lock_version(<#model as #orm::Resource>::RUSH_LOCK_VERSION)
                    .with_queryable_fields(&[#(#queryable_field_specs),*])
                    .with_relationships(&[#(#relationship_specs),*])
                    .with_identities(&[#(#identity_specs),*])
                    .with_actions(&[
                        #(#builtin_action_specs,)*
                    ])
                    .with_private(&[#(#private_names),*])
                    .with_nullable_inputs(&[#(#nullable_inputs),*])
                    #struct_desc
                    #struct_title_tokens
                    .with_read_rules(&[#(#read_rule_entries),*])
                    .with_display(&[#(#display_entries),*]);
                // The typed actions (`#[onrush::actions]`) are read through the autoref
                // probe, which is not `const`: a resource that has some builds its full
                // schema once, on first use.
                use #orm::typed::{ViaNone as _, ViaTyped as _};
                let __typed = (&#orm::typed::Probe::<#model>::new()).typed_specs();
                if __typed.is_empty() {
                    return __RUSH_SCHEMA;
                }
                static __RUSH_FULL: ::std::sync::OnceLock<#orm::ResourceSchema> =
                    ::std::sync::OnceLock::new();
                __RUSH_FULL.get_or_init(|| {
                    let mut __all = __RUSH_SCHEMA.actions.to_vec();
                    __all.extend_from_slice(__typed);
                    (*__RUSH_SCHEMA).with_actions(::std::boxed::Box::leak(__all.into_boxed_slice()))
                })
            }

            fn changeset(
                params: &::std::collections::BTreeMap<::std::string::String, ::std::string::String>,
            ) -> #orm::Changeset<Self> {
                // Typed consts keep the slices' element type concrete even when a
                // list is empty (`cast`/`validate_required` take `&[impl AsRef<str>]`).
                // Per-field rules only: the struct-level `#[rush(validate = …)]` hook
                // runs once, at the repo write path (`Resource::RUSH_VALIDATE`).
                const __RUSH_PERMITTED: &[&str] = &[#(#perm_names),*];
                const __RUSH_REQUIRED: &[&str] = &[#(#req_names),*];
                #orm::Changeset::from_raw(#orm::RawChangeset::new()
                    .cast(params, __RUSH_PERMITTED)
                    // Required runs on the raw text (so a blank required field is
                    // "can't be blank", not a cast artifact), then the typed casts,
                    // then the declared constraints.
                    .validate_required(__RUSH_REQUIRED)
                    #(#type_casts)*
                    #(#scale_validations)*
                    #(#len_validations)*
                    #(#num_validations)*
                    #(#text_validations)*)
            }

            fn rush_required() -> &'static [&'static str] {
                const __RUSH_REQUIRED: &[&str] = &[#(#req_names),*];
                __RUSH_REQUIRED
            }

            fn rush_validate_fields(__cs: #orm::RawChangeset) -> #orm::RawChangeset {
                __cs
                    #(#scale_validations_all)*
                    #(#len_validations)*
                    #(#num_validations)*
                    #(#text_validations)*
            }

            #validate_method

            #parent_const

            #references_const

            #actor_methods

            // Actor-aware: an `#[rush(actor)]` owner column, or declared `#[policy]` fns
            // (`#[onrush::actions]`, found through an autoref probe: no flag to forget).
            fn rush_actor_aware() -> bool {
                #has_owner || <Self as #orm::Resource>::rush_policies().is_some()
            }

            fn rush_sign_in_required() -> bool {
                #sign_in_required
            }

            const RUSH_AUDITED: bool = #audited;
            #history_method
            const RUSH_WORKSPACE: bool = #workspace;

            fn rush_policies() -> ::std::option::Option<&'static #orm::PolicySet<Self>> {
                use #orm::policy_probe::{NoPolicies as _, ViaPolicies as _};
                (&#orm::typed::Probe::<#model>::new()).policy_set()
            }

            fn rush_invariants() -> ::std::option::Option<&'static #orm::InvariantSet<Self>> {
                use #orm::invariant_probe::{NoInvariants as _, ViaInvariants as _};
                (&#orm::typed::Probe::<#model>::new()).invariant_set()
            }

            fn rush_key(&self) -> ::std::option::Option<Self::Id> {
                ::std::option::Option::Some(::std::clone::Clone::clone(&self.#key_ident_for_policy))
            }

            #eager_exposure_method

            #soft_delete_field_method

            #label_field_method

            #label_fn_method

            #picker_label_fn_method

            fn primary_key_fields() -> &'static [&'static str] {
                &[#(#key_names),*]
            }

            #updated_at_fields_method
            #version_method

            #managed_columns_method

            #defaults_method

            #created_at_field_method

            #sequence_method

            #column_value_methods

            #attachment_methods

            async fn rush_create(
                exec: &mut dyn #orm::toasty::Executor,
                changes: &#orm::Changes,
            ) -> #orm::Result<Self> {
                #writable_guard
                #(#private_required_guards)*
                #ts_create_now
                let mut builder = #model::create()
                    #(#create_setters)*
                    #(#readonly_create_setters)*
                    #(#ts_create_setters)*
                    #version_create;
                #(#private_create_setters)*
                #(#attachment_create_setters)*
                builder.exec(exec).await.map_err(#orm::map_toasty_err)
            }

            async fn rush_get(
                exec: &mut dyn #orm::toasty::Executor,
                id: Self::Id,
            ) -> #orm::Result<::std::option::Option<Self>> {
                #model::filter_by_id(&id)#sd_read_filter.first().exec(exec).await.map_err(#orm::map_toasty_err)
            }

            async fn rush_get_trashed(
                exec: &mut dyn #orm::toasty::Executor,
                id: Self::Id,
            ) -> #orm::Result<::std::option::Option<Self>> {
                #model::filter_by_id(&id).first().exec(exec).await.map_err(#orm::map_toasty_err)
            }

            async fn rush_list(
                exec: &mut dyn #orm::toasty::Executor,
            ) -> #orm::Result<::std::vec::Vec<Self>> {
                #model::all()#sd_read_filter.exec(exec).await.map_err(#orm::map_toasty_err)
            }

            async fn rush_update(
                exec: &mut dyn #orm::toasty::Executor,
                id: Self::Id,
                changes: &#orm::Changes,
            ) -> #orm::Result<Self> {
                #writable_guard
                if #model::filter_by_id(&id)#sd_read_filter
                    .first()
                    .exec(exec)
                    .await
                    .map_err(#orm::map_toasty_err)?
                    .is_none()
                {
                    return ::std::result::Result::Err(#orm::Error::not_found(#not_found));
                }
                #ts_update_now
                let mut update = #model::filter_by_id(&id)#sd_read_filter.update()#version_update;
                // `updated_at` always assigns something; otherwise every change may have
                // been a skipped blank (see `update_setters`), and Toasty asserts on an
                // UPDATE with no assignments — then there is nothing to write.
                #[allow(unused_mut)]
                let mut fired = #ts_always_assigns;
                #(#update_setters)*
                #(#ts_update_setters)*
                if fired {
                    update.exec(exec).await.map_err(#orm::map_toasty_err)?;
                }
                #model::filter_by_id(&id)#sd_read_filter
                    .first()
                    .exec(exec)
                    .await
                    .map_err(#orm::map_toasty_err)?
                    .ok_or_else(|| #orm::Error::not_found(#not_found))
            }

            async fn rush_update_trashed(
                exec: &mut dyn #orm::toasty::Executor,
                id: Self::Id,
                changes: &#orm::Changes,
            ) -> #orm::Result<Self> {
                #writable_guard
                if #model::filter_by_id(&id)
                    .first()
                    .exec(exec)
                    .await
                    .map_err(#orm::map_toasty_err)?
                    .is_none()
                {
                    return ::std::result::Result::Err(#orm::Error::not_found(#not_found));
                }
                #ts_update_now
                let mut update = #model::filter_by_id(&id).update()#version_update;
                // `updated_at` always assigns something; otherwise every change may have
                // been a skipped blank (see `update_setters`), and Toasty asserts on an
                // UPDATE with no assignments — then there is nothing to write.
                #[allow(unused_mut)]
                let mut fired = #ts_always_assigns;
                #(#update_setters)*
                #(#ts_update_setters)*
                if fired {
                    update.exec(exec).await.map_err(#orm::map_toasty_err)?;
                }
                #model::filter_by_id(&id)
                    .first()
                    .exec(exec)
                    .await
                    .map_err(#orm::map_toasty_err)?
                    .ok_or_else(|| #orm::Error::not_found(#not_found))
            }

            async fn rush_delete(
                exec: &mut dyn #orm::toasty::Executor,
                id: Self::Id,
            ) -> #orm::Result<bool> {
                #rush_delete_body
            }

            async fn rush_purge(
                exec: &mut dyn #orm::toasty::Executor,
                id: Self::Id,
            ) -> #orm::Result<bool> {
                #hard_delete_body
            }

            async fn rush_restore(
                exec: &mut dyn #orm::toasty::Executor,
                id: Self::Id,
            ) -> #orm::Result<bool> {
                #rush_restore_body
            }

            async fn rush_count(
                exec: &mut dyn #orm::toasty::Executor,
            ) -> #orm::Result<u64> {
                #model::all()#sd_read_filter.count().exec(exec).await.map_err(#orm::map_toasty_err)
            }

            async fn rush_find_unique(
                exec: &mut dyn #orm::toasty::Executor,
                field: &str,
                value: &str,
            ) -> #orm::Result<::std::option::Option<Self>> {
                match field {
                    #(#find_arms)*
                    // A programmer named a non-#[unique] (or nonexistent) column — an
                    // *internal* error, so the hint reaches the logs, not a client.
                    _ => {
                        const COLUMNS: &[&str] = &[#(#column_names),*];
                        let fix = #owner_refusal if !COLUMNS.contains(&field) {
                            ::std::format!(
                                "`{model}` has no column `{field}` (its columns: {columns})",
                                model = #model_str,
                                columns = COLUMNS.join(", "),
                            )
                        } else {
                            ::std::format!(
                                "Add `#[unique]` to `{field}` if it must hold one row per value, \
                                 or filter instead: \
                                 `repo.query::<{model}>().filter({model}::{handle}.eq(..)).first()`",
                                model = #model_str,
                                handle = field.to_uppercase(),
                            )
                        };
                        ::std::result::Result::Err(#orm::Error::internal(::std::format!(
                            "no unique-field lookup for `{field}` on `{model}`: find_by reads one \
                             row by a `#[unique]` column (the unique columns of `{model}`: \
                             {unique}). {fix}",
                            model = #model_str,
                            unique = #unique_list,
                        )))
                    }
                }
            }

            async fn rush_query(
                exec: &mut dyn #orm::toasty::Executor,
                spec: &#orm::query::QuerySpec,
            ) -> #orm::Result<::std::vec::Vec<Self>> {
                let mut __q = #model::all();
                #apply_filters
                for __rel in &spec.preload {
                    match *__rel {
                        #(#preload_arms)*
                        other => return ::std::result::Result::Err(
                            #orm::query::unknown_relation::<Self>(other),
                        ),
                    }
                }
                for (__field, __dir) in &spec.order {
                    match *__field {
                        #(#order_arms)*
                        other => return ::std::result::Result::Err(
                            #orm::query::unknown_field::<Self>(other),
                        ),
                    }
                }
                if let ::std::option::Option::Some(n) = spec.limit {
                    __q = __q.limit(n);
                }
                if let ::std::option::Option::Some(n) = spec.offset {
                    // Guarded by the builder, re-checked here: Toasty's `offset`
                    // panics without a limit.
                    if spec.limit.is_none() {
                        return ::std::result::Result::Err(#orm::Error::internal(
                            "query offset requires a limit (Toasty cannot express \
                             OFFSET without LIMIT)",
                        ));
                    }
                    __q = __q.offset(n);
                }
                __q.exec(exec).await.map_err(#orm::map_toasty_err)
            }

            async fn rush_query_count(
                exec: &mut dyn #orm::toasty::Executor,
                spec: &#orm::query::QuerySpec,
            ) -> #orm::Result<u64> {
                let mut __q = #model::all();
                #apply_filters
                __q.count().exec(exec).await.map_err(#orm::map_toasty_err)
            }

            fn rush_decimal_columns() -> &'static [&'static str] {
                static COLUMNS: ::std::sync::OnceLock<::std::vec::Vec<&'static str>> =
                    ::std::sync::OnceLock::new();
                COLUMNS
                    .get_or_init(|| {
                        #orm::query::decimal_columns_of(
                            &<#model as #orm::toasty::schema::Model>::schema(),
                            &[#(#scalar_names),*],
                        )
                    })
                    .as_slice()
            }

            fn rush_decimal_filter(__node: &#orm::query::FilterNode) -> bool {
                #orm::query::filter_compares_decimal::<Self>(__node, &|__rel, __child| {
                    match __rel {
                        #(#rel_check_arms)*
                        _ => false,
                    }
                })
            }

            fn rush_model_id() -> ::std::option::Option<#orm::toasty::schema::app::ModelId> {
                ::std::option::Option::Some(
                    <#model as #orm::toasty::schema::Model>::id(),
                )
            }

            fn rush_table_name() -> ::std::option::Option<&'static str> {
                static NAME: ::std::sync::OnceLock<::std::string::String> =
                    ::std::sync::OnceLock::new();
                ::std::option::Option::Some(
                    NAME.get_or_init(|| {
                        <#model as #orm::toasty::schema::Model>::schema()
                            .as_root()
                            .map(|root| root.table_name.clone())
                            .unwrap_or_default()
                    })
                    .as_str(),
                )
            }

            // Walk one type-erased `FilterNode` into Toasty's typed `Expr<bool>`,
            // recursing through `Any`/`All` combinators and dispatching `Rel`
            // (relation-predicate) subtrees to the child model's own bridge.
            fn rush_filter_expr(
                __app: &#orm::toasty::schema::app::Schema,
                __node: &#orm::query::FilterNode,
            ) -> #orm::Result<#orm::toasty::stmt::Expr<bool>> {
                match __node {
                    #orm::query::FilterNode::Parent(scope)=>scope.render(__app),
                    #orm::query::FilterNode::Cmp(__spec) => match __spec.field {
                        #(#filter_arms)*
                        other => ::std::result::Result::Err(
                            #orm::query::unknown_field::<Self>(other),
                        ),
                    },
                    #orm::query::FilterNode::Null { field: __field, not: __not } => {
                        match *__field {
                            #(#null_arms)*
                            other => ::std::result::Result::Err(
                                #orm::query::unknown_field::<Self>(other),
                            ),
                        }
                    }
                    #orm::query::FilterNode::InList { field: __field, values: __values, not: __not } => {
                        match *__field {
                            #(#in_arms)*
                            other => ::std::result::Result::Err(
                                #orm::query::unknown_field::<Self>(other),
                            ),
                        }
                    }
                    #orm::query::FilterNode::Rel {
                        relation: __relation,
                        mode: __mode,
                        node: __child_node,
                    } => match *__relation {
                        #(#rel_arms)*
                        other => ::std::result::Result::Err(
                            #orm::query::relation_predicate_unsupported::<Self>(other),
                        ),
                    },
                    #orm::query::FilterNode::Any(__children) => {
                        // Validated non-empty by the query builder; re-checked here so a
                        // hand-built spec can't reach Toasty with an undefined OR.
                        let mut __iter = __children.iter();
                        let __first = __iter.next().ok_or_else(|| #orm::Error::internal(
                            ::std::concat!(
                                "empty `any_of` reached the `", #model_str,
                                "` query bridge — an empty OR has no defined rows",
                            ),
                        ))?;
                        let mut __expr = Self::rush_filter_expr(__app, __first)?;
                        for __child in __iter {
                            __expr = __expr.or(Self::rush_filter_expr(__app, __child)?);
                        }
                        ::std::result::Result::Ok(__expr)
                    }
                    #orm::query::FilterNode::All(__children) => {
                        let mut __iter = __children.iter();
                        let __first = __iter.next().ok_or_else(|| #orm::Error::internal(
                            ::std::concat!(
                                "empty `all_of` reached the `", #model_str,
                                "` query bridge — an empty AND has no defined rows",
                            ),
                        ))?;
                        let mut __expr = Self::rush_filter_expr(__app, __first)?;
                        for __child in __iter {
                            __expr = __expr.and(Self::rush_filter_expr(__app, __child)?);
                        }
                        ::std::result::Result::Ok(__expr)
                    }
                }
            }
        }

        // Typed field handles — one per scalar column — and typed relation handles —
        // one per Toasty relation field. See each const's doc.
        #(#join_pairs)*

        impl #model {
            #(#field_consts)*

            #(#relation_consts)*

            // The names `#[onrush::actions]` checks an action against (a hidden const each:
            // an action may not reuse a field's const name, nor a relation's accessor name,
            // and its arguments must be writable fields).
            #[doc(hidden)]
            pub const __RUSH_FIELD_CONSTS: &'static [&'static str] = &[#(#all_const_names),*];
            #[doc(hidden)]
            pub const __RUSH_RELATION_NAMES: &'static [&'static str] = &[#(#relation_names),*];
            // The writable fields (`Resource::permitted`), as a const: an action's arguments
            // must be among them, checked at compile time.
            #[doc(hidden)]
            pub const __RUSH_WRITABLE: &'static [&'static str] = &[#(#perm_names),*];
        }

        // ADR 0006: the `Writable` handles and `__RUSH_WRITABLE` are one set.
        const _: () = {
            #(#writable_assert_in)*
        };
        const _: () = {
            #[allow(dead_code)]
            fn __rush_assert_writable<T>(_: #orm::FieldRef<#model, T, #orm::Writable>) {}
            #[allow(dead_code)]
            fn __rush_check() {
                #(#writable_assert_out)*
            }
        };

        #orm::inventory::submit! {
            #orm::Registered {
                schema: <#model as #orm::Resource>::resource_schema,
                register: <#model as #orm::toasty::schema::Model>::register,
                type_id: ::std::any::TypeId::of::<#model>,
                sequenced: || <#model as #orm::Resource>::rush_sequence().is_some(),
            }
        }

        // The rows a reference `<select>` offers (ADR 0011).
        #orm::inventory::submit! {
            #orm::RegisteredChoices {
                schema: <#model as #orm::Resource>::resource_schema,
                type_id: ::std::any::TypeId::of::<#model>,
                label: <#model as #orm::Resource>::label_field,
                has_label: || {
                    <#model as #orm::Resource>::label_field().is_some()
                        || <#model as #orm::Resource>::label_fn().is_some()
                },
                actor_aware: <#model as #orm::Resource>::rush_actor_aware,
                load: #orm::choices::loader::<#model>,
                load_where: #orm::choices::loader_where::<#model>,
                search: #orm::choices::search::<#model>,
                labels: #orm::choices::label_loader::<#model>,
            }
        }

        // Facts the i64 -> uuid migrator (`onrush::orm::migrate_ids`) reads per model.
        #orm::inventory::submit! {
            #orm::RegisteredMeta {
                model_id: <#model as #orm::toasty::schema::Model>::id,
                owner_field: <#model as #orm::Resource>::owner_field,
                created_at_field: <#model as #orm::Resource>::created_at_field,
                parent_field: <#model as #orm::Resource>::parent_field,
                soft_delete_field: <#model as #orm::Resource>::soft_delete_field,
                schema: <#model as #orm::Resource>::resource_schema,
                defaults: <#model as #orm::Resource>::rush_defaults,
                gates_reads: <#model as #orm::Resource>::rush_data_layer_gates_reads,
                reads_all: <#model as #orm::Resource>::rush_reads_all,
                audited: <#model as #orm::Resource>::RUSH_AUDITED,
                parent_model: #parent_model,
                workspace: || <#model as #orm::Resource>::RUSH_WORKSPACE.then(#orm::changes::table_key::<#model>),
            }
        }

        #actions_impl

        // Structural redaction (see the comment where these are built): private fields
        // never reach a serializer, and `Debug` prints them as `"[redacted]"`.
        impl ::core::fmt::Debug for #model {
            fn fmt(&self, __f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                __f.debug_struct(#model_str)
                    #(#debug_entries)*
                    .finish()
            }
        }

        impl #orm::serde::Serialize for #model {
            fn serialize<__S>(&self, __serializer: __S) -> ::core::result::Result<__S::Ok, __S::Error>
            where
                __S: #orm::serde::Serializer,
            {
                let mut __state = #orm::serde::Serializer::serialize_struct(
                    __serializer,
                    #model_str,
                    #serialize_len,
                )?;
                #(#serialize_entries)*
                #orm::serde::ser::SerializeStruct::end(__state)
            }
        }

        #key_assert
        #actor_assert

        #(#timestamp_asserts)*

        #soft_delete_assert
        #sequence_assert
        #label_assert
        #parent_assert
        #(#deferred_asserts)*

        #(#constraint_asserts)*
    })
}

fn parse_field(field: &syn::Field) -> syn::Result<Field> {
    let ident = field
        .ident
        .clone()
        .ok_or_else(|| syn::Error::new_spanned(field, "expected a named field"))?;
    let is_key = field.attrs.iter().any(|a| a.path().is_ident("key"));
    let auto = field.attrs.iter().any(|a| a.path().is_ident("auto"));
    let unique = field.attrs.iter().any(|a| a.path().is_ident("unique"));

    // Read Toasty's own relation attributes — the single source of truth for
    // relationships. A relation field is not a writable scalar column.
    let mut rel = None;
    let mut rel_fk = None;
    for attr in &field.attrs {
        if attr.path().is_ident("belongs_to") {
            rel = Some(RelTag::BelongsTo);
            // `#[belongs_to(key = fk, references = pk)]` — capture the fk. Errors are
            // surfaced (a malformed `key` is a real problem); other args (`references`,
            // future ones, including a bare flag with no `= value`) are consumed and
            // ignored so we don't reject valid Toasty — that's Toasty's own derive to
            // validate, not ours. Check `meta.path` *before* touching `meta.value()`
            // (mirroring the `#[rush(...)]` parser below): calling `.value()`
            // unconditionally would demand a `= value` even on a bare flag, turning a
            // harmless typo like `#[belongs_to(unique)]` into a misleading syn
            // "expected `=`" error instead of just passing it through untouched.
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("key") {
                    rel_fk = Some(meta.value()?.parse::<Ident>()?.to_string());
                } else if meta.input.peek(syn::Token![=]) {
                    let _: proc_macro2::TokenStream = meta.value()?.parse()?;
                }
                Ok(())
            })?;
        } else if attr.path().is_ident("has_many") {
            rel = Some(RelTag::HasMany);
        } else if attr.path().is_ident("has_one") {
            rel = Some(RelTag::HasOne);
        }
    }

    check_alias_matches_attribute(&field.ty, rel)?;

    let mut f = Field {
        name: ident.to_string(),
        ident,
        ty: field.ty.clone(),
        is_key,
        auto,
        skip: None,
        required: None,
        min_len: None,
        max_len: None,
        min: None,
        max: None,
        min_dec: None,
        max_dec: None,
        email: None,
        url: None,
        one_of: None,
        readonly: None,
        parent: None,
        textarea: None,
        scale: None,
        default: None,
        label: None,
        title: None,
        hide: None,
        sequence: None,
        choices: None,
        read_if: None,
        references_unchecked: None,
        rel,
        rel_fk,
        join: field
            .attrs
            .iter()
            .find(|a| a.path().is_ident("onrush_join"))
            .map(|a| {
                a.parse_args_with(|p: syn::parse::ParseStream| {
                    let join = p.parse()?;
                    p.parse::<syn::Token![,]>()?;
                    Ok((join, p.parse::<syn::LitBool>()?.value))
                })
            })
            .transpose()?,
        unique,
        private: false,
        actor: false,
        created_at: None,
        updated_at: None,
        lock_version: None,
        soft_delete: None,
        datetime: None,
        decimal: None,
        attachment: None,
    };

    /// The valid `#[rush(...)]` field attributes — kept next to the parser so the
    /// "expected one of …" error can never drift from what's actually accepted.
    const FIELD_ATTRS: &[&str] = &[
        "required",
        "min_length",
        "max_length",
        "min",
        "max",
        "email",
        "url",
        "one_of",
        "readonly",
        "parent",
        "textarea",
        "scale",
        "default",
        "label",
        "title",
        "hide",
        "sequence",
        "choices",
        "read_if",
        "references_unchecked",
        "skip",
        "private",
        "actor",
        "created_at",
        "updated_at",
        "lock_version",
        "soft_delete",
        "datetime",
        "decimal",
        "attachment",
    ];

    for attr in field.attrs.iter().filter(|a| a.path().is_ident("rush")) {
        attr.parse_nested_meta(|meta| {
            let span = meta.path.span();
            if meta.path.is_ident("required") {
                if f.required.is_some() {
                    return Err(duplicate_attr(span, "required", DUP_FLAG));
                }
                f.required = Some(span);
            } else if meta.path.is_ident("skip") {
                if f.skip.is_some() {
                    return Err(duplicate_attr(span, "skip", DUP_FLAG));
                }
                f.skip = Some(span);
            } else if meta.path.is_ident("min_len") || meta.path.is_ident("max_len") {
                // Removed in 0.23 (deprecated since 0.21): name the replacement rather
                // than fall through to the generic did-you-mean list.
                let old = key_name(&meta.path);
                let new = format!("{old}gth");
                return Err(meta.error(format!(
                    "`{old}` was removed in onrush 0.23: use `{new}` (`#[rush({new} = N)]`)"
                )));
            } else if meta.path.is_ident("min_length") {
                if f.min_len.is_some() {
                    return Err(duplicate_attr(span, &key_name(&meta.path), DUP_VALUED));
                }
                f.min_len = Some((meta.value()?.parse::<LitInt>()?.base10_parse()?, span));
            } else if meta.path.is_ident("max_length") {
                if f.max_len.is_some() {
                    return Err(duplicate_attr(span, &key_name(&meta.path), DUP_VALUED));
                }
                f.max_len = Some((meta.value()?.parse::<LitInt>()?.base10_parse()?, span));
            } else if meta.path.is_ident("scale") {
                if f.scale.is_some() {
                    return Err(duplicate_attr(span, "scale", DUP_VALUED));
                }
                let lit = meta.value()?.parse::<LitInt>()?;
                let places: u32 = lit.base10_parse()?;
                if places > 28 {
                    return Err(syn::Error::new(
                        lit.span(),
                        "#[rush(scale = N)] takes 0 to 28: a `Decimal` has at most 28 decimal places",
                    ));
                }
                f.scale = Some((places, span));
            } else if meta.path.is_ident("default") {
                if f.default.is_some() {
                    return Err(duplicate_attr(span, "default", DUP_VALUED));
                }
                f.default = Some((default_value::parse(meta.value()?, &f.ty)?, span));
            } else if meta.path.is_ident("email") {
                if f.email.is_some() {
                    return Err(duplicate_attr(span, "email", DUP_FLAG));
                }
                f.email = Some(span);
            } else if meta.path.is_ident("url") {
                if f.url.is_some() {
                    return Err(duplicate_attr(span, "url", DUP_FLAG));
                }
                f.url = Some(span);
            } else if meta.path.is_ident("textarea") {
                if f.textarea.is_some() {
                    return Err(duplicate_attr(span, "textarea", DUP_FLAG));
                }
                f.textarea = Some(span);
            } else if meta.path.is_ident("label") {
                if f.label.is_some() {
                    return Err(duplicate_attr(span, "label", DUP_FLAG));
                }
                f.label = Some(span);
            } else if meta.path.is_ident("title") {
                if f.title.is_some() {
                    return Err(duplicate_attr(span, "title", DUP_VALUED));
                }
                let lit: syn::LitStr = meta.value()?.parse().map_err(|e| {
                    syn::Error::new(
                        e.span(),
                        "`title` takes a string literal: `#[rush(title = \"SKU\")]`",
                    )
                })?;
                if lit.value().trim().is_empty() {
                    return Err(syn::Error::new(lit.span(), "`title` is empty: name the field"));
                }
                f.title = Some((lit.value(), span));
            } else if meta.path.is_ident("hide") {
                if f.hide.is_some() {
                    return Err(duplicate_attr(span, "hide", DUP_VALUED));
                }
                f.hide = Some((parse_hide_list(&meta)?, span));
            } else if meta.path.is_ident("sequence") {
                if f.sequence.is_some() {
                    return Err(duplicate_attr(span, "sequence", DUP_VALUED));
                }
                if f.readonly.is_some() {
                    return Err(syn::Error::new(
                        span,
                        "#[rush(sequence)] implies #[rush(readonly)] (the server assigns the \
                         number and no client sends it); drop `readonly` or `parent`",
                    ));
                }
                f.sequence = Some((parse_sequence_scope(&meta)?, span));
                f.readonly = Some(span);
            } else if meta.path.is_ident("choices") {
                if f.choices.is_some() {
                    return Err(duplicate_attr(span, "choices", DUP_VALUED));
                }
                f.choices = Some((meta.value()?.parse::<syn::Path>()?, span));
            } else if meta.path.is_ident("read_if") {
                if f.read_if.is_some() {
                    return Err(duplicate_attr(span, "read_if", DUP_VALUED));
                }
                f.read_if = Some((meta.value()?.parse::<syn::Path>()?, span));
            } else if meta.path.is_ident("references_unchecked") {
                if f.references_unchecked.is_some() {
                    return Err(duplicate_attr(span, "references_unchecked", DUP_FLAG));
                }
                f.references_unchecked = Some(span);
            } else if meta.path.is_ident("readonly") {
                if f.readonly.is_some() {
                    return Err(if f.sequence.is_some() {
                        syn::Error::new(
                            span,
                            "#[rush(readonly)] is implied by #[rush(sequence)] (the server \
                             assigns the number); drop `readonly`",
                        )
                    } else if f.parent.is_some() {
                        syn::Error::new(
                            span,
                            "#[rush(readonly)] is implied by #[rush(parent)] (the parent key is \
                             server-stamped and never mass-assignable); drop `readonly`",
                        )
                    } else {
                        duplicate_attr(span, "readonly", DUP_FLAG)
                    });
                }
                f.readonly = Some(span);
            } else if meta.path.is_ident("parent") {
                if f.parent.is_some() {
                    return Err(duplicate_attr(span, "parent", DUP_FLAG));
                }
                if f.readonly.is_some() {
                    return Err(syn::Error::new(
                        span,
                        "#[rush(parent)] implies #[rush(readonly)] (the parent key is \
                         server-stamped and never mass-assignable); drop `readonly`",
                    ));
                }
                f.parent = Some(span);
                f.readonly = Some(span);
            } else if meta.path.is_ident("one_of") {
                if f.one_of.is_some() {
                    return Err(duplicate_attr(span, "one_of", DUP_VALUED));
                }
                let value = meta.value()?;
                let list: syn::ExprArray = value.parse()?;
                let mut vals = Vec::new();
                for el in &list.elems {
                    match el {
                        syn::Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(lit),
                            ..
                        }) => vals.push(lit.value()),
                        other => {
                            return Err(syn::Error::new(
                                other.span(),
                                "`one_of` takes string literals: `one_of = [\"draft\", \"live\"]`",
                            ));
                        }
                    }
                }
                if vals.is_empty() {
                    return Err(syn::Error::new(
                        list.span(),
                        "`one_of` needs at least one value — an empty list would reject every input",
                    ));
                }
                f.one_of = Some((vals, span));
            } else if meta.path.is_ident("min") {
                if f.min.is_some() || f.min_dec.is_some() {
                    return Err(duplicate_attr(span, "min", DUP_VALUED));
                }
                match bound::parse(meta.value()?, is_written_as(&f.ty, "Decimal"))? {
                    bound::Bound::Whole(n) => f.min = Some((n, span)),
                    bound::Bound::Decimal(t) => f.min_dec = Some((t, span)),
                }
            } else if meta.path.is_ident("max") {
                if f.max.is_some() || f.max_dec.is_some() {
                    return Err(duplicate_attr(span, "max", DUP_VALUED));
                }
                match bound::parse(meta.value()?, is_written_as(&f.ty, "Decimal"))? {
                    bound::Bound::Whole(n) => f.max = Some((n, span)),
                    bound::Bound::Decimal(t) => f.max_dec = Some((t, span)),
                }
            } else if meta.path.is_ident("private") {
                if f.private {
                    return Err(duplicate_attr(span, "private", DUP_FLAG));
                }
                f.private = true;
            } else if meta.path.is_ident("actor") {
                if f.actor {
                    return Err(duplicate_attr(span, "actor", DUP_FLAG));
                }
                f.actor = true;
            } else if meta.path.is_ident("created_at") {
                if f.created_at.is_some() {
                    return Err(duplicate_attr(span, "created_at", DUP_FLAG));
                }
                f.created_at = Some(span);
            } else if meta.path.is_ident("updated_at") {
                if f.updated_at.is_some() {
                    return Err(duplicate_attr(span, "updated_at", DUP_FLAG));
                }
                f.updated_at = Some(span);
            } else if meta.path.is_ident("lock_version") {
                if f.lock_version.replace(span).is_some() {
                    return Err(duplicate_attr(span, "lock_version", DUP_FLAG));
                }
            } else if meta.path.is_ident("soft_delete") {
                if f.soft_delete.is_some() {
                    return Err(duplicate_attr(span, "soft_delete", DUP_FLAG));
                }
                f.soft_delete = Some(span);
            } else if meta.path.is_ident("datetime") {
                if f.datetime.is_some() {
                    return Err(duplicate_attr(span, "datetime", DUP_FLAG));
                }
                f.datetime = Some(span);
            } else if meta.path.is_ident("decimal") {
                if f.decimal.is_some() {
                    return Err(duplicate_attr(span, "decimal", DUP_FLAG));
                }
                f.decimal = Some(span);
            } else if meta.path.is_ident("attachment") {
                if f.attachment.is_some() {
                    return Err(duplicate_attr(span, "attachment", DUP_FLAG));
                }
                f.attachment = Some(span);
            } else {
                return Err(meta.error(unknown_attr_message("field", &meta.path, FIELD_ATTRS)));
            }
            Ok(())
        })?;
    }
    Ok(f)
}

/// Whether the struct carries a Toasty `#[unique(a, b)]` over exactly the columns `names`
/// (any order).
fn struct_has_unique(attrs: &[syn::Attribute], names: &[&str]) -> bool {
    attrs
        .iter()
        .filter(|a| a.path().is_ident("unique"))
        .any(|a| {
            let Ok(list) = a.parse_args_with(
                syn::punctuated::Punctuated::<Ident, syn::Token![,]>::parse_terminated,
            ) else {
                return false;
            };
            let mut have: Vec<String> = list.iter().map(|i| i.to_string()).collect();
            let mut want: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            have.sort();
            want.sort();
            have == want
        })
}

/// Parse `sequence` (no scope) or `sequence(scope = column)`.
fn parse_sequence_scope(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<Option<String>> {
    if !meta.input.peek(syn::token::Paren) {
        return Ok(None);
    }
    let mut scope: Option<String> = None;
    meta.parse_nested_meta(|inner| {
        if !inner.path.is_ident("scope") {
            return Err(inner.error(
                "`sequence` takes only `scope = column`: `#[rush(sequence(scope = shop_id))]`",
            ));
        }
        if scope.is_some() {
            return Err(inner.error("`scope` is given twice"));
        }
        let ident: Ident = inner.value()?.parse().map_err(|e: syn::Error| {
            syn::Error::new(
                e.span(),
                "`scope` names a column of this struct: `sequence(scope = shop_id)`",
            )
        })?;
        scope = Some(ident.to_string());
        Ok(())
    })?;
    if scope.is_none() {
        return Err(meta.error(
            "`sequence()` is empty: write `#[rush(sequence)]` or `#[rush(sequence(scope = shop_id))]`",
        ));
    }
    Ok(scope)
}

/// The pages that `#[rush(hide(..))]` names.
const HIDE_PAGES: [&str; 3] = ["index", "show", "form"];

/// Parse the list of `hide(index, show, form)`: at least one page, each at most once.
fn parse_hide_list(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<Vec<String>> {
    let mut pages: Vec<String> = Vec::new();
    meta.parse_nested_meta(|page| {
        let Some(ident) = page.path.get_ident() else {
            return Err(page.error("a page is one of `index`, `show`, `form`"));
        };
        let name = ident.to_string();
        if !HIDE_PAGES.contains(&name.as_str()) {
            return Err(page.error(format!(
                "unknown page `{name}`; `#[rush(hide(..))]` takes `index`, `show` and `form`. \
                 `hide` is layout only: JSON, MCP and CSV still serve the column. To keep a \
                 column from them, use `#[rush(private)]` or `#[rush(read_if = path::fn)]`"
            )));
        }
        if pages.contains(&name) {
            return Err(page.error(format!("`{name}` is listed twice")));
        }
        pages.push(name);
        Ok(())
    })?;
    if pages.is_empty() {
        return Err(meta.error(
            "`hide()` is empty: list at least one of `index`, `show`, `form`. `hide` is layout \
             only: for access, use `#[rush(private)]` or `#[rush(read_if = path::fn)]`",
        ));
    }
    Ok(pages)
}

/// The written name of an attribute key (for messages that echo the spelling used).
fn key_name(path: &syn::Path) -> String {
    path.get_ident().map(|i| i.to_string()).unwrap_or_default()
}

/// The hint for a repeated *valued* attribute (`min_length = 10, min_length = 1`), where
/// silently keeping the last value would drop the other bound.
const DUP_VALUED: &str =
    "remove one (a repeated bound would otherwise silently keep only the last value)";
/// The hint for a repeated flag attribute, where the repeat is just noise.
const DUP_FLAG: &str = "remove the repeat";

/// The re-declaration error for a repeated `#[rush(...)]` field attribute, spanned at
/// the *second* occurrence (which also covers a repeat across two separate
/// `#[rush(...)]` attributes on the same field).
fn duplicate_attr(span: Span, name: &str, hint: &str) -> syn::Error {
    syn::Error::new(
        span,
        format!("duplicate `{name}` — declared earlier on this field; {hint}"),
    )
}

/// Build the "unknown attribute" message: list the valid vocabulary and, when a typo
/// is close enough (edit distance ≤ 2), suggest the nearest valid name.
fn unknown_attr_message(level: &str, path: &syn::Path, valid: &[&str]) -> String {
    let list = valid
        .iter()
        .map(|v| format!("`{v}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let Some(ident) = path.get_ident() else {
        return format!("unknown #[rush(...)] {level} attribute; expected one of {list}");
    };
    let name = ident.to_string();
    let mut msg =
        format!("unknown #[rush(...)] {level} attribute `{name}`; expected one of {list}");
    // Suggest the nearest valid name when it's plausibly a typo — the threshold scales
    // with length so a long typo like `min_lenght` still reaches `min_length`, while short
    // names keep a tight bound.
    let threshold = (name.len() / 3).max(2);
    if let Some(best) = valid
        .iter()
        .map(|v| (edit_distance(&name, v), *v))
        .min_by_key(|(d, _)| *d)
        .filter(|(d, _)| *d <= threshold)
        .map(|(_, v)| v)
    {
        msg.push_str(&format!(" — did you mean `{best}`?"));
    }
    msg
}

/// Plain Levenshtein distance — small inputs, two-row DP, no dependencies.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The struct-level `#[rush(...)]` options.
struct StructAttrs {
    /// `validate = path::to::fn` — the resource-level validation hook,
    /// `fn(Changeset<Model>) -> Changeset<Model>`.
    validate: Option<syn::Path>,
    /// `describe = false` turns it off: whether `///` docs are published as schema
    /// descriptions (default `true`).
    describe: bool,
    /// `operations(list, show, ..)` — the CRUD operations the generated edges expose
    /// (`None`: all five). The names are checked against [`CRUD_OPERATIONS`].
    operations: Option<Vec<String>>,
    /// `title = "Order line"` — the display name of the resource in derived pages and flash
    /// text (ADR 0028).
    title: Option<(String, Span)>,
    /// `label_with = path::fn` — `fn(&Model) -> String`, the text that names a row in a
    /// `<select>` and in a link (ADR 0028).
    label_with: Option<(syn::Path, Span)>,
    /// `picker_label_with = path::fn` — `fn(&Model) -> String`, the text of an option in a
    /// `<select>` only. The pages keep `label_with` (R4-16).
    picker_label_with: Option<(syn::Path, Span)>,
    /// `sign_in_required`: an anonymous actor is refused (401) on every actor-scoped path.
    sign_in_required: bool,
    /// `audited`: every write appends an audit row in the same transaction (ADR 0033).
    audited: bool,
    history: Option<syn::Ident>,
    workspace: bool,
}

/// The CRUD operations of `#[rush(operations(..))]`, in the order of the schema.
const CRUD_OPERATIONS: [&str; 5] = ["create", "list", "show", "update", "destroy"];

/// Parse the struct-level `#[rush(...)]`: `validate = path` and `describe = false`
/// (relationships are read from Toasty's field attributes, not declared again here).
/// Rejects a repeated `validate` and a repeated `describe`. The removed `actions(..)` key
/// gets a message that names the replacement.
fn parse_struct_attrs(input: &DeriveInput) -> syn::Result<StructAttrs> {
    let mut validate: Option<syn::Path> = None;
    let mut describe: Option<bool> = None;
    let mut operations: Option<Vec<String>> = None;
    let mut title: Option<(String, Span)> = None;
    let mut label_with: Option<(syn::Path, Span)> = None;
    let mut picker_label_with: Option<(syn::Path, Span)> = None;
    let mut sign_in_required = false;
    let mut audited = false;
    let mut history = None;
    let mut workspace = false;
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("rush")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("actions") {
                Err(meta.error(
                    "`#[rush(actions(..))]` was removed in 0.26: declare actions with \
                     `#[onrush::actions]` and `#[action]`",
                ))
            } else if meta.path.is_ident("validate") {
                if validate.is_some() {
                    return Err(meta.error(
                        "duplicate `validate` — a resource has one validation hook; compose \
                         several rules inside that one function",
                    ));
                }
                validate = Some(meta.value()?.parse::<syn::Path>()?);
                Ok(())
            } else if meta.path.is_ident("operations") {
                if operations.is_some() {
                    return Err(meta.error("`operations` is given twice"));
                }
                let mut names: Vec<String> = Vec::new();
                meta.parse_nested_meta(|op| {
                    let Some(ident) = op.path.get_ident() else {
                        return Err(op.error(
                            "an operation is one of `list`, `show`, `create`, `update`, `destroy`",
                        ));
                    };
                    let name = ident.to_string();
                    if !CRUD_OPERATIONS.contains(&name.as_str()) {
                        return Err(op.error(format!(
                            "unknown operation `{name}`; `#[rush(operations(..))]` takes `list`, \
                             `show`, `create`, `update` and `destroy` (a typed action narrows \
                             itself with `#[action(edges(..))]`)"
                        )));
                    }
                    if names.contains(&name) {
                        return Err(op.error(format!("`{name}` is listed twice")));
                    }
                    names.push(name);
                    Ok(())
                })?;
                if names.is_empty() {
                    return Err(meta.error(
                        "`operations()` is empty: list at least one of `list`, `show`, \
                         `create`, `update`, `destroy`. To keep a resource off every generated \
                         edge, do not mount it",
                    ));
                }
                operations = Some(names);
                Ok(())
            } else if meta.path.is_ident("title") {
                if title.is_some() {
                    return Err(meta.error("`title` is given twice"));
                }
                let span = meta.path.span();
                let lit: syn::LitStr = meta.value()?.parse().map_err(|e| {
                    syn::Error::new(
                        e.span(),
                        "`title` takes a string literal: `#[rush(title = \"Order line\")]`",
                    )
                })?;
                if lit.value().trim().is_empty() {
                    return Err(syn::Error::new(
                        lit.span(),
                        "`title` is empty: name the resource",
                    ));
                }
                title = Some((lit.value(), span));
                Ok(())
            } else if meta.path.is_ident("label_with") {
                if label_with.is_some() {
                    return Err(meta.error("`label_with` is given twice"));
                }
                let span = meta.path.span();
                label_with = Some((meta.value()?.parse::<syn::Path>()?, span));
                Ok(())
            } else if meta.path.is_ident("picker_label_with") {
                if picker_label_with.is_some() {
                    return Err(meta.error("`picker_label_with` is given twice"));
                }
                let span = meta.path.span();
                picker_label_with = Some((meta.value()?.parse::<syn::Path>()?, span));
                Ok(())
            } else if meta.path.is_ident("sign_in_required") {
                if sign_in_required {
                    return Err(meta.error("`sign_in_required` is given twice"));
                }
                if meta.input.peek(Token![=]) {
                    return Err(meta.error(
                        "`sign_in_required` is a flag and takes no value: write \
                         `#[rush(sign_in_required)]`",
                    ));
                }
                sign_in_required = true;
                Ok(())
            } else if meta.path.is_ident("workspace") {
                if workspace {
                    return Err(meta.error("`workspace` is given twice"));
                }
                workspace = true;
                Ok(())
            } else if meta.path.is_ident("history") {
                if history.is_some() {
                    return Err(meta.error("`history` is given twice"));
                }
                history = Some(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("audited") {
                if audited {
                    return Err(meta.error("`audited` is given twice"));
                }
                if meta.input.peek(Token![=]) {
                    return Err(meta.error(
                        "`audited` is a flag and takes no value: write `#[rush(audited)]`",
                    ));
                }
                audited = true;
                Ok(())
            } else if meta.path.is_ident("describe") {
                if describe.is_some() {
                    return Err(meta.error("`describe` is given twice"));
                }
                let lit: syn::LitBool = meta.value()?.parse().map_err(|e| {
                    syn::Error::new(
                        e.span(),
                        "`describe` takes `true` or `false`: `#[rush(describe = false)]` \
                         keeps every `///` on this struct and its fields out of the schema",
                    )
                })?;
                describe = Some(lit.value);
                Ok(())
            } else {
                Err(meta.error(unknown_attr_message(
                    "struct",
                    &meta.path,
                    &[
                        "validate",
                        "describe",
                        "operations",
                        "sign_in_required",
                        "audited",
                        "history",
                        "workspace",
                        "title",
                        "label_with",
                        "picker_label_with",
                    ],
                )))
            }
        })?;
    }
    Ok(StructAttrs {
        validate,
        describe: describe.unwrap_or(true),
        operations,
        title,
        label_with,
        picker_label_with,
        sign_in_required,
        audited,
        history,
        workspace,
    })
}

/// The schema [`Constraint`] tokens a field declares — one source for both the writable
/// `fields` and the `queryable_fields` lists.
fn constraint_tokens(f: &Field, orm: &TokenStream2) -> Vec<TokenStream2> {
    let mut cons: Vec<TokenStream2> = Vec::new();
    if f.required.is_some() {
        cons.push(quote!(#orm::Constraint::Required));
    }
    if let Some((n, _)) = f.min_len {
        cons.push(quote!(#orm::Constraint::MinLen(#n)));
    }
    if let Some((n, _)) = f.max_len {
        cons.push(quote!(#orm::Constraint::MaxLen(#n)));
    }
    if let Some((n, _)) = f.min {
        cons.push(quote!(#orm::Constraint::Min(#n)));
    }
    if let Some((n, _)) = f.max {
        cons.push(quote!(#orm::Constraint::Max(#n)));
    }
    if let Some((t, _)) = &f.min_dec {
        cons.push(quote!(#orm::Constraint::MinNumeric(#t)));
    }
    if let Some((t, _)) = &f.max_dec {
        cons.push(quote!(#orm::Constraint::MaxNumeric(#t)));
    }
    if f.email.is_some() {
        cons.push(quote!(#orm::Constraint::Email));
    }
    if f.url.is_some() {
        cons.push(quote!(#orm::Constraint::Url));
    }
    if let Some((vals, _)) = &f.one_of {
        cons.push(quote!(#orm::Constraint::OneOf(&[#(#vals),*])));
    }
    if f.readonly.is_some() {
        cons.push(quote!(#orm::Constraint::ReadOnly));
    }
    if f.textarea.is_some() {
        cons.push(quote!(#orm::Constraint::Textarea));
    }
    if let Some((places, _)) = f.scale {
        let places = places as u8;
        cons.push(quote!(#orm::Constraint::Scale(#places)));
    }
    if let Some((literal, _)) = &f.default {
        let lit = default_lit_tokens(orm, f, literal);
        cons.push(quote!(#orm::Constraint::Default(#lit)));
    }
    cons
}

/// The `DefaultLit` value of a `default` literal. A `Decimal` is padded to its `scale`.
fn default_lit_tokens(
    orm: &TokenStream2,
    f: &Field,
    literal: &default_value::Literal,
) -> TokenStream2 {
    match literal {
        default_value::Literal::Bool(b) => quote!(#orm::DefaultLit::Bool(#b)),
        default_value::Literal::Int(n) => quote!(#orm::DefaultLit::Int(#n)),
        default_value::Literal::Number(t) => quote!(#orm::DefaultLit::Number(#t)),
        default_value::Literal::Text(t) => quote!(#orm::DefaultLit::Text(#t)),
        default_value::Literal::Decimal(t) => {
            let text = match f.scale {
                Some((places, _)) => {
                    default_value::pad_to_scale(t, places).unwrap_or_else(|| t.clone())
                }
                None => t.clone(),
            };
            quote!(#orm::DefaultLit::Decimal(#text))
        }
    }
}

/// Whether a field's type is written as `f64` (or `Option<f64>`), used to pick float
/// vs. integer numeric validation. This is a best-effort syntactic check; a `f64`
/// behind a type alias falls back to integer validation, which is an acceptable
/// limitation for the `min`/`max` numeric constraints.
fn is_f64_type(ty: &Type) -> bool {
    is_written_as(ty, "f64")
}

/// Whether a field's type is written as `String` (or `Option<String>`), used to pick
/// the query-bridge helper that supports `LIKE`. Best-effort syntactic check: a
/// `String` behind a type alias falls back to the comparison-only helper, where `like`
/// is an explicit runtime error (never a silent misquery).
fn is_text_type(ty: &Type) -> bool {
    is_written_as(ty, "String")
}

/// Whether a field's type is written as `Option<…>`, used to pick the query-bridge
/// arm for `IS NULL`/`IS NOT NULL` (Toasty's `is_none()`/`is_some()` exist only on
/// `Option` paths). Best-effort syntactic check, like [`is_text_type`]: an `Option`
/// behind a type alias gets the non-nullable arm, which reports an explicit runtime
/// error (never a silent misquery) — and the typed `FieldRef::is_null` op is only
/// *offered* on `Option`-written handles anyway.
fn is_option_type(ty: &Type) -> bool {
    let Type::Path(tp) = ty else { return false };
    tp.path
        .segments
        .last()
        .is_some_and(|seg| seg.ident == "Option")
}

/// Syntactic check: is `ty` written as `name`, or as `Option<name>`? Unwraps one
/// level of `Option<…>` so nullable columns are classified like their inner type.
fn is_written_as(ty: &Type, name: &str) -> bool {
    let Type::Path(tp) = ty else { return false };
    let Some(seg) = tp.path.segments.last() else {
        return false;
    };
    if seg.ident == name {
        return true;
    }
    if seg.ident == "Option"
        && let syn::PathArguments::AngleBracketed(args) = &seg.arguments
        && let Some(syn::GenericArgument::Type(inner)) = args.args.first()
    {
        return is_written_as(inner, name);
    }
    false
}

/// The related model's name from a relation field's type: unwrap `Deferred<…>`,
/// `Vec<…>`, `Option<…>` to the innermost path segment (e.g. `Deferred<Vec<Todo>>` →
/// `"Todo"`).
fn relation_target(ty: &Type) -> Option<String> {
    relation_target_type(ty).and_then(|t| {
        if let Type::Path(tp) = t {
            Some(tp.path.segments.last()?.ident.to_string())
        } else {
            None
        }
    })
}

/// A relation alias must agree with the attribute on its field: `HasMany<T>` belongs under
/// `#[has_many]`, `BelongsTo<T>` under `#[belongs_to]`, `HasOne<T>` under `#[has_one]`. The
/// aliases are only names for `toasty::Deferred<…>`, so a mismatch compiles in some shapes
/// and then misdescribes the relationship (the name would say one thing, the schema
/// another); say so on the type. Plain `Deferred<…>` carries no claim and is always
/// accepted.
fn check_alias_matches_attribute(ty: &Type, rel: Option<RelTag>) -> syn::Result<()> {
    let (Some(rel), Type::Path(tp)) = (rel, ty) else {
        return Ok(());
    };
    let Some(seg) = tp.path.segments.last() else {
        return Ok(());
    };
    let (written, expected) = match seg.ident.to_string().as_str() {
        "HasMany" => ("HasMany", RelTag::HasMany),
        "BelongsTo" => ("BelongsTo", RelTag::BelongsTo),
        "HasOne" => ("HasOne", RelTag::HasOne),
        _ => return Ok(()),
    };
    if rel == expected {
        return Ok(());
    }
    let attr = |t: RelTag| match t {
        RelTag::HasMany => "#[has_many]",
        RelTag::BelongsTo => "#[belongs_to]",
        RelTag::HasOne => "#[has_one]",
    };
    let alias_for = |t: RelTag| match t {
        RelTag::HasMany => "HasMany",
        RelTag::BelongsTo => "BelongsTo",
        RelTag::HasOne => "HasOne",
    };
    Err(syn::Error::new_spanned(
        ty,
        format!(
            "`{written}<…>` pairs with `{}`, but this field is declared `{}`: write \
             `{}<…>` here (or `toasty::Deferred<…>`, which makes no claim), or change the \
             attribute",
            attr(expected),
            attr(rel),
            alias_for(rel),
        ),
    ))
}

/// Whether a relation field is written `Deferred<…>` (loaded only on `preload`) rather than
/// eager (loaded by every query).
fn is_deferred_relation(ty: &Type) -> bool {
    let Type::Path(tp) = ty else { return false };
    tp.path
        .segments
        .last()
        .is_some_and(|seg| is_relation_wrapper_ident(&seg.ident))
}

/// The idents that mean "deferred relation": Toasty's `Deferred` and the prelude's
/// `HasMany`/`BelongsTo`/`HasOne` aliases over it.
fn is_relation_wrapper_ident(ident: &Ident) -> bool {
    ident == "Deferred"
        || ident == "ManyToMany"
        || ident == "HasMany"
        || ident == "BelongsTo"
        || ident == "HasOne"
}

/// The related model's *type* from a relation field's written type: unwrap
/// `Deferred<…>`, `Vec<…>`, `Option<…>` to the innermost type (e.g.
/// `Deferred<Vec<Todo>>` → `Todo`). Used for the `RelationRef<Model, Target>` consts,
/// which carry the target as a real type, not a string.
///
/// Only unwraps those three named wrappers — recursing into *any* generic type's
/// first argument would misread e.g. `HashMap<String, Todo>`'s key type (`String`) as
/// the relation target. An unrecognized wrapper is returned as-is (its own name
/// becomes the reported "target"), a visibly wrong result rather than a silently
/// wrong one. In practice this case can't ship: Toasty's own
/// `#[belongs_to]`/`#[has_many]`/`#[has_one]` derives independently reject a relation
/// field written in any other shape, so a build using one already fails on Toasty's
/// own error before this function's (wrong) metadata could ever reach anything.
fn relation_target_type(ty: &Type) -> Option<&Type> {
    let Type::Path(tp) = ty else { return None };
    let seg = tp.path.segments.last()?;
    // `HasMany<T>`/`BelongsTo<T>`/`HasOne<T>` are the prelude's aliases for
    // `Deferred<Vec<T>>`/`Deferred<T>`: unwrapped by ident, like `Deferred` itself.
    if (is_relation_wrapper_ident(&seg.ident) || seg.ident == "Vec" || seg.ident == "Option")
        && let syn::PathArguments::AngleBracketed(args) = &seg.arguments
    {
        for arg in &args.args {
            if let syn::GenericArgument::Type(inner) = arg {
                return relation_target_type(inner);
            }
        }
    }
    Some(ty)
}

fn opt_usize(v: Option<usize>) -> TokenStream2 {
    match v {
        Some(n) => quote!(::std::option::Option::Some(#n)),
        None => quote!(::std::option::Option::None),
    }
}

fn opt_i64(v: Option<i64>) -> TokenStream2 {
    match v {
        Some(n) => quote!(::std::option::Option::Some(#n)),
        None => quote!(::std::option::Option::None),
    }
}

/// Render an `Option<i64>` bound as an `Option<f64>` literal, so an integer
/// `#[rush(min = N)]` on a `f64` field becomes a float bound.
fn opt_i64_as_f64(v: Option<i64>) -> TokenStream2 {
    match v {
        Some(n) => quote!(::std::option::Option::Some(#n as f64)),
        None => quote!(::std::option::Option::None),
    }
}

/// The path to `onrush_orm`, resolved against how the dependent crate imports rush: a
/// direct `onrush-orm` dependency, or via the `rush` umbrella (`onrush::orm`), or the
/// crate itself (onrush-orm's own tests). Errors — rather than guessing `::onrush_orm`
/// — when neither can be resolved at all: a silent guess there would surface, on the
/// rare Cargo.toml misconfiguration that actually hits this branch, as a confusing
/// downstream `unresolved crate/module` error pointing at macro-generated code the
/// user never wrote, instead of a clear message pointing at their own derive.
/// (The `Err` branch has no trybuild fixture: this crate's own dev-dependencies
/// always make `onrush-orm` resolvable, so the branch is only reachable from a
/// dependent crate with a misconfigured Cargo.toml.)
/// The error for a crate that depends on neither `onrush-orm` nor `onrush`, naming the
/// macro the user actually wrote.
fn missing_orm_message(macro_name: &str) -> String {
    format!(
        "{macro_name} needs `onrush-orm` (or the `onrush` umbrella crate) as \
         a direct dependency of this crate — neither could be resolved. Add one to \
         Cargo.toml."
    )
}

fn orm_path(macro_name: &str) -> syn::Result<TokenStream2> {
    if let Ok(found) = crate_name("onrush-orm") {
        return Ok(match found {
            // Inside onrush-orm itself, `::onrush_orm` still resolves (the crate
            // declares `extern crate self as onrush_orm`) — and unlike `crate::…` it
            // also resolves in the crate's doctests, where `crate` is the doctest.
            FoundCrate::Itself => quote!(::onrush_orm),
            FoundCrate::Name(name) => {
                let id = Ident::new(&name, proc_macro2::Span::call_site());
                quote!(::#id)
            }
        });
    }
    match crate_name("onrush") {
        Ok(FoundCrate::Itself) => Ok(quote!(crate::orm)),
        Ok(FoundCrate::Name(name)) => {
            let id = Ident::new(&name, proc_macro2::Span::call_site());
            Ok(quote!(::#id::orm))
        }
        Err(_) => Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            missing_orm_message(macro_name),
        )),
    }
}

// =============================================================================
// #[mcp_tool] — author an MCP tool from an `async fn`
// =============================================================================

/// Turn an `async fn` into a registrable MCP tool.
///
/// The function's typed parameters become the tool's JSON-Schema `inputSchema` (each via
/// `onrush_mcp::schema::ArgSchema`), its doc comment becomes the tool description,
/// and its body becomes the handler. An optional **first** parameter of type `McpCtx` (by value
/// or `&McpCtx`) receives the call context and is *not* part of the input schema. A non-`Option`
/// parameter is `required`; an `Option<T>` parameter is optional. The function must return
/// `Result<T, onrush_core::Error>` with `T: Serialize`; an `Err` becomes a tool error with the
/// public/internal message split applied.
///
/// The macro replaces the function with a same-named, same-visibility factory
/// `fn name() -> ToolDef`, so it registers with the builder as `.tool(name)`.
///
/// ```ignore
/// /// Search posts by full-text query.
/// #[mcp_tool(read_only)]
/// async fn search(ctx: McpCtx, query: String, limit: Option<u32>) -> Result<Vec<Post>> {
///     // …
/// }
///
/// let mcp = Mcp::new("blog").tool(search).routes("/mcp");
/// ```
///
/// Attribute options: `read_only`, `destructive`, `idempotent` (tool annotations),
/// `name = "…"` (override the tool name), `description = "…"` (override the doc comment),
/// `title = "…"` (a short display name, `title` in `tools/list`), and `output_schema` (advertise
/// the success type `T` of the `Result<T, _>` return as the tool's `outputSchema`, via
/// `ArgSchema::output_schema`; `T` must implement `ArgSchema`), and `timeout = "30s"` (abandon a
/// call after that long with a `timed out` tool error; units `ms`, `s`, `m`, `h`; wins over
/// `Mcp::tool_timeout`; `"0s"` means no timeout for this tool even when the server sets a
/// default).
///
/// **Scope class** (token calls only): `read`, `write` or `scope = "orders:refund"`. A call that
/// authenticates with an OAuth access token must hold the scope of the class (see
/// `Mcp::read_scope` and `Mcp::write_scope`), and `tools/list` hides the tool from a token
/// that lacks it. **A tool with no class is `write`**: mark a tool that only reads `read`, else a
/// read-only token cannot call it. The `read_only` hint does not change the class.
///
/// A parameter is described to the model by a `///` doc comment on it or by
/// `#[arg(description = "…")]` (which wins when both are present); either becomes that
/// property's `description`. The macro removes both before the function is compiled.
///
/// ```ignore
/// #[mcp_tool(title = "Search posts", output_schema)]
/// async fn search(
///     /// Full-text query.
///     query: String,
///     #[arg(description = "Max rows, default 20.")] limit: Option<u32>,
/// ) -> Result<Page> {
///     // …
/// }
/// ```
#[proc_macro_attribute]
pub fn mcp_tool(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as McpToolArgs);
    let func = parse_macro_input!(item as ItemFn);
    match expand_mcp_tool(args, func) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// Parsed `#[mcp_tool(...)]` options.
#[derive(Default)]
struct McpToolArgs {
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    name: Option<String>,
    description: Option<String>,
    title: Option<String>,
    output_schema: bool,
    /// `timeout = "30s"`, in milliseconds.
    timeout_ms: Option<u64>,
    /// `read`, `write` or `scope = "x"`: the tool's scope class.
    scope: Option<McpToolScope>,
}

/// The scope class a `#[mcp_tool]` declares.
enum McpToolScope {
    Read,
    Write,
    Named(String),
}

/// Parse a `timeout = "…"` value: an integer and a unit, `ms`,
/// `s`, `m` or `h`. Zero (`"0s"`) is accepted and means no timeout.
fn parse_timeout_ms(value: &syn::Expr) -> syn::Result<u64> {
    let text = expr_str(value)?;
    let bad = || {
        syn::Error::new_spanned(
            value,
            "invalid `timeout`; expected a duration such as \"500ms\", \"30s\", \"5m\" or \"1h\" (\"0s\" means no timeout)",
        )
    };
    let trimmed = text.trim();
    let (digits, unit_ms) = if let Some(n) = trimmed.strip_suffix("ms") {
        (n, 1)
    } else if let Some(n) = trimmed.strip_suffix('s') {
        (n, 1_000)
    } else if let Some(n) = trimmed.strip_suffix('m') {
        (n, 60_000)
    } else if let Some(n) = trimmed.strip_suffix('h') {
        (n, 3_600_000)
    } else {
        return Err(bad());
    };
    let n: u64 = digits.trim().parse().map_err(|_| bad())?;
    // Zero is allowed and means "no timeout" (`Duration::ZERO`, like `Mcp::tool_timeout`).
    n.checked_mul(unit_ms).ok_or_else(bad)
}

impl Parse for McpToolArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut args = McpToolArgs::default();
        for meta in Punctuated::<Meta, Token![,]>::parse_terminated(input)? {
            match &meta {
                Meta::Path(p) if p.is_ident("read_only") => args.read_only = true,
                Meta::Path(p) if p.is_ident("destructive") => args.destructive = true,
                Meta::Path(p) if p.is_ident("idempotent") => args.idempotent = true,
                Meta::Path(p) if p.is_ident("output_schema") => args.output_schema = true,
                Meta::Path(p) if p.is_ident("read") || p.is_ident("write") => {
                    if args.scope.is_some() {
                        return Err(syn::Error::new_spanned(
                            p,
                            "a tool has one scope class: use one of `read`, `write` or `scope = \"…\"`",
                        ));
                    }
                    args.scope = Some(if p.is_ident("read") {
                        McpToolScope::Read
                    } else {
                        McpToolScope::Write
                    });
                }
                Meta::NameValue(nv) if nv.path.is_ident("scope") => {
                    if args.scope.is_some() {
                        return Err(syn::Error::new_spanned(
                            nv,
                            "a tool has one scope class: use one of `read`, `write` or `scope = \"…\"`",
                        ));
                    }
                    let scope = expr_str(&nv.value)?;
                    let valid = !scope.is_empty()
                        && scope.bytes().all(|b| {
                            b == 0x21 || (0x23..=0x5B).contains(&b) || (0x5D..=0x7E).contains(&b)
                        });
                    if !valid {
                        return Err(syn::Error::new_spanned(
                            &nv.value,
                            "`scope` must be one OAuth scope: not empty, with no space, quote or backslash",
                        ));
                    }
                    args.scope = Some(McpToolScope::Named(scope));
                }
                Meta::NameValue(nv) if nv.path.is_ident("title") => {
                    args.title = Some(expr_str(&nv.value)?);
                }
                Meta::NameValue(nv) if nv.path.is_ident("timeout") => {
                    args.timeout_ms = Some(parse_timeout_ms(&nv.value)?);
                }
                Meta::NameValue(nv) if nv.path.is_ident("name") => {
                    args.name = Some(expr_str(&nv.value)?);
                }
                Meta::NameValue(nv) if nv.path.is_ident("description") => {
                    args.description = Some(expr_str(&nv.value)?);
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "unknown #[mcp_tool] argument; expected `read_only`, `destructive`, \
                         `idempotent`, `read`, `write`, `scope = \"…\"`, `output_schema`, `name = \"…\"`, `title = \"…\"`, \
                         `timeout = \"30s\"`, or `description = \"…\"`",
                    ));
                }
            }
        }
        Ok(args)
    }
}

fn expand_mcp_tool(args: McpToolArgs, func: ItemFn) -> syn::Result<TokenStream2> {
    let mcp = mcp_path();

    if func.sig.generics.params.iter().next().is_some() {
        return Err(syn::Error::new_spanned(
            &func.sig.generics,
            "#[mcp_tool] does not support generic functions",
        ));
    }
    ensure_result_return(
        &func.sig,
        "#[mcp_tool] functions must return `Result<T, onrush_core::Error>` (any `Result` alias \
         works) — `Ok` becomes the JSON tool result, `Err` the tool error",
    )?;

    let vis = func.vis.clone();
    let fn_ident = func.sig.ident.clone();
    let asyncness = func.sig.asyncness.is_some();
    let tool_name = args.name.clone().unwrap_or_else(|| fn_ident.to_string());

    // Description: an explicit `description = …` wins, else the doc comment, else the name.
    let description = match args.description.clone() {
        Some(d) => d,
        None => doc_string(&func.attrs),
    };
    let description = if description.is_empty() {
        tool_name.clone()
    } else {
        description
    };

    // Split inputs into an optional leading `McpCtx` and the JSON-derived arguments.
    let mut ctx_pass: Option<TokenStream2> = None;
    let mut arg_idents: Vec<Ident> = Vec::new();
    let mut schema_entries: Vec<TokenStream2> = Vec::new();
    let mut extractions: Vec<TokenStream2> = Vec::new();

    for (i, input) in func.sig.inputs.iter().enumerate() {
        let FnArg::Typed(pt) = input else {
            return Err(syn::Error::new_spanned(
                input,
                "#[mcp_tool] functions cannot take `self`",
            ));
        };
        if i == 0
            && let Some(by_ref) = ctx_kind(&pt.ty)
        {
            ctx_pass = Some(if by_ref {
                quote!(&__ctx)
            } else {
                quote!(__ctx)
            });
            continue;
        }
        // A context parameter anywhere but first would fall through into the JSON-argument
        // path and fail as an inscrutable `ArgSchema`/`Deserialize` trait-solver wall — name
        // the actual problem instead.
        if ctx_kind(&pt.ty).is_some() {
            return Err(syn::Error::new_spanned(
                pt,
                "the McpCtx parameter must be first — move it ahead of the other parameters",
            ));
        }
        let Pat::Ident(pat_ident) = &*pt.pat else {
            return Err(syn::Error::new_spanned(
                &pt.pat,
                "#[mcp_tool] arguments must be simple identifiers",
            ));
        };
        let ident = pat_ident.ident.clone();
        let name = ident.to_string();
        let ty = &*pt.ty;
        let optional = is_option_type(ty);
        let required = !optional;
        let inner = if optional {
            option_inner(ty).unwrap_or(ty)
        } else {
            ty
        };
        let param_description = param_description(&pt.attrs)?;
        let fragment = quote!(<#inner as #mcp::schema::ArgSchema>::arg_schema());
        let fragment = match param_description {
            Some(d) => quote!(#mcp::macro_support::described(#fragment, #d)),
            None => fragment,
        };

        schema_entries.push(quote! {
            (#name, #fragment, #required)
        });
        if optional {
            extractions.push(quote! {
                let #ident: #ty = match #mcp::macro_support::tool_optional_arg(&__args, #name) {
                    ::std::result::Result::Ok(v) => v,
                    ::std::result::Result::Err(r) => return ::std::result::Result::Ok(r),
                };
            });
        } else {
            extractions.push(quote! {
                let #ident: #ty = match #mcp::macro_support::tool_arg(&__args, #name) {
                    ::std::result::Result::Ok(v) => v,
                    ::std::result::Result::Err(r) => return ::std::result::Result::Ok(r),
                };
            });
        }
        arg_idents.push(ident);
    }

    // The original function, nested + renamed, called by the handler.
    let mut impl_fn = func.clone();
    impl_fn.sig.ident = Ident::new("__impl", func.sig.ident.span());
    impl_fn.vis = syn::Visibility::Inherited;
    // `#[arg(..)]` is ours and `///` on a parameter is not accepted by rustc: both were read
    // above, so strip them before the function is compiled.
    for input in &mut impl_fn.sig.inputs {
        if let FnArg::Typed(pt) = input {
            pt.attrs
                .retain(|a| !a.path().is_ident("doc") && !a.path().is_ident("arg"));
        }
    }

    let mut call_args: Vec<TokenStream2> = Vec::new();
    if let Some(ctx) = &ctx_pass {
        call_args.push(ctx.clone());
    }
    for id in &arg_idents {
        call_args.push(quote!(#id));
    }
    let call = quote!(__impl(#(#call_args),*));
    let call = if asyncness { quote!(#call.await) } else { call };
    let ctx_param = if ctx_pass.is_some() {
        quote!(__ctx)
    } else {
        quote!(_ctx)
    };
    // The `__args` binding is only read when the tool has JSON arguments to extract; name it
    // `_args` otherwise so a context-only or no-arg tool doesn't warn on an unused parameter.
    let args_param = if arg_idents.is_empty() {
        quote!(_args)
    } else {
        quote!(__args)
    };

    let annotations = if args.read_only || args.destructive || args.idempotent {
        let ro = opt_true(args.read_only);
        let de = opt_true(args.destructive);
        let id = opt_true(args.idempotent);
        quote! {
            __tool = __tool.with_annotations(#mcp::ToolAnnotations {
                title: ::std::option::Option::None,
                read_only_hint: #ro,
                destructive_hint: #de,
                idempotent_hint: #id,
            });
        }
    } else {
        quote! {}
    };

    let title = args.title.as_ref().map(|t| {
        quote! { __tool = __tool.with_title(#t); }
    });
    let scope = args.scope.as_ref().map(|c| {
        let class = match c {
            McpToolScope::Read => quote!(#mcp::ToolScope::Read),
            McpToolScope::Write => quote!(#mcp::ToolScope::Write),
            McpToolScope::Named(n) => {
                quote!(#mcp::ToolScope::Named(::std::string::String::from(#n)))
            }
        };
        quote! { __tool = __tool.with_scope(#class); }
    });
    let timeout = args.timeout_ms.map(|ms| {
        quote! { __tool = __tool.with_timeout(::std::time::Duration::from_millis(#ms)); }
    });
    let output_schema = if args.output_schema {
        let ok_ty = result_ok_type(&func.sig).ok_or_else(|| {
            syn::Error::new_spanned(
                &func.sig.output,
                "`output_schema` needs the return type spelled `Result<T, …>` so the macro can \
                 find `T` (a type alias that hides it can't be read)",
            )
        })?;
        Some(quote! {
            __tool = __tool.with_output_schema(
                <#ok_ty as #mcp::schema::ArgSchema>::output_schema(),
            );
        })
    } else {
        None
    };

    // Carry the doc comment onto the factory so `name`'s rustdoc reads naturally.
    let doc_attrs: Vec<&Attribute> = func
        .attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .collect();

    Ok(quote! {
        #(#doc_attrs)*
        #vis fn #fn_ident() -> #mcp::ToolDef {
            #impl_fn

            let __schema = #mcp::macro_support::object_schema(::std::vec![ #(#schema_entries),* ]);
            let mut __tool = #mcp::ToolDef::from_handler(
                #tool_name,
                #description,
                __schema,
                move |#ctx_param, #args_param| async move {
                    #(#extractions)*
                    ::std::result::Result::Ok(#mcp::macro_support::tool_result_named(#tool_name, #call))
                },
            );
            #annotations
            #title
            #timeout
            #scope
            #output_schema
            __tool
        }
    })
}

/// The `T` of a signature's `-> Result<T, …>` (the first type argument of the last path
/// segment), if it is written out.
fn result_ok_type(sig: &syn::Signature) -> Option<&Type> {
    let syn::ReturnType::Type(_, ty) = &sig.output else {
        return None;
    };
    let Type::Path(tp) = &**ty else { return None };
    let syn::PathArguments::AngleBracketed(args) = &tp.path.segments.last()?.arguments else {
        return None;
    };
    args.args.iter().find_map(|a| match a {
        syn::GenericArgument::Type(t) => Some(t),
        _ => None,
    })
}

/// A parameter's description: `#[arg(description = "…")]` if present (it wins), else its `///`
/// doc comment, else none. Any other `#[arg(..)]` key, a repeated key or a repeated `#[arg]` is
/// a compile error.
fn param_description(attrs: &[Attribute]) -> syn::Result<Option<String>> {
    let mut explicit: Option<String> = None;
    for attr in attrs.iter().filter(|a| a.path().is_ident("arg")) {
        let metas = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
        for meta in &metas {
            match meta {
                Meta::NameValue(nv) if nv.path.is_ident("description") => {
                    if explicit.is_some() {
                        return Err(syn::Error::new_spanned(
                            nv,
                            "`description` is given twice for this parameter",
                        ));
                    }
                    explicit = Some(expr_str(&nv.value)?);
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "unknown #[arg] option; expected `description = \"…\"`",
                    ));
                }
            }
        }
    }
    if explicit.is_some() {
        return Ok(explicit);
    }
    let doc = doc_string(attrs);
    Ok((!doc.is_empty()).then_some(doc))
}

/// Pull a string out of an attribute's `= "value"` expression.
fn expr_str(expr: &syn::Expr) -> syn::Result<String> {
    if let syn::Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(s),
        ..
    }) = expr
    {
        Ok(s.value())
    } else {
        Err(syn::Error::new_spanned(expr, "expected a string literal"))
    }
}

/// The joined text of a function's `///` doc comments (each line trimmed).
fn doc_string(attrs: &[Attribute]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("doc")
            && let Meta::NameValue(nv) = &attr.meta
            && let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) = &nv.value
        {
            lines.push(s.value().trim().to_string());
        }
    }
    lines.join(" ").trim().to_string()
}

/// Whether a parameter type is the call context: `Some(false)` for `McpCtx` (by value),
/// `Some(true)` for `&McpCtx`, `None` otherwise.
fn ctx_kind(ty: &Type) -> Option<bool> {
    match ty {
        Type::Reference(r) => is_mcp_ctx(&r.elem).then_some(true),
        other => is_mcp_ctx(other).then_some(false),
    }
}

/// Whether a type is written as `McpCtx` (best-effort, last path segment).
fn is_mcp_ctx(ty: &Type) -> bool {
    matches!(ty, Type::Path(tp) if tp.path.segments.last().is_some_and(|s| s.ident == "McpCtx"))
}

/// Whether a type is written as `Result<…>` (best-effort, last path segment, so any
/// `Result` alias like `onrush_core::Result<T>` counts).
fn is_result_type(ty: &Type) -> bool {
    matches!(ty, Type::Path(tp) if tp.path.segments.last().is_some_and(|s| s.ident == "Result"))
}

/// Require a `Result<…>` return type, checked syntactically like [`is_mcp_ctx`]. Without
/// this, a non-`Result` return surfaces as an E0308 spanned at the *attribute* — with rustc
/// suggesting the nonsense `Ok(#[mcp_tool])` — instead of a message naming what the macro
/// needs. `message` is the macro-specific explanation.
fn ensure_result_return(sig: &syn::Signature, message: &str) -> syn::Result<()> {
    match &sig.output {
        syn::ReturnType::Type(_, ty) if is_result_type(ty) => Ok(()),
        syn::ReturnType::Type(_, ty) => Err(syn::Error::new_spanned(ty, message)),
        syn::ReturnType::Default => Err(syn::Error::new(sig.ident.span(), message)),
    }
}

/// The `T` of a `BelongsTo<T>` / `Deferred<T>` field type, unwrapped one level only (so a
/// nullable `BelongsTo<Option<T>>` yields `Option<T>`, which `#[rush(parent)]` refuses).
fn deferred_inner(ty: &Type) -> Option<Type> {
    let Type::Path(tp) = ty else { return None };
    let seg = tp.path.segments.last()?;
    if seg.ident != "BelongsTo" && seg.ident != "Deferred" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &seg.arguments else {
        return None;
    };
    args.args.iter().find_map(|a| match a {
        syn::GenericArgument::Type(t) => Some(t.clone()),
        _ => None,
    })
}

/// The inner type of `Option<T>`, if `ty` is written as `Option<…>`.
fn option_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(tp) = ty else { return None };
    let seg = tp.path.segments.last()?;
    if seg.ident != "Option" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &seg.arguments else {
        return None;
    };
    args.args.iter().find_map(|a| match a {
        syn::GenericArgument::Type(t) => Some(t),
        _ => None,
    })
}

/// `Some(true)` as an `Option<bool>` token stream when `b`, else `None` — for tool annotations.
fn opt_true(b: bool) -> TokenStream2 {
    if b {
        quote!(::std::option::Option::Some(true))
    } else {
        quote!(::std::option::Option::None)
    }
}

/// The path to `onrush_mcp`, resolved like [`orm_path`]: a direct `onrush-mcp` dependency, the
/// `onrush` umbrella (`onrush::mcp`), or the crate itself (onrush-mcp's own tests/doctests).
fn mcp_path() -> TokenStream2 {
    if let Ok(found) = crate_name("onrush-mcp") {
        return match found {
            FoundCrate::Itself => quote!(::onrush_mcp),
            FoundCrate::Name(name) => {
                let id = Ident::new(&name, Span::call_site());
                quote!(::#id)
            }
        };
    }
    match crate_name("onrush") {
        Ok(FoundCrate::Itself) => quote!(crate::mcp),
        Ok(FoundCrate::Name(name)) => {
            let id = Ident::new(&name, Span::call_site());
            quote!(::#id::mcp)
        }
        Err(_) => quote!(::onrush_mcp),
    }
}

// =============================================================================
// #[derive(ArgSchema)] — an object schema from a struct's named fields
// =============================================================================

/// Derive `onrush_mcp::ArgSchema` for a struct with named fields, so it can be used as a
/// `#[mcp_tool]` object parameter — see issue #172: without this, an object parameter has no
/// way to advertise its shape short of hand-writing `impl ArgSchema`, so authors reach for
/// `serde_json::Value` instead. `Value`'s schema is the empty object (`{}`) — honest ("accepts
/// anything"), but a client sees no signal that a *structured* argument is wanted and may
/// serialize it as a string, which fails the server's own deserialization on every call.
///
/// Reuses exactly the rule `#[mcp_tool]` already applies to a function's parameters, because a
/// struct field is the same kind of thing: field type resolves through `ArgSchema` (so nesting
/// a type that also derives `ArgSchema` "just works"), a bare field is `required`, an
/// `Option<T>` field is not. There is no separate convention to learn.
///
/// **Field docs are descriptions.** A field's `///` doc comment becomes that property's
/// `description` (lines joined with a space), the same as a `///` on an `#[mcp_tool]`
/// parameter. A flattened field's docs are ignored: it has no property of its own.
///
/// **`#[serde(...)]`:** a schema that disagrees with what serde actually deserializes is worse
/// than no schema, so each attribute is reflected faithfully, accepted where it cannot affect
/// deserialization, or rejected — never silently mis-described.
/// - `rename = "..."` — the schema property (and `required` entry, if any) uses the renamed
///   wire name, matching what serde actually reads.
/// - `default` (bare or `= "path"`), field- or container-level — the field is dropped from
///   `required`: a missing key still deserializes, via `Default::default()` or the named
///   function. The field's own schema is unchanged; only its required-ness moves.
/// - `flatten` — serde merges the flattened type's keys into the *same* JSON object rather than
///   nesting them under the field's name, so the schema does the same: at the generated
///   `arg_schema()` call, the flattened field's own `properties`/`required` are copied straight
///   into the parent's (see `onrush_mcp::macro_support::merge_flattened`; on a name collision
///   the parent's property wins, matching serde's precedence). Rejected on an `Option<T>`
///   field: serde makes an optional flattened group all-or-nothing *with silent data loss* — a
///   payload carrying only some of the inner type's keys deserializes to `None` and drops the
///   keys it did carry — and no flat `required` list can describe that honestly. A flattened
///   *map* (`HashMap<String, V>`, serde's catch-all for every remaining key) contributes no
///   named properties — it has none — and only its member schema, if the members are typed,
///   carries over as the parent's `additionalProperties`.
/// - `skip` — the field is invisible to serde, so it is invisible here too: no `properties`
///   entry, no `required` entry, and its type is never referenced (it need not even implement
///   `ArgSchema`, mirroring serde's own requirement of `Default` instead).
/// - `deny_unknown_fields` (container-level) — exactly `"additionalProperties": false`.
///   Rejected in combination with `flatten`, which serde itself documents as unsupported.
/// - `alias` — accepted and not reflected: purely additive (the canonical name the schema
///   advertises stays an honest subset of what serde accepts).
/// - `skip_serializing`, `skip_serializing_if` — no effect on `arg_schema()` (they cannot change
///   what deserializes), but they shape the generated `output_schema()`; see below.
///
/// **`output_schema()`** describes what the type *serializes* to, since that is what a tool's
/// `structuredContent` must conform to ("Servers MUST provide structured results that conform
/// to this schema"). It differs from `arg_schema()` in three ways: an `Option<T>` field is
/// nullable (`None` serializes to `null`) and, unless skipped, still `required` (the key is
/// always written); `skip_serializing_if` removes the field from `required`; `skip` and
/// `skip_serializing` omit the field. `default` does not relax `required` on output.
///
/// Anything else under `#[serde(...)]` (`rename_all`, `deserialize_with`, `with`, …) is a
/// compile error naming the attribute — not a guess.
///
/// A tuple struct, unit struct, enum, or generic type is also a compile error: none has named
/// fields to become `properties` keys (or, for an enum, a shape an object schema's flat
/// `properties`/`required` can express at all).
#[proc_macro_derive(ArgSchema, attributes(serde))]
pub fn derive_arg_schema(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_arg_schema(input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// A field's parsed `#[serde(...)]` attributes — see [`derive_arg_schema`] for what each does
/// to the generated schema and why. `rename` carries the renamed string; the rest are markers,
/// so only their span (for error reporting) is kept.
#[derive(Default)]
struct FieldSerde {
    rename: Option<(String, Span)>,
    default: Option<Span>,
    flatten: Option<Span>,
    skip: Option<Span>,
    skip_serializing: Option<Span>,
    skip_serializing_if: Option<Span>,
}

/// The `#[serde(...)]` field-attribute vocabulary [`derive_arg_schema`] reflects in the schema,
/// plus the attributes it accepts without reflecting in `arg_schema()`: `alias` is purely
/// additive (the canonical name stays an honest subset of what serde accepts), and
/// `skip_serializing`/`skip_serializing_if` affect only serialization, which only the
/// generated `output_schema()` reflects.
const SERDE_FIELD_ATTRS: &[&str] = &[
    "rename",
    "default",
    "flatten",
    "skip",
    "alias",
    "skip_serializing",
    "skip_serializing_if",
];

/// The `#[serde(...)]` container-attribute vocabulary [`derive_arg_schema`] reflects:
/// `default`, applied to every field that doesn't override it (serde has no way for a field to
/// opt back out of a container-level default, so neither does this), and `deny_unknown_fields`,
/// which is exactly JSON Schema's `"additionalProperties": false`.
const SERDE_CONTAINER_ATTRS: &[&str] = &["default", "deny_unknown_fields"];

/// A `#[serde(...)]` attribute this derive doesn't understand, at either level. Reported at the
/// attribute rather than silently ignored — see [`derive_arg_schema`]'s doc comment for why.
fn unsupported_serde_attr(path: &syn::Path, level: &str, valid: &[&str]) -> String {
    let list = valid
        .iter()
        .map(|v| format!("`{v}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let name = path
        .get_ident()
        .map(|i| i.to_string())
        .unwrap_or_else(|| "...".to_string());
    format!(
        "#[derive(ArgSchema)] doesn't understand `#[serde({name})]` on a {level} — only {list} \
         are supported here; remove it, or hand-write `impl ArgSchema for YourType` (see \
         onrush_mcp::schema)"
    )
}

/// Parse a field's `#[serde(...)]` attributes into the four this derive reflects (`rename`,
/// `default`, `flatten`, `skip`), consuming the deserialization-irrelevant ones (`alias`,
/// `skip_serializing`, `skip_serializing_if`) and rejecting anything else at the offending
/// attribute.
fn parse_field_serde(attrs: &[Attribute]) -> syn::Result<FieldSerde> {
    let mut fs = FieldSerde::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("serde")) {
        attr.parse_nested_meta(|meta| {
            let span = meta.path.span();
            if meta.path.is_ident("rename") {
                // serde's split form — `rename(serialize = "...", deserialize = "...")` — is a
                // parse error below (`meta.value()` wants `=`), which without this arm reports
                // a bare "expected `=`" that never mentions ArgSchema.
                if meta.input.peek(syn::token::Paren) {
                    return Err(syn::Error::new(
                        span,
                        "#[derive(ArgSchema)] doesn't understand serde's split \
                         `rename(serialize = ..., deserialize = ...)` form — use \
                         `rename = \"...\"`, or hand-write `impl ArgSchema for YourType` (see \
                         onrush_mcp::schema)",
                    ));
                }
                fs.rename = Some((meta.value()?.parse::<syn::LitStr>()?.value(), span));
            } else if meta.path.is_ident("default") {
                // Bare `default` or `default = "path::to::fn"` — either way the field can be
                // absent from the wire, so only its required-ness changes; the function name
                // (if any) doesn't affect the schema and is just consumed here.
                if meta.input.peek(Token![=]) {
                    let _: proc_macro2::TokenStream = meta.value()?.parse()?;
                }
                fs.default = Some(span);
            } else if meta.path.is_ident("flatten") {
                fs.flatten = Some(span);
            } else if meta.path.is_ident("skip") {
                fs.skip = Some(span);
            } else if meta.path.is_ident("alias") {
                // Accepted, not reflected in `arg_schema` — purely additive on input.
                let _: syn::LitStr = meta.value()?.parse()?;
            } else if meta.path.is_ident("skip_serializing_if") {
                // Not an input concern; `output_schema` drops the field from `required`.
                let _: syn::LitStr = meta.value()?.parse()?;
                fs.skip_serializing_if = Some(span);
            } else if meta.path.is_ident("skip_serializing") {
                // Not an input concern; `output_schema` omits the field.
                fs.skip_serializing = Some(span);
            } else {
                return Err(meta.error(unsupported_serde_attr(
                    &meta.path,
                    "field",
                    SERDE_FIELD_ATTRS,
                )));
            }
            Ok(())
        })?;
    }
    Ok(fs)
}

/// The struct's own `#[serde(...)]` attributes this derive reflects: `default` makes every
/// field optional unless a field-level attribute already does; `deny_unknown_fields` becomes
/// `"additionalProperties": false`. Spans are kept for error reporting (`deny_unknown_fields` +
/// `flatten` is rejected at expansion, once the fields have been seen).
#[derive(Default)]
struct ContainerSerde {
    default: Option<Span>,
    deny_unknown_fields: Option<Span>,
}

/// Parse the struct's own `#[serde(...)]` attributes — see [`ContainerSerde`].
fn parse_container_serde(attrs: &[Attribute]) -> syn::Result<ContainerSerde> {
    let mut cs = ContainerSerde::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("serde")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("default") {
                if meta.input.peek(Token![=]) {
                    let _: proc_macro2::TokenStream = meta.value()?.parse()?;
                }
                cs.default = Some(meta.path.span());
                Ok(())
            } else if meta.path.is_ident("deny_unknown_fields") {
                cs.deny_unknown_fields = Some(meta.path.span());
                Ok(())
            } else {
                Err(meta.error(unsupported_serde_attr(
                    &meta.path,
                    "struct",
                    SERDE_CONTAINER_ATTRS,
                )))
            }
        })?;
    }
    Ok(cs)
}

fn expand_arg_schema(input: DeriveInput) -> syn::Result<TokenStream2> {
    let mcp = mcp_path();
    let name = &input.ident;

    // Same reasoning as `#[mcp_tool]`'s identical guard (see its comment): nothing generated
    // below carries a type parameter, so a generic struct would otherwise fail deep inside the
    // generated `impl`, not here at the derive.
    if input.generics.params.iter().next().is_some() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "#[derive(ArgSchema)] does not support generic types or lifetimes — an MCP argument \
             type is a concrete, 'static shape",
        ));
    }

    let named = match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(named) => &named.named,
            Fields::Unnamed(_) => {
                return Err(syn::Error::new_spanned(
                    name,
                    "#[derive(ArgSchema)] requires named fields — a tuple struct has no field \
                     names to become JSON Schema `properties` keys; add names, or hand-write \
                     `impl ArgSchema for YourType` (see onrush_mcp::schema)",
                ));
            }
            Fields::Unit => {
                return Err(syn::Error::new_spanned(
                    name,
                    "#[derive(ArgSchema)] requires named fields — a unit struct has none to \
                     describe; hand-write `impl ArgSchema for YourType` (see onrush_mcp::schema)",
                ));
            }
        },
        Data::Enum(_) => {
            return Err(syn::Error::new_spanned(
                name,
                "#[derive(ArgSchema)] does not support enums — a flat `properties`/`required` \
                 object schema can't express a tagged union; hand-write `impl ArgSchema for \
                 YourType` (an `anyOf` schema, most likely — see onrush_mcp::schema)",
            ));
        }
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                name,
                "#[derive(ArgSchema)] does not support unions",
            ));
        }
    };

    let container = parse_container_serde(&input.attrs)?;

    let mut schema_entries: Vec<TokenStream2> = Vec::new();
    let mut flatten_merges: Vec<TokenStream2> = Vec::new();
    let mut out_entries: Vec<TokenStream2> = Vec::new();
    let mut out_merges: Vec<TokenStream2> = Vec::new();

    for field in named {
        // Guaranteed by `Fields::Named` above — every field in it has an ident.
        let ident = field.ident.as_ref().expect("named field has an ident");
        let fs = parse_field_serde(&field.attrs)?;
        let ty = &field.ty;

        if fs.skip.is_some() {
            if let Some(flatten_span) = fs.flatten {
                return Err(syn::Error::new(
                    flatten_span,
                    "#[serde(flatten)] and #[serde(skip)] cannot combine on the same field",
                ));
            }
            continue; // Invisible to serde, so invisible here: no properties/required entry.
        }

        if let Some(flatten_span) = fs.flatten {
            if let Some((_, rename_span)) = fs.rename {
                return Err(syn::Error::new(
                    rename_span,
                    "#[serde(rename)] has no effect on a #[serde(flatten)] field — flatten has \
                     no key of its own to rename; drop one or the other",
                ));
            }
            if let Some(default_span) = fs.default {
                return Err(syn::Error::new(
                    default_span,
                    "#[serde(default)] is not supported on a #[serde(flatten)] field — the \
                     flattened type's own fields already carry their own required-ness",
                ));
            }
            if is_option_type(ty) {
                return Err(syn::Error::new(
                    flatten_span,
                    "#[serde(flatten)] on an Option<T> is not supported — serde makes an \
                     optional flattened group all-or-nothing with silent data loss (a payload \
                     carrying only some of the inner type's keys deserializes to `None` and \
                     drops the keys it did carry), and no flat `required` list can describe \
                     that honestly; drop the Option, or drop flatten",
                ));
            }
            if let Some(deny_span) = container.deny_unknown_fields {
                return Err(syn::Error::new(
                    deny_span,
                    "#[serde(deny_unknown_fields)] cannot combine with #[serde(flatten)] — \
                     serde itself documents the combination as unsupported (the flattened \
                     field consumes the \"unknown\" keys), so there is no behaviour for \
                     `additionalProperties: false` to describe",
                ));
            }
            flatten_merges.push(quote! {
                #mcp::macro_support::merge_flattened(
                    &mut __schema,
                    <#ty as #mcp::schema::ArgSchema>::arg_schema(),
                );
            });
            if let Some(span) = fs.skip_serializing_if {
                return Err(syn::Error::new(
                    span,
                    "#[serde(skip_serializing_if)] is not supported on a #[serde(flatten)] field \
                     — the output schema cannot say whether the flattened group's keys appear; \
                     drop one or the other",
                ));
            }
            // `skip_serializing` leaves the whole group out of the serialized value, so the
            // output schema leaves it out too (the input schema keeps it: deserializing reads it).
            if fs.skip_serializing.is_none() {
                out_merges.push(quote! {
                    #mcp::macro_support::merge_flattened(
                        &mut __schema,
                        <#ty as #mcp::schema::ArgSchema>::output_schema(),
                    );
                });
            }
            continue;
        }

        let wire_name = fs
            .rename
            .map(|(name, _)| name)
            .unwrap_or_else(|| ident.to_string());
        let is_opt = is_option_type(ty);
        let inner: &Type = if is_opt {
            option_inner(ty).unwrap_or(ty)
        } else {
            ty
        };
        let required = !(is_opt || fs.default.is_some() || container.default.is_some());
        let fragment = quote!(<#inner as #mcp::schema::ArgSchema>::arg_schema());
        let doc = doc_string(&field.attrs);
        let fragment = if doc.is_empty() {
            fragment
        } else {
            quote!(#mcp::macro_support::described(#fragment, #doc))
        };

        schema_entries.push(quote! {
            (#wire_name, #fragment, #required)
        });

        if fs.skip_serializing.is_none() {
            // Serialization always writes the key (a `None` as `null`) unless
            // `skip_serializing_if` leaves it out, so `required` ignores `default`/`Option`.
            let out_required = fs.skip_serializing_if.is_none();
            let out_fragment = quote!(<#ty as #mcp::schema::ArgSchema>::output_schema());
            let out_fragment = if doc.is_empty() {
                out_fragment
            } else {
                quote!(#mcp::macro_support::described(#out_fragment, #doc))
            };
            out_entries.push(quote! {
                (#wire_name, #out_fragment, #out_required)
            });
        }
    }

    // `deny_unknown_fields` is exactly JSON Schema's closed object. Never set alongside a
    // flatten merge — the combination was rejected above.
    let deny_unknown = container.deny_unknown_fields.map(|_| {
        quote! {
            __schema["additionalProperties"] = #mcp::schema::Value::Bool(false);
        }
    });

    // Only bind `__schema` mutably when something merges into it after assembly (a `flatten`
    // field, or `deny_unknown_fields`) — the common case has neither, and a needless `mut`
    // would be its own clippy warning.
    let body = if flatten_merges.is_empty() && deny_unknown.is_none() {
        quote! {
            #mcp::macro_support::object_schema(::std::vec![ #(#schema_entries),* ])
        }
    } else {
        quote! {
            let mut __schema =
                #mcp::macro_support::object_schema(::std::vec![ #(#schema_entries),* ]);
            #(#flatten_merges)*
            #deny_unknown
            __schema
        }
    };

    let out_body = if out_merges.is_empty() && deny_unknown.is_none() {
        quote! {
            #mcp::macro_support::object_schema(::std::vec![ #(#out_entries),* ])
        }
    } else {
        quote! {
            let mut __schema =
                #mcp::macro_support::object_schema(::std::vec![ #(#out_entries),* ]);
            #(#out_merges)*
            #deny_unknown
            __schema
        }
    };

    Ok(quote! {
        impl #mcp::schema::ArgSchema for #name {
            fn arg_schema() -> #mcp::schema::Value {
                #body
            }

            fn output_schema() -> #mcp::schema::Value {
                #out_body
            }
        }
    })
}

// =============================================================================
// #[mcp_resource] and #[mcp_prompt] — shared param splitting + the two macros
// =============================================================================

/// A function parameter destined to become a tool/resource/prompt input.
struct ParamInfo {
    ident: Ident,
    ty: Type,
    optional: bool,
}

/// The parsed inputs of an authored function: an optional leading `McpCtx` (as the token to
/// pass at the call site) and the remaining value parameters.
struct ParsedParams {
    ctx_pass: Option<TokenStream2>,
    params: Vec<ParamInfo>,
}

fn split_params(sig: &syn::Signature) -> syn::Result<ParsedParams> {
    let mut ctx_pass = None;
    let mut params = Vec::new();
    for (i, input) in sig.inputs.iter().enumerate() {
        let FnArg::Typed(pt) = input else {
            return Err(syn::Error::new_spanned(
                input,
                "an authored MCP function cannot take `self`",
            ));
        };
        if i == 0
            && let Some(by_ref) = ctx_kind(&pt.ty)
        {
            ctx_pass = Some(if by_ref {
                quote!(&__ctx)
            } else {
                quote!(__ctx)
            });
            continue;
        }
        // Same guard as `#[mcp_tool]`: a misplaced context parameter would otherwise be
        // treated as a value argument and fail far away from the actual mistake.
        if ctx_kind(&pt.ty).is_some() {
            return Err(syn::Error::new_spanned(
                pt,
                "the McpCtx parameter must be first — move it ahead of the other parameters",
            ));
        }
        let Pat::Ident(pi) = &*pt.pat else {
            return Err(syn::Error::new_spanned(
                &pt.pat,
                "MCP function arguments must be simple identifiers",
            ));
        };
        params.push(ParamInfo {
            ident: pi.ident.clone(),
            ty: (*pt.ty).clone(),
            optional: is_option_type(&pt.ty),
        });
    }
    Ok(ParsedParams { ctx_pass, params })
}

/// The nested, renamed copy of the original function the generated factory calls.
fn impl_fn_of(func: &ItemFn) -> ItemFn {
    let mut impl_fn = func.clone();
    impl_fn.sig.ident = Ident::new("__impl", func.sig.ident.span());
    impl_fn.vis = syn::Visibility::Inherited;
    impl_fn
}

/// The `///` doc attributes carried onto a generated factory.
fn doc_attrs_of(func: &ItemFn) -> Vec<&Attribute> {
    func.attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .collect()
}

/// Expand the original function into a call expression (awaited when the function is async).
fn call_expr(func: &ItemFn, ctx_pass: &Option<TokenStream2>, params: &[ParamInfo]) -> TokenStream2 {
    let mut call_args: Vec<TokenStream2> = Vec::new();
    if let Some(ctx) = ctx_pass {
        call_args.push(ctx.clone());
    }
    for p in params {
        let id = &p.ident;
        call_args.push(quote!(#id));
    }
    let call = quote!(__impl(#(#call_args),*));
    if func.sig.asyncness.is_some() {
        quote!(#call.await)
    } else {
        call
    }
}

/// Build an MCP **resource** from an `async fn` returning `Result<String, onrush_core::Error>`.
///
/// `#[mcp_resource(uri = "post://{id}")]` declares the URI (fixed or a `{var}` template); a
/// template's `{var}`s are matched against function parameters of the same name (parsed via
/// `FromStr`), and the two sides must match one-for-one — a `{var}` without a parameter or a
/// parameter without a `{var}` is a compile error. An optional leading `McpCtx` parameter
/// receives the context. The returned `String` becomes the resource's text contents.
///
/// Return `Err(onrush_core::Error::not_found(...))` (or let `?` on `Repo::fetch_or_404`
/// propagate one) when `{id}` names a record that doesn't exist — it comes back to the client
/// as JSON-RPC `-32602`, the code the MCP spec requires for a missing resource. Any other
/// `Err` is `-32603`, with its detail redacted unless the error is otherwise public. Don't
/// reach for `Error::internal(...)` to report "no such record"; that collapses the two cases
/// the client needs to tell apart.
///
/// ```ignore
/// /// A single post as JSON.
/// #[mcp_resource(uri = "post://{id}", mime = "application/json")]
/// async fn one_post(ctx: McpCtx, id: Uuid) -> Result<String> {
///     // Read as the caller: a hidden post is a NotFound too.
///     let post = ctx.repo().as_actor(ctx.actor()).fetch_or_404::<Post>(id).await?; // -32602
///     Ok(serde_json::to_string(&post)?)
/// }
///
/// let mcp = Mcp::new("blog").mcp_resource(one_post).routes("/mcp");
/// ```
///
/// Options: `uri = "…"` (required), `name = "…"`, `description = "…"`, `mime = "…"`.
#[proc_macro_attribute]
pub fn mcp_resource(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as McpResourceArgs);
    let func = parse_macro_input!(item as ItemFn);
    match expand_mcp_resource(args, func) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

struct McpResourceArgs {
    uri: String,
    /// The span of the `uri = "…"` value — template/parameter mismatches point here.
    uri_span: Span,
    name: Option<String>,
    description: Option<String>,
    mime: Option<String>,
}

impl Parse for McpResourceArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let (mut uri, mut name, mut description, mut mime) = (None, None, None, None);
        for meta in Punctuated::<Meta, Token![,]>::parse_terminated(input)? {
            match &meta {
                Meta::NameValue(nv) if nv.path.is_ident("uri") => {
                    uri = Some((expr_str(&nv.value)?, nv.value.span()));
                }
                Meta::NameValue(nv) if nv.path.is_ident("name") => {
                    name = Some(expr_str(&nv.value)?)
                }
                Meta::NameValue(nv) if nv.path.is_ident("description") => {
                    description = Some(expr_str(&nv.value)?)
                }
                Meta::NameValue(nv) if nv.path.is_ident("mime") => {
                    mime = Some(expr_str(&nv.value)?)
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "unknown #[mcp_resource] argument; expected `uri = \"…\"`, `name = \"…\"`, \
                         `description = \"…\"`, or `mime = \"…\"`",
                    ));
                }
            }
        }
        let (uri, uri_span) = uri.ok_or_else(|| {
            syn::Error::new(Span::call_site(), "#[mcp_resource] requires `uri = \"…\"`")
        })?;
        Ok(McpResourceArgs {
            uri,
            uri_span,
            name,
            description,
            mime,
        })
    }
}

/// The `{var}` placeholder names in a URI template, in order of appearance.
fn uri_template_vars(template: &str) -> Vec<String> {
    let mut vars = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        rest = &rest[open + 1..];
        let Some(close) = rest.find('}') else { break };
        vars.push(rest[..close].to_string());
        rest = &rest[close + 1..];
    }
    vars
}

/// Cross-check the `uri = "…"` template's `{var}`s against the function's value parameters
/// (the leading `McpCtx`, already split off, doesn't count). A resource parameter is only
/// ever filled from the matched URI, so a mismatch on either side used to compile clean and
/// then fail *every* read at runtime with a -32602 ("missing path variable"). All mismatches
/// are reported together: missing parameters at the uri value, stray parameters at their
/// identifier.
fn check_uri_template(args: &McpResourceArgs, params: &[ParamInfo]) -> syn::Result<()> {
    let vars = uri_template_vars(&args.uri);
    let mut mismatch: Option<syn::Error> = None;
    let mut report = |e: syn::Error| match &mut mismatch {
        Some(prev) => prev.combine(e),
        None => mismatch = Some(e),
    };
    for var in &vars {
        if !params.iter().any(|p| p.ident == var.as_str()) {
            report(syn::Error::new(
                args.uri_span,
                format!(
                    "uri template declares {{{var}}} but the function has no `{var}` parameter"
                ),
            ));
        }
    }
    for p in params {
        let name = p.ident.to_string();
        if !vars.contains(&name) {
            report(syn::Error::new(
                p.ident.span(),
                format!(
                    "parameter `{name}` does not appear in the uri template — rename it to a \
                     template variable or add {{{name}}}"
                ),
            ));
        }
    }
    match mismatch {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn expand_mcp_resource(args: McpResourceArgs, func: ItemFn) -> syn::Result<TokenStream2> {
    let mcp = mcp_path();
    if func.sig.generics.params.iter().next().is_some() {
        return Err(syn::Error::new_spanned(
            &func.sig.generics,
            "#[mcp_resource] does not support generic functions",
        ));
    }
    ensure_result_return(
        &func.sig,
        "#[mcp_resource] functions must return `Result<String, onrush_core::Error>` (any \
         `Result` alias works) — the `String` becomes the resource text contents",
    )?;

    let vis = func.vis.clone();
    let fn_ident = func.sig.ident.clone();
    let name = args.name.clone().unwrap_or_else(|| fn_ident.to_string());
    let description = match args.description.clone() {
        Some(d) => d,
        None => doc_string(&func.attrs),
    };
    let uri = args.uri.clone();

    let ParsedParams { ctx_pass, params } = split_params(&func.sig)?;
    check_uri_template(&args, &params)?;
    let ctx_param = if ctx_pass.is_some() {
        quote!(__ctx)
    } else {
        quote!(_ctx)
    };
    // Template variables are pulled from the matched URI, not from JSON arguments.
    let extractions = params.iter().map(|p| {
        let ident = &p.ident;
        let ty = &p.ty;
        let name = ident.to_string();
        quote! { let #ident: #ty = #mcp::macro_support::path_var(&__match.vars, #name)?; }
    });
    let call = call_expr(&func, &ctx_pass, &params);

    let (mime_set, mime_opt) = match &args.mime {
        Some(m) => (
            quote!(__res = __res.mime(#m);),
            quote!(::std::option::Option::Some(#m.to_string())),
        ),
        None => (quote! {}, quote!(::std::option::Option::None)),
    };
    let describe_set = if description.is_empty() {
        quote! {}
    } else {
        quote!(__res = __res.describe(#description);)
    };

    let impl_fn = impl_fn_of(&func);
    let doc_attrs = doc_attrs_of(&func);

    Ok(quote! {
        #(#doc_attrs)*
        #vis fn #fn_ident() -> #mcp::McpResourceDef {
            #impl_fn

            let mut __res = #mcp::McpResourceDef::from_handler(
                #uri,
                #name,
                move |#ctx_param, __match| async move {
                    #(#extractions)*
                    #mcp::macro_support::resource_contents_from(#call, __match.uri, #mime_opt)
                },
            );
            #describe_set
            #mime_set
            __res
        }
    })
}

/// Build an MCP **prompt** from a function returning `Vec<PromptMessage>`.
///
/// Each parameter becomes a declared prompt argument (deserialized from the supplied
/// `arguments`; `Option<T>` ⇒ optional, else required); an optional leading `McpCtx` parameter
/// receives the context. The doc comment becomes the description.
///
/// ```ignore
/// /// Draft a social-media summary of a post.
/// #[mcp_prompt]
/// fn summarize(title: String, tone: Option<String>) -> Vec<PromptMessage> { /* … */ }
///
/// let mcp = Mcp::new("blog").prompt(summarize).routes("/mcp");
/// ```
///
/// Options: `name = "…"`, `description = "…"`.
#[proc_macro_attribute]
pub fn mcp_prompt(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as McpPromptArgs);
    let func = parse_macro_input!(item as ItemFn);
    match expand_mcp_prompt(args, func) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

#[derive(Default)]
struct McpPromptArgs {
    name: Option<String>,
    description: Option<String>,
}

impl Parse for McpPromptArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut args = McpPromptArgs::default();
        for meta in Punctuated::<Meta, Token![,]>::parse_terminated(input)? {
            match &meta {
                Meta::NameValue(nv) if nv.path.is_ident("name") => {
                    args.name = Some(expr_str(&nv.value)?)
                }
                Meta::NameValue(nv) if nv.path.is_ident("description") => {
                    args.description = Some(expr_str(&nv.value)?)
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "unknown #[mcp_prompt] argument; expected `name = \"…\"` or \
                         `description = \"…\"`",
                    ));
                }
            }
        }
        Ok(args)
    }
}

fn expand_mcp_prompt(args: McpPromptArgs, func: ItemFn) -> syn::Result<TokenStream2> {
    let mcp = mcp_path();
    if func.sig.generics.params.iter().next().is_some() {
        return Err(syn::Error::new_spanned(
            &func.sig.generics,
            "#[mcp_prompt] does not support generic functions",
        ));
    }
    // The generated handler wraps the returned messages in `Ok` itself, so a `Result` return
    // here is the *inverse* mistake of the tool/resource case — and would otherwise fail the
    // handler bound with a trait-solver wall pointing at the attribute.
    if let syn::ReturnType::Type(_, ty) = &func.sig.output
        && is_result_type(ty)
    {
        return Err(syn::Error::new_spanned(
            ty,
            "#[mcp_prompt] functions return `Vec<PromptMessage>` directly — drop the `Result`; \
             the macro wraps the messages for you",
        ));
    }

    let vis = func.vis.clone();
    let fn_ident = func.sig.ident.clone();
    let name = args.name.clone().unwrap_or_else(|| fn_ident.to_string());
    let description = match args.description.clone() {
        Some(d) => d,
        None => doc_string(&func.attrs),
    };

    let ParsedParams { ctx_pass, params } = split_params(&func.sig)?;
    let ctx_param = if ctx_pass.is_some() {
        quote!(__ctx)
    } else {
        quote!(_ctx)
    };
    let args_param = if params.is_empty() {
        quote!(_args)
    } else {
        quote!(__args)
    };

    let extractions = params.iter().map(|p| {
        let ident = &p.ident;
        let ty = &p.ty;
        let name = ident.to_string();
        if p.optional {
            quote! { let #ident: #ty = #mcp::macro_support::optional_arg(&__args, #name)?; }
        } else {
            quote! { let #ident: #ty = #mcp::macro_support::require_arg(&__args, #name)?; }
        }
    });
    let arg_decls = params.iter().map(|p| {
        let name = p.ident.to_string();
        let required = !p.optional;
        quote!(__prompt = __prompt.arg(#name, #required, ::std::option::Option::None);)
    });
    let call = call_expr(&func, &ctx_pass, &params);

    let describe_set = if description.is_empty() {
        quote! {}
    } else {
        quote!(__prompt = __prompt.describe(#description);)
    };

    let impl_fn = impl_fn_of(&func);
    let doc_attrs = doc_attrs_of(&func);

    Ok(quote! {
        #(#doc_attrs)*
        #vis fn #fn_ident() -> #mcp::PromptDef {
            #impl_fn

            let mut __prompt = #mcp::PromptDef::from_handler(
                #name,
                move |#ctx_param, #args_param| async move {
                    #(#extractions)*
                    ::std::result::Result::Ok(#call)
                },
            );
            #describe_set
            #(#arg_decls)*
            __prompt
        }
    })
}

// =============================================================================
// #[memoize] — per-request memoization, keyed by arguments, with in-flight dedup
// =============================================================================

/// The path to `onrush_web`, resolved the same way [`orm_path`]/[`mcp_path`] resolve
/// their crates: a direct `onrush-web` dependency, the `onrush` umbrella
/// (`onrush::web`), or the crate itself (onrush-web's own tests/doctests).
fn web_path() -> syn::Result<TokenStream2> {
    if let Ok(found) = crate_name("onrush-web") {
        return Ok(match found {
            FoundCrate::Itself => quote!(::onrush_web),
            FoundCrate::Name(name) => {
                let id = Ident::new(&name, proc_macro2::Span::call_site());
                quote!(::#id)
            }
        });
    }
    match crate_name("onrush") {
        Ok(FoundCrate::Itself) => Ok(quote!(crate::web)),
        Ok(FoundCrate::Name(name)) => {
            let id = Ident::new(&name, proc_macro2::Span::call_site());
            Ok(quote!(::#id::web))
        }
        Err(_) => Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            "This web macro needs `onrush-web` (or the `onrush` umbrella crate) as a direct \
             dependency of this crate — neither could be resolved. Add one to Cargo.toml.",
        )),
    }
}

/// Cache the result of a function for the duration of one request, keyed by its
/// arguments — the per-request equivalent of React's `cache()`. Call the same
/// function twice with the same arguments during one request and the body runs only
/// once; the second call returns the cached value. Concurrent callers with the same
/// arguments (two branches of a page rendering in parallel, say) share a single
/// in-flight computation instead of each starting their own.
///
/// Annotate any function — sync or `async` — whose **first** parameter is literally
/// named `cache` with type `&MemoCache`:
///
/// ```ignore
/// use onrush::prelude::*;
///
/// #[memoize]
/// async fn current_user(cache: &MemoCache, state: &AppState, user_id: Uuid) -> Option<User> {
///     state.repo().fetch::<User>(user_id).await.ok().flatten()
/// }
/// ```
///
/// (This exact shape — down to the database round trip — is compiled and run in
/// `tests/ui/pass/memoize_current_user_example.rs`; it's `ignore`d here only because
/// a doctest can't reach this crate's `onrush-web`/`onrush-orm` dev-dependencies the
/// way that pass case can. Keep the two in sync.)
///
/// Note what `current_user` does **not** take: `session: &Session` or `repo: &Repo`.
/// Neither is `Hash + Eq` (a session's contents aren't a meaningful cache key to
/// begin with) — pull the id you actually need out of the session in the *caller*
/// (`session.user_any_id()`, never the raw `_rush_user_id` text: its format is the
/// session's own business) and pass that as `user_id` instead; the
/// `#[memoize]` chapter in `docs/src/caching.md` shows the full round trip from a
/// controller. `AppState` is the one handle that *is* safe to pass straight through:
/// its clones
/// share one `Arc`, so it's `Eq`/`Hash` by pointer identity — see the impl docs on
/// `onrush_web::AppState` — which costs one pointer compare in the key path rather
/// than fragmenting the cache (every caller in one process passes the same handle).
///
/// The return type `T` is rewritten to `Arc<T>` — cheap to clone (one atomic
/// refcount bump) and, unlike a borrowed `&T`, usable anywhere in the request
/// without fighting a lifetime tied to some earlier call's stack frame (see the
/// `onrush_web::memoize` module docs
/// for why). Extract a `MemoCache` in a controller like any other extractor
/// (`cache: MemoCache`), share it with a live view's disconnected SSR mount via
/// `live_render_with_cache`, or hand it to a template global through the render
/// context — the pipeline installs one per request, so all three see the same cache.
///
/// Every argument after `cache` is part of the cache key; two calls hit the same
/// entry iff every argument is equal. **Borrowed arguments** (`&str` and friends)
/// don't clone on a cache hit — only a miss clones the value once, into the cache.
/// Each `#[memoize]` function gets its own cache slot, so two functions with
/// identical argument lists never collide.
///
/// Compile-time requirements (enforced with a targeted error naming the missing
/// trait, right at the argument or return type):
/// - An owned argument `T` needs `Clone + Hash + Eq + Send + Sync + 'static`.
/// - A borrowed argument `&P` needs `P: ToOwned` with `P::Owned: Hash + Eq + Send +
///   Sync + 'static` (`&str` and `&[T]` — where `T` qualifies — satisfy this out of
///   the box).
/// - The return type needs `Send + Sync + 'static`.
///
/// `#[memoize]` does not support generic functions, a `self` receiver, or `&mut`
/// arguments.
///
/// If a request never passes through `browser_pipeline`/`api_pipeline`, extracting
/// `MemoCache` still works but every extraction gets its own fresh, unshared cache —
/// in development this logs a warning naming the missing pipeline layer, the same as
/// extracting `Session` outside a pipeline.
#[proc_macro_attribute]
pub fn memoize(attr: TokenStream, item: TokenStream) -> TokenStream {
    if !attr.is_empty() {
        return syn::Error::new(
            proc_macro2::Span::call_site(),
            "#[memoize] does not take any arguments",
        )
        .to_compile_error()
        .into();
    }
    let func = parse_macro_input!(item as ItemFn);
    match expand_memoize(func) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// A single non-`cache` argument of a `#[memoize]`-annotated function, classified
/// into the owned/borrowed shapes the macro treats differently (see the module docs).
struct MemoizeArg {
    ident: Ident,
    /// `mut` if the original pattern was `mut x: T` — preserved on the parameter the
    /// original body (now `__memoize_impl`) actually runs against, since the body may
    /// rely on being able to reassign it.
    mut_tok: TokenStream2,
    /// `true` for `&P` (shared reference); `false` for a plain by-value `T`.
    borrowed: bool,
    /// For a borrowed argument, `P` (the referent, possibly unsized: `str`, `[T]`,
    /// …). For an owned argument, `T` itself.
    inner_ty: Type,
    /// The parameter's original type, exactly as written (`T` or `&P`) — used for
    /// both the outer wrapper's and `__memoize_impl`'s parameter lists.
    full_ty: Type,
    /// `true` for a borrowed argument whose referent is (syntactically) `AppState`
    /// — routed through `AppState::memoize_key()`/`state::AppStateKey` as its cache
    /// key instead of requiring `AppState` itself to be `Hash + Eq` (it deliberately
    /// isn't — see `onrush_web::state::AppStateKey`'s docs). The name match alone
    /// can be wrong (see [`is_app_state_ref`]); `expand_memoize` also emits a
    /// `require_app_state::<T>()` assertion for every such argument, so a wrong
    /// guess is a targeted compile error, not silent.
    is_app_state: bool,
}

/// Whether `ty` is a shared reference (`&P`, not `&mut P`) whose last path segment is
/// literally `MemoCache` — a syntactic check (macros have no type information), same
/// spirit as topcoat's `cx: &Cx` requirement.
fn is_memo_cache_ref(ty: &Type) -> bool {
    is_shared_ref_to(ty, "MemoCache")
}

/// Whether `ty` is a shared reference (`&P`, not `&mut P`) whose last path segment is
/// literally `AppState` — same syntactic check as [`is_memo_cache_ref`]. `#[memoize]`
/// gives an `&AppState` argument special handling (see [`MemoizeArg::is_app_state`])
/// so a memoized function can take one for data access without `AppState` itself
/// needing `Hash + Eq` on its public API.
///
/// This is necessarily just a name match — a proc macro can't resolve types, so it
/// can't tell the real `onrush_web::AppState` from an unrelated type an app happens
/// to also name `AppState`, or from the real type reached through an alias whose
/// last path segment reads differently. Rather than let either case fail silently
/// (or with a confusing downstream error), `expand_memoize` backs every argument
/// this returns `true` for with a `require_app_state::<T>()` compile-time assertion
/// (`onrush_web::memoize::macro_support::IsAppState`, sealed to the real type) —
/// a wrong guess is a named diagnostic, not a silently-wrong or inscrutable one.
fn is_app_state_ref(ty: &Type) -> bool {
    is_shared_ref_to(ty, "AppState")
}

/// Whether `ty` is `&P` (never `&mut P`) whose referent's last path segment is
/// literally `name`.
fn is_shared_ref_to(ty: &Type, name: &str) -> bool {
    let Type::Reference(r) = ty else { return false };
    if r.mutability.is_some() {
        return false;
    }
    let Type::Path(p) = r.elem.as_ref() else {
        return false;
    };
    p.path.segments.last().is_some_and(|seg| seg.ident == name)
}

/// Validate `#[memoize]`'s required first parameter: literally named `cache`, typed
/// `&MemoCache`.
fn check_cache_param(pt: &PatType) -> syn::Result<()> {
    let named_cache = matches!(pt.pat.as_ref(), Pat::Ident(pi) if pi.ident == "cache");
    if named_cache && is_memo_cache_ref(&pt.ty) {
        return Ok(());
    }
    Err(syn::Error::new_spanned(
        pt,
        "#[memoize] functions must take `cache: &MemoCache` as their first parameter — the \
         name `cache` and the type `&MemoCache` are both required, e.g. `async fn \
         current_user(cache: &MemoCache, id: i64) -> User { … }`",
    ))
}

fn expand_memoize(func: ItemFn) -> syn::Result<TokenStream2> {
    let web = web_path()?;

    if matches!(func.sig.safety, syn::Safety::Unsafe(_)) {
        return Err(syn::Error::new_spanned(
            &func.sig,
            "#[memoize] does not support `unsafe fn`",
        ));
    }
    if !func.sig.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &func.sig.generics,
            "#[memoize] does not support generic functions — each instantiation would need \
             its own cache slot, which the macro can't express here; wrap a concrete call in \
             a non-generic memoized function instead",
        ));
    }

    let mut inputs = func.sig.inputs.iter();
    let cache_param = match inputs.next() {
        Some(FnArg::Receiver(recv)) => {
            return Err(syn::Error::new_spanned(
                recv,
                "#[memoize] does not support methods (a `self` receiver) — extract the body \
                 into a plain function that takes `cache: &MemoCache` first",
            ));
        }
        Some(FnArg::Typed(pt)) => pt,
        None => {
            return Err(syn::Error::new_spanned(
                &func.sig,
                "#[memoize] functions must take `cache: &MemoCache` as their first parameter \
                 — add it, e.g. `async fn current_user(cache: &MemoCache, id: i64) -> User { … }`",
            ));
        }
    };
    check_cache_param(cache_param)?;
    let cache_pat = &cache_param.pat;
    let cache_ty = &cache_param.ty;

    let mut args = Vec::new();
    for input in inputs {
        let FnArg::Typed(pt) = input else {
            return Err(syn::Error::new_spanned(
                input,
                "#[memoize] does not support methods (a `self` receiver) — extract the body \
                 into a plain function that takes `cache: &MemoCache` first",
            ));
        };
        let Pat::Ident(pat_ident) = pt.pat.as_ref() else {
            return Err(syn::Error::new_spanned(
                &pt.pat,
                "#[memoize] arguments must be simple identifiers (`name: T`), not a pattern",
            ));
        };
        let ident = pat_ident.ident.clone();
        let mut_tok = if pat_ident.mutability.is_some() {
            quote!(mut)
        } else {
            quote!()
        };
        let ty = pt.ty.as_ref().clone();
        match &ty {
            Type::Reference(r) if r.mutability.is_some() => {
                return Err(syn::Error::new_spanned(
                    &pt.ty,
                    "#[memoize] arguments cannot be `&mut` — memoized arguments are cache keys, \
                     so pass by value or by shared reference (`&T`) instead",
                ));
            }
            Type::Reference(r) => {
                args.push(MemoizeArg {
                    ident,
                    mut_tok,
                    borrowed: true,
                    inner_ty: r.elem.as_ref().clone(),
                    is_app_state: is_app_state_ref(&ty),
                    full_ty: ty.clone(),
                });
            }
            _ => {
                args.push(MemoizeArg {
                    ident,
                    mut_tok,
                    borrowed: false,
                    inner_ty: ty.clone(),
                    is_app_state: false,
                    full_ty: ty.clone(),
                });
            }
        }
    }

    let asyncness = func.sig.asyncness.is_some();
    let ret_ty: Type = match &func.sig.output {
        ReturnType::Default => syn::parse_quote!(()),
        ReturnType::Type(_, ty) => ty.as_ref().clone(),
    };
    let ret_span = match &func.sig.output {
        ReturnType::Default => func.sig.output.span(),
        ReturnType::Type(_, ty) => ty.span(),
    };

    // Compile-time bound checks, spanned onto the argument/return type that must
    // satisfy them so a missing `Hash`/`Clone`/`Send` points straight at the type
    // that needs it, not at macro-generated plumbing.
    let mut assertions = Vec::new();
    for arg in &args {
        // An `&AppState` argument doesn't need (and, deliberately, can't get) the
        // generic `Hash + Eq` bound check: it's keyed through
        // `AppState::memoize_key()` / `state::AppStateKey` instead (see
        // `is_app_state` docs), which is already `Hash + Eq + Clone` on its own.
        // `is_app_state_ref` is a syntactic (name-only) check, though — a proc macro
        // can't resolve types, so some unrelated type an app happens to have also
        // named `AppState` matches it too. `require_app_state` is the check that
        // catches that: a targeted, named diagnostic (see its `on_unimplemented`)
        // instead of a bare "no method named `memoize_key`" — or, worse, silent
        // success if the lookalike happens to expose a same-named method of its own.
        if arg.is_app_state {
            let ty = &arg.inner_ty;
            let span = arg.full_ty.span();
            assertions.push(quote_spanned! {span=>
                #web::memoize::macro_support::require_app_state::<#ty>();
            });
            continue;
        }
        let ty = &arg.inner_ty;
        let span = arg.full_ty.span();
        let helper = if arg.borrowed {
            quote!(require_borrowed_memoize_key)
        } else {
            quote!(require_owned_memoize_key)
        };
        assertions.push(quote_spanned! {span=>
            #web::memoize::macro_support::#helper::<#ty>();
        });
    }
    assertions.push(quote_spanned! {ret_span=>
        #web::memoize::macro_support::require_memoize_return::<#ret_ty>();
    });

    // Build the nested slot types from the leaf outward: `level_types[args.len()]`
    // is the leaf cell; `level_types[i]` (i < args.len()) is a `Mutex<HashMap<..>>`
    // mapping argument `i`'s owned key to `level_types[i + 1]`. Zero arguments means
    // `level_types[0]` *is* the leaf — the whole function shares one cell, no map.
    let leaf_inner = if asyncness {
        quote!(#web::memoize::macro_support::OnceCell<::std::sync::Arc<#ret_ty>>)
    } else {
        quote!(::std::sync::OnceLock<::std::sync::Arc<#ret_ty>>)
    };
    let n = args.len();
    let mut level_types: Vec<TokenStream2> = vec![TokenStream2::new(); n + 1];
    level_types[n] = quote!(::std::sync::Arc<#leaf_inner>);
    for i in (0..n).rev() {
        let key_ty = if args[i].is_app_state {
            // AppStateKey is Clone + Hash + Eq on its own — no ToOwned indirection
            // needed (see `AppState::memoize_key`/`state::AppStateKey` docs).
            quote!(#web::state::AppStateKey)
        } else if args[i].borrowed {
            let p = &args[i].inner_ty;
            quote!(<#p as ::std::borrow::ToOwned>::Owned)
        } else {
            let t = &args[i].inner_ty;
            quote!(#t)
        };
        let next = &level_types[i + 1];
        level_types[i] = quote!(::std::sync::Arc<::std::sync::Mutex<::std::collections::HashMap<#key_ty, #next>>>);
    }

    let marker = quote!(__OnrushMemoizeMarker);
    let top_ty = &level_types[0];
    let mut traversal = vec![quote! {
        let __level0: #top_ty = #web::memoize::macro_support::slot_for::<#marker, #top_ty>(cache);
    }];
    for (i, arg) in args.iter().enumerate() {
        let cur_var = format_ident!("__level{}", i);
        let next_var = format_ident!("__level{}", i + 1);
        let next_ty = &level_types[i + 1];
        let ident = &arg.ident;
        // `.memoize_key()` only exists on the real `onrush_web::AppState`, so this
        // call would itself be a (worse-quality) type check even without the
        // `require_app_state::<T>()` assertion generated above — that assertion is
        // what turns a name-only false positive into the named diagnostic instead.
        let (query_ty, query_expr) = if arg.is_app_state {
            (
                quote!(#web::state::AppStateKey),
                quote!(&#ident.memoize_key()),
            )
        } else if arg.borrowed {
            let p = &arg.inner_ty;
            (quote!(#p), quote!(#ident))
        } else {
            let t = &arg.inner_ty;
            (quote!(#t), quote!(&#ident))
        };
        traversal.push(quote! {
            let #next_var: #next_ty =
                #web::memoize::macro_support::level::<#query_ty, #next_ty>(&#cur_var, #query_expr);
        });
    }
    let leaf_var = format_ident!("__level{}", n);

    let impl_ident = format_ident!("__memoize_impl");
    let impl_params = args.iter().map(|a| {
        let mut_tok = &a.mut_tok;
        let ident = &a.ident;
        let ty = &a.full_ty;
        quote!(#mut_tok #ident: #ty)
    });
    let impl_asyncness = if asyncness { quote!(async) } else { quote!() };
    let body = &func.block;
    let impl_fn = quote! {
        #impl_asyncness fn #impl_ident(
            cache: & #web::memoize::MemoCache,
            #(#impl_params),*
        ) -> #ret_ty #body
    };

    let call_args = args.iter().map(|a| {
        let ident = &a.ident;
        quote!(#ident)
    });
    let call_expr = quote!(#impl_ident(cache, #(#call_args),*));
    let get_or_init = if asyncness {
        quote! {
            #leaf_var
                .get_or_init(|| async { ::std::sync::Arc::new(#call_expr .await) })
                .await
                .clone()
        }
    } else {
        quote! {
            #leaf_var
                .get_or_init(|| ::std::sync::Arc::new(#call_expr))
                .clone()
        }
    };

    let attrs = &func.attrs;
    let vis = &func.vis;
    let fn_ident = &func.sig.ident;
    let outer_asyncness = if asyncness { quote!(async) } else { quote!() };
    let outer_other_params = args.iter().map(|a| {
        let ident = &a.ident;
        let ty = &a.full_ty;
        quote!(#ident: #ty)
    });

    Ok(quote! {
        #(#attrs)*
        #[allow(clippy::type_complexity)]
        #vis #outer_asyncness fn #fn_ident(
            #cache_pat: #cache_ty,
            #(#outer_other_params),*
        ) -> ::std::sync::Arc<#ret_ty> {
            #(#assertions)*
            #impl_fn
            struct #marker;
            #(#traversal)*
            #get_or_init
        }
    })
}

// =============================================================================
// `routes!` — the declarative route table (`path!`, `ROUTE_PATTERNS`, `routes()`)
// =============================================================================
//
// Implementation lives in `routes.rs` (this file is already ~3900 lines without
// it); `routes!` and `__onrush_no_route!` themselves have to stay here, at the
// crate root — `#[proc_macro]`/`#[proc_macro_attribute]`/`#[proc_macro_derive]`
// functions are only permitted at a proc-macro crate's top level, a hard
// compiler restriction, not a style choice.
mod action_input;
mod actions;
mod bound;
mod default_value;
mod describe;
mod input_enum;
mod resource_attr;
mod routes;

/// Declare an app's route table — the compile-time-verified half of "verified
/// paths" (`path!`, `ROUTE_PATTERNS`, `routes()`); the runtime half
/// (`onrush_view::path::build`, the declared-route registry) lives in
/// `onrush_view::path` and needs no macro at all.
///
/// Invoke it once, near the **top** of the app crate root (`main.rs`/`lib.rs`),
/// above every `mod` declaration whose code calls `path!`. `#[macro_export]
/// macro_rules! path { ... }` (see below) is a *proc-macro-expanded*
/// `macro_export`, which `rustc` resolves purely by **textual** scope, not by
/// `$crate`-style path: `path!` is visible, unqualified, only in modules declared
/// textually *after* this invocation in the same file (and their descendants);
/// a module declared before it gets "cannot find macro `path` in this scope".
/// Neither `crate::path!` nor `use crate::path;` work *at all* — both are rejected
/// by the deny-by-default
/// `macro_expanded_macro_exports_accessed_by_absolute_paths` lint, regardless
/// of where the invocation sits. `ROUTE_PATTERNS` and the generated `routes()`
/// fn, unlike `path!`, are ordinary items and land exactly where you invoke this,
/// with the usual path/import rules.
///
/// ```ignore
/// onrush::routes! {
///     fn app_routes;                              // optional: override the fn name (default `routes`)
///     get  "/"                       => home;
///     get  "/about"                  => about;
///     resources "/posts"             => PostsController;
///     post "/posts/{id}/comments"    => create_comment;
///     get,post "/subscribe"          => subscribe;   // several verbs, one handler
///     get  "/uploads/{*key}"         => serve_upload;
///     declare "/login", "/logout";                   // wired by a merged router elsewhere
/// }
///
/// // Elsewhere in the same crate:
/// let url = path!("/posts/{id}/edit", post.id);          // -> "/posts/42/edit"
/// let search = path!("/posts", ?page = 2, ?q = q);        // q: impl Display, or Option<impl Display>
/// let router = app_routes();                           // wired, registered, table populated
/// ```
///
/// Emits, at the invocation site:
///
/// - `#[macro_export] macro_rules! path { ... }` — one arm triple per declared
///   route and spelling (a `resources` entry contributes its four RESTful
///   routes; `declare` contributes its own). The call-site literal is matched
///   in **either** spelling: the declared, named form (`path!("/posts/{id}/edit",
///   id)`, preferred) or the normalized `{}`/`{*}` form (`path!("/posts/{}/edit",
///   id)`). Named placeholders must match the declaration exactly —
///   `path!("/posts/{post}/edit", id)` against a declared `{id}` is a
///   `compile_error!` naming the declared spelling. Argument order is
///   positional: the names are checked against the declaration, never matched
///   to the arguments, so swapped arguments to a two-placeholder pattern still
///   compile. The arms are emitted directly (no hidden
///   forwarder), so an app's own `macro_rules! path` in scope cannot capture a
///   `path!` call. An undeclared or
///   misspelled pattern matches no arm but a final catch-all, which reports a
///   `compile_error!` naming the closest declared pattern (Levenshtein ≤ 3);
///   the wrong number of segment arguments for a *declared* pattern is also a
///   `compile_error!` (a dedicated arm intercepts it before the catch-all can
///   "helpfully" suggest the very pattern that was already right).
/// - `pub const ROUTE_PATTERNS: &[(&str, &str)]` — every declared `(method,
///   pattern)`, declared (not normalized) form, sorted by pattern then method.
///   `declare`d entries carry the method `"*"`.
/// - `pub fn routes() -> AppRouter` (name overridable via `fn <name>;`) —
///   builds the router (`resources` delegates to
///   `onrush_web::router::RouterExt::resources`, everything else becomes
///   `.route(...)`), seeds `onrush_view::path::set_table`, and registers
///   every hand-written route with `onrush_web::routes::register` (source
///   `"declared"`) — the gap `onrush_web::routes`' own doc names: a
///   hand-registered `.route(...)` used to be invisible to `rush routes`.
///
/// **Validated at expansion time**, not left to fail later inside axum's own
/// router: every pattern must start with `/` and not end with `/` (except the
/// bare `"/"`); `{name}` / `{*name}` (axum 0.8 syntax, not the old `:name`) are
/// the only placeholder forms; a `{*name}` wildcard must be the pattern's last
/// segment; and an exact `(method, pattern)` duplicate — including one that
/// collides with a `resources` entry's own four derived routes — is a
/// `compile_error!` naming both declarations.
///
/// A query value after `?key =` can be a bare `impl Display` value (always
/// present) or an `Option<impl Display>` (skipped on `None`) — both resolve
/// through `onrush_view::path::QueryArg`, whose doc explains why that's a
/// small wrapper type rather than a single blanket trait.
#[proc_macro]
pub fn routes(input: TokenStream) -> TokenStream {
    match routes::expand_routes(input.into()) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// `routes!`'s generated `path!` catch-all arm's diagnostic — **not a public API**,
/// called only by `path!`'s own generated catch-all (`$web::__onrush_no_route!(...)`).
/// Reports a `compile_error!` naming the mismatched literal and, when one
/// declared pattern is within Levenshtein distance 3, suggesting it.
#[doc(hidden)]
#[proc_macro]
pub fn __onrush_no_route(input: TokenStream) -> TokenStream {
    match routes::expand_no_route(input.into()) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ty(src: &str) -> Type {
        syn::parse_str(src).unwrap()
    }

    #[test]
    fn the_missing_dependency_error_names_the_macro_used() {
        assert!(
            missing_orm_message("#[onrush::resource]").starts_with("#[onrush::resource] needs")
        );
        assert!(
            missing_orm_message("#[derive(Resource)]").starts_with("#[derive(Resource)] needs")
        );
    }

    #[test]
    fn relation_aliases_unwrap_and_count_as_deferred() {
        for (src, want) in [
            ("HasMany<Todo>", "Todo"),
            ("BelongsTo<Todo>", "Todo"),
            ("BelongsTo<Option<Todo>>", "Todo"),
            ("HasOne<Option<Todo>>", "Todo"),
            ("onrush::prelude::HasMany<Todo>", "Todo"),
        ] {
            assert_eq!(relation_target(&ty(src)).as_deref(), Some(want), "{src}");
            assert!(is_deferred_relation(&ty(src)), "{src}");
        }
        assert!(!is_deferred_relation(&ty("Vec<Todo>")));
    }

    #[test]
    fn an_alias_must_match_its_relation_attribute_in_every_spelling() {
        use RelTag::*;
        for (src, rel) in [
            ("HasMany<Todo>", HasMany),
            ("BelongsTo<Todo>", BelongsTo),
            ("BelongsTo<Option<Todo>>", BelongsTo),
            ("HasOne<Option<Todo>>", HasOne),
            ("onrush::prelude::HasOne<Todo>", HasOne),
            ("toasty::Deferred<Todo>", BelongsTo),
            ("Deferred<Vec<Todo>>", HasMany),
        ] {
            assert!(
                check_alias_matches_attribute(&ty(src), Some(rel)).is_ok(),
                "{src}"
            );
        }
        for (src, rel) in [
            ("BelongsTo<Option<Todo>>", HasOne),
            ("onrush::prelude::HasOne<Todo>", BelongsTo),
            ("::onrush_orm::HasMany<Todo>", HasOne),
            ("HasOne<Todo>", HasMany),
        ] {
            assert!(
                check_alias_matches_attribute(&ty(src), Some(rel)).is_err(),
                "{src}"
            );
        }
    }

    #[test]
    fn unwraps_the_known_relation_wrapper_names() {
        assert_eq!(
            relation_target(&ty("Deferred<Todo>")).as_deref(),
            Some("Todo")
        );
        assert_eq!(
            relation_target(&ty("Deferred<Vec<Todo>>")).as_deref(),
            Some("Todo")
        );
        assert_eq!(
            relation_target(&ty("Deferred<Option<Todo>>")).as_deref(),
            Some("Todo")
        );
        assert_eq!(relation_target(&ty("Vec<Todo>")).as_deref(), Some("Todo"));
        assert_eq!(
            relation_target(&ty("Option<Todo>")).as_deref(),
            Some("Todo")
        );
    }

    #[test]
    fn a_plain_type_with_no_wrapper_returns_itself() {
        assert_eq!(relation_target(&ty("Todo")).as_deref(), Some("Todo"));
    }

    #[test]
    fn an_unrecognized_generic_wrapper_is_not_blindly_unwrapped() {
        // Regression: the old implementation took *any* generic type's first
        // argument. For a map that's a silent wrong answer — the *key* type
        // (neither the value type nor a relation target) reported as the
        // target. These shapes can't occur on a real relation field (Toasty's
        // own derives restrict them to Deferred/Vec/Option first), but the
        // fix must return a visibly wrong result (the wrapper's own name), not
        // a silently wrong one, if one ever reached it.
        assert_eq!(
            relation_target(&ty("HashMap<String, Todo>")).as_deref(),
            Some("HashMap")
        );
        assert_eq!(
            relation_target(&ty("BTreeMap<TodoId, Todo>")).as_deref(),
            Some("BTreeMap")
        );
        // `Result`'s first argument (the `Ok` type) happens to already BE the
        // right answer under the old, unconditional-recursion behavior — this
        // case isn't about correcting a wrong answer, just confirming `Result`
        // is treated the same as every other non-whitelisted wrapper (its own
        // name reported, not silently unwrapped) rather than an inconsistent
        // exception.
        assert_eq!(
            relation_target(&ty("Result<Todo, Error>")).as_deref(),
            Some("Result")
        );
    }
}

mod from_params;
/// Parse a named form struct and collect validation errors by control.
/// Use `#[form(trim, required)]` for nonblank text and `#[form(validate = check)]`
/// for a field or whole-form check. A fixed `#[form(locale = "pl-PL")]` applies
/// to the struct and its nested rows. Each scalar must be unambiguous.
#[proc_macro_derive(FromParams, attributes(form))]
pub fn derive_from_params(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    from_params::expand(syn::parse_macro_input!(input as syn::DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Parse a fieldless enum as one form control. Values are case-sensitive
/// snake_case variant names, or the exact text of `#[rush(rename = "…")]`.
#[proc_macro_derive(FormValue, attributes(rush))]
pub fn derive_form_value(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    web_path()
        .and_then(|web| input_enum::form_value(input, web))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
