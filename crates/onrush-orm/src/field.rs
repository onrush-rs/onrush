//! Typed field handles — the compile-checked alternative to stringly-typed names.
//!
//! `#[derive(Resource)]` emits one [`FieldRef`] associated const per scalar column
//! (`Post::TITLE`, `Post::PUBLISHED`, …). A handle carries the column name *and* the
//! field's Rust type, so the places that used to take a bare `&str` can now be fed a
//! value the compiler checks:
//!
//! - [`Changeset<R>`](crate::Changeset) takes handles of `R` only: `put`, `cast`, `get`,
//!   `change`, the `validate_*` rules and `add_error`. A handle of another model, a value
//!   of the wrong type, or a column of the wrong writing class is a compile error;
//! - [`Repo::find_by`](crate::Repo::find_by) accepts a handle as the field name;
//! - [`ValidationErrors::get`](onrush_core::error::ValidationErrors::get) takes `&str`,
//!   and a handle derefs to one: `errors.get(&Post::TITLE)`;
//! - [`Repo::query`](crate::Repo::query) filters are *built from* handles
//!   (`Post::TITLE.eq("Hello")`), which is what makes `like` on an integer column or a
//!   filter from the wrong model a **compile** error instead of a runtime surprise.
//!
//! A runtime column name (a `&str`) goes through [`RawChangeset`](crate::RawChangeset)
//! instead. In app code that is rare: say why in a comment.
//!
//! # Writing classes
//!
//! A handle has a third type parameter, its writing class: `FieldRef<M, T, W = Writable>`.
//! The derive picks the class of each column. It is a compile-time fact about the write path.
//!
//! | Class | Columns | `put` and rules | `cast` |
//! |---|---|---|---|
//! | [`Writable`] | plain columns and plain `belongs_to` keys | yes | yes |
//! | [`ServerSet`] | `readonly`, `parent`, `private`, `actor`, attachment | yes | no |
//! | [`Managed`] | `#[key]`, `created_at`, `updated_at`, `soft_delete`, `skip` | no | no |
//!
//! [`Settable`] is `Writable` or `ServerSet`. [`MassAssignable`] is `Writable`. Reads, filters,
//! `order_by`, aggregates and `add_error` take every class. A `Writable` handle omits the third
//! argument, so `FieldRef<Post, String>` is still the type of a plain column. Generic code over a
//! handle names the class: `fn f<R, T, W>(h: FieldRef<R, T, W>)`.
//!
//! A hand-built handle (`FieldRef::<M, T>::new("name")`) is `Writable`. The compiler cannot see
//! the column behind it, so the write path checks its name and class at run time.
//!
//! ```
//! use onrush_orm::FieldRef;
//!
//! struct Post; // stand-in: the derive emits the consts for you
//! impl Post {
//!     pub const TITLE: FieldRef<Post, String> = FieldRef::new("title");
//! }
//!
//! assert_eq!(Post::TITLE.name(), "title");
//! let filter = Post::TITLE.eq("Hello"); // typed: `.eq(42)` would not compile
//! # let _ = filter;
//! ```
//!
//! This module also defines the marker traits the derive macro uses to reject
//! type-mismatched `#[rush(...)]` constraints at compile time (see
//! [`NumericConstraint`], [`TextConstraint`], [`RequiredConstraint`],
//! [`SkippableField`]).

use std::marker::PhantomData;

use crate::query::{Filter, FilterOp, escape_like};
use crate::value::Value;

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::Writable {}
    impl Sealed for super::ServerSet {}
    impl Sealed for super::Managed {}
}

/// Writability class of a column that is mass-assignable: `cast` copies it from client
/// params and `put` sets it. A plain column and a plain `belongs_to` foreign key.
#[derive(Debug, Clone, Copy)]
pub struct Writable;

/// Writability class of a column that only server code sets: `put` sets it and `cast`
/// never copies it. `readonly`, `private`, `actor`, `parent` and attachment columns.
#[derive(Debug, Clone, Copy)]
pub struct ServerSet;

/// Writability class of a column that the framework writes itself: no changeset sets it.
/// The `#[key]`, `created_at`, `updated_at`, `soft_delete` and `skip` columns.
#[derive(Debug, Clone, Copy)]
pub struct Managed;

/// The writability class of a [`FieldRef`]: [`Writable`], [`ServerSet`] or [`Managed`].
/// Sealed: no other type is a class.
pub trait Writability: sealed::Sealed {}
impl Writability for Writable {}
impl Writability for ServerSet {}
impl Writability for Managed {}

/// A class that `put` and the changeset rules accept: [`Writable`] or [`ServerSet`].
#[diagnostic::on_unimplemented(
    message = "this column is managed by the framework: a changeset cannot set it",
    label = "a managed column (`#[key]`, `created_at`, `updated_at`, `soft_delete` or `skip`)",
    note = "the server writes this column itself, so a changeset cannot set, cast or validate \
            it; for a deliberate server-side write use `repo.db()` and say why in a comment"
)]
pub trait Settable: Writability {}
impl Settable for Writable {}
impl Settable for ServerSet {}

/// A class that `cast` accepts: [`Writable`] only.
#[diagnostic::on_unimplemented(
    message = "this column is not mass-assignable: `cast` cannot copy it from params",
    label = "not a writable input column",
    note = "`cast` copies only the writable columns; set a `readonly`, `private`, `actor`, \
            `parent` or attachment column server-side with `put`; the server writes a managed \
            column (key, timestamps, `soft_delete`, `skip`) itself"
)]
pub trait MassAssignable: Settable {}
impl MassAssignable for Writable {}

/// A typed handle to one column of model `M`: the column name, a type marker `T`
/// (the field's declared Rust type) and the writing class `W` ([`Writable`], [`ServerSet`] or
/// [`Managed`]; the default is `Writable`).
///
/// You don't construct these by hand — `#[derive(Resource)]` emits one associated
/// const per scalar column, named after the field in `SCREAMING_SNAKE_CASE`
/// (`title` → `Post::TITLE`). See the [module docs](self) for everything a handle
/// plugs into.
///
/// A `FieldRef` is `Copy` and derefs to `str`, so it can stand in for the column name
/// (`&Post::TITLE` coerces to `&str`). To list handles of different field types, use a
/// tuple (`cast(params, (Post::TITLE, Post::PUBLISHED))`) or [`AnyField`]s.
pub struct FieldRef<M, T, W = Writable> {
    name: &'static str,
    // A function pointer keeps `FieldRef` `Send + Sync` and variance-neutral. The tuple is
    // the model, the value type and the writing class (the same three as the type parameters).
    #[allow(clippy::type_complexity)]
    _marker: PhantomData<fn() -> (M, T, W)>,
}

impl<M, T, W> FieldRef<M, T, W> {
    /// Build a handle for the column `name`. Generated code calls this; hand-written
    /// code should prefer the derived consts (a hand-built name is unchecked and, if
    /// it names no column, query methods return an internal error at runtime).
    pub const fn new(name: &'static str) -> Self {
        FieldRef {
            name,
            _marker: PhantomData,
        }
    }

    /// The column name, e.g. `"title"`. `const`, so it works in a `const` context.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    fn filter(self, op: FilterOp, value: Value) -> Filter<M> {
        Filter::new(self.name, op, value)
    }
}

// Manual impls: a derived `Copy`/`Clone` would wrongly require `M: Copy` / `T: Copy`.
impl<M, T, W> Copy for FieldRef<M, T, W> {}
impl<M, T, W> Clone for FieldRef<M, T, W> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M, T, W> std::fmt::Debug for FieldRef<M, T, W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FieldRef").field(&self.name).finish()
    }
}

impl<M, T, W> std::fmt::Display for FieldRef<M, T, W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

/// Deref to the column name, so `&Post::TITLE` coerces to `&str` — which is what lets
/// a handle flow into APIs whose signature is fixed at `&str`, like
/// [`ValidationErrors::get`](onrush_core::error::ValidationErrors::get):
/// `errors.get(&Post::TITLE)`.
impl<M, T, W> std::ops::Deref for FieldRef<M, T, W> {
    type Target = str;
    fn deref(&self) -> &str {
        self.name
    }
}

impl<M, T, W> AsRef<str> for FieldRef<M, T, W> {
    fn as_ref(&self) -> &str {
        self.name
    }
}

/// [`RawChangeset::put`](crate::RawChangeset::put) takes `impl Into<String>`, so a handle
/// works there too: `raw.put(Account::TOKEN, secret)`.
impl<M, T, W> From<FieldRef<M, T, W>> for String {
    fn from(f: FieldRef<M, T, W>) -> String {
        f.name.to_string()
    }
}

// --- relation handles (the typed names for `Query::preload` + relation predicates) -

/// Kind marker for a [`RelationRef`] to a `#[has_many]` relation — the kind that
/// supports the relation predicates [`any`](RelationRef::any) /
/// [`none`](RelationRef::none) (a collection can be quantified over; a single
/// `belongs_to`/`has_one` target cannot, so those handles are [`OneRel`]-kinded and
/// the predicate methods don't exist on them — a compile error, not a runtime one).
pub struct ManyRel;

/// Kind marker for a [`RelationRef`] to a `#[belongs_to]` / `#[has_one]` relation.
/// These handles preload like any other but carry no relation predicates — to filter
/// children by their parent's columns, filter on the FK column
/// (`Comment::POST_ID.eq(id)`) or drop to `repo.db()` for a parent-side join.
pub struct OneRel;

/// A typed handle to one declared **relation** of model `M`: the relation field's
/// name, the target model type `T`, and the relation kind `K` ([`ManyRel`] for
/// `#[has_many]`, [`OneRel`] for `#[belongs_to]`/`#[has_one]`).
///
/// You don't construct these by hand — `#[derive(Resource)]` emits one associated
/// const per Toasty relation field, named after the field in `SCREAMING_SNAKE_CASE`:
/// `comments` → `Post::COMMENTS: RelationRef<Post, Comment, ManyRel>`, `post` →
/// `Comment::POST: RelationRef<Comment, Post, OneRel>`.
///
/// A handle feeds two things:
/// - [`Query::preload`](crate::query::Query::preload) — the typed, compile-checked
///   way to name a relation to eager-load (any kind);
/// - the relation predicates [`any`](Self::any) / [`none`](Self::none) — filtering
///   the *parent* by conditions on its `has_many` children, pushed to SQL as a
///   subquery ([`ManyRel`] handles only).
pub struct RelationRef<M, T, K = OneRel> {
    name: &'static str,
    /// Whether the target model is actor-aware (see [`RelationRef::target_actor_aware`]).
    target_actor_aware: fn() -> bool,
    /// Whether loading the target exposes an actor-aware model (see
    /// [`RelationRef::target_exposes_actor`]).
    target_exposes_actor: fn() -> bool,
    // `fn() -> …` keeps the marker covariant and auto-trait-transparent, exactly
    // like `FieldRef`'s — the three-way tuple is inherent to carrying model,
    // target, and kind.
    #[allow(clippy::type_complexity)]
    _marker: PhantomData<fn() -> (M, T, K)>,
}

impl<M, T, K> RelationRef<M, T, K> {
    /// Build a handle for the relation field `name`. Generated code calls this;
    /// hand-written code should prefer the derived consts (a hand-built name is
    /// unchecked and, if it names no relation, `preload` reports an internal error at
    /// execution).
    pub const fn new(name: &'static str) -> Self {
        RelationRef {
            name,
            // Unknown target: fail closed (treated as actor-aware).
            target_actor_aware: || true,
            target_exposes_actor: || true,
            _marker: PhantomData,
        }
    }

    /// Attach the target checks: `aware` — is the target itself actor-aware — and
    /// `exposes` — is it, or anything it eagerly loads (transitively), actor-aware. Generated
    /// code calls this; an owner-seeded [`Query`](crate::query::Query) (from
    /// [`ActorRepo::query`](crate::ActorRepo::query)) refuses to `preload` a relation whose
    /// target `exposes` an actor-aware model, and to filter by one whose target is `aware`.
    #[doc(hidden)]
    pub const fn with_target_actor_checks(
        mut self,
        aware: fn() -> bool,
        exposes: fn() -> bool,
    ) -> Self {
        self.target_actor_aware = aware;
        self.target_exposes_actor = exposes;
        self
    }

    /// Whether the relation's target model is actor-aware (`true` when unknown).
    pub fn target_actor_aware(&self) -> bool {
        (self.target_actor_aware)()
    }

    /// Whether loading the relation's target pulls in an actor-aware model: the target is
    /// one, or it eagerly loads one (transitively). `true` when unknown.
    pub fn target_exposes_actor(&self) -> bool {
        (self.target_exposes_actor)()
    }

    /// The relation field name, e.g. `"comments"`.
    pub const fn name(&self) -> &'static str {
        self.name
    }
}

/// Relation predicates for `has_many` and `many_to_many` collections only
/// (`Comment::POST.any(…)` on the `belongs_to` side is a method-not-found error).
impl<M, T> RelationRef<M, T, ManyRel> {
    /// Match parents having **at least one** child that satisfies `filter`:
    /// `Post::COMMENTS.any(Comment::BODY.like("%spam%"))` is "posts with a spam
    /// comment". Pushed to SQL as a subquery on the child table (Toasty renders an
    /// `IN (SELECT fk …)`); a parent with no children never matches.
    ///
    /// The filter is typed against the **child** model (`Filter<Comment>` here), so
    /// quantifying with a parent-model filter is a compile error. Child filters
    /// compose like any other (`or`/`and`/`any_of`), including *nested* relation
    /// predicates (`Forum::THREADS.any(Thread::REPLIES.any(…))`).
    pub fn any(self, filter: Filter<T>) -> Filter<M> {
        let actor_rel = self.target_actor_aware() || filter.has_actor_rel();
        Filter::from_node(crate::query::FilterNode::Rel {
            relation: self.name,
            mode: crate::query::RelMode::Any,
            node: Box::new(filter.into_node()),
        })
        .with_actor_rel(actor_rel)
    }

    /// Match parents having **no** child that satisfies `filter` — the negation of
    /// [`any`](Self::any): `Post::COMMENTS.none(Comment::BODY.like("%spam%"))` is
    /// "posts without a single spam comment". A parent with no children at all
    /// matches (vacuously — `[].iter().any(…)` is false).
    ///
    /// For a **nullable** FK (`Option<i64>` or `Option<Uuid>`), orphaned children (FK `NULL`) belong
    /// to no parent and are excluded from the test — the generated bridge adds the
    /// `fk IS NOT NULL` guard that SQL's `NOT IN` semantics would otherwise trip
    /// over (a `NULL` in a `NOT IN` subquery silently matches *no* parents).
    pub fn none(self, filter: Filter<T>) -> Filter<M> {
        let actor_rel = self.target_actor_aware() || filter.has_actor_rel();
        Filter::from_node(crate::query::FilterNode::Rel {
            relation: self.name,
            mode: crate::query::RelMode::None,
            node: Box::new(filter.into_node()),
        })
        .with_actor_rel(actor_rel)
    }
}

// Manual impls: a derived `Copy`/`Clone` would wrongly require `M: Copy` / `T: Copy`.
impl<M, T, K> Copy for RelationRef<M, T, K> {}
impl<M, T, K> Clone for RelationRef<M, T, K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M, T, K> std::fmt::Debug for RelationRef<M, T, K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RelationRef").field(&self.name).finish()
    }
}

impl<M, T, K> std::fmt::Display for RelationRef<M, T, K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

// --- filter construction (the typed op set for `Repo::query`) ---------------------

/// A value that can be compared against a field of type `T` in a query filter.
///
/// This is what makes `Post::TITLE.eq("Hello")` and `Post::VIEWS.gt(10)` ergonomic
/// while staying typed: `&str` compares against a `String` column, `i64`/`i32`
/// against an `i64` column, a `Uuid` against a `Uuid` column, and any of those against the matching `Option<…>` column.
/// `Post::TITLE.eq(42)` is a compile error.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be compared against this field (its column type is `{T}`)",
    note = "filter values must match the field's declared type: \
            &str/String for text, i64/i32 for integers, f64 for floats, bool for booleans, \
            Uuid for uuids"
)]
pub trait IntoFieldValue<T> {
    /// Convert into the changeset/query [`Value`].
    fn into_field_value(self) -> Value;
}

impl IntoFieldValue<String> for &str {
    fn into_field_value(self) -> Value {
        Value::Text(self.to_string())
    }
}
impl IntoFieldValue<String> for String {
    fn into_field_value(self) -> Value {
        Value::Text(self)
    }
}
impl IntoFieldValue<i64> for i64 {
    fn into_field_value(self) -> Value {
        Value::Int(self)
    }
}
impl IntoFieldValue<i64> for i32 {
    fn into_field_value(self) -> Value {
        Value::Int(self as i64)
    }
}
impl IntoFieldValue<onrush_core::uuid::Uuid> for onrush_core::uuid::Uuid {
    fn into_field_value(self) -> Value {
        Value::Uuid(self)
    }
}
impl IntoFieldValue<onrush_core::Decimal> for onrush_core::Decimal {
    fn into_field_value(self) -> Value {
        Value::Decimal(self)
    }
}
impl IntoFieldValue<onrush_core::Decimal> for i64 {
    fn into_field_value(self) -> Value {
        Value::Decimal(onrush_core::Decimal::from(self))
    }
}
impl IntoFieldValue<f64> for f64 {
    fn into_field_value(self) -> Value {
        Value::Float(self)
    }
}
impl IntoFieldValue<bool> for bool {
    fn into_field_value(self) -> Value {
        Value::Bool(self)
    }
}
/// Anything that compares against `T` also compares against an `Option<T>` column
/// (`Post::SUBTITLE.eq("x")` on a nullable column). To test for `NULL` itself, use
/// [`is_null`](FieldRef::is_null) / [`is_not_null`](FieldRef::is_not_null) (defined
/// on `Option`-typed handles only).
impl<T, V: IntoFieldValue<T>> IntoFieldValue<Option<T>> for V {
    fn into_field_value(self) -> Value {
        V::into_field_value(self)
    }
}

/// Equality and membership ops — available on every scalar field type.
impl<M, T, W> FieldRef<M, T, W> {
    /// `field = value`.
    pub fn eq(self, value: impl IntoFieldValue<T>) -> Filter<M> {
        self.filter(FilterOp::Eq, value.into_field_value())
    }

    /// `field <> value`.
    pub fn ne(self, value: impl IntoFieldValue<T>) -> Filter<M> {
        self.filter(FilterOp::Ne, value.into_field_value())
    }

    /// `field IN (values…)` — SQL membership, pushed to the database. The values are
    /// typed like [`eq`](Self::eq) (`Post::TITLE.is_in(["a", "b"])`,
    /// `Post::VIEWS.is_in([1, 2, 3])` — `Post::TITLE.is_in([1, 2])` does not compile).
    ///
    /// An **empty** list matches nothing — the SQL semantic. The query builder
    /// constant-folds it (a `false` leaf erases its `OR` branch / sinks its `AND`
    /// group; a top-level `false` answers the query without a database round-trip).
    /// Toasty 0.7 could not execute a constant-`false` filter. Toasty 0.12 runs one
    /// (`tests/toasty_const_false.rs`), but the fold stays: it saves the round trip and
    /// gives one behaviour for every predicate, including relation predicates.
    pub fn is_in<V: IntoFieldValue<T>>(self, values: impl IntoIterator<Item = V>) -> Filter<M> {
        self.in_list_node(values, false)
    }

    /// `field NOT IN (values…)`, pushed to SQL. Typed like [`is_in`](Self::is_in).
    ///
    /// - An **empty** list matches **everything** (the complement of `is_in([])`,
    ///   which matches nothing); the builder folds it away without a round-trip.
    ///   As the entire child filter of a relation predicate
    ///   (`Post::COMMENTS.any(Comment::BODY.is_not_in([]))`) it is an error instead:
    ///   an "always true" subquery filter cannot be executed.
    /// - SQL three-valued logic applies: on a nullable (`Option`) column a row whose
    ///   value is `NULL` is **not** matched (`NULL NOT IN (1, 2)` is unknown, not
    ///   true). To include the `NULL` rows, spell it out:
    ///   `Post::RATING.is_not_in([1, 2]).or(Post::RATING.is_null())`.
    pub fn is_not_in<V: IntoFieldValue<T>>(self, values: impl IntoIterator<Item = V>) -> Filter<M> {
        self.in_list_node(values, true)
    }

    fn in_list_node<V: IntoFieldValue<T>>(
        self,
        values: impl IntoIterator<Item = V>,
        not: bool,
    ) -> Filter<M> {
        Filter::from_node(crate::query::FilterNode::InList {
            field: self.name,
            values: values
                .into_iter()
                .map(IntoFieldValue::into_field_value)
                .collect(),
            not,
        })
    }
}

/// Nullability tests — **nullable (`Option`-typed) fields only**, enforced at compile
/// time: `Post::TITLE.is_null()` on a `String` column is a method-not-found error
/// (a non-nullable column can never be `NULL`, so the test would be dead weight).
impl<M, T, W> FieldRef<M, Option<T>, W> {
    /// `field IS NULL`.
    ///
    /// Note: support is wired up by the derive based on the field's *written* type; an
    /// `Option<…>` hidden behind a type alias accepts `.is_null()` here but reports an
    /// explicit error at execution time (never a silent misquery).
    pub fn is_null(self) -> Filter<M> {
        Filter::from_node(crate::query::FilterNode::Null {
            field: self.name,
            not: false,
        })
    }

    /// `field IS NOT NULL`. See [`is_null`](Self::is_null) for the type-alias caveat.
    pub fn is_not_null(self) -> Filter<M> {
        Filter::from_node(crate::query::FilterNode::Null {
            field: self.name,
            not: true,
        })
    }
}

/// Marker: field types that support the ordered comparison filters
/// (`gt`/`ge`/`lt`/`le`): `i64`, `f64`, `Decimal`, `Uuid` (v7 ids are time-ordered), and their `Option`s.
#[diagnostic::on_unimplemented(
    message = "`gt`/`ge`/`lt`/`le` filters need an ordered field (a number or a uuid), but this field is `{Self}`",
    note = "ordered comparisons are supported on `i64`, `f64`, `Decimal` and `Uuid` columns (and `Option`s of them); \
            for text matching use `.like(...)`, for equality use `.eq(...)`"
)]
pub trait ComparableField {}
impl ComparableField for i64 {}
impl ComparableField for f64 {}
impl ComparableField for onrush_core::Decimal {}
impl ComparableField for onrush_core::uuid::Uuid {}
impl<T: ComparableField> ComparableField for Option<T> {}

/// Ordered comparisons — numeric and uuid fields only (enforced at compile time).
impl<M, T: ComparableField, W> FieldRef<M, T, W> {
    /// `field > value`.
    pub fn gt(self, value: impl IntoFieldValue<T>) -> Filter<M> {
        self.filter(FilterOp::Gt, value.into_field_value())
    }

    /// `field >= value`.
    pub fn ge(self, value: impl IntoFieldValue<T>) -> Filter<M> {
        self.filter(FilterOp::Ge, value.into_field_value())
    }

    /// `field < value`.
    pub fn lt(self, value: impl IntoFieldValue<T>) -> Filter<M> {
        self.filter(FilterOp::Lt, value.into_field_value())
    }

    /// `field <= value`.
    pub fn le(self, value: impl IntoFieldValue<T>) -> Filter<M> {
        self.filter(FilterOp::Le, value.into_field_value())
    }
}

/// Marker: field types that support SQL `LIKE` (`String` and `Option<String>`).
#[diagnostic::on_unimplemented(
    message = "`.like(...)` needs a text field, but this field is `{Self}`",
    note = "`like` is supported on `String` columns (and `Option<String>`); \
            for numeric bounds use `.gt(...)`/`.lt(...)`"
)]
pub trait TextField {}
impl TextField for String {}
impl<T: TextField> TextField for Option<T> {}

/// Text matching — string fields only (enforced at compile time).
impl<M, T: TextField, W> FieldRef<M, T, W> {
    /// `field LIKE pattern` (you supply the `%`/`_` wildcards). Case sensitivity is the
    /// backend's own `LIKE` behavior: case-insensitive for ASCII on SQLite,
    /// case-sensitive on PostgreSQL.
    ///
    /// Note: support is wired up by the derive based on the field's *written* type; a
    /// `String` hidden behind a type alias accepts `.like(...)` here but reports an
    /// explicit error at execution time.
    pub fn like(self, pattern: impl Into<String>) -> Filter<M> {
        self.filter(FilterOp::Like, Value::Text(pattern.into()))
    }

    /// `field ILIKE pattern` (you supply the `%`/`_` wildcards): case-insensitive on
    /// PostgreSQL. SQLite has no `ILIKE`, so there it runs as `LIKE`, which folds
    /// **ASCII** case only (`"żółw"` does not match `"ŻÓŁW"`).
    pub fn ilike(self, pattern: impl Into<String>) -> Filter<M> {
        self.filter(FilterOp::ILike, Value::Text(pattern.into()))
    }

    /// The field contains `s` literally (`LIKE '%s%' ESCAPE '\'`, with `\`, `%` and
    /// `_` in `s` escaped). Case sensitivity is the backend's `LIKE` behavior; see
    /// [`icontains`](Self::icontains) for the case-insensitive form.
    pub fn contains(self, s: impl AsRef<str>) -> Filter<M> {
        self.filter(
            FilterOp::LikeEscaped,
            Value::Text(format!("%{}%", escape_like(s.as_ref()))),
        )
    }

    /// The field starts with `s` literally (`LIKE 's%' ESCAPE '\'`).
    pub fn starts_with(self, s: impl AsRef<str>) -> Filter<M> {
        self.filter(
            FilterOp::LikeEscaped,
            Value::Text(format!("{}%", escape_like(s.as_ref()))),
        )
    }

    /// The field ends with `s` literally (`LIKE '%s' ESCAPE '\'`).
    pub fn ends_with(self, s: impl AsRef<str>) -> Filter<M> {
        self.filter(
            FilterOp::LikeEscaped,
            Value::Text(format!("%{}", escape_like(s.as_ref()))),
        )
    }

    /// Case-insensitive [`contains`](Self::contains) (`ILIKE '%s%' ESCAPE '\'`).
    /// On SQLite the fold is ASCII only (`"żółw"` does not match `"ŻÓŁW"`).
    pub fn icontains(self, s: impl AsRef<str>) -> Filter<M> {
        self.filter(
            FilterOp::ILikeEscaped,
            Value::Text(format!("%{}%", escape_like(s.as_ref()))),
        )
    }
}

// --- aggregate op/type compatibility (used by `Query::sum`/`avg`/`min`/`max`) ------

use crate::aggregate::FromSqlScalar;

/// Marker: field types that support `SUM` / `AVG` — `i64`, `f64`, `Decimal`, and `Option`s of
/// them. `Sum` is the result type: summing an `i64` column yields `i64`, a `f64`
/// column `f64`; the `Option` wrapper on the *field* doesn't change it (SQL
/// aggregates skip `NULL`s — the result's own `Option` layer instead says "no
/// non-NULL input rows at all").
#[diagnostic::on_unimplemented(
    message = "`sum`/`avg` need a numeric field, but this field is `{Self}`",
    note = "SUM and AVG are supported on `i64`, `f64` and `Decimal` columns (and `Option`s of them); \
            to count rows use `.count()`, to pick an extreme of a text column use \
            `.min(...)`/`.max(...)`"
)]
pub trait SummableField {
    /// The Rust type of `SUM(column)` (the column's own scalar type).
    type Sum: FromSqlScalar;
    /// The Rust type of `AVG(column)`: `f64` for a number column, `Decimal` for a
    /// `Decimal` column (an average of exact values is not rounded through a float).
    type Avg: FromSqlScalar;
}
impl SummableField for i64 {
    type Sum = i64;
    type Avg = f64;
}
impl SummableField for f64 {
    type Sum = f64;
    type Avg = f64;
}
impl SummableField for onrush_core::Decimal {
    type Sum = onrush_core::Decimal;
    type Avg = onrush_core::Decimal;
}
impl<T: SummableField> SummableField for Option<T> {
    type Sum = T::Sum;
    type Avg = T::Avg;
}

/// Marker: field types that support `MIN` / `MAX` — the numeric types **and**
/// `String` (SQL orders text by the database collation; both supported backends
/// implement `MIN`/`MAX` over text), plus `Option`s of them.
#[diagnostic::on_unimplemented(
    message = "`min`/`max` need an orderable field, but this field is `{Self}`",
    note = "MIN and MAX are supported on `i64`, `f64`, `Decimal` and `String` columns (and `Option`s \
            of them); a `bool` column has no useful extreme — filter with `.eq(...)` instead"
)]
pub trait MinMaxField {
    /// The Rust type of `MIN(column)` / `MAX(column)` (the column's own scalar type).
    type Value: FromSqlScalar;
}
impl MinMaxField for i64 {
    type Value = i64;
}
impl MinMaxField for f64 {
    type Value = f64;
}
impl MinMaxField for String {
    type Value = String;
}
impl MinMaxField for onrush_core::Decimal {
    type Value = onrush_core::Decimal;
}
impl<T: MinMaxField> MinMaxField for Option<T> {
    type Value = T::Value;
}

/// Marker: field types usable as a [`group_count`](crate::query::Query::group_count)
/// key — `i64`, `String`, `bool`, `Uuid`, and `Option`s of them. A nullable column groups its
/// `NULL`s into one `None` key. `f64` is deliberately excluded: grouping by floating
/// point equality is a well-known footgun (NaN, -0.0, rounding), and SQL backends
/// disagree on the edge cases.
#[diagnostic::on_unimplemented(
    message = "`group_count` needs a discrete grouping key, but this field is `{Self}`",
    note = "group keys can be `i64`, `String`, `bool` or `Uuid` columns (and `Option`s of them); \
            grouping by a float column is a footgun (NaN / rounding) and is not offered"
)]
pub trait GroupableField {
    /// The Rust type of the group key (`Option<…>` for a nullable column — the
    /// `NULL` group decodes to `None`).
    type Key: FromSqlScalar;
}
impl GroupableField for i64 {
    type Key = i64;
}
impl GroupableField for String {
    type Key = String;
}
impl GroupableField for bool {
    type Key = bool;
}
impl GroupableField for onrush_core::uuid::Uuid {
    type Key = onrush_core::uuid::Uuid;
}
impl<T: GroupableField> GroupableField for Option<T> {
    type Key = Option<T::Key>;
}

/// What a query groups by. Today it is one column: a [`FieldRef`] to a [`GroupableField`].
///
/// [`group_count`](crate::query::Query::group_count) and the `group_sum`, `group_avg`,
/// `group_min` and `group_max` methods take `impl GroupKey<R>`, not a bare [`FieldRef`]. So a
/// computed key (the local day of a `datetime` column in a time zone, [`FieldRef::local_day`]) is
/// one more implementor. A caller that passes `Payment::METHOD` does not change.
/// The trait is sealed: only onrush implements it.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be a grouping key",
    note = "group keys are `i64`, `String`, `bool` or `Uuid` columns (and `Option`s of them); \
            grouping by a float column is a footgun (NaN / rounding) and is not offered"
)]
pub trait GroupKey<R>: group_key::Sealed {
    /// The Rust type of the group key (`Option<…>` for a nullable column).
    type Key: FromSqlScalar;
    #[doc(hidden)]
    fn group_spec(&self) -> group_key::GroupSpec;
}

impl<R, T: GroupableField, W> GroupKey<R> for FieldRef<R, T, W> {
    type Key = T::Key;
    fn group_spec(&self) -> group_key::GroupSpec {
        group_key::GroupSpec::Column(self.name())
    }
}

/// A date-time column (epoch seconds) that [`FieldRef::local_day`] can bucket: an `i64`, or an
/// `Option<i64>` (the `NULL` rows form one `None` group).
pub trait DayColumn {
    /// The type of the day key: `String` (`"2026-12-03"`), or `Option<String>`.
    type Key: FromSqlScalar;
}
impl DayColumn for i64 {
    type Key = String;
}
impl DayColumn for Option<i64> {
    type Key = Option<String>;
}

impl<M, T: DayColumn, W> FieldRef<M, T, W> {
    /// Group by the **local day** of an epoch-second column in `tz`: the key is the date,
    /// `"2026-12-03"`. For example, sales per local day:
    /// `repo.query::<Payment>().group_sum(Payment::PAID_AT.local_day(&tz), Payment::AMOUNT)`.
    ///
    /// The bucket is DST-correct: an instant belongs to the day that its local clock shows, so
    /// the day a clock change happens has 23 or 25 hours. One statement on both backends.
    /// PostgreSQL converts with `AT TIME ZONE` and its own tz database. SQLite has none, so
    /// onrush sends the offset changes of `tz` between 1970 and 2100 in the statement. An
    /// instant outside that range takes the nearest known offset. Keys sort as dates, with the
    /// `NULL` group last.
    pub fn local_day(self, tz: &onrush_core::time::TimeZone) -> LocalDayKey<M, T, W> {
        LocalDayKey {
            field: self,
            tz: tz.clone(),
        }
    }
}

/// A grouping key: the local day of an epoch-second column. Build one with
/// [`FieldRef::local_day`].
#[derive(Debug, Clone)]
pub struct LocalDayKey<M, T, W = Writable> {
    field: FieldRef<M, T, W>,
    tz: onrush_core::time::TimeZone,
}

impl<R, T: DayColumn, W> GroupKey<R> for LocalDayKey<R, T, W> {
    type Key = T::Key;
    fn group_spec(&self) -> group_key::GroupSpec {
        group_key::GroupSpec::LocalDay {
            column: self.field.name(),
            tz: self.tz.clone(),
        }
    }
}

// Private module: `Sealed` and `GroupSpec` cannot be named outside the crate, so no other crate
// can implement `GroupKey` (the trait is sealed, not only hidden).
pub(crate) mod group_key {
    /// How a group key reads its rows. Not public API.
    #[derive(Debug, Clone)]
    #[non_exhaustive]
    pub enum GroupSpec {
        /// One column of the model, by name.
        Column(&'static str),
        /// The local day of an epoch-second column, in a zone.
        LocalDay {
            column: &'static str,
            tz: onrush_core::time::TimeZone,
        },
    }

    impl GroupSpec {
        /// The column that the key reads.
        pub fn column(&self) -> &'static str {
            match self {
                GroupSpec::Column(c) | GroupSpec::LocalDay { column: c, .. } => c,
            }
        }
    }

    pub trait Sealed {}
    impl<R, T, W> Sealed for super::FieldRef<R, T, W> {}
    impl<R, T, W> Sealed for super::LocalDayKey<R, T, W> {}
}

// --- compile-time constraint compatibility (used by #[derive(Resource)]) ----------

/// Marker enforcing that `#[rush(min = …)]` / `#[rush(max = …)]` sit on a numeric
/// field. The derive emits an assertion against this trait, spanned to the attribute,
/// so `#[rush(min = 3)]` on a `String` is a compile error instead of a baffling
/// "is not a valid integer" on every submit.
#[diagnostic::on_unimplemented(
    message = "#[rush(min/max)] is a numeric range constraint, but this field is `{Self}`",
    note = "`min`/`max` apply to `i64`, `f64` and `Decimal` fields (and `Option`s of them); \
            to constrain text length, use `min_length`/`max_length` instead"
)]
pub trait NumericConstraint {}
impl NumericConstraint for i64 {}
impl NumericConstraint for f64 {}
impl NumericConstraint for onrush_core::Decimal {}
impl<T: NumericConstraint> NumericConstraint for Option<T> {}

/// Marker enforcing that the text constraints (`min_length`/`max_length`/`email`/`url`/`one_of`) sit on a text
/// field. The derive emits an assertion against this trait, spanned to the attribute,
/// so `#[rush(min_length = 2)]` on an `i64` (which would "validate" the digit count) is a
/// compile error.
#[diagnostic::on_unimplemented(
    message = "#[rush(min_length/max_length/email/url/one_of)] is a text constraint, but this field is `{Self}`",
    note = "`min_length`/`max_length`/`email`/`url`/`one_of` apply to `String` fields (and \
            `Option<String>`); to constrain a numeric range, use `min`/`max` instead"
)]
pub trait TextConstraint {}
impl TextConstraint for String {}
impl<T: TextConstraint> TextConstraint for Option<T> {}

/// Marker enforcing that `#[rush(required)]` is meaningful for the field's type.
///
/// It is implemented for every scalar type **except** bare `bool`: an HTML checkbox
/// submits `false` when unchecked (never *blank*), so `required` on a `bool` can
/// neither express "must be checked" nor ever fail in a useful way — it only breaks
/// forms. `Option<bool>` (a tri-state field, e.g. a yes/no `<select>` with a blank
/// option) keeps `required` because "must answer" is meaningful there.
#[diagnostic::on_unimplemented(
    message = "#[rush(required)] on a `bool` field can never express \"must be checked\"",
    note = "a checkbox submits `false` when unchecked (never blank), so `required` would always \
            pass; drop `required` (a bool column simply defaults to false), use `Option<bool>` \
            for a tri-state \"must answer\" field, or add a custom validation for \
            must-accept-terms semantics"
)]
pub trait RequiredConstraint {}
impl RequiredConstraint for String {}
impl RequiredConstraint for i64 {}
impl RequiredConstraint for f64 {}
impl RequiredConstraint for onrush_core::Decimal {}
impl RequiredConstraint for onrush_core::uuid::Uuid {}
impl<T> RequiredConstraint for Option<T> {}

/// Marker enforcing that `#[rush(skip)]` only excludes fields the database can cope
/// without: a skipped field is never set by the generated create bridge, so a
/// non-nullable (non-`Option`, non-`#[auto]`) column would make **every** plain
/// `create` fail at the database with an opaque 500. The derive asserts this trait
/// (spanned to the attribute) for skipped fields that aren't `#[auto]`.
#[diagnostic::on_unimplemented(
    message = "#[rush(skip)] on the non-nullable type `{Self}` makes every `create` fail: \
               the generated INSERT never sets a skipped field, and the database rejects the \
               missing column",
    note = "make the field `Option<…>` (a nullable column), mark it `#[auto]`, or drop `skip` \
            and set it server-side with `Changeset::put` + `create_with`"
)]
pub trait SkippableField {}
impl<T> SkippableField for Option<T> {}

// --- typed changesets: the value traits (ADR 0005) ----------------------------------
//
// These traits give `Changeset<R>` its compile-time checks: which values a field takes
// (`PutValue`), which a read gives back (`ReadValue`), which rules fit which field
// (`TextLike`, `Ranged`) and which lists of handles belong to one model (`FieldList`).

/// A field type that a changeset can read. `Inner` drops one `Option`: an
/// `Option<String>` field reads as `String`, and `None` means "no value" (absent or `NULL`).
///
/// A [`Secret`](onrush_core::Secret) has no impl: a changeset never reads one.
#[diagnostic::on_unimplemented(
    message = "a changeset cannot read a `{Self}` field",
    note = "`get`/`change` read `String`, `i64`, `f64`, `bool`, `Uuid`, `Decimal` and their \
            `Option`s; a `Secret` is never read from a changeset: use `validate_confirmation`, \
            or read it in the action through `input`"
)]
pub trait ReadValue {
    /// What a read gives: the field type without its `Option`.
    type Inner;
    /// Read one value. Text that no type cast has typed yet is parsed; text that does not
    /// parse reads as `None`. Not public API.
    #[doc(hidden)]
    fn read(value: &Value) -> Option<Self::Inner>;
}

impl ReadValue for String {
    type Inner = String;
    fn read(value: &Value) -> Option<String> {
        match value {
            Value::Text(s) => Some(s.clone()),
            _ => None,
        }
    }
}
impl ReadValue for i64 {
    type Inner = i64;
    fn read(value: &Value) -> Option<i64> {
        match value {
            Value::Int(n) => Some(*n),
            Value::Text(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}
impl ReadValue for f64 {
    type Inner = f64;
    fn read(value: &Value) -> Option<f64> {
        match value {
            Value::Float(x) => Some(*x),
            Value::Text(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}
impl ReadValue for bool {
    type Inner = bool;
    fn read(value: &Value) -> Option<bool> {
        match value {
            Value::Bool(b) => Some(*b),
            // The parser of `cast_bool` (`on`, `yes`, `1`, ...), so a read agrees with the cast.
            Value::Text(s) => crate::value::parse_bool(s),
            _ => None,
        }
    }
}
impl ReadValue for onrush_core::uuid::Uuid {
    type Inner = onrush_core::uuid::Uuid;
    fn read(value: &Value) -> Option<Self::Inner> {
        match value {
            Value::Uuid(u) => Some(*u),
            Value::Text(s) => onrush_core::uuid::Uuid::parse_str(s.trim()).ok(),
            _ => None,
        }
    }
}
impl ReadValue for onrush_core::Decimal {
    type Inner = onrush_core::Decimal;
    fn read(value: &Value) -> Option<Self::Inner> {
        match value {
            Value::Decimal(d) => Some(*d),
            // The parser of `cast_numeric`: text that the cast refuses (`1_000`, more places
            // than a `Decimal` holds) must not read as a value either.
            Value::Text(s) => crate::value::parse_decimal_exact(s),
            _ => None,
        }
    }
}
impl<T: ReadValue<Inner = T>> ReadValue for Option<T> {
    type Inner = T;
    fn read(value: &Value) -> Option<T> {
        T::read(value)
    }
}

/// A value that [`Changeset::put`](crate::Changeset::put) accepts for a field of type `T`.
///
/// | Field type `T` | `put` accepts |
/// |---|---|
/// | `String` | `String`, `&str` |
/// | `i64` | `i64`, `i32` |
/// | `f64` | `f64` |
/// | `bool` | `bool` |
/// | `Uuid` | `Uuid` |
/// | `Decimal` | `Decimal`, `i64` (exact) |
/// | `Option<X>` | what `X` accepts, `Option<X>` and `None` |
/// | an `InputEnum` type | the enum |
///
/// A `Secret` field takes no value.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be put into a field of type `{T}`",
    label = "this value does not fit the field",
    note = "`put` takes the field's own type (or `&str` for text, `i32` for `i64`, `i64` for \
            `Decimal`, a bare value or `None` for an `Option` field)"
)]
pub trait PutValue<T> {
    /// The [`Value`] to store. Not public API.
    #[doc(hidden)]
    fn into_value(self) -> Value;
}

macro_rules! own_put {
    ($($t:ty => $v:ident),* $(,)?) => {
        $(impl PutValue<$t> for $t {
            fn into_value(self) -> Value {
                Value::$v(self)
            }
        })*
    };
}
own_put!(
    String => Text,
    i64 => Int,
    f64 => Float,
    bool => Bool,
    onrush_core::uuid::Uuid => Uuid,
    onrush_core::Decimal => Decimal,
);
impl PutValue<String> for &str {
    fn into_value(self) -> Value {
        Value::Text(self.to_string())
    }
}
impl PutValue<i64> for i32 {
    fn into_value(self) -> Value {
        Value::Int(i64::from(self))
    }
}
impl PutValue<onrush_core::Decimal> for i64 {
    fn into_value(self) -> Value {
        Value::Decimal(onrush_core::Decimal::from(self))
    }
}
impl<T: PutValue<T>> PutValue<Option<T>> for T {
    fn into_value(self) -> Value {
        PutValue::<T>::into_value(self)
    }
}
impl<T: PutValue<T>> PutValue<Option<T>> for Option<T> {
    fn into_value(self) -> Value {
        match self {
            Some(v) => PutValue::<T>::into_value(v),
            None => Value::Null,
        }
    }
}
impl PutValue<Option<String>> for &str {
    fn into_value(self) -> Value {
        Value::Text(self.to_string())
    }
}
impl PutValue<Option<i64>> for i32 {
    fn into_value(self) -> Value {
        Value::Int(i64::from(self))
    }
}
impl PutValue<Option<onrush_core::Decimal>> for i64 {
    fn into_value(self) -> Value {
        Value::Decimal(onrush_core::Decimal::from(self))
    }
}

/// Marker: a text field. The length, email, url and one-of rules need it.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a text field",
    note = "length, email, url and one_of rules apply to `String`, `Option<String>` and \
            `Secret` fields"
)]
pub trait TextLike {}
impl TextLike for String {}
impl TextLike for onrush_core::Secret {}
impl<T: TextLike> TextLike for Option<T> {}

/// Marker: a numeric field, with the type of its range bounds.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a numeric field",
    note = "`validate_number` applies to `i64`, `f64` and `Decimal` fields (and their \
            `Option`s); its bounds have the field's own type"
)]
pub trait Ranged {
    /// The type of a bound: the field type without its `Option`.
    type Bound;
    /// Apply the range rule to `field`. Not public API.
    #[doc(hidden)]
    fn check(
        cs: crate::RawChangeset,
        field: &str,
        min: Option<Self::Bound>,
        max: Option<Self::Bound>,
    ) -> crate::RawChangeset;
}
impl Ranged for i64 {
    type Bound = i64;
    fn check(
        cs: crate::RawChangeset,
        field: &str,
        min: Option<i64>,
        max: Option<i64>,
    ) -> crate::RawChangeset {
        cs.validate_number(field, min, max)
    }
}
impl Ranged for f64 {
    type Bound = f64;
    fn check(
        cs: crate::RawChangeset,
        field: &str,
        min: Option<f64>,
        max: Option<f64>,
    ) -> crate::RawChangeset {
        cs.validate_number_f64(field, min, max)
    }
}
impl Ranged for onrush_core::Decimal {
    type Bound = onrush_core::Decimal;
    fn check(
        cs: crate::RawChangeset,
        field: &str,
        min: Option<onrush_core::Decimal>,
        max: Option<onrush_core::Decimal>,
    ) -> crate::RawChangeset {
        cs.validate_decimal_range(field, min, max)
    }
}
impl<T: Ranged> Ranged for Option<T> {
    type Bound = T::Bound;
    fn check(
        cs: crate::RawChangeset,
        field: &str,
        min: Option<T::Bound>,
        max: Option<T::Bound>,
    ) -> crate::RawChangeset {
        T::check(cs, field, min, max)
    }
}

/// A handle with its value type erased, for field lists longer than 16 and for lists
/// that code builds at run time. Make one with `.into()` or [`FieldRef::any`].
pub struct AnyField<R> {
    name: &'static str,
    _model: PhantomData<fn() -> R>,
}

impl<R> AnyField<R> {
    /// The column name.
    pub const fn name(&self) -> &'static str {
        self.name
    }
}
impl<R> Clone for AnyField<R> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R> Copy for AnyField<R> {}
impl<R> std::fmt::Debug for AnyField<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AnyField").field(&self.name).finish()
    }
}
impl<R, T> From<FieldRef<R, T, Writable>> for AnyField<R> {
    fn from(field: FieldRef<R, T, Writable>) -> Self {
        AnyField {
            name: field.name,
            _model: PhantomData,
        }
    }
}
impl<M, T> FieldRef<M, T, Writable> {
    /// This handle with its value type erased, for a mixed field list:
    /// `[Post::TITLE.any(), Post::PUBLISHED.any()]`. Only a [`Writable`] handle erases:
    /// a server-set or managed column has no erased form.
    pub const fn any(self) -> AnyField<M> {
        AnyField {
            name: self.name,
            _model: PhantomData,
        }
    }
}

/// A list of fields of the model `R` that a changeset rule may judge: one settable handle
/// (writable or server-set), a tuple of them (1 to 16), or an array, slice or `Vec` of
/// [`AnyField<R>`]. A handle of another model, or of a managed column, does not fit.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a list of settable fields of `{R}`",
    note = "pass one handle (`Post::TITLE`), a tuple of handles (`(Post::TITLE, Post::BODY)`), \
            or `&[AnyField<Post>]`; every handle must belong to the changeset's model, and a \
            managed column (key, timestamps, `soft_delete`, `skip`) cannot be in the list"
)]
pub trait FieldList<R> {
    /// The column names, in order. Not public API.
    #[doc(hidden)]
    fn names(&self) -> Vec<&'static str>;
}

/// A list of fields of the model `R` that `cast` may copy from client params: one writable
/// handle, a tuple of them (1 to 16), or an array, slice or `Vec` of [`AnyField<R>`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a list of writable fields of `{R}`",
    note = "`cast` copies client input, so every handle must be a writable column of the \
            changeset's model; set a server-only column with `put`"
)]
pub trait CastList<R> {
    /// The column names, in order. Not public API.
    #[doc(hidden)]
    fn names(&self) -> Vec<&'static str>;
}

impl<R, T, W: Settable> FieldList<R> for FieldRef<R, T, W> {
    fn names(&self) -> Vec<&'static str> {
        vec![self.name]
    }
}
impl<R, T, W: MassAssignable> CastList<R> for FieldRef<R, T, W> {
    fn names(&self) -> Vec<&'static str> {
        vec![self.name]
    }
}
impl<R> FieldList<R> for AnyField<R> {
    fn names(&self) -> Vec<&'static str> {
        vec![self.name]
    }
}
impl<R> CastList<R> for AnyField<R> {
    fn names(&self) -> Vec<&'static str> {
        vec![self.name]
    }
}
impl<R> FieldList<R> for &[AnyField<R>] {
    fn names(&self) -> Vec<&'static str> {
        self.iter().map(|f| f.name).collect()
    }
}
impl<R> CastList<R> for &[AnyField<R>] {
    fn names(&self) -> Vec<&'static str> {
        self.iter().map(|f| f.name).collect()
    }
}
impl<R, const N: usize> FieldList<R> for [AnyField<R>; N] {
    fn names(&self) -> Vec<&'static str> {
        self.iter().map(|f| f.name).collect()
    }
}
impl<R, const N: usize> CastList<R> for [AnyField<R>; N] {
    fn names(&self) -> Vec<&'static str> {
        self.iter().map(|f| f.name).collect()
    }
}
impl<R> FieldList<R> for Vec<AnyField<R>> {
    fn names(&self) -> Vec<&'static str> {
        self.iter().map(|f| f.name).collect()
    }
}
impl<R> CastList<R> for Vec<AnyField<R>> {
    fn names(&self) -> Vec<&'static str> {
        self.iter().map(|f| f.name).collect()
    }
}
macro_rules! tuple_field_list {
    ($($T:ident $W:ident $i:tt),+) => {
        impl<R, $($T, $W: Settable),+> FieldList<R> for ($(FieldRef<R, $T, $W>,)+) {
            fn names(&self) -> Vec<&'static str> {
                vec![$(self.$i.name),+]
            }
        }
        impl<R, $($T, $W: MassAssignable),+> CastList<R> for ($(FieldRef<R, $T, $W>,)+) {
            fn names(&self) -> Vec<&'static str> {
                vec![$(self.$i.name),+]
            }
        }
    };
}
tuple_field_list!(A WA 0);
tuple_field_list!(A WA 0, B WB 1);
tuple_field_list!(A WA 0, B WB 1, C WC 2);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4, F WF 5);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4, F WF 5, G WG 6);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4, F WF 5, G WG 6, H WH 7);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4, F WF 5, G WG 6, H WH 7, I WI 8);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4, F WF 5, G WG 6, H WH 7, I WI 8, J WJ 9);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4, F WF 5, G WG 6, H WH 7, I WI 8, J WJ 9, K WK 10);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4, F WF 5, G WG 6, H WH 7, I WI 8, J WJ 9, K WK 10, L WL 11);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4, F WF 5, G WG 6, H WH 7, I WI 8, J WJ 9, K WK 10, L WL 11, M2 WM 12);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4, F WF 5, G WG 6, H WH 7, I WI 8, J WJ 9, K WK 10, L WL 11, M2 WM 12, N WN 13);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4, F WF 5, G WG 6, H WH 7, I WI 8, J WJ 9, K WK 10, L WL 11, M2 WM 12, N WN 13, O WO 14);
tuple_field_list!(A WA 0, B WB 1, C WC 2, D WD 3, E WE 4, F WF 5, G WG 6, H WH 7, I WI 8, J WJ 9, K WK 10, L WL 11, M2 WM 12, N WN 13, O WO 14, P WP 15);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{FilterNode, FilterOp};

    struct Post;
    impl Post {
        const TITLE: FieldRef<Post, String> = FieldRef::new("title");
        const VIEWS: FieldRef<Post, i64> = FieldRef::new("views");
        const SUBTITLE: FieldRef<Post, Option<String>> = FieldRef::new("subtitle");
    }

    #[test]
    fn handle_is_a_name() {
        assert_eq!(Post::TITLE.name(), "title");
        assert_eq!(Post::TITLE.as_ref(), "title");
        assert_eq!(&*Post::TITLE, "title"); // Deref
        assert_eq!(String::from(Post::TITLE), "title"); // Into<String> (Changeset::put)
        assert_eq!(format!("{}", Post::VIEWS), "views");
    }

    /// Unwrap a leaf comparison node (panics on a combinator — tests only).
    fn leaf(f: &Filter<Post>) -> &crate::query::FilterSpec {
        match f.node() {
            FilterNode::Cmp(spec) => spec,
            other => panic!("expected a comparison leaf, got {other:?}"),
        }
    }

    #[test]
    fn typed_filters_carry_op_and_value() {
        let f = Post::TITLE.eq("Hello");
        assert_eq!(leaf(&f).field, "title");
        assert_eq!(leaf(&f).op, FilterOp::Eq);
        assert_eq!(leaf(&f).value, Value::Text("Hello".into()));

        let f = Post::VIEWS.gt(10);
        assert_eq!(leaf(&f).op, FilterOp::Gt);
        assert_eq!(leaf(&f).value, Value::Int(10));

        let f = Post::TITLE.like("He%");
        assert_eq!(leaf(&f).op, FilterOp::Like);

        let f = Post::TITLE.ilike("He%");
        assert_eq!(leaf(&f).op, FilterOp::ILike);
        assert_eq!(leaf(&f).value, Value::Text("He%".into()));

        // contains / starts_with / ends_with / icontains escape `\`, `%` and `_`.
        let f = Post::TITLE.contains("50%_a\\b");
        assert_eq!(leaf(&f).op, FilterOp::LikeEscaped);
        assert_eq!(leaf(&f).value, Value::Text("%50\\%\\_a\\\\b%".into()));
        let f = Post::TITLE.starts_with("a_b");
        assert_eq!(leaf(&f).op, FilterOp::LikeEscaped);
        assert_eq!(leaf(&f).value, Value::Text("a\\_b%".into()));
        let f = Post::TITLE.ends_with("x%");
        assert_eq!(leaf(&f).value, Value::Text("%x\\%".into()));
        let f = Post::SUBTITLE.icontains("Ab");
        assert_eq!(leaf(&f).op, FilterOp::ILikeEscaped);
        assert_eq!(leaf(&f).value, Value::Text("%Ab%".into()));

        // An Option<String> column compares against a plain &str.
        let f = Post::SUBTITLE.eq("x");
        assert_eq!(leaf(&f).value, Value::Text("x".into()));
    }

    #[test]
    fn null_in_and_or_build_the_expected_trees() {
        // is_null / is_not_null exist only on Option-typed handles.
        match Post::SUBTITLE.is_null().node() {
            FilterNode::Null { field, not } => {
                assert_eq!(*field, "subtitle");
                assert!(!not);
            }
            other => panic!("expected Null, got {other:?}"),
        }
        match Post::SUBTITLE.is_not_null().node() {
            FilterNode::Null { not, .. } => assert!(not),
            other => panic!("expected Null, got {other:?}"),
        }

        // is_in carries the typed values (and an empty list is representable).
        match Post::VIEWS.is_in([1, 2, 3]).node() {
            FilterNode::InList { field, values, not } => {
                assert_eq!(*field, "views");
                assert_eq!(values, &[Value::Int(1), Value::Int(2), Value::Int(3)]);
                assert!(!not);
            }
            other => panic!("expected InList, got {other:?}"),
        }
        // is_in is the same node; is_not_in sets `not`.
        match Post::VIEWS.is_in([1, 2, 3]).node() {
            FilterNode::InList { values, not, .. } => {
                assert_eq!(values.len(), 3);
                assert!(!not);
            }
            other => panic!("expected InList, got {other:?}"),
        }
        match Post::VIEWS.is_not_in([1, 2]).node() {
            FilterNode::InList { field, values, not } => {
                assert_eq!(*field, "views");
                assert_eq!(values, &[Value::Int(1), Value::Int(2)]);
                assert!(not);
            }
            other => panic!("expected InList, got {other:?}"),
        }
        match Post::TITLE.is_in(Vec::<&str>::new()).node() {
            FilterNode::InList { values, .. } => assert!(values.is_empty()),
            other => panic!("expected InList, got {other:?}"),
        }

        // `a.or(b).or(c)` flattens to one three-way OR; `and` groups inside it.
        let f = Post::TITLE
            .eq("a")
            .or(Post::TITLE.eq("b"))
            .or(Post::VIEWS.gt(10));
        match f.node() {
            FilterNode::Any(children) => assert_eq!(children.len(), 3),
            other => panic!("expected Any, got {other:?}"),
        }
        let f = Post::TITLE.eq("a").and(Post::VIEWS.gt(1));
        match f.node() {
            FilterNode::All(children) => assert_eq!(children.len(), 2),
            other => panic!("expected All, got {other:?}"),
        }
    }

    #[test]
    fn relation_refs_carry_the_field_name() {
        struct Comment;
        let rel: RelationRef<Post, Comment> = RelationRef::new("comments");
        assert_eq!(rel.name(), "comments");
        assert_eq!(format!("{rel}"), "comments");
        assert_eq!(format!("{rel:?}"), "RelationRef(\"comments\")");
    }

    #[test]
    fn relation_predicates_build_rel_nodes() {
        use crate::query::RelMode;

        struct Comment;
        impl Comment {
            const BODY: FieldRef<Comment, String> = FieldRef::new("body");
        }
        let rel: RelationRef<Post, Comment, ManyRel> = RelationRef::new("comments");

        let f: Filter<Post> = rel.any(Comment::BODY.like("%spam%"));
        match f.node() {
            FilterNode::Rel {
                relation,
                mode,
                node,
            } => {
                assert_eq!(*relation, "comments");
                assert_eq!(*mode, RelMode::Any);
                assert!(matches!(**node, FilterNode::Cmp(_)));
            }
            other => panic!("expected Rel, got {other:?}"),
        }

        // `none`, and composition with an ordinary parent filter.
        let f = rel.none(Comment::BODY.eq("x")).and(Post::TITLE.like("A%"));
        match f.node() {
            FilterNode::All(children) => {
                assert!(matches!(
                    children[0],
                    FilterNode::Rel {
                        mode: RelMode::None,
                        ..
                    }
                ));
            }
            other => panic!("expected All, got {other:?}"),
        }
    }

    #[test]
    fn deref_reaches_validation_errors_get() {
        let mut errors = onrush_core::error::ValidationErrors::new();
        errors.add("title", "can't be blank");
        // The fixed `get(&str)` signature accepts a handle through deref coercion.
        assert!(errors.get(&Post::TITLE).is_some());
        assert!(errors.get(&Post::VIEWS).is_none());
    }

    #[test]
    fn put_value_table() {
        use onrush_core::Decimal;
        use onrush_core::uuid::Uuid;
        fn v<T, V: PutValue<T>>(value: V) -> Value {
            value.into_value()
        }
        assert_eq!(v::<String, _>("x"), Value::Text("x".into()));
        assert_eq!(v::<String, _>(String::from("x")), Value::Text("x".into()));
        assert_eq!(v::<i64, _>(3_i32), Value::Int(3));
        assert_eq!(v::<i64, _>(3_i64), Value::Int(3));
        assert_eq!(v::<f64, _>(1.5), Value::Float(1.5));
        assert_eq!(v::<bool, _>(true), Value::Bool(true));
        let id = Uuid::new_v4();
        assert_eq!(v::<Uuid, _>(id), Value::Uuid(id));
        assert_eq!(v::<Decimal, _>(5_i64), Value::Decimal(Decimal::from(5)));
        assert_eq!(
            v::<Decimal, _>(Decimal::new(1999, 2)),
            Value::Decimal(Decimal::new(1999, 2))
        );
        // Option columns: the bare value, `Some`, or `None`.
        assert_eq!(v::<Option<String>, _>("x"), Value::Text("x".into()));
        assert_eq!(
            v::<Option<String>, _>(Some("x".to_string())),
            Value::Text("x".into())
        );
        assert_eq!(v::<Option<String>, _>(None::<String>), Value::Null);
        assert_eq!(v::<Option<i64>, _>(3_i32), Value::Int(3));
        assert_eq!(v::<Option<i64>, _>(None::<i64>), Value::Null);
        assert_eq!(
            v::<Option<Decimal>, _>(7_i64),
            Value::Decimal(Decimal::from(7))
        );
        assert_eq!(v::<Option<Uuid>, _>(id), Value::Uuid(id));
    }

    #[test]
    fn read_value_reads_typed_and_text() {
        use onrush_core::Decimal;
        assert_eq!(
            <String as ReadValue>::read(&Value::Text("a".into())),
            Some("a".into())
        );
        assert_eq!(<Option<String> as ReadValue>::read(&Value::Null), None);
        assert_eq!(<i64 as ReadValue>::read(&Value::Int(4)), Some(4));
        assert_eq!(
            <i64 as ReadValue>::read(&Value::Text(" 12 ".into())),
            Some(12)
        );
        assert_eq!(<i64 as ReadValue>::read(&Value::Text("abc".into())), None);
        assert_eq!(<f64 as ReadValue>::read(&Value::Float(0.5)), Some(0.5));
        assert_eq!(<bool as ReadValue>::read(&Value::Bool(true)), Some(true));
        assert_eq!(
            <Option<bool> as ReadValue>::read(&Value::Bool(false)),
            Some(false)
        );
        assert_eq!(
            <Decimal as ReadValue>::read(&Value::Text("1.50".into())),
            Some(Decimal::new(150, 2))
        );
        assert_eq!(<Decimal as ReadValue>::read(&Value::Int(1)), None);
        // A read parses text the way the cast does: what the cast refuses reads as `None`.
        assert_eq!(
            <Decimal as ReadValue>::read(&Value::Text("1_000".into())),
            None
        );
        assert_eq!(
            <Decimal as ReadValue>::read(&Value::Text("1.500".into())).map(|d| d.scale()),
            Some(3)
        );
        assert_eq!(
            <bool as ReadValue>::read(&Value::Text("on".into())),
            Some(true)
        );
        assert_eq!(
            <bool as ReadValue>::read(&Value::Text("maybe".into())),
            None
        );
    }

    #[test]
    fn field_lists_cover_every_shape() {
        fn names<R>(list: impl FieldList<R>) -> Vec<&'static str> {
            list.names()
        }
        assert_eq!(names::<Post>(Post::TITLE), ["title"]);
        assert_eq!(
            names::<Post>((Post::TITLE, Post::VIEWS)),
            ["title", "views"]
        );
        assert_eq!(
            names::<Post>((Post::TITLE, Post::VIEWS, Post::SUBTITLE)),
            ["title", "views", "subtitle"]
        );
        let any = [Post::TITLE.any(), Post::VIEWS.any()];
        assert_eq!(names::<Post>(any), ["title", "views"]);
        assert_eq!(names::<Post>(&any[..]), ["title", "views"]);
        assert_eq!(names::<Post>(vec![Post::SUBTITLE.any()]), ["subtitle"]);
        let _: AnyField<Post> = Post::TITLE.into();
        // A handle of another model does not fit (a compile error, pinned by trybuild).
    }
}
