//! The scoped query builder — the middle ground between `list` (everything) and
//! `find_by` (one unique column).
//!
//! [`Repo::query`](crate::Repo::query) starts a typed, SQL-pushed query over one
//! resource:
//!
//! ```no_run
//! # use onrush_orm::prelude::*;
//! # use onrush_orm::SortDir;
//! # #[derive(toasty::Model, onrush_orm::Resource)]
//! # struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, published: bool }
//! # async fn demo(repo: &Repo) -> onrush_core::Result<()> {
//! let recent: Vec<Post> = repo
//!     .query::<Post>()
//!     .filter(Post::PUBLISHED.eq(true))
//!     .order_by(Post::ID, SortDir::Desc)
//!     .limit(20)
//!     .all()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! The same builder runs on an open transaction. [`TxRepo::query`](crate::TxRepo::query) is the
//! trusted query, and [`TxRepo::as_actor`](crate::TxRepo::as_actor) (`ctx.tx()` in an action)
//! gives the scoped one. Every statement then runs on the transaction, and a bulk write queues
//! its change notice until the commit.
//!
//! # What is (and isn't) supported
//!
//! Everything below is compiled to SQL by Toasty and **pushed down to the database** —
//! there is deliberately no in-memory fallback, so nothing here silently degrades into
//! a full-table scan:
//!
//! - **Filters**, AND-combined by chaining [`filter`](Query::filter):
//!   - `eq` / `ne` on every scalar field;
//!   - `gt` / `ge` / `lt` / `le` on numeric (`i64`/`f64`, and `Option`) fields;
//!   - `like` on text (`String`/`Option<String>`) fields;
//!   - `is_in` (SQL `IN`) on every scalar field — an empty list matches nothing,
//!     mirroring SQL/Rails semantics;
//!   - `is_null` / `is_not_null` on `Option`-typed (nullable) fields.
//!
//!   Op/type compatibility is enforced at **compile time** by the [`FieldRef`]
//!   handles (`Post::VIEWS.like("x%")` or `Post::TITLE.is_null()` on a non-nullable
//!   column do not compile).
//! - **`OR` combinations**: [`Filter::or`] chains two filters, and
//!   [`any_of`]/[`all_of`] combine a whole list. Filters nest arbitrarily —
//!   `any_of([a.and(b), c])` is `(a AND b) OR c` in SQL.
//! - **Eager loading** with [`preload`](Query::preload): load a declared relation in
//!   the same query execution (no N+1) — see the
//!   [relationships chapter](https://github.com/onrush-rs/onrush) docs for the loading
//!   patterns.
//! - **Ordering** with [`order_by`](Query::order_by) (chain for tie-breakers).
//! - **Relation predicates** on `#[has_many]` relations:
//!   `Post::COMMENTS.any(Comment::BODY.like("%spam%"))` matches posts having at
//!   least one such comment, `.none(…)` posts having none — both compiled by Toasty
//!   into a subquery on the child table, never a per-row loop. The child filter is
//!   typed against the child model (compile-checked) and composes/nests like any
//!   other filter. Only collection handles carry these methods (quantifying over a
//!   `belongs_to` parent is a compile error — filter on the FK column instead).
//! - **`limit` / `offset`** — with one caveat inherited from Toasty: `OFFSET` cannot
//!   be expressed without `LIMIT`, so `.offset(n)` without `.limit(m)` is an explicit
//!   error at execution, never a silent scan.
//! - [`all`](Query::all), [`first`](Query::first) (forces `LIMIT 1`), and
//!   [`count`](Query::count) (counts every matching row — `order`/`limit`/`offset`
//!   are ignored for the count).
//! - **Typed aggregates** over the filtered rows: [`sum`](Query::sum) /
//!   [`avg`](Query::avg) on numeric fields, [`min`](Query::min) / [`max`](Query::max)
//!   on numeric *and* text fields, [`group_count`](Query::group_count) (rows per
//!   group key) and the grouped [`group_sum`](Query::group_sum) /
//!   [`group_avg`](Query::group_avg) / [`group_min`](Query::group_min) /
//!   [`group_max`](Query::group_max) (one `GROUP BY` column, no `HAVING`). Toasty 0.12's typed statement layer has no aggregate functions beyond
//!   `COUNT`, so these run as **rush-rendered SQL** — a `SELECT <agg> FROM <table>
//!   WHERE <the same filter tree>` built per backend (SQLite / PostgreSQL) with every
//!   value bound as a driver-level **parameter** (placeholders, never string
//!   interpolation) and executed through Toasty's raw-SQL API. Like `count`, they
//!   ignore `order_by`/`limit`/`offset`/`preload`. See each method for `NULL`
//!   semantics (`SUM` over zero rows is `None`, not `0` — SQL's answer).
//!
//! Not in this op set (use [`Repo::db`](crate::Repo::db) and Toasty's typed query API
//! for these): `NOT` of an arbitrary subtree, counted relation predicates ("posts
//! with at least N comments" — neither Toasty's typed layer nor a composable subquery
//! expresses it today), multi-step `via` traversals, and aggregates other than the
//! five above.
//!
//! Only `#[derive(Resource)]` models support the builder — the query bridge is
//! generated from the model's fields, so a hand-written `impl Resource` falls through
//! to the trait's default bridge, which returns an explicit error (again: no silent
//! fallback).
//!
//! [`FieldRef`]: crate::FieldRef

use std::marker::PhantomData;

use onrush_core::AnyId;
use onrush_core::{Error, Result};

use crate::aggregate::{AggFunc, Conn, FromSqlScalar, ScalarKind};
use crate::changes::Outbox;
use crate::repo::{Repo, SqlBackend, WritePermit};
use crate::resource::FieldType;
use crate::resource::Resource;
use crate::value::Value;

/// A comparison operator in a [`FilterSpec`]. Constructed through the typed
/// [`FieldRef`](crate::FieldRef) ops (`eq`/`ne`/`gt`/`ge`/`lt`/`le`/`like`/`ilike`/`contains`/
/// `starts_with`/`ends_with`/`icontains`), which is
/// where op/type compatibility is checked at compile time. (`IN` and `IS [NOT] NULL`
/// are separate [`FilterNode`] variants — they don't compare against a single value.)
///
/// `#[non_exhaustive]`: later releases may add operators, so a `match` outside onrush
/// needs a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FilterOp {
    /// `=`
    Eq,
    /// `<>`
    Ne,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// SQL `LIKE` (text fields only). The pattern is raw: no `ESCAPE` clause, so a
    /// `\` in it keeps whatever meaning the backend gives it.
    Like,
    /// SQL `ILIKE` (text fields only), raw pattern. SQLite has no `ILIKE`: there it
    /// runs as `LIKE`, which folds ASCII case only.
    ILike,
    /// `LIKE … ESCAPE '\'` (text fields only): `\` escapes `%`, `_` and itself in
    /// the pattern. Build the pattern with [`escape_like`].
    LikeEscaped,
    /// `ILIKE … ESCAPE '\'` (text fields only); on SQLite, `LIKE … ESCAPE '\'`
    /// (ASCII-only case folding).
    ILikeEscaped,
}

impl FilterOp {
    /// Whether this is one of the four `LIKE` operators (text columns only).
    pub(crate) fn is_like(self) -> bool {
        matches!(
            self,
            FilterOp::Like | FilterOp::ILike | FilterOp::LikeEscaped | FilterOp::ILikeEscaped
        )
    }

    /// The operator SQLite runs: it has no `ILIKE`, so the case-insensitive forms
    /// become their `LIKE` counterparts (which fold ASCII case on SQLite anyway).
    fn for_sqlite(self) -> Self {
        match self {
            FilterOp::ILike => FilterOp::Like,
            FilterOp::ILikeEscaped => FilterOp::LikeEscaped,
            other => other,
        }
    }
}

/// Escape `s` for use inside a `LIKE` pattern with `ESCAPE '\'`: `\`, `%` and `_`
/// each get a leading `\`, so the result matches `s` literally. The wildcards you add
/// yourself (`%{escaped}%`) stay live.
pub fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// How a relation predicate quantifies over a `#[has_many]` relation's children.
/// Built by [`RelationRef::any`](crate::RelationRef::any) /
/// [`RelationRef::none`](crate::RelationRef::none); consumed by the generated
/// `rush_filter_expr` bridge (typed Toasty path) and the aggregate SQL renderer
/// (`EXISTS` path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelMode {
    /// At least one child matches the filter.
    Any,
    /// No child matches the filter (vacuously true for a parent with no children).
    None,
}

/// Sort direction for [`Query::order_by`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDir {
    /// Ascending (`ORDER BY … ASC`).
    Asc,
    /// Descending (`ORDER BY … DESC`).
    Desc,
}

/// Whether [`Query::delete_unless_last`] enforces its "leave a sibling behind"
/// rule. Deliberately not a bare `bool` — `.delete_unless_last(true, …)` reads
/// as "yes, guard this" and would mean the opposite; `SiblingGuard::Require` /
/// `SiblingGuard::Waive` cannot be misread at the call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiblingGuard {
    /// The normal case: refuse the delete if it would leave no row with a
    /// matching `sibling_field` behind.
    Require,
    /// Skip the check — the caller already knows, from state *outside* this
    /// table, that emptying this group is safe (e.g. a second factor confirmed
    /// on a different table entirely).
    Waive,
}

/// One type-erased comparison: column, operator, comparison value. Produced from a
/// typed [`Filter`]; consumed by the generated `rush_query` bridge.
#[derive(Debug, Clone)]
pub struct FilterSpec {
    /// The column name.
    pub field: &'static str,
    /// The comparison operator.
    pub op: FilterOp,
    /// The value compared against.
    pub value: Value,
}

type ParentExpr =
    fn(&toasty::schema::app::Schema, &[FilterNode]) -> Result<toasty::stmt::Expr<bool>>;

/// The parent policy, already validated and folded in the parent model's scope.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct ParentScope {
    pub(crate) field: &'static str,
    pub(crate) model: toasty::schema::app::ModelId,
    pub(crate) filters: Vec<FilterNode>,
    pub(crate) decimal: bool,
    pub(crate) expr: ParentExpr,
}
impl ParentScope {
    pub fn render(&self, app: &toasty::schema::app::Schema) -> Result<toasty::stmt::Expr<bool>> {
        (self.expr)(app, &self.filters)
    }
}

/// The type-erased filter tree a [`Filter`] carries — what the generated
/// `rush_query` bridge walks to build Toasty's `Expr<bool>`. Public so the derive
/// macro can consume it from downstream crates; apps build it through the typed
/// [`FieldRef`](crate::FieldRef) ops and the [`Filter`] combinators, never by hand.
#[derive(Debug, Clone)]
pub enum FilterNode {
    #[doc(hidden)]
    Parent(ParentScope),
    /// A single comparison (`eq`/`ne`/`gt`/`ge`/`lt`/`le` or one of the four `LIKE` ops).
    Cmp(FilterSpec),
    /// `field IS NULL` (`not: false`) or `field IS NOT NULL` (`not: true`).
    /// Only nullable (`Option`-typed) columns can express this.
    Null {
        /// The column name.
        field: &'static str,
        /// `true` for `IS NOT NULL`.
        not: bool,
    },
    /// `field IN (values…)` (`not: false`) or `field NOT IN (values…)`
    /// (`not: true`). An empty `IN` list matches **nothing**, an empty `NOT IN`
    /// list matches **everything** (SQL semantics; the query builder folds both
    /// before execution). `NOT IN` follows SQL's three-valued logic: a `NULL`
    /// column never matches.
    InList {
        /// The column name.
        field: &'static str,
        /// The candidate values.
        values: Vec<Value>,
        /// `true` for `NOT IN`.
        not: bool,
    },
    /// `OR` of the children (at least one must be present — an empty `any_of` is an
    /// explicit error at execution).
    Any(Vec<FilterNode>),
    /// `AND` of the children (at least one must be present).
    All(Vec<FilterNode>),
    /// A relation predicate over a `#[has_many]` relation: `mode` quantifies the
    /// children (`Any` = at least one matches, `None` = none match), `node` is the
    /// child-model filter tree. Pushed to SQL as a subquery on the child table.
    Rel {
        /// The relation field name on the parent (e.g. `"comments"`).
        relation: &'static str,
        /// How the children are quantified.
        mode: RelMode,
        /// The filter tree over the **child** model's columns (and, recursively,
        /// its own relations).
        node: Box<FilterNode>,
    },
}

/// A typed filter on model `M`, built from a [`FieldRef`](crate::FieldRef) op
/// (e.g. `Post::TITLE.eq("Hello")`). The `M` parameter is what stops a `Post` filter
/// from being applied to a `Comment` query — at compile time.
///
/// Filters compose: [`or`](Filter::or) / [`and`](Filter::and) chain two, and
/// [`any_of`] / [`all_of`] combine a list. The whole tree is pushed to SQL.
pub struct Filter<M> {
    node: FilterNode,
    /// Whether the tree holds a relation predicate over an actor-aware child model (see
    /// [`RelationRef::any`](crate::RelationRef::any)): an owner-seeded query refuses it.
    actor_rel: bool,
    _marker: PhantomData<fn() -> M>,
}

impl<M> Filter<M> {
    pub(crate) fn new(field: &'static str, op: FilterOp, value: Value) -> Self {
        Filter::from_node(FilterNode::Cmp(FilterSpec { field, op, value }))
    }

    pub(crate) fn from_node(node: FilterNode) -> Self {
        Filter {
            node,
            actor_rel: false,
            _marker: PhantomData,
        }
    }

    /// Mark the tree as holding a relation predicate over an actor-aware child model.
    pub(crate) fn with_actor_rel(mut self, actor_rel: bool) -> Self {
        self.actor_rel |= actor_rel;
        self
    }

    pub(crate) fn has_actor_rel(&self) -> bool {
        self.actor_rel
    }

    /// The type-erased filter tree.
    pub fn node(&self) -> &FilterNode {
        &self.node
    }

    /// A filter every row matches. Lowered like an empty `NOT IN ()`: constant-folded out of
    /// the query before it reaches SQL (a top-level `always()` is simply no filter), so it is
    /// the explicit spelling of "no restriction" in a policy, e.g. for [`Actor::System`](onrush_core::Actor).
    /// Unlike an empty [`all_of`], which is an error, this is well defined.
    pub fn always() -> Filter<M> {
        Filter::from_node(FilterNode::InList {
            field: "",
            values: Vec::new(),
            not: true,
        })
    }

    /// A filter no row matches (a top-level `never()` answers the query as "nothing"
    /// without a database round-trip). The explicit spelling of "nobody" in a policy, e.g.
    /// for an anonymous caller. An empty [`any_of`] stays an error.
    pub fn never() -> Filter<M> {
        Filter::from_node(FilterNode::InList {
            field: "",
            values: Vec::new(),
            not: false,
        })
    }

    pub(crate) fn into_node(self) -> FilterNode {
        self.node
    }

    /// Combine with `other` as SQL `OR`:
    /// `Post::PUBLISHED.eq(true).or(Post::VIEWS.gt(1000))`. Chains flatten — `a.or(b).or(c)`
    /// is one three-way `OR`. For a whole list, see [`any_of`].
    pub fn or(self, other: Filter<M>) -> Filter<M> {
        let actor_rel = self.actor_rel || other.actor_rel;
        Filter::from_node(match self.node {
            FilterNode::Any(mut children) => {
                children.push(other.into_node());
                FilterNode::Any(children)
            }
            node => FilterNode::Any(vec![node, other.into_node()]),
        })
        .with_actor_rel(actor_rel)
    }

    /// Combine with `other` as SQL `AND` — useful for grouping *inside* an
    /// [`or`](Filter::or)/[`any_of`]: `any_of([a.and(b), c])` is `(a AND b) OR c`.
    /// (Top-level chained [`Query::filter`] calls are already AND-combined.)
    pub fn and(self, other: Filter<M>) -> Filter<M> {
        let actor_rel = self.actor_rel || other.actor_rel;
        Filter::from_node(match self.node {
            FilterNode::All(mut children) => {
                children.push(other.into_node());
                FilterNode::All(children)
            }
            node => FilterNode::All(vec![node, other.into_node()]),
        })
        .with_actor_rel(actor_rel)
    }
}

impl<M: Resource> Filter<M> {
    /// The owner rule as a filter, for composing a custom policy with it in one call:
    /// `Filter::owned_by(actor).or(Post::PUBLISHED.eq(true))`.
    ///
    /// - [`Actor::System`](onrush_core::Actor) → [`always`](Filter::always) (trusted);
    /// - an authenticated user → `owner_column = <the actor's id>`;
    /// - [`Anonymous`](onrush_core::Actor), an id of the wrong kind for the owner column, or a
    ///   resource with **no** `#[rush(actor)]` column → [`never`](Filter::never) (fail closed;
    ///   the last case is a bug in the policy and is logged).
    ///
    /// A declared `#[policy]` *replaces* the owner default for its operation, so a read
    /// policy that forgets this widens access to every row its filter matches.
    pub fn owned_by(actor: &onrush_core::Actor) -> Filter<M> {
        if actor.is_system() {
            return Filter::always();
        }
        let Some(field) = M::owner_field() else {
            tracing::error!(
                resource = M::resource_schema().name,
                "`Filter::owned_by` on a resource with no `#[rush(actor)]` column matches nothing"
            );
            return Filter::never();
        };
        let Some(owner) = actor.user_any_id() else {
            return Filter::never();
        };
        match M::rush_owner_value(owner) {
            Ok(value) => Filter::from_node(FilterNode::Cmp(FilterSpec {
                field,
                op: FilterOp::Eq,
                value,
            })),
            Err(_) => Filter::never(),
        }
    }
}

impl<M: Resource> Filter<M> {
    /// "The row is the actor": the resource key equals the actor's user id. For a resource that
    /// holds the user itself, such as a `User` that may read and change only its own row:
    /// `#[policy(read)] fn own(actor: &Actor) -> Filter<User> { Filter::is_actor(actor) }`.
    ///
    /// - [`Actor::System`](onrush_core::Actor) gives [`always`](Filter::always) (trusted);
    /// - a user gives `id = <the actor's id>`;
    /// - [`Anonymous`](onrush_core::Actor), or a user id of the other kind than the key (an
    ///   `i64` user on a uuid key, or the reverse), gives [`never`](Filter::never). This is
    ///   the same fail-closed rule as [`owned_by`](Filter::owned_by).
    ///
    /// Unlike `owned_by` it needs no `#[rush(actor)]` column. A declared `#[policy]` replaces
    /// the owner default for its operation, so this alone does not add the owner rule.
    pub fn is_actor(actor: &onrush_core::Actor) -> Filter<M> {
        if actor.is_system() {
            return Filter::always();
        }
        let Some(user) = actor.user_any_id() else {
            return Filter::never();
        };
        match crate::resource::owner_value::<M::Id>(user) {
            Ok(value) => Filter::from_node(FilterNode::Cmp(FilterSpec {
                field: "id",
                op: FilterOp::Eq,
                value,
            })),
            Err(_) => Filter::never(),
        }
    }
}

/// `OR` a list of filters together: `any_of([Post::TITLE.eq("a"), Post::TITLE.eq("b")])`
/// is `title = 'a' OR title = 'b'` in SQL. An **empty** list is an explicit error at
/// execution (an empty `OR` has no defined rows — express "match nothing" explicitly,
/// e.g. with `is_in` on an empty list).
pub fn any_of<M>(filters: impl IntoIterator<Item = Filter<M>>) -> Filter<M> {
    let mut actor_rel = false;
    let nodes = filters
        .into_iter()
        .map(|f| {
            actor_rel |= f.actor_rel;
            f.into_node()
        })
        .collect();
    Filter::from_node(FilterNode::Any(nodes)).with_actor_rel(actor_rel)
}

/// `AND` a list of filters together — the combinator form of chaining
/// [`Query::filter`], for building a group inside an [`any_of`]:
/// `any_of([all_of([a, b]), c])` is `(a AND b) OR c`. An **empty** list is an explicit
/// error at execution.
pub fn all_of<M>(filters: impl IntoIterator<Item = Filter<M>>) -> Filter<M> {
    let mut actor_rel = false;
    let nodes = filters
        .into_iter()
        .map(|f| {
            actor_rel |= f.actor_rel;
            f.into_node()
        })
        .collect();
    Filter::from_node(FilterNode::All(nodes)).with_actor_rel(actor_rel)
}

impl<M> std::fmt::Debug for Filter<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.node.fmt(f)
    }
}

/// The accumulated, type-erased description of a query, handed to the generated
/// `rush_query`/`rush_query_count` bridges. Public so the derive macro can consume it
/// from downstream crates; apps interact with [`Query`] instead.
#[derive(Debug, Clone, Default)]
pub struct QuerySpec {
    /// Filter trees, AND-combined.
    pub filters: Vec<FilterNode>,
    /// `(column, direction)` pairs, applied in order (later entries are tie-breakers).
    pub order: Vec<(&'static str, SortDir)>,
    /// `LIMIT`, if set.
    pub limit: Option<usize>,
    /// `OFFSET`, if set. Only valid together with `limit` (a Toasty constraint).
    pub offset: Option<usize>,
    /// Relation field names to eager-load alongside the rows (see
    /// [`Query::preload`]). Ignored by `count`.
    pub preload: Vec<&'static str>,
    /// Include soft-deleted rows (set by [`Query::with_trashed`]). When `false` (the
    /// default), a resource with a `#[rush(soft_delete)]` column filters them out; this
    /// flag opts back in. No effect on a resource without a soft-delete column.
    pub include_trashed: bool,
}

/// One page of query results plus the total count of rows matching the filters — the
/// output of [`Query::paginate`]. It carries enough to render pagination controls
/// ("page X of Y", prev/next links) without a second trip to the database.
///
/// `items` are the rows on this page (at most `per_page`); `total` is every row
/// matching the query's filters across all pages. The derived helpers
/// ([`total_pages`](Self::total_pages), [`has_next`](Self::has_next), …) compute the
/// rest. Serializes as `{ "items": [...], "meta": { page, per_page, total,
/// total_pages, has_prev, has_next } }`, so a JSON index can hand the metadata
/// straight to a client.
#[derive(Debug, Clone)]
pub struct Page<R> {
    /// The rows on this page (at most [`per_page`](Self::per_page)).
    pub items: Vec<R>,
    /// Total rows matching the query's filters, across every page.
    pub total: u64,
    /// The 1-based page number these rows represent.
    pub page: usize,
    /// The page size that was requested.
    pub per_page: usize,
}

impl<R> Page<R> {
    /// The number of rows on this page.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether this page has no rows (e.g. a page past the end of the data).
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Total number of pages — at least `1`, even when there are no rows (so "page 1
    /// of 1" reads naturally for an empty collection).
    pub fn total_pages(&self) -> usize {
        let per = self.per_page.max(1) as u64;
        (self.total.div_ceil(per)).max(1) as usize
    }

    /// Whether a page after this one exists.
    pub fn has_next(&self) -> bool {
        self.page < self.total_pages()
    }

    /// Whether a page before this one exists.
    pub fn has_prev(&self) -> bool {
        self.page > 1
    }

    /// The next page number, or `None` on the last page.
    pub fn next_page(&self) -> Option<usize> {
        self.has_next().then(|| self.page + 1)
    }

    /// The previous page number, or `None` on the first page.
    pub fn prev_page(&self) -> Option<usize> {
        self.has_prev().then(|| self.page - 1)
    }

    /// The pagination metadata as a flat, serializable value (the `meta` object in the
    /// serialized form) — handy for building links or a JSON envelope by hand.
    pub fn meta(&self) -> PageMeta {
        PageMeta {
            page: self.page,
            per_page: self.per_page,
            total: self.total,
            total_pages: self.total_pages(),
            has_prev: self.has_prev(),
            has_next: self.has_next(),
        }
    }
}

/// The pagination metadata for a [`Page`] — page position, size, totals, and the
/// derived prev/next flags. Returned by [`Page::meta`] and embedded as the `meta`
/// object when a [`Page`] is serialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct PageMeta {
    /// The 1-based page number.
    pub page: usize,
    /// The page size.
    pub per_page: usize,
    /// Total rows matching the filters, across every page.
    pub total: u64,
    /// Total number of pages (at least `1`).
    pub total_pages: usize,
    /// Whether a previous page exists.
    pub has_prev: bool,
    /// Whether a next page exists.
    pub has_next: bool,
}

impl<R: serde::Serialize> serde::Serialize for Page<R> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("Page", 2)?;
        state.serialize_field("items", &self.items)?;
        state.serialize_field("meta", &self.meta())?;
        state.end()
    }
}

/// What a [`Query`] runs against: the pool (each terminal takes a connection of its own and
/// writes autocommit) or the open transaction of a [`TxRepo`](crate::TxRepo) (every read and
/// write runs on it, and the notices of a write wait for the commit).
pub(crate) enum Target<'a> {
    Pool(&'a Repo),
    Tx(&'a mut dyn TxAccess),
}

impl<'a> From<&'a Repo> for Target<'a> {
    fn from(repo: &'a Repo) -> Self {
        Target::Pool(repo)
    }
}

/// What a query needs from a transaction handle. [`TxRepo`](crate::TxRepo) implements it; the
/// trait only exists so a [`Query`] does not carry the lifetime of the transaction.
pub(crate) trait TxAccess: Send {
    /// The open transaction as an executor, and the outbox that buffers a write's notice.
    fn parts(&mut self) -> TxParts<'_>;
    /// The clock of the repo that opened the transaction.
    fn clock(&self) -> onrush_core::Clock;
    /// The backend of the repo that opened the transaction.
    fn backend(&self) -> std::result::Result<SqlBackend, String>;
    /// The resources the repo registered.
    fn registered(&self) -> &std::collections::HashSet<std::any::TypeId>;
    /// Whether the transaction holds the SQLite write lock from its first statement.
    fn writer_serialized(&self) -> bool;
}

/// See [`TxAccess::parts`].
pub(crate) struct TxParts<'x> {
    pub(crate) exec: &'x mut (dyn toasty::Executor + 'x),
    pub(crate) out: Outbox<'x>,
}

impl Target<'_> {
    /// A shorter-lived view of the same target, for a helper that must not consume it.
    pub(crate) fn reborrow(&mut self) -> Target<'_> {
        match self {
            Target::Pool(repo) => Target::Pool(repo),
            Target::Tx(tx) => Target::Tx(&mut **tx),
        }
    }

    /// The clock of the repo: what a bulk write stamps by.
    fn clock(&self) -> onrush_core::Clock {
        match self {
            Target::Pool(repo) => repo.clock(),
            Target::Tx(tx) => tx.clock(),
        }
    }

    fn ensure_registered<R: Resource>(&self) -> Result<()> {
        match self {
            Target::Pool(repo) => repo.ensure_registered::<R>(),
            Target::Tx(tx) => crate::repo::ensure_registered_in::<R>(tx.registered()),
        }
    }

    fn backend(&self) -> std::result::Result<SqlBackend, String> {
        match self {
            Target::Pool(repo) => repo.sql_backend(),
            Target::Tx(tx) => tx.backend(),
        }
    }

    fn sqlite(&self) -> bool {
        self.backend() == Ok(SqlBackend::Sqlite)
    }

    /// The connection to run on, and the outbox for the notices of a write.
    async fn open(&mut self) -> Result<(Conn<'_>, Outbox<'_>)> {
        let (conn, out, _) = self.open_for(false).await?;
        Ok((conn, out))
    }

    /// [`open`](Self::open) for a write: on a pool the SQLite write gate comes first (see
    /// [`Repo::write_permit`](crate::Repo::write_permit)); the caller keeps the permit for the
    /// statement. A transaction holds the gate already.
    async fn open_write(&mut self) -> Result<(Conn<'_>, Outbox<'_>, WritePermit)> {
        self.open_for(true).await
    }

    async fn open_for(&mut self, write: bool) -> Result<(Conn<'_>, Outbox<'_>, WritePermit)> {
        match self {
            Target::Pool(repo) => {
                let permit = if write {
                    repo.write_permit().await?
                } else {
                    WritePermit::none()
                };
                Ok((Conn::pool(repo).await?, Outbox::now(&repo.changes), permit))
            }
            Target::Tx(tx) => {
                let backend = tx.backend();
                let TxParts { exec, out } = tx.parts();
                Ok((Conn::tx(exec, backend), out, WritePermit::none()))
            }
        }
    }
}

/// The extra condition a scoped query's bulk write carries beyond the read scope.
#[derive(Debug, Clone)]
pub(crate) enum BulkScope {
    /// Nothing beyond the seed (the legacy owner scope already is the write rule).
    Plain,
    /// The write rule as a filter, ANDed into the statement.
    And(FilterNode),
    /// The write rule cannot be pushed down (a per-record `Access` fn): refused.
    Refused(String),
    /// The write rule could not decide (it read a role of an unresolved actor): a `500`.
    Failed(String),
}

/// A query over resource `R`, started with [`Repo::query`]. See the
/// [module docs](self) for the supported op set and its limits.
#[must_use = "a query does nothing until you call `.all()`, `.first()`, or `.count()`"]
pub struct Query<'a, R: Resource> {
    target: Target<'a>,
    spec: QuerySpec,
    /// The owner scope of an [`ActorRepo::query`](crate::ActorRepo::query), kept apart from
    /// `spec.filters` too so a terminal that issues a *different* statement than the
    /// row select (`delete_unless_last`'s survivor count) can AND it in.
    seed: Option<FilterNode>,
    /// Whether this is an actor-scoped query (seeded by a scope node, even one that folded to
    /// a constant): the preload / relation-predicate refusals key on it.
    scoped: bool,
    /// What a scoped query's bulk update / destroy must additionally satisfy (the matching
    /// write policy), see [`BulkScope`].
    bulk_update: BulkScope,
    bulk_destroy: BulkScope,
    /// Set when a seeded query was asked for something it cannot keep scoped (a preload
    /// or relation predicate over an actor-aware model); every terminal returns it.
    refused: Option<&'static str>,
    /// The parent of a query made through `ActorRepo::under`. The change notice of a bulk write
    /// names it, also when the notice cannot name the rows.
    parent: Option<onrush_core::AnyId>,
    /// Whether a bulk write collects the ids it touched for its change notice
    /// ([`coarse_notice`](Self::coarse_notice) turns it off).
    notice_ids: bool,
    /// The actor whose writes an audit row names, set by the scoped handles (ADR 0033).
    audit_who: Option<crate::audit::AuditWho>,
    _marker: PhantomData<fn() -> R>,
}

impl<'a, R: Resource> Query<'a, R> {
    pub(crate) fn new(target: impl Into<Target<'a>>) -> Self {
        Query {
            target: target.into(),
            spec: QuerySpec::default(),
            seed: None,
            scoped: false,
            bulk_update: BulkScope::Plain,
            bulk_destroy: BulkScope::Plain,
            refused: None,
            parent: None,
            notice_ids: true,
            audit_who: None,
            _marker: PhantomData,
        }
    }

    /// Name `actor` in the audit rows of this query's bulk writes (ADR 0033).
    pub(crate) fn audited_as(mut self, actor: onrush_core::Actor) -> Self {
        self.audit_who = Some(crate::audit::AuditWho::of(actor));
        self
    }

    /// Confine this query's change notices to `parent` (the handle's `ParentGuard` key).
    pub(crate) fn under_parent(mut self, fk: &Value) -> Self {
        self.parent = crate::changes::parent_id(fk.clone());
        self
    }

    /// Publish one **coarse** change notice for the bulk writes of this query (`update_all`,
    /// `destroy_all`, `purge_all`). The notice has a row count and no ids.
    ///
    /// A bulk write normally names the affected ids. First it runs a bounded probe
    /// (`SELECT 1 … LIMIT 1001`, with the same filters). When the probe finds at most
    /// [`MAX_BULK_IDS`](crate::changes::MAX_BULK_IDS) rows, the write collects the ids with
    /// `RETURNING`. Otherwise the notice is coarse. This method skips the probe and `RETURNING`.
    /// Every record view of the resource then re-reads on the bulk notice.
    pub fn coarse_notice(mut self) -> Self {
        self.notice_ids = false;
        self
    }

    /// A query whose spec starts with `seed` as a mandatory filter (the owner scope of
    /// [`ActorRepo::query`](crate::ActorRepo::query)). The seed lives in `spec.filters`,
    /// which every builder method only ever *appends* to and every terminal (`all`,
    /// `first`, `count`, `paginate` — which copies the filters into its counter — the
    /// aggregates and the bulk writes) AND-combines and renders, so no method can drop it;
    /// `delete_unless_last`, which issues its own survivor statement, ANDs the separately
    /// kept `seed` into it. The seed covers this model's own rows only: a `preload` whose
    /// target is actor-aware (eagerly loads an actor-aware model, or is a non-`Resource` model onrush cannot inspect), or a relation predicate
    /// over an actor-aware child, is refused at the terminal, since the joined rows are not
    /// covered by the seed. (`ActorRepo::query` itself refuses a model that eagerly loads an
    /// actor-aware one, before a seeded query exists.)
    /// There is deliberately no API that clears or replaces `spec.filters`.
    pub(crate) fn seeded(
        target: impl Into<Target<'a>>,
        seed: FilterNode,
        bulk: (BulkScope, BulkScope),
    ) -> Result<Self> {
        let mut query = Self::new(target);
        // The seed is rendered raw by `delete_unless_last`'s survivor statement, so its
        // constants (a policy's `Filter::always()`/`never()`) are folded out here. A
        // constant-false seed stays in the filters (it sinks every terminal) and is not
        // kept apart: the survivor statement is never reached.
        let kept = match fold_node(seed.clone())? {
            Folded::True => None,
            Folded::False => None,
            Folded::Node(node) => Some(node),
        };
        query.spec.filters.push(seed);
        query.seed = kept;
        query.scoped = true;
        (query.bulk_update, query.bulk_destroy) = bulk;
        Ok(query)
    }

    /// How this query's bulk writes report their rows (see [`crate::write::BulkNotice`]).
    fn bulk_notice(&self) -> crate::write::BulkNotice {
        crate::write::BulkNotice {
            ids: self.notice_ids,
            parent: self.parent,
            who: self.audit_who,
        }
    }

    /// Terminal guard for a seeded query: surface a refused preload / relation predicate.
    fn ensure_seed_policy(&self) -> Result<()> {
        match self.refused {
            Some(msg) => Err(Error::internal(msg)),
            None => Ok(()),
        }
    }

    /// Add a filter; multiple calls are AND-combined. Build filters from the derived
    /// field handles: `.filter(Post::PUBLISHED.eq(true)).filter(Post::VIEWS.gt(10))`.
    /// For `OR`, combine filters first: `.filter(a.or(b))` or `.filter(any_of([...]))`.
    pub fn filter(mut self, filter: Filter<R>) -> Self {
        if self.scoped && filter.has_actor_rel() {
            self.refused = Some(REFUSED_ACTOR_REL_FILTER);
        }
        self.spec.filters.push(filter.into_node());
        self
    }

    /// Eager-load a declared relation **in the same query execution**, so iterating
    /// the results doesn't issue one query per row (the N+1 problem):
    ///
    /// ```ignore
    /// let posts = repo.query::<Post>().preload(Post::COMMENTS).all().await?;
    /// for post in &posts {
    ///     // Loaded — `.get()` would panic without the preload.
    ///     let comments: &Vec<Comment> = post.comments.get();
    /// }
    /// ```
    ///
    /// Takes the typed [`RelationRef`](crate::RelationRef) handles the derive emits
    /// (`Post::COMMENTS`, `Comment::POST`), one call per relation. After the load,
    /// read a `toasty::Deferred<…>` field with `.get()` / `.into_inner()` (an eager —
    /// non-`Deferred` — relation field is loaded by every query anyway, so
    /// preloading it is a no-op). `count()` and the aggregates ignore preloads.
    pub fn preload<T, K>(mut self, rel: impl Into<crate::RelationRef<R, T, K>>) -> Self {
        let rel = rel.into();
        if self.scoped && rel.target_exposes_actor() {
            self.refused = Some(REFUSED_ACTOR_PRELOAD);
        }
        self.spec.preload.push(rel.name());
        self
    }

    /// Sort by `field`. Chain calls for tie-breakers:
    /// `.order_by(Post::PUBLISHED, SortDir::Desc).order_by(Post::ID, SortDir::Asc)`.
    pub fn order_by<T, W>(mut self, field: crate::FieldRef<R, T, W>, dir: SortDir) -> Self {
        self.spec.order.push((field.name(), dir));
        self
    }

    /// Add a filter built from a **field name validated at the call site** — e.g.
    /// checked against [`Resource::resource_schema`]
    /// — rather than a compile-time [`FieldRef`](crate::FieldRef). This is the
    /// query-builder counterpart to [`Repo::find_by`](crate::Repo::find_by)'s
    /// runtime-string escape hatch, for a caller building a query from **request
    /// data** (an HTTP query string, a generic admin UI) that has no compile-time
    /// field name to reach for.
    ///
    /// The generated `rush_query` bridge still rejects an unknown column with a
    /// named [`unknown_field`] error — this only skips the *compile-time* check
    /// `FieldRef` gives, not the runtime one. Prefer [`filter`](Self::filter)
    /// whenever the field is known up front.
    pub fn filter_dyn(mut self, node: FilterNode) -> Self {
        // A raw tree carries no child-model info, so a seeded query refuses any relation
        // predicate in it.
        if self.scoped && node_has_rel(&node) {
            self.refused = Some(REFUSED_ACTOR_REL_FILTER);
        }
        self.spec.filters.push(node);
        self
    }

    /// Sort by a field name validated at the call site, rather than a compile-time
    /// [`FieldRef`](crate::FieldRef). See [`filter_dyn`](Self::filter_dyn).
    pub fn order_by_dyn(mut self, field: &'static str, dir: SortDir) -> Self {
        self.spec.order.push((field, dir));
        self
    }

    /// Return at most `n` rows (`LIMIT n`).
    pub fn limit(mut self, n: usize) -> Self {
        self.spec.limit = Some(n);
        self
    }

    /// Include soft-deleted rows in the results.
    ///
    /// By default a resource with a `#[rush(soft_delete)]` column hides rows whose marker
    /// is set; this opts the query back into seeing them (e.g. an admin "trash" view, or to
    /// `restore` a specific record found here). A no-op on a resource without a soft-delete
    /// column. Applies to [`all`](Self::all), [`first`](Self::first), [`count`](Self::count),
    /// and [`paginate`](Self::paginate); the aggregates honor it too.
    pub fn with_trashed(mut self) -> Self {
        self.spec.include_trashed = true;
        self
    }

    /// Skip the first `n` rows (`OFFSET n`). **Requires** [`limit`](Self::limit):
    /// Toasty (and several databases) cannot express `OFFSET` without `LIMIT`, so an
    /// offset-only query is an explicit error at execution rather than a silent scan.
    pub fn offset(mut self, n: usize) -> Self {
        self.spec.offset = Some(n);
        self
    }

    /// Inject the soft-delete exclusion (`deleted_at IS NULL`) into the spec for the
    /// spec-based terminals (`all`/`count`/aggregates), so they agree with the spec-less
    /// row bridges and with each other. A no-op unless the resource declares a
    /// `#[rush(soft_delete)]` column and the caller hasn't opted into trashed rows with
    /// [`with_trashed`](Self::with_trashed). Pushed as a `FilterNode` so it flows through
    /// the same translation as any other filter (the typed bridge for rows, the SQL
    /// renderer for aggregates).
    fn scope_out_trashed(spec: &mut QuerySpec) {
        if !spec.include_trashed
            && let Some(field) = R::soft_delete_field()
        {
            spec.filters.push(FilterNode::Null { field, not: false });
        }
    }

    /// Append the primary key (ascending) to the ordering unless it is already
    /// sorted on, so ties in a user-chosen order — or no order at all — still resolve
    /// the same way on every call. Used by the windowed terminals (`paginate`, `first`),
    /// where an unstable order means duplicated or skipped rows across pages.
    fn order_by_key(spec: &mut QuerySpec) {
        for key in R::primary_key_fields() {
            if !spec.order.iter().any(|(field, _)| field == key) {
                spec.order.push((key, SortDir::Asc));
            }
        }
    }

    /// Execute and return every matching row.
    pub async fn all(mut self) -> Result<Vec<R>> {
        self.run_all().await
    }

    /// The common start of every spec-based terminal: the model is registered, the seed has
    /// no refusal, soft-deleted rows are scoped out, the spec is valid and its constants are
    /// folded. `None`: the filters fold to a constant `false` (an empty `is_in([])`
    /// somewhere), so the query matches nothing, answered without a database round-trip.
    fn prepare(&mut self, spec: QuerySpec) -> Result<Option<QuerySpec>> {
        self.target.ensure_registered::<R>()?;
        self.ensure_seed_policy()?;
        let mut spec = spec;
        Self::scope_out_trashed(&mut spec);
        validate_spec::<R>(&spec)?;
        fold_filters(spec, self.target.sqlite())
    }

    pub(crate) fn parent_filters(mut self) -> Result<Option<Vec<FilterNode>>> {
        let spec = std::mem::take(&mut self.spec);
        Ok(self.prepare(spec)?.map(|s| s.filters))
    }

    async fn run_all(&mut self) -> Result<Vec<R>> {
        let spec = std::mem::take(&mut self.spec);
        let Some(spec) = self.prepare(spec)? else {
            return Ok(Vec::new());
        };
        let sqlite = self.target.sqlite();
        let (mut conn, _) = self.target.open().await?;
        let start = crate::diagnostics::record::<R>("select", &spec.filters);
        let result = run_select::<R>(conn.exec(), sqlite, &spec).await;
        drop(conn);
        if let (Ok(_), Some(start), Target::Pool(repo)) = (&result, start, &self.target) {
            repo.observe_read::<R>(&spec.filters, start.elapsed());
        }
        result
    }

    async fn run_count(&mut self, spec: QuerySpec) -> Result<u64> {
        let Some(spec) = self.prepare(spec)? else {
            return Ok(0); // constant `false`: nothing can match (see `all`)
        };
        let sqlite = self.target.sqlite();
        let (mut conn, _) = self.target.open().await?;
        let start = crate::diagnostics::record::<R>("count", &spec.filters);
        let result = run_count::<R>(conn.exec(), sqlite, &spec).await;
        drop(conn);
        if let (Ok(_), Some(start), Target::Pool(repo)) = (&result, start, &self.target) {
            repo.observe_read::<R>(&spec.filters, start.elapsed());
        }
        result
    }

    /// Execute with `LIMIT 1` and return the first matching row, if any. Overrides a
    /// previously set `limit`; combine with [`order_by`](Self::order_by) to make
    /// "first" deterministic.
    pub async fn first(mut self) -> Result<Option<R>> {
        self.spec.limit = Some(1);
        Self::order_by_key(&mut self.spec);
        Ok(self.all().await?.into_iter().next())
    }

    /// Count every row matching the filters. `order_by`/`limit`/`offset`/`preload`
    /// do not apply to a count (it answers "how many match", not "how many were
    /// returned").
    pub async fn count(mut self) -> Result<u64> {
        let spec = std::mem::take(&mut self.spec);
        self.run_count(spec).await
    }

    /// Fetch one **page** of results together with the total row count — the middle
    /// ground a list UI or a JSON index needs, in two pushed-down queries.
    ///
    /// `page` is 1-based and `per_page` is the page size; both are clamped to a
    /// minimum of `1` (page `0` and a zero-size page have no meaning). The query's
    /// filters, ordering, and preloads apply to the returned rows; the
    /// [`total`](Page::total) counts every row matching the **same filters** (ignoring
    /// the page window), so the result can answer "page X of Y" and whether a next
    /// page exists — see [`Page`].
    ///
    /// Two round-trips (a `COUNT` and a windowed `SELECT`); reach for
    /// [`all`](Self::all) with [`limit`](Self::limit)/[`offset`](Self::offset) when you
    /// don't need the total. The window is `LIMIT per_page OFFSET (page-1)*per_page`;
    /// a page past the end simply comes back empty (the total is still exact).
    /// The rows are ordered by the query's `order_by` entries, then by the primary key
    /// ascending (unless already listed), so consecutive pages never repeat or skip a row
    /// that was not itself written in between.
    /// Windows outside the database's signed 64-bit range return a bad-request
    /// error before dispatch, rather than overflowing or panicking.
    pub async fn paginate(self, page: usize, per_page: usize) -> Result<Page<R>> {
        self.ensure_seed_policy()?;
        let page = page.max(1);
        let per_page = per_page.max(1);
        let offset = (page - 1)
            .checked_mul(per_page)
            .filter(|offset| i64::try_from(*offset).is_ok())
            .ok_or_else(|| Error::bad_request("pagination offset exceeds the database range"))?;
        if i64::try_from(per_page).is_err() {
            return Err(Error::bad_request("page size exceeds the database range"));
        }
        // The total honors the filters but not the page window. Reuse this query's
        // filter trees for it (order/limit/offset/preload don't affect a count).
        let counter = QuerySpec {
            filters: self.spec.filters.clone(),
            // Match the page's trashed scope so the total counts the same row set.
            include_trashed: self.spec.include_trashed,
            ..QuerySpec::default()
        };
        let mut q = self;
        let total = q.run_count(counter).await?;
        // The page itself keeps filters/order/preload and adds the window. `OFFSET 0`
        // is elided (page 1) so a first page never emits a needless offset, which also
        // sidesteps Toasty's offset-requires-limit rule for the common case.
        q.spec.limit = Some(per_page);
        q.spec.offset = (offset > 0).then_some(offset);
        // Stable pages: the primary key breaks ties after any caller-chosen order.
        Self::order_by_key(&mut q.spec);
        let items = q.run_all().await?;
        Ok(Page {
            items,
            total,
            page,
            per_page,
        })
    }

    /// Whether the query runs on SQLite (the order of `NULL` differs from PostgreSQL).
    pub(crate) fn is_sqlite(&self) -> bool {
        self.target.sqlite()
    }

    /// The rows `offset..offset + limit` of the query, with no total. Like
    /// [`paginate`](Self::paginate) it breaks ties by the primary key after the query's own
    /// order, so the order is total. Two OFFSET windows are not one snapshot: a row that
    /// another writer inserts or deletes before `offset` between the two reads moves the
    /// others, so a row can repeat or be skipped. A streamed export pages by key instead
    /// (see [`Repo::export_window`](crate::Repo::export_window)). A `limit` of 0 is read as 1.
    pub async fn window(mut self, offset: usize, limit: usize) -> Result<Vec<R>> {
        self.ensure_seed_policy()?;
        if i64::try_from(offset).is_err() || i64::try_from(limit).is_err() {
            return Err(Error::bad_request("the window exceeds the database range"));
        }
        self.spec.limit = Some(limit.max(1));
        self.spec.offset = (offset > 0).then_some(offset);
        Self::order_by_key(&mut self.spec);
        self.run_all().await
    }

    // --- bulk writes (rush-rendered, parameterized SQL — see module docs) ---------

    /// Guard the bulk-write terminals against query parts a `DELETE`/`UPDATE`
    /// cannot express — refusing loudly instead of silently ignoring them.
    fn ensure_bulk_shape(&mut self, verb: &str) -> Result<()> {
        // A declared write policy narrows (or refuses) the bulk write: the read scope seeded
        // the query, and the operation's own rule is ANDed in, so a bulk write can never reach a
        // row the per-record `update`/`destroy` would have refused.
        let guard = if verb == "update_all" {
            &self.bulk_update
        } else {
            &self.bulk_destroy
        };
        match guard {
            BulkScope::Plain => {}
            BulkScope::And(node) => {
                match fold_node(node.clone())? {
                    Folded::True => {}
                    // Sinks the statement (every terminal folds a constant-false filter away).
                    Folded::False => self.spec.filters.push(node.clone()),
                    Folded::Node(folded) => {
                        self.spec.filters.push(folded.clone());
                        // `delete_unless_last` renders the seed raw: the rule must be in it too.
                        self.seed = Some(match self.seed.take() {
                            Some(seed) => FilterNode::All(vec![seed, folded]),
                            None => folded,
                        });
                    }
                }
            }
            BulkScope::Refused(why) => return Err(Error::forbidden(why.clone())),
            BulkScope::Failed(why) => return Err(Error::internal(why.clone())),
        }
        if !self.spec.order.is_empty()
            || self.spec.limit.is_some()
            || self.spec.offset.is_some()
            || !self.spec.preload.is_empty()
        {
            return Err(Error::internal(format!(
                "{verb} applies to *every* row matching the filters — \
                 order_by/limit/offset/preload cannot apply to a bulk write; remove \
                 them (to affect a bounded subset, select ids first and filter with \
                 `.is_in(ids)`)"
            )));
        }
        Ok(())
    }

    /// **Bulk-destroy** every row matching the filters, entirely in the database;
    /// returns the number of rows affected. The natural end of a filter chain:
    ///
    /// ```ignore
    /// let purged = repo.query::<Session>()
    ///     .filter(Session::EXPIRES_AT.lt(now))
    ///     .destroy_all()
    ///     .await?;
    /// ```
    ///
    /// **Soft-delete aware**, exactly like [`Repo::destroy`](crate::Repo::destroy):
    /// on a `#[rush(soft_delete)]` resource this *stamps* the marker on every
    /// matching visible row (an `UPDATE`, recoverable from the trash) rather than
    /// issuing a `DELETE` — use [`purge_all`](Self::purge_all) for a real bulk
    /// `DELETE`. Combining it with [`with_trashed`](Self::with_trashed) on a soft
    /// resource is ambiguous (re-stamp hidden rows? remove them?) and is an
    /// explicit error pointing at `purge_all`.
    ///
    /// No callbacks or per-row validation run (there is no per-row anything — that
    /// is the point); `order_by`/`limit`/`offset` are rejected, not ignored.
    ///
    /// **A real `DELETE` cascades, as a single [`destroy`](crate::Repo::destroy) does.**
    /// The relations that `#[has_many]`/`#[has_one]` declare decide it: a required foreign
    /// key deletes the children, a nullable one detaches them (sets it to `NULL`), and the
    /// walk follows grandchildren, required `has_one` parents and trees. All statements run
    /// in one transaction: a failure in any of them changes nothing. Only the children of the
    /// rows that the statement deletes are touched (owner, parent and policy scopes
    /// apply). No policy or owner rule runs again on a child. A soft `destroy_all` is an
    /// `UPDATE` of the marker and cascades nowhere. A model without relations pays nothing.
    ///
    /// **Footgun:** the filter decides what is destroyed, so a filter that quietly
    /// matches everything destroys everything. `filter(X.is_not_in(keep)).destroy_all()`
    /// with an *empty* `keep` is `NOT IN ()`, which matches every row — and every
    /// row is destroyed. Guard the list (`if keep.is_empty() { … }`) or select ids
    /// first when it can be empty.
    pub async fn destroy_all(mut self) -> Result<u64> {
        self.target.ensure_registered::<R>()?;
        self.ensure_seed_policy()?;
        self.ensure_bulk_shape("destroy_all")?;
        let bulk = self.bulk_notice();
        if let Some(marker) = R::soft_delete_field() {
            if self.spec.include_trashed {
                return Err(Error::internal(
                    "destroy_all with with_trashed() is ambiguous on a soft-delete \
                     resource — use purge_all() to hard-delete rows (trashed included), \
                     or drop with_trashed() to stamp the visible ones",
                ));
            }
            // Stamp the marker on the matching *visible* rows — a bulk `destroy`.
            Self::scope_out_trashed(&mut self.spec);
            let Some(spec) = fold_filters(self.spec, self.target.sqlite())? else {
                return Ok(0);
            };
            let sets = vec![(
                marker.to_string(),
                Value::Int(self.target.clock().now_secs()),
            )];
            let (mut conn, out, _permit) = self.target.open_write().await?;
            return crate::write::bulk_update::<R>(
                &mut conn,
                out,
                &spec.filters,
                &sets,
                crate::changes::BulkOp::Destroy,
                None,
                bulk,
            )
            .await;
        }
        let Some(spec) = fold_filters(self.spec, self.target.sqlite())? else {
            return Ok(0); // constant `false` — nothing can match
        };
        let (mut conn, out, _permit) = self.target.open_write().await?;
        crate::write::bulk_delete::<R>(
            &mut conn,
            out,
            &spec.filters,
            crate::changes::BulkOp::Destroy,
            bulk,
        )
        .await
    }

    /// **Guarded single-row delete**: delete the (at most one) row matching this
    /// query's filters, but delete nothing when that row would be the last
    /// surviving sibling — another row of this *same* resource sharing the
    /// target row's own `sibling_field` value must still exist, **as of this
    /// method's own locked read**, once this one is gone, unless `guard` is
    /// [`SiblingGuard::Waive`]. That qualifier matters: the guard counts the
    /// sibling group once, under lock, and does not re-check the target row's
    /// group membership again at delete time — see the caveat below and
    /// `onrush_orm::aggregate::render_delete_by_pk`'s doc for a race this
    /// leaves open on PostgreSQL.
    ///
    /// This exists for one specific shape of bug: a route that reads "would
    /// removing this row leave zero of something important behind?" and then
    /// issues a plain [`destroy`](crate::Repo::destroy) is a check-then-act
    /// race — two concurrent removals of two *different* rows can each see the
    /// other as the required survivor and both win, leaving zero. This method
    /// closes it with a real transaction: it reads the matching row's own
    /// `sibling_field` value (unlocked — see the implementation's doc for why
    /// locking here specifically would deadlock), then locks *every* row
    /// sharing that value, in a deterministic order (`SELECT … ORDER BY
    /// <primary key> FOR UPDATE` on PostgreSQL; `BEGIN IMMEDIATE` up front on
    /// SQLite, which has no row-lock syntax), before counting survivors and
    /// deleting. Two concurrent calls racing two different sibling rows
    /// genuinely conflict on that lock — whichever the database serializes
    /// second sees the first's already-committed removal. (An earlier version
    /// folded a `COUNT(*) > 1` subquery into the `DELETE`'s own `WHERE`
    /// clause instead, reasoning that a `DELETE` and its own `WHERE` clause
    /// run as one atomic statement. True, but insufficient: PostgreSQL
    /// only locks rows a statement *matches*, and two `DELETE`s targeting two
    /// different rows never match the same row, so they never conflict — the
    /// guard was silently a no-op on PostgreSQL, saved only by SQLite's
    /// single-writer lock. See `onrush-orm`'s `aggregate::execute_delete_unless_last`
    /// doc for the full account.)
    /// The motivating case was the passkey removal of `onrush_auth` up to 0.26
    /// — an account must always keep at least one confirmed MFA factor, and two
    /// concurrent "remove my other passkey" requests must not both succeed.
    /// Since 0.27 that removal locks the user row instead, because it must also
    /// exclude a concurrent TOTP disable, which this guard cannot see.
    ///
    /// `sibling_field`'s *value* is never taken from the caller — it is read
    /// off the target row itself, so there is no bind for a caller to
    /// accidentally (or maliciously) pass mismatched against `filters`; the
    /// guard is correlated to the row actually being removed by construction,
    /// not by caller discipline.
    ///
    /// [`SiblingGuard::Waive`] is for a precondition the caller already knows
    /// holds from *outside* this table (e.g. "TOTP is also confirmed, so
    /// removing the last passkey row is still safe") — when passed, the
    /// survivor lock/count is not even run.
    ///
    /// **Known gap, not closed here:** the guard's survivor count is taken
    /// once, under lock, against `sibling_field`'s value as of that read — it
    /// is not re-checked against the target row's *current* group membership
    /// at delete time. A concurrent `UPDATE` that moves the target row into a
    /// *different* sibling group between that locked read and the eventual
    /// `DELETE` can, on PostgreSQL, defeat the guard for the group the row
    /// lands in (reproduced at 197/200 rounds on real PostgreSQL with a bare
    /// primary-key filter and no owner/group-scoping predicate — see
    /// `onrush_orm::aggregate::render_delete_by_pk`'s doc for the mechanism).
    /// This is why `filters` is still ANDed into the
    /// eventual `DELETE` rather than replaced by the primary key alone: an
    /// owner/group-scoping predicate in `filters` (such as
    /// `id = X AND user_id = U`)
    /// stops matching once the row's scoping value changes, closing this
    /// specific hole for every caller that scopes its filters that way.
    /// Fixing the race itself — re-verifying group membership at delete time
    /// for callers whose `filters` do *not* carry such a predicate — is not
    /// done in this crate.
    ///
    /// A model with relations cascades as a single destroy does: the children are deleted
    /// or detached in the same transaction as the row, and only when the row is deleted.
    ///
    /// This query must already narrow to at most one row (typically a
    /// primary-key equality, optionally combined with an owner-scoping filter)
    /// — **enforced**, not merely documented: matching more than one row *at
    /// the moment this call reads its target* is a refused error, not a bulk
    /// delete of everything matched — that shape of silent widening ("3
    /// siblings matched, all 3 removed, survivors: 0") from a filter too
    /// broad to begin with cannot be the failure mode of a call that started
    /// out correctly narrowed. It is a **separate** question whether a filter
    /// that *did* narrow to one row at read time can still end up deleting a
    /// second row a concurrent write adds afterward — it cannot, but not
    /// because of this check: see
    /// `onrush_orm::aggregate::execute_delete_unless_last`'s doc for how the
    /// eventual `DELETE` is bound to the specific row this call read, by
    /// primary key, rather than by re-running the filter and trusting it to
    /// still match only that row. Like the other bulk writes, `order_by` /
    /// `limit`/`offset`/`preload` are rejected rather than ignored, and a
    /// `#[rush(soft_delete)]` resource is not supported — its "delete" is a
    /// stamped `UPDATE`, so a soft-deleted sibling would still count as a
    /// surviving row, which this guard does not (yet) account for. Returns `0`
    /// or `1`.
    pub async fn delete_unless_last(
        mut self,
        guard: SiblingGuard,
        sibling_field: &'static str,
    ) -> Result<u64> {
        self.target.ensure_registered::<R>()?;
        self.ensure_seed_policy()?;
        self.ensure_bulk_shape("delete_unless_last")?;
        let bulk = self.bulk_notice();
        if R::soft_delete_field().is_some() {
            return Err(Error::internal(
                "delete_unless_last does not support #[rush(soft_delete)] resources — \
                 its guard assumes a real DELETE removes the row, but a soft-delete \
                 resource's destroy only stamps a marker, so a soft-deleted sibling \
                 would still count as a survivor",
            ));
        }
        let sqlite = self.target.sqlite();
        let Some(spec) = fold_filters(self.spec, sqlite)? else {
            return Ok(0);
        };
        // The seed is rendered raw: lower `ILIKE` for SQLite as `fold_filters` did the filters.
        let mut seed = self.seed;
        if sqlite && let Some(node) = seed.as_mut() {
            lower_ilike_for_sqlite(node);
        }
        let (mut conn, out, _permit) = self.target.open_write().await?;
        crate::write::delete_unless_last::<R>(
            &mut conn,
            out,
            &spec.filters,
            guard,
            sibling_field,
            seed.as_ref(),
            bulk,
        )
        .await
    }

    /// **Hard bulk-delete**: a real `DELETE` for every matching row — trashed rows
    /// included — even on a `#[rush(soft_delete)]` resource (the bulk counterpart
    /// of [`Repo::purge`](crate::Repo::purge)). Identical to
    /// [`destroy_all`](Self::destroy_all) on a resource without a soft-delete column.
    /// It cascades through the declared relations, in one transaction, as a single
    /// `purge` does (see [`destroy_all`](Self::destroy_all)); a child that soft-deletes
    /// itself is deleted for good.
    pub async fn purge_all(mut self) -> Result<u64> {
        self.target.ensure_registered::<R>()?;
        self.ensure_seed_policy()?;
        self.ensure_bulk_shape("purge_all")?;
        let bulk = self.bulk_notice();
        // Deliberately no trashed scoping: purge targets every matching row.
        let Some(spec) = fold_filters(self.spec, self.target.sqlite())? else {
            return Ok(0);
        };
        let (mut conn, out, _permit) = self.target.open_write().await?;
        crate::write::bulk_delete::<R>(
            &mut conn,
            out,
            &spec.filters,
            crate::changes::BulkOp::Purge,
            bulk,
        )
        .await
    }

    /// **Bulk-update** every row matching the filters from a [`Changeset`](crate::Changeset),
    /// entirely in the database; returns the number of rows written.
    ///
    /// ```ignore
    /// let archived = repo.query::<Post>()
    ///     .filter(Post::PUBLISHED.eq(false))
    ///     .update_all(Changeset::new().put(Post::ARCHIVED, true))
    ///     .await?;
    /// ```
    ///
    /// The changeset goes through the same gate as
    /// [`update_with`](crate::Repo::update_with): its validations must pass, and
    /// requiredness is relaxed for the fields it doesn't touch. A `cast` of a
    /// `private`, `readonly`, owner or attachment column does not compile with a derived
    /// handle; from a hand-built handle or a `RawChangeset` it is dropped. A `put` or
    /// `cast` of the primary key, a `created_at`, `updated_at` or `soft_delete` column, or
    /// a `skip` column does not compile with a derived handle (the class is `Managed`);
    /// from a hand-built one it is an internal error (500) that names the column and its
    /// class.
    /// Each written value is type-checked against its column. `#[rush(updated_at)]`
    /// columns are always stamped with the current time. Soft-deleted rows are
    /// untouched unless [`with_trashed`](Self::with_trashed) opted in.
    ///
    /// This writes columns to constants — every matching row gets the same
    /// values. Per-row logic still means loading the rows and using
    /// [`Repo::update`](crate::Repo::update).
    ///
    /// # Resources with a validation hook
    ///
    /// A resource that declares `#[rush(validate = …)]` is **refused** here with an
    /// internal error (a programmer error, not user input): a bulk write has no single
    /// stored row, so the hook cannot judge a cross-field rule (`ends_at > starts_at`)
    /// against the record as it will be written, and running it over the changes alone
    /// would pass a write that breaks the rule on the rows it does not mention. Update
    /// such rows one at a time with [`Repo::update_with`](crate::Repo::update_with), or —
    /// for a deliberate server-side bulk write — use
    /// [`update_all_skipping_hook`](Self::update_all_skipping_hook).
    pub async fn update_all(self, changeset: crate::Changeset<R>) -> Result<u64> {
        if let Some((hook, _)) = R::RUSH_VALIDATE {
            return Err(Error::internal(format!(
                "update_all cannot run on `{}`: its validation hook `{hook}` needs the stored \
                 row, which a bulk write does not load; update the rows one at a time, or \
                 call update_all_skipping_hook to skip the hook deliberately",
                R::resource_schema().name,
            )));
        }
        self.update_all_inner(changeset.into_raw(), None).await
    }

    /// [`update_all`](Self::update_all) for a deliberate server-side bulk write on a
    /// resource with a `#[rush(validate = …)]` hook. **The hook does not run**, so a rule
    /// that spans fields is not checked against the rows written. Everything else still
    /// applies: the per-field rules (`min_length`/`max_length`, `min`/`max`, `email`,
    /// `url`, `one_of`) are checked on the values the changeset sets — `put` values
    /// included. The writability guards are those of [`update_all`](Self::update_all):
    /// a derived handle of a column the bulk write refuses does not compile, and a
    /// hand-built one is dropped (`private`, `readonly`, owner, attachment) or refused
    /// with a 500 (`Managed` columns). `updated_at` is stamped and values are type-checked. A
    /// resource without a hook behaves exactly like `update_all`.
    pub async fn update_all_skipping_hook(self, changeset: crate::Changeset<R>) -> Result<u64> {
        self.update_all_inner(changeset.into_raw(), None).await
    }

    /// A bulk write the caller knows touches **one row, by key** (`id`): the same write as
    /// [`update_all_skipping_hook`](Self::update_all_skipping_hook), but its change notice is a
    /// precise `Updated` naming `id` instead of a coarse bulk one. What the attachments
    /// helpers use for their key-filtered column write. Not public API.
    #[doc(hidden)]
    pub async fn update_all_by_key_skipping_hook(
        self,
        changeset: crate::Changeset<R>,
        id: impl Into<onrush_core::AnyId>,
    ) -> Result<u64> {
        self.update_all_inner(changeset.into_raw(), Some(id.into()))
            .await
    }

    async fn update_all_inner(
        mut self,
        changeset: crate::RawChangeset,
        precise: Option<onrush_core::AnyId>,
    ) -> Result<u64> {
        self.target.ensure_registered::<R>()?;
        self.ensure_seed_policy()?;
        self.ensure_bulk_shape("update_all")?;
        if R::RUSH_HISTORY {
            return Err(Error::internal(
                "Document history requires a per-row update.",
            ));
        }
        let bulk = self.bulk_notice();
        // A write through an actor's handle drops the client input of a column that its actor may not read
        // (`#[rush(read_if = ..)]`, ADR 0042), as the per-row writes do.
        let changeset = match &self.audit_who {
            Some(who) => crate::resource::drop_hidden_input::<R>(changeset, &who.actor),
            None => changeset,
        };
        let finished = changeset.finish_bulk::<R>();
        // A bulk write has no row to read and no transaction to check in, so it cannot judge a
        // key that the client sent (ADR 0015). Refuse it loudly: the server sets such a key with
        // `put`, which is trusted code.
        if self.scoped
            && let Some(first) = crate::references::client_refs::<R>(&finished).first()
        {
            return Err(Error::internal(format!(
                "update_all on a scoped query cannot write `{}` from client input: it names a \
                 row of `{}` that the actor must be able to read, and a bulk write does not \
                 check that. Set the column with `put` (server code), or write the rows one at \
                 a time with `update_with`",
                first.field, first.target
            )));
        }
        let mut changes = finished.apply()?;
        // A bulk write has no bridge that refuses a managed column, so refuse it here: the
        // key, the timestamps, the soft-delete marker and the `skip` columns. The framework
        // writes them through `destroy`, `restore`, `create` and `update`, never through this.
        for (column, class) in R::rush_managed_columns() {
            if changes.contains_key(*column) {
                return Err(crate::resource::managed_column_error(
                    column,
                    class,
                    R::resource_schema().name,
                ));
            }
        }
        // A seeded (actor) query may never hand rows to another owner: same refusal
        // as `ActorRepo::update_with`.
        if self.scoped
            && let Some(field) = R::owner_field()
            && changes.contains_key(field)
        {
            return Err(Error::forbidden(
                "the owner of a record cannot be reassigned",
            ));
        }
        // Nor move rows to another parent: a scoped query of a parent-scoped resource exists
        // only under its parent (`ActorRepo::under`), and no write through that handle may
        // change the key (as `update_with` on it refuses).
        if self.scoped
            && let Some(link) = R::RUSH_PARENT
            && changes.contains_key(link.field)
        {
            return Err(Error::forbidden(
                "a record cannot be moved to another parent",
            ));
        }
        // Stamp updated_at like every per-row update path would. The guard above refused an
        // explicit value, so no bulk write can backdate it.
        for field in R::updated_at_fields() {
            changes.insert(
                field.to_string(),
                Value::Int(self.target.clock().now_secs()),
            );
        }
        Self::scope_out_trashed(&mut self.spec);
        let Some(spec) = fold_filters(self.spec, self.target.sqlite())? else {
            return Ok(0);
        };
        let sets: Vec<(String, Value)> = changes.into_iter().collect();
        let (mut conn, out, _permit) = self.target.open_write().await?;
        crate::write::bulk_update::<R>(
            &mut conn,
            out,
            &spec.filters,
            &sets,
            crate::changes::BulkOp::Update,
            precise,
            bulk,
        )
        .await
    }

    /// **Lock** every row the query matches, for the rest of the transaction, and return how
    /// many it locked. Only a query on a transaction ([`TxRepo::query`](crate::TxRepo::query),
    /// [`ScopedTx::query`](crate::ScopedTx::query)) can lock: on the pool the lock would end
    /// with the statement, so this is an error there.
    ///
    /// Lock first, then read the rows that a decision rests on: another transaction cannot
    /// write or lock a locked row until this one ends. PostgreSQL runs
    /// `SELECT … ORDER BY <key> FOR UPDATE`. The order is the same for every caller, so two
    /// transactions that lock overlapping sets do not deadlock. SQLite has no row locks: its
    /// transaction already holds the write lock from the first statement, so the call counts
    /// the rows, and a transaction opened with a deferred mode is refused. Every writer that
    /// must exclude this one has to take the same lock.
    ///
    /// The filters, the read scope of a scoped query and the soft-delete default apply, so a
    /// scoped query locks only the rows its actor may read. `order_by`, `limit`, `offset` and
    /// `preload` are refused: the call locks *every* matching row.
    pub async fn lock_rows(mut self) -> Result<u64> {
        let serialized = match &self.target {
            Target::Tx(tx) => tx.writer_serialized(),
            Target::Pool(_) => {
                return Err(Error::internal(
                    "lock_rows needs a transaction: a row lock ends with its statement on the \
                     pool. Call it on `tx.query::<R>()` inside `repo.transaction`",
                ));
            }
        };
        if !self.spec.order.is_empty()
            || self.spec.limit.is_some()
            || self.spec.offset.is_some()
            || !self.spec.preload.is_empty()
        {
            return Err(Error::internal(
                "lock_rows locks *every* row matching the filters — order_by/limit/offset/\
                 preload cannot apply; remove them (to lock a bounded subset, select ids first \
                 and filter with `.is_in(ids)`)",
            ));
        }
        let spec = std::mem::take(&mut self.spec);
        let Some(spec) = self.prepare(spec)? else {
            return Ok(0);
        };
        let (mut conn, _) = self.target.open().await?;
        crate::aggregate::execute_lock_rows::<R>(&mut conn, &spec.filters, serialized).await
    }

    // --- typed aggregates (rush-rendered, parameterized SQL — see module docs) ----

    /// `SUM(field)` over every row matching the filters, pushed to the database.
    /// Numeric fields only (compile-checked): an `i64` column sums to `i64`, an
    /// `f64` column to `f64`.
    ///
    /// Returns `None` when **no row contributed a value** — zero matching rows, or
    /// a nullable column whose every matching value is `NULL` (SQL's `SUM` skips
    /// `NULL`s and returns `NULL`, not `0`, over an empty input; rush keeps that
    /// honest instead of inventing a zero). Like [`count`](Self::count), ignores
    /// `order_by`/`limit`/`offset`/`preload`.
    pub async fn sum<T: crate::SummableField, W>(
        self,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Option<T::Sum>> {
        let out = <T::Sum as FromSqlScalar>::KIND;
        let value = self
            .scalar_aggregate(AggFunc::Sum, field.name(), out)
            .await?;
        Option::<T::Sum>::from_sql_scalar(&value)
    }

    /// `AVG(field)` over every row matching the filters. Numeric fields only
    /// (compile-checked); the result is always `f64` (the SQL average of integers is
    /// fractional). `None` when no row contributed a value — zero matching rows or
    /// all-`NULL` input (`NULL`s are skipped, exactly like SQL).
    pub async fn avg<T: crate::SummableField, W>(
        self,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Option<T::Avg>> {
        let out = <T::Avg as FromSqlScalar>::KIND;
        let value = self
            .scalar_aggregate(AggFunc::Avg, field.name(), out)
            .await?;
        Option::<T::Avg>::from_sql_scalar(&value)
    }

    /// `MIN(field)` over every row matching the filters. Numeric and text fields
    /// (compile-checked — text compares by the database's collation, so `min` of a
    /// `String` column is its collation-first value). `None` when no row contributed
    /// a value.
    pub async fn min<T: crate::MinMaxField, W>(
        self,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Option<T::Value>> {
        let out = <T::Value as FromSqlScalar>::KIND;
        let value = self
            .scalar_aggregate(AggFunc::Min, field.name(), out)
            .await?;
        Option::<T::Value>::from_sql_scalar(&value)
    }

    /// `MAX(field)` over every row matching the filters. See [`min`](Self::min).
    pub async fn max<T: crate::MinMaxField, W>(
        self,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Option<T::Value>> {
        let out = <T::Value as FromSqlScalar>::KIND;
        let value = self
            .scalar_aggregate(AggFunc::Max, field.name(), out)
            .await?;
        Option::<T::Value>::from_sql_scalar(&value)
    }

    /// Rows per group: `SELECT field, COUNT(*) … GROUP BY field`, returned as
    /// `(key, count)` pairs — e.g.
    /// `repo.query::<Comment>().group_count(Comment::POST_ID)` is "comments per
    /// post id" in one query. Filters apply before grouping; groups with no
    /// matching rows simply don't appear (SQL semantics — `COUNT` per existing
    /// group is never 0).
    ///
    /// Keys are discrete columns only (`i64`/`String`/`bool`/`Uuid`, compile-checked); a
    /// nullable column yields an `Option` key with one `None` group for the `NULL`s.
    /// Results are ordered by key ascending with the `NULL` group last — the same
    /// order on both backends. Ignores `order_by`/`limit`/`offset`/`preload`.
    pub async fn group_count<K: crate::GroupKey<R>>(
        mut self,
        key: K,
    ) -> Result<Vec<(K::Key, u64)>> {
        let spec = std::mem::take(&mut self.spec);
        let Some(spec) = self.prepare(spec)? else {
            return Ok(Vec::new()); // constant `false` — no rows, so no groups
        };
        let key_spec = key.group_spec();
        let key_kind = <K::Key as FromSqlScalar>::KIND;
        let (mut conn, _) = self.target.open().await?;
        let rows = crate::aggregate::execute_group_count::<R>(
            &mut conn,
            &spec.filters,
            &key_spec,
            key_kind,
        )
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for (key, count) in rows {
            out.push((K::Key::from_sql_scalar(&key)?, count));
        }
        Ok(out)
    }

    /// `SUM(value)` per group: `SELECT key, SUM(value) … GROUP BY key`, as `(key, sum)` pairs.
    /// For example, sales per payment method:
    /// `repo.query::<Payment>().filter(..).group_sum(Payment::METHOD, Payment::AMOUNT)`.
    ///
    /// The key, the order (key ascending, the `NULL` group last), the filters, the soft-delete
    /// default and the scope of a scoped query are those of [`group_count`](Self::group_count).
    /// The sum is `None` when every value of a group is `NULL`. The value column follows the
    /// rules of [`sum`](Self::sum): a `Decimal` is exact and has the same text on both backends.
    /// There is no `HAVING` and one key only. Ignores `order_by`/`limit`/`offset`/`preload`.
    pub async fn group_sum<K: crate::GroupKey<R>, T: crate::SummableField, W>(
        self,
        key: K,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Vec<(K::Key, Option<T::Sum>)>> {
        self.group_agg::<K, T::Sum>(AggFunc::Sum, key, field.name())
            .await
    }

    /// `AVG(value)` per group. See [`group_sum`](Self::group_sum) for the key, the order and the
    /// filters, and [`avg`](Self::avg) for the value.
    pub async fn group_avg<K: crate::GroupKey<R>, T: crate::SummableField, W>(
        self,
        key: K,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Vec<(K::Key, Option<T::Avg>)>> {
        self.group_agg::<K, T::Avg>(AggFunc::Avg, key, field.name())
            .await
    }

    /// `MIN(value)` per group. See [`group_sum`](Self::group_sum) for the key, the order and the
    /// filters, and [`min`](Self::min) for the value.
    pub async fn group_min<K: crate::GroupKey<R>, T: crate::MinMaxField, W>(
        self,
        key: K,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Vec<(K::Key, Option<T::Value>)>> {
        self.group_agg::<K, T::Value>(AggFunc::Min, key, field.name())
            .await
    }

    /// `MAX(value)` per group. See [`group_sum`](Self::group_sum) for the key, the order and the
    /// filters, and [`max`](Self::max) for the value.
    pub async fn group_max<K: crate::GroupKey<R>, T: crate::MinMaxField, W>(
        self,
        key: K,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Vec<(K::Key, Option<T::Value>)>> {
        self.group_agg::<K, T::Value>(AggFunc::Max, key, field.name())
            .await
    }

    pub(crate) async fn report_sum<K: crate::GroupKey<R>, T: crate::SummableField, W>(
        mut self,
        key: K,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Vec<crate::report::Group<K::Key, T::Sum>>> {
        let spec = std::mem::take(&mut self.spec);
        let Some(spec) = self.prepare(spec)? else {
            return Ok(Vec::new());
        };
        let (mut conn, _) = self.target.open().await?;
        let rows = crate::aggregate::execute_group_agg::<R>(
            &mut conn,
            &spec.filters,
            &key.group_spec(),
            K::Key::KIND,
            AggFunc::Sum,
            field.name(),
            T::Sum::KIND,
            true,
        )
        .await?;
        if rows.len() > crate::report::MAX_GROUPS {
            return Err(Error::bad_request(
                "too many report groups, narrow the filters",
            ));
        }
        rows.into_iter()
            .map(|(key, value, count)| {
                Ok(crate::report::Group {
                    key: K::Key::from_sql_scalar(&key)?,
                    count: count.ok_or_else(|| Error::internal("missing report count"))?,
                    total: Option::<T::Sum>::from_sql_scalar(&value)?,
                })
            })
            .collect()
    }

    /// Shared grouped-aggregate path (see [`group_sum`](Self::group_sum)).
    async fn group_agg<K: crate::GroupKey<R>, V: FromSqlScalar>(
        mut self,
        func: AggFunc,
        key: K,
        value_column: &str,
    ) -> Result<Vec<(K::Key, Option<V>)>> {
        let spec = std::mem::take(&mut self.spec);
        let Some(spec) = self.prepare(spec)? else {
            return Ok(Vec::new());
        };
        let key_spec = key.group_spec();
        let (mut conn, _) = self.target.open().await?;
        let rows = crate::aggregate::execute_group_agg::<R>(
            &mut conn,
            &spec.filters,
            &key_spec,
            <K::Key as FromSqlScalar>::KIND,
            func,
            value_column,
            <V as FromSqlScalar>::KIND,
            false,
        )
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for (key, value, _) in rows {
            out.push((
                K::Key::from_sql_scalar(&key)?,
                Option::<V>::from_sql_scalar(&value)?,
            ));
        }
        Ok(out)
    }

    /// Shared scalar-aggregate path: validate + constant-fold the spec, then render
    /// and run the parameterized aggregate SELECT. A constant-`false` filter answers
    /// `NULL` (→ `None`) without touching the database — the same value SQL would
    /// return for an aggregate over zero rows.
    async fn scalar_aggregate(
        mut self,
        func: AggFunc,
        column: &str,
        out: ScalarKind,
    ) -> Result<toasty::stmt::Value> {
        self.target.ensure_registered::<R>()?;
        self.ensure_seed_policy()?;
        let mut spec = std::mem::take(&mut self.spec);
        Self::scope_out_trashed(&mut spec);
        validate_spec::<R>(&spec)?;
        let Some(spec) = fold_filters(spec, self.target.sqlite())? else {
            return Ok(toasty::stmt::Value::Null);
        };
        let (mut conn, _) = self.target.open().await?;
        crate::aggregate::execute_scalar::<R>(&mut conn, &spec.filters, func, column, out).await
    }
}

/// The result of constant-folding one filter node: a constant, or a residual tree.
enum Folded {
    /// The node can never match (an empty `IN ()` somewhere).
    False,
    /// The node always matches (a `.none(…)` whose child filter can never match —
    /// no child matches an impossible filter, vacuously, for every parent).
    True,
    /// A residual tree with the constants folded out.
    Node(FilterNode),
}

/// Constant-fold the spec's filter trees. `Ok(None)` means the filters reduce to a
/// constant `false` — the query can't match any row.
///
/// The `false` source is an **empty `IN ()`** (SQL: false for every row); `true`
/// arises from `.none(impossible)` (vacuously true) and from an **empty
/// `NOT IN ()`** (`is_not_in([])` — the complement of the empty `IN ()`, so it matches
/// every row). Toasty 0.7's *planner* could not
/// execute a constant filter (it panicked during statement planning). Toasty 0.12 runs a
/// plain constant `false` (`tests/toasty_const_false.rs`), but rush still folds
/// constants away first, so every predicate (relation predicates too) behaves the same, by
/// plain boolean algebra: `false` erases itself from an `OR` and
/// sinks its `AND`; `true` erases itself from an `AND` and completes its `OR`; a
/// top-level `false` answers the query as match-nothing without a database
/// round-trip, a top-level `true` is simply no filter. Never an in-memory scan of
/// data. The one inexpressible corner — a constant *inside* a relation predicate's
/// child filter, which would need a constant subquery — is a loud `Err`, never a
/// silent misquery.
pub(crate) fn fold_filters(mut spec: QuerySpec, sqlite: bool) -> Result<Option<QuerySpec>> {
    let filters = std::mem::take(&mut spec.filters);
    let mut folded = Vec::with_capacity(filters.len());
    for node in filters {
        // Top-level filters are AND-combined: one constant-false sinks the query,
        // a constant-true contributes nothing.
        match fold_node(node)? {
            Folded::False => return Ok(None),
            Folded::True => {}
            Folded::Node(mut node) => {
                if sqlite {
                    lower_ilike_for_sqlite(&mut node);
                }
                folded.push(node);
            }
        }
    }
    spec.filters = folded;
    Ok(Some(spec))
}

/// Select the rows matching `filters` (AND-combined, soft-deleted rows hidden unless
/// `include_trashed`) on an executor that is not a pooled connection: the open transaction of
/// a policy check or an action's scoped reads. Same validation and folding as [`Query::all`].
pub(crate) async fn select_on<R: Resource>(
    exec: &mut dyn toasty::Executor,
    sqlite: bool,
    mut spec: QuerySpec,
) -> Result<Vec<R>> {
    Query::<R>::scope_out_trashed(&mut spec);
    validate_spec::<R>(&spec)?;
    let Some(spec) = fold_filters(spec, sqlite)? else {
        return Ok(Vec::new());
    };
    run_select::<R>(exec, sqlite, &spec).await
}

/// [`select_on`]'s count.
pub(crate) async fn count_on<R: Resource>(
    exec: &mut dyn toasty::Executor,
    sqlite: bool,
    mut spec: QuerySpec,
) -> Result<u64> {
    Query::<R>::scope_out_trashed(&mut spec);
    validate_spec::<R>(&spec)?;
    let Some(spec) = fold_filters(spec, sqlite)? else {
        return Ok(0);
    };
    run_count::<R>(exec, sqlite, &spec).await
}

/// Whether a SQLite query must run through the exact decimal SQL path: it compares or sorts a
/// `Decimal` column, which SQLite keeps as `TEXT` (see [`crate::decimal_text`]).
fn needs_exact_decimal<R: Resource>(spec: &QuerySpec, sorted: bool) -> bool {
    spec.filters.iter().any(R::rush_decimal_filter)
        || (sorted
            && spec
                .order
                .iter()
                .any(|(field, _)| is_numeric_field::<R>(field)))
}

/// Run a folded spec. On SQLite a query that compares or sorts a `Decimal` runs in two steps:
/// one raw `SELECT` of the keys of the matching rows (filtered, ordered and windowed by the
/// exact decimal expressions), then the rows by key through Toasty, put back in that order.
/// Everything else goes straight to Toasty.
pub(crate) async fn run_select<R: Resource>(
    exec: &mut dyn toasty::Executor,
    sqlite: bool,
    spec: &QuerySpec,
) -> Result<Vec<R>> {
    if !(sqlite && needs_exact_decimal::<R>(spec, true)) {
        return R::rush_query(exec, spec).await;
    }
    let [pk] = R::primary_key_fields() else {
        return Err(Error::internal(format!(
            "`{}` has no single key, so a `Decimal` query cannot load its rows",
            R::resource_schema().name
        )));
    };
    let order: Vec<(&str, bool)> = spec
        .order
        .iter()
        .map(|(field, dir)| (*field, *dir == SortDir::Desc))
        .collect();
    let keys =
        crate::aggregate::select_ids_on::<R>(exec, &spec.filters, &order, spec.limit, spec.offset)
            .await?;
    let any_id = |value: &Value| match value {
        Value::Int(i) => Some(AnyId::Int(*i)),
        Value::Uuid(u) => Some(AnyId::Uuid(*u)),
        _ => None,
    };
    let mut loaded: std::collections::HashMap<AnyId, R> =
        std::collections::HashMap::with_capacity(keys.len());
    // Step 2 checks again every top-level filter that Toasty can run (the owner scope, a
    // policy, soft delete, a parent): a row that left the scope between the two steps is
    // dropped, never returned. A filter that compares a `Decimal` stays with step 1 only,
    // because Toasty would compare text. The top-level filters are AND-combined, so a
    // subset of them only widens the match, and the key list narrows it again.
    let recheck: Vec<FilterNode> = spec
        .filters
        .iter()
        .filter(|node| !R::rush_decimal_filter(node))
        .cloned()
        .collect();
    // A chunk keeps the `IN` list far below SQLite's bound-variable limit.
    for chunk in keys.chunks(500) {
        let mut filters = recheck.clone();
        filters.push(FilterNode::InList {
            field: pk,
            values: chunk.to_vec(),
            not: false,
        });
        let by_key = QuerySpec {
            filters,
            order: Vec::new(),
            limit: None,
            offset: None,
            preload: spec.preload.clone(),
            include_trashed: true,
        };
        for row in R::rush_query(exec, &by_key).await? {
            if let Some(key) = row.rush_key() {
                loaded.insert(key.into(), row);
            }
        }
    }
    // A row deleted, or moved out of the scope, between the two steps is skipped.
    Ok(keys
        .iter()
        .filter_map(|key| any_id(key).and_then(|id| loaded.remove(&id)))
        .collect())
}

/// [`run_select`]'s count.
pub(crate) async fn run_count<R: Resource>(
    exec: &mut dyn toasty::Executor,
    sqlite: bool,
    spec: &QuerySpec,
) -> Result<u64> {
    if sqlite && needs_exact_decimal::<R>(spec, false) {
        return crate::aggregate::count_on::<R>(exec, &spec.filters).await;
    }
    R::rush_query_count(exec, spec).await
}

/// SQLite has no `ILIKE` (Toasty rejects it there): rewrite `ILike`/`ILikeEscaped` to
/// `Like`/`LikeEscaped` throughout the tree, relation predicates included. SQLite's
/// `LIKE` already folds ASCII case.
fn lower_ilike_for_sqlite(node: &mut FilterNode) {
    match node {
        FilterNode::Cmp(spec) => spec.op = spec.op.for_sqlite(),
        FilterNode::Any(children) | FilterNode::All(children) => {
            children.iter_mut().for_each(lower_ilike_for_sqlite)
        }
        FilterNode::Rel { node, .. } => lower_ilike_for_sqlite(node),
        _ => {}
    }
}

/// Fold one node (see [`fold_filters`]).
fn fold_node(node: FilterNode) -> Result<Folded> {
    Ok(match node {
        FilterNode::InList { values, not, .. } if values.is_empty() => {
            if not {
                Folded::True
            } else {
                Folded::False
            }
        }
        leaf @ (FilterNode::Parent(_)
        | FilterNode::Cmp(_)
        | FilterNode::Null { .. }
        | FilterNode::InList { .. }) => Folded::Node(leaf),
        FilterNode::Any(children) => {
            // OR: a `true` child completes the group; `false` children drop out;
            // all-false (or none left) is `false`.
            let mut folded = Vec::with_capacity(children.len());
            for child in children {
                match fold_node(child)? {
                    Folded::True => return Ok(Folded::True),
                    Folded::False => {}
                    Folded::Node(node) => folded.push(node),
                }
            }
            if folded.is_empty() {
                Folded::False
            } else {
                Folded::Node(FilterNode::Any(folded))
            }
        }
        FilterNode::All(children) => {
            // AND: a `false` child sinks the group; `true` children drop out;
            // all-true (or none left) is `true`.
            let mut folded = Vec::with_capacity(children.len());
            for child in children {
                match fold_node(child)? {
                    Folded::False => return Ok(Folded::False),
                    Folded::True => {}
                    Folded::Node(node) => folded.push(node),
                }
            }
            if folded.is_empty() {
                Folded::True
            } else {
                Folded::Node(FilterNode::All(folded))
            }
        }
        FilterNode::Rel {
            relation,
            mode,
            node,
        } => match fold_node(*node)? {
            // No child can match: `.any(…)` is false, `.none(…)` vacuously true.
            Folded::False => match mode {
                RelMode::Any => Folded::False,
                RelMode::None => Folded::True,
            },
            // Every child matches: `.any(true)` is "has at least one child at all"
            // and `.none(true)` "has no children at all" — neither is expressible
            // as a subquery whose filter is a constant (Toasty's planner cannot
            // execute one), so this is a loud error instead of a wrong answer. It
            // arises from a child filter that folds to "always true": an empty
            // `is_not_in([])`, or a nested `.none(…)` over an empty `is_in([])`.
            Folded::True => {
                return Err(Error::internal(format!(
                    "the child filter of the relation predicate on `{relation}` reduces to a \
                     constant \"always true\" (an empty `is_not_in([])`, or a nested \
                     `.none(…)` over an empty `is_in([])`) — a constant subquery filter \
                     cannot be executed; give the inner predicate a real condition, or \
                     restructure the query"
                )));
            }
            Folded::Node(child) => Folded::Node(FilterNode::Rel {
                relation,
                mode,
                node: Box::new(child),
            }),
        },
    })
}

/// Reject specs Toasty cannot express, with an actionable message.
fn validate_spec<R: Resource>(spec: &QuerySpec) -> Result<()> {
    if spec
        .limit
        .into_iter()
        .chain(spec.offset)
        .any(|n| i64::try_from(n).is_err())
    {
        return Err(Error::bad_request(
            "query window exceeds the database range",
        ));
    }
    if spec.offset.is_some() && spec.limit.is_none() {
        return Err(Error::internal(format!(
            "query on `{}` sets `.offset(..)` without `.limit(..)` — Toasty cannot express \
             OFFSET without LIMIT; add `.limit(n)` (use a large limit for \"the rest\")",
            R::resource_schema().name
        )));
    }
    for node in &spec.filters {
        validate_node::<R>(node)?;
    }
    Ok(())
}

/// Reject empty `Any`/`All` combinators: an empty `OR` has no defined row set, so
/// `any_of([])` is a loud error rather than a silent match-all or match-none.
fn validate_node<R: Resource>(node: &FilterNode) -> Result<()> {
    match node {
        FilterNode::Parent(_)
        | FilterNode::Cmp(_)
        | FilterNode::Null { .. }
        | FilterNode::InList { .. } => Ok(()),
        FilterNode::Rel { node, .. } => validate_node::<R>(node),
        FilterNode::Any(children) | FilterNode::All(children) => {
            if children.is_empty() {
                let which = if matches!(node, FilterNode::Any(_)) {
                    "any_of"
                } else {
                    "all_of"
                };
                return Err(Error::internal(format!(
                    "query on `{}` has an empty `{which}([])` — an empty combinator has no \
                     defined rows; build the list before combining, or express \"match \
                     nothing\" explicitly (e.g. `.is_in([])`, which matches no rows)",
                    R::resource_schema().name
                )));
            }
            children.iter().try_for_each(validate_node::<R>)
        }
    }
}

/// The most values of one `filter[field][in]=a,b,c`.
pub const MAX_FILTER_IN: usize = 100;

const FILTER_OPERATOR_HELP: &str = "`ne`, `in`, and on number, decimal and date-time fields \
     `gt`, `ge`, `lt`, `le`, and on text fields `contains`";

/// Whether `ty` has an order a client can range over (`gt`/`ge`/`lt`/`le`).
fn is_ordered(ty: FieldType) -> bool {
    matches!(
        ty,
        FieldType::Integer
            | FieldType::Float
            | FieldType::Numeric
            | FieldType::Decimal
            | FieldType::DateTime
    )
}

/// The `filter[field][op]` operators a client may use on a field of type `ty`, besides the
/// bare `filter[field]` (equals). The JSON API and the MCP list tool document these.
pub fn filter_operators(ty: FieldType) -> &'static [&'static str] {
    if is_ordered(ty) {
        &["ne", "in", "gt", "ge", "lt", "le"]
    } else if ty == FieldType::Text {
        &["ne", "in", "contains"]
    } else {
        &["ne", "in"]
    }
}

/// A client's `list` request (`page`/`per_page`/`sort`/`filter[field]` params) parsed and
/// validated against `R::resource_schema()` — the one parser behind the JSON `GET {base}`
/// and the MCP `{resource}_list` tool, so both edges accept, reject and order alike. The
/// point past which nothing client-supplied (a field name, an operator, a value) reaches
/// the database un-checked.
///
/// - `page` / `per_page` — 1-based page number / page size (`per_page` defaults to the
///   caller's default and is silently capped at the caller's maximum rather than rejected,
///   so a client asking for "everything" gets the largest page instead of an error).
/// - `sort=field` (ascending) or `sort=-field` (descending) — at most one field. The
///   primary key breaks ties on its own (see [`Query::paginate`]).
/// - `filter[field][contains]=value` — on a text field, a case-insensitive substring match
///   (`ILIKE '%value%'` with `\`, `%` and `_` in `value` escaped; ASCII-only case folding on
///   SQLite). A non-text field is a `400`.
/// - `filter[field]=value` — exact-match, repeatable; multiple filters AND-combine. The
///   value is cast to the field's declared [`FieldType`] (an unparseable value or an unknown
///   field is a `400` naming the problem, never a raw ORM error). A date-time column takes
///   `2026-07-04T12:00`, a date or epoch seconds; a `#[rush(decimal)]` column takes major
///   units (`12.34`); an exact `Decimal` column takes decimal text.
/// - `filter[field][op]=value` — `ne` (not equal) on any field. `gt`, `ge`, `lt` and `le` on a
///   number, decimal or date-time field (a range is two of them: `filter[price][ge]=5` and
///   `filter[price][lt]=10`). `in` takes up to [`MAX_FILTER_IN`] comma-separated values. A
///   value that does not fit the field type, or an operator the type lacks, is a `400`.
///   [`filter_operators`] lists them for a type.
///
/// Only [`queryable_fields`](crate::ResourceSchema::queryable_fields) can be named, so a
/// `#[rush(private)]` column is unreachable even through ordering.
#[derive(Debug)]
pub struct ListQuery {
    /// 1-based page number.
    pub page: usize,
    /// Page size, already capped.
    pub per_page: usize,
    /// The requested sort, if any.
    pub order: Option<(&'static str, SortDir)>,
    /// The validated filters: equals, `ne`, `in`, ranges and `contains`.
    pub filters: Vec<FilterNode>,
}

impl ListQuery {
    /// Parse `params` for `R`, **trusted**: every queryable column can be named. See the type
    /// docs for the accepted keys. An edge that serves a client calls
    /// [`parse_as`](Self::parse_as) instead, so a column that the viewer may not read
    /// (`#[rush(read_if = ..)]`) cannot be filtered or sorted on.
    pub fn parse<R: Resource>(
        params: &std::collections::BTreeMap<String, String>,
        default_per_page: usize,
        max_per_page: usize,
    ) -> Result<Self> {
        Self::parse_as::<R>(
            params,
            &onrush_core::Actor::System,
            default_per_page,
            max_per_page,
        )
    }

    /// [`parse`](Self::parse) for the client `viewer`. A column that the viewer may not read
    /// (`#[rush(read_if = ..)]`) is **unknown**: naming it in `sort` or `filter[..]` is the same
    /// `400` as a column that does not exist, and the list of known fields leaves it out. So a
    /// client cannot learn the value by probing (`filter[supplier_note][contains]=x`).
    pub fn parse_as<R: Resource>(
        params: &std::collections::BTreeMap<String, String>,
        viewer: &onrush_core::Actor,
        default_per_page: usize,
        max_per_page: usize,
    ) -> Result<Self> {
        Self::parse_columns_as::<R>(params, viewer, default_per_page, max_per_page, None)
    }

    /// Parse a list restricted to an app-defined set of columns. A caller
    /// cannot probe an omitted field by filtering or sorting on it.
    pub fn parse_columns_as<R: Resource>(
        params: &std::collections::BTreeMap<String, String>,
        viewer: &onrush_core::Actor,
        default_per_page: usize,
        max_per_page: usize,
        columns: Option<&[&str]>,
    ) -> Result<Self> {
        let schema = R::resource_schema();
        let queryable = || {
            schema.queryable_fields.iter().filter(|f| {
                columns.is_none_or(|names| names.contains(&f.name))
                    && schema.can_read(f.name, viewer)
            })
        };
        let find = |name: &str| {
            queryable().find(|f| f.name == name).ok_or_else(|| {
                let known = queryable().map(|f| f.name).collect::<Vec<_>>().join(", ");
                Error::bad_request(format!(
                    "`{name}` is not a sortable/filterable field on `{}` (known fields: {known})",
                    schema.name
                ))
            })
        };

        let page = match params.get("page") {
            Some(s) => s
                .trim()
                .parse::<usize>()
                .map_err(|_| {
                    Error::bad_request(format!("`page` must be a positive integer, got {s:?}"))
                })?
                .max(1),
            None => 1,
        };
        let per_page = match params.get("per_page") {
            Some(s) => s
                .trim()
                .parse::<usize>()
                .map_err(|_| {
                    Error::bad_request(format!("`per_page` must be a positive integer, got {s:?}"))
                })?
                .clamp(1, max_per_page),
            None => default_per_page,
        };

        let order = match params.get("sort") {
            Some(raw) => {
                let (desc, name) = match raw.strip_prefix('-') {
                    Some(rest) => (true, rest),
                    None => (false, raw.as_str()),
                };
                let field = find(name)?;
                Some((field.name, if desc { SortDir::Desc } else { SortDir::Asc }))
            }
            None => None,
        };

        let mut filters = Vec::new();
        for (key, raw_value) in params {
            let Some(inner) = key
                .strip_prefix("filter[")
                .and_then(|s| s.strip_suffix(']'))
            else {
                continue;
            };
            // `filter[field]` (exact match) or `filter[field][op]`.
            let (name, op) = match inner.split_once("][") {
                Some((name, op)) => (name, Some(op)),
                None => (inner, None),
            };
            let field = find(name)?;
            let ty = field.field_type;
            let cast = |text: &str, label: &str| {
                let value = crate::value::cast_scalar(ty, text)
                    .map_err(|msg| Error::bad_request(format!("{label} {msg} (got {text:?})")))?;
                // A float filter that is not finite compares nothing useful.
                if matches!(value, Value::Float(f) if !f.is_finite()) {
                    return Err(Error::bad_request(format!(
                        "{label} must be a finite number (got {text:?})"
                    )));
                }
                Ok::<Value, Error>(value)
            };
            match op {
                None => {
                    filters.push(FilterNode::Cmp(FilterSpec {
                        field: field.name,
                        op: FilterOp::Eq,
                        value: cast(raw_value, &format!("filter[{name}]"))?,
                    }));
                }
                Some("contains") => {
                    if field.field_type != FieldType::Text {
                        return Err(Error::bad_request(format!(
                            "filter[{name}][contains] needs a text field, but `{name}` is not one"
                        )));
                    }
                    filters.push(FilterNode::Cmp(FilterSpec {
                        field: field.name,
                        op: FilterOp::ILikeEscaped,
                        value: Value::Text(format!("%{}%", escape_like(raw_value))),
                    }));
                }
                Some(op @ ("gt" | "ge" | "lt" | "le")) => {
                    if !is_ordered(ty) {
                        return Err(Error::bad_request(format!(
                            "filter[{name}][{op}] needs a number, decimal or date-time field, \
                             but `{name}` is not one"
                        )));
                    }
                    filters.push(FilterNode::Cmp(FilterSpec {
                        field: field.name,
                        op: match op {
                            "gt" => FilterOp::Gt,
                            "ge" => FilterOp::Ge,
                            "lt" => FilterOp::Lt,
                            _ => FilterOp::Le,
                        },
                        value: cast(raw_value, &format!("filter[{name}][{op}]"))?,
                    }));
                }
                Some("ne") => {
                    filters.push(FilterNode::Cmp(FilterSpec {
                        field: field.name,
                        op: FilterOp::Ne,
                        value: cast(raw_value, &format!("filter[{name}][ne]"))?,
                    }));
                }
                Some("in") => {
                    let label = format!("filter[{name}][in]");
                    let items: Vec<&str> = raw_value.split(',').collect();
                    if items.len() > MAX_FILTER_IN {
                        return Err(Error::bad_request(format!(
                            "{label} takes at most {MAX_FILTER_IN} values, got {}",
                            items.len()
                        )));
                    }
                    let values = items
                        .into_iter()
                        .map(|item| cast(item, &label))
                        .collect::<Result<Vec<_>>>()?;
                    filters.push(FilterNode::InList {
                        field: field.name,
                        values,
                        not: false,
                    });
                }
                Some(other) => {
                    return Err(Error::bad_request(format!(
                        "filter[{name}][{other}] is not a supported operator \
                         (supported: {})",
                        FILTER_OPERATOR_HELP
                    )));
                }
            }
        }

        Ok(Self {
            page,
            per_page,
            order,
            filters,
        })
    }

    /// Apply the filters and the sort to `query` (the window is applied by
    /// [`Query::paginate`] with [`page`](Self::page) / [`per_page`](Self::per_page)).
    pub fn apply<'a, R: Resource>(&self, mut query: Query<'a, R>) -> Query<'a, R> {
        for filter in &self.filters {
            query = query.filter_dyn(filter.clone());
        }
        if let Some((field, dir)) = self.order {
            query = query.order_by_dyn(field, dir);
        }
        query
    }
}

const REFUSED_ACTOR_PRELOAD: &str = "an actor-scoped query (`ActorRepo::query`) cannot preload a \
     relation whose target is actor-aware, eagerly loads an actor-aware model, or is a plain \
     (non-`Resource`) model onrush cannot inspect: the preloaded rows are not owner-scoped and could belong to another owner. Fetch the related rows \
     through `ActorRepo` instead";

const REFUSED_ACTOR_REL_FILTER: &str = "an actor-scoped query (`ActorRepo::query`) cannot use a \
     relation predicate (`any`/`none`) over an actor-aware child model: the child filter is not \
     owner-scoped, so it would match (and reveal) another owner's rows";

/// Whether a filter tree contains any relation predicate.
fn node_has_rel(node: &FilterNode) -> bool {
    match node {
        FilterNode::Rel { .. } => true,
        FilterNode::Any(children) | FilterNode::All(children) => children.iter().any(node_has_rel),
        _ => false,
    }
}

/// Error for a filter/order naming a column the model doesn't have. Unreachable
/// through the derived [`FieldRef`](crate::FieldRef) consts; reachable only via a
/// hand-built `FieldRef::new("typo")`.
pub fn unknown_field<R: Resource>(field: &str) -> Error {
    Error::internal(format!(
        "`{}` has no queryable column `{field}` — use the field handles generated by \
         #[derive(Resource)] (e.g. `{}::{}`)",
        R::resource_schema().name,
        R::resource_schema().name,
        field.to_uppercase(),
    ))
}

/// Error for a `preload` naming a relation the model doesn't declare. Unreachable
/// through the derived [`RelationRef`](crate::RelationRef) consts; reachable only via
/// a hand-built `RelationRef::new("typo")`.
pub fn unknown_relation<R: Resource>(relation: &str) -> Error {
    Error::internal(format!(
        "`{}` has no relation `{relation}` to preload — use the relation handles \
         generated by #[derive(Resource)] (e.g. `{}::{}`), declared with Toasty's \
         #[belongs_to]/#[has_many]/#[has_one] attributes",
        R::resource_schema().name,
        R::resource_schema().name,
        relation.to_uppercase(),
    ))
}

/// Error for an `is_null`/`is_not_null` filter on a column that isn't nullable.
/// Unreachable through the typed [`FieldRef`](crate::FieldRef) ops (they exist only on
/// `Option`-typed handles); reachable via a hand-built `FieldRef` or a type alias the
/// derive couldn't see through.
pub fn not_nullable<R: Resource>(field: &str) -> Error {
    Error::internal(format!(
        "`{}.{field}` is not a nullable column, so IS NULL / IS NOT NULL cannot apply — \
         if the field's type is an alias of `Option<…>`, write it as `Option<…>` so the \
         derive can see it",
        R::resource_schema().name,
    ))
}

/// Error returned by the default `rush_query`/`rush_query_count`/`rush_filter_expr`
/// bridges — i.e. for a resource whose `impl Resource` is hand-written and therefore
/// overrode none of them. There is intentionally no in-memory fallback (that would be a
/// silent table scan).
pub fn query_unsupported<R: Resource>() -> Error {
    Error::internal(format!(
        "`{}` provides no query bridge, so `repo.query()` cannot run — the bridge is \
         generated by #[derive(Resource)] from the model's fields. Either declare the \
         model with #[derive(Resource)] or drop to Toasty's typed query API via \
         `repo.db()`",
        R::resource_schema().name
    ))
}

/// Error for a relation predicate (`.any()`/`.none()`) naming a relation that isn't a
/// declared `#[has_many]` of the model. Unreachable through the derived
/// [`RelationRef`](crate::RelationRef) consts (only collection handles carry the
/// predicate methods); reachable via a hand-built `RelationRef::new("typo")` or a
/// hand-built spec.
pub fn relation_predicate_unsupported<R: Resource>(relation: &str) -> Error {
    Error::internal(format!(
        "`{}` has no #[has_many] relation `{relation}` to quantify with `.any()`/`.none()` — \
         relation predicates are supported on the `has_many` handles generated by \
         #[derive(Resource)] (e.g. `{}::{}`); for the `belongs_to` side, filter on the FK \
         column instead",
        R::resource_schema().name,
        R::resource_schema().name,
        relation.to_uppercase(),
    ))
}

/// Resolve the `IS NOT NULL` guards a `.none(…)` predicate needs over a **nullable**
/// foreign key. Called by the generated `rush_filter_expr` bridge for
/// [`RelMode::None`]; resolves the `has_many` pair's FK fields from Toasty's runtime
/// schema (the single source of truth for the linkage — no name guessing).
///
/// Why: toasty 0.8 lowered `.none(f)` to `pk NOT IN (SELECT fk FROM child WHERE f)`, and
/// SQL's `NOT IN` returns `NULL` (never true) as soon as the subquery yields one
/// `NULL`, so a single *orphaned* child matching `f` silently emptied the whole result.
/// toasty 0.11 and 0.12 no longer lower it that way and does not need the guard (the unguarded form
/// matches again, pinned in `toasty_uuid_key_cases.rs`). The guard stays: it is correct
/// under both semantics, costs one predicate, and states the intent. Orphans belong to no
/// parent, so excluding them (`fk IS NOT NULL`) is the correct semantics. Non-nullable FKs
/// need (and get) no guard.
pub fn nullable_fk_guards<P, C>(
    app: &toasty::schema::app::Schema,
    relation: &'static str,
) -> Result<Vec<Expr<bool>>>
where
    P: Resource + toasty::schema::Model,
    C: toasty::schema::Model,
{
    use toasty::schema::app::FieldTy;

    let root = app.model(P::id()).as_root_unwrap();
    let field = root
        .field_by_name(relation)
        .ok_or_else(|| unknown_relation::<P>(relation))?;
    let FieldTy::Has(has) = &field.ty else {
        return Err(relation_predicate_unsupported::<P>(relation));
    };
    let pair = app.field(has.pair_id);
    let FieldTy::BelongsTo(belongs_to) = &pair.ty else {
        // The schema names a pair that isn't the owning side — broken linkage is a
        // bug in the declaration, not something to paper over.
        return Err(Error::internal(format!(
            "the `has_many` pair of `{}.{relation}` is not a belongs_to field — cannot \
             resolve the FK for a `.none(…)` predicate",
            P::resource_schema().name,
        )));
    };
    let mut guards = Vec::new();
    for fk_field in &belongs_to.foreign_key.fields {
        let source = app.field(fk_field.source);
        if source.nullable {
            // The type parameters of a Path are compile-time markers only — the
            // untyped path (model id + field index) is what renders. `is_some()`
            // emits `fk IS NOT NULL` regardless of the claimed inner type.
            let path = C::path_field::<Option<i64>>(fk_field.source.index);
            guards.push(path.is_some());
        }
    }
    Ok(guards)
}

// --- helpers the generated bridges call --------------------------------------------

use crate::value::FromValue;
use toasty::schema::Field as ToastyField;
use toasty::stmt::{Expr, IntoExpr, Path};

fn filter_value_err<E: std::fmt::Display>(model: &str, field: &str) -> impl FnOnce(E) -> Error {
    move |e| {
        Error::internal(format!(
            "query filter value for `{model}.{field}` does not fit the column type: {e}"
        ))
    }
}

/// Whether `field` of `R` is an exact `Decimal` column, `private` and `skip` ones included.
fn is_numeric_field<R: Resource>(field: &str) -> bool {
    R::rush_decimal_columns().contains(&field)
}

/// The names in `names` whose field in `model` is a `Decimal` (or `Option<Decimal>`). Backs
/// the generated `Resource::rush_decimal_columns`. Not public API.
#[doc(hidden)]
pub fn decimal_columns_of(
    model: &toasty::schema::app::Model,
    names: &[&'static str],
) -> Vec<&'static str> {
    let Some(root) = model.as_root() else {
        return Vec::new();
    };
    names
        .iter()
        .copied()
        .filter(|name| {
            root.fields.iter().any(|f| {
                f.name.app.as_deref() == Some(*name)
                    && f.ty
                        .as_primitive()
                        .is_some_and(|p| matches!(p.ty, toasty::stmt::Type::Decimal))
            })
        })
        .collect()
}

/// Whether a filter tree compares a `Decimal` column of `R` (`IS NULL` does not). Behind the
/// generated `Resource::rush_decimal_filter`. `rel` asks a relation predicate's child model
/// about the child tree.
pub fn filter_compares_decimal<R: Resource>(
    node: &FilterNode,
    rel: &dyn Fn(&str, &FilterNode) -> bool,
) -> bool {
    match node {
        FilterNode::Parent(scope) => scope.decimal,
        FilterNode::Cmp(spec) => is_numeric_field::<R>(spec.field),
        FilterNode::InList { field, .. } => is_numeric_field::<R>(field),
        FilterNode::Null { .. } => false,
        FilterNode::Rel { relation, node, .. } => rel(relation, node),
        FilterNode::Any(children) | FilterNode::All(children) => children
            .iter()
            .any(|c| filter_compares_decimal::<R>(c, rel)),
    }
}

/// Build the Toasty filter expression for one comparison on a non-text column.
/// Called by the generated `rush_query` bridge; `like` on such a column is an explicit
/// error (it is also already a compile error through the typed [`FieldRef`] ops).
///
/// [`FieldRef`]: crate::FieldRef
pub fn cmp_filter_expr<M, U>(
    path: Path<M, U>,
    op: FilterOp,
    value: &Value,
    field: &'static str,
    model: &'static str,
) -> Result<Expr<bool>>
where
    U: FromValue + IntoExpr<U>,
{
    let v = U::from_value(value).map_err(filter_value_err(model, field))?;
    Ok(match op {
        FilterOp::Eq => path.eq(v),
        FilterOp::Ne => path.ne(v),
        FilterOp::Gt => path.gt(v),
        FilterOp::Ge => path.ge(v),
        FilterOp::Lt => path.lt(v),
        FilterOp::Le => path.le(v),
        FilterOp::Like | FilterOp::ILike | FilterOp::LikeEscaped | FilterOp::ILikeEscaped => {
            return Err(Error::internal(format!(
                "`{op:?}` is not supported on `{model}.{field}` — it is not a text column \
                 (if the field's type is an alias of String, write the type as `String` \
                 so the derive can see it)"
            )));
        }
    })
}

/// Build the Toasty filter expression for one comparison on a text column
/// (`String` / `Option<String>`), which additionally supports `LIKE`.
pub fn text_filter_expr<M, U>(
    path: Path<M, U>,
    op: FilterOp,
    value: &Value,
    field: &'static str,
    model: &'static str,
) -> Result<Expr<bool>>
where
    U: FromValue + IntoExpr<U> + ToastyField<Inner = String>,
{
    match op {
        FilterOp::Like => {
            let pattern = String::from_value(value).map_err(filter_value_err(model, field))?;
            Ok(path.like(pattern))
        }
        FilterOp::ILike => {
            let pattern = String::from_value(value).map_err(filter_value_err(model, field))?;
            Ok(path.ilike(pattern))
        }
        FilterOp::LikeEscaped => {
            let pattern = String::from_value(value).map_err(filter_value_err(model, field))?;
            Ok(path.like_with_escape(pattern, '\\'))
        }
        FilterOp::ILikeEscaped => {
            let pattern = String::from_value(value).map_err(filter_value_err(model, field))?;
            Ok(path.ilike_with_escape(pattern, '\\'))
        }
        other => cmp_filter_expr(path, other, value, field, model),
    }
}

/// Build the Toasty `IN (…)` expression for one column. Called by the generated
/// `rush_query` bridge; each candidate value is converted to the column's Rust type
/// (a mismatch is a loud internal error, not a silent non-match).
///
/// An **empty** list never reaches this helper through [`Query`] — the builder
/// constant-folds it to match-nothing first (Toasty 0.7's planner could not execute a
/// constant-`false` filter; 0.12 can, and the fold stays for one behaviour everywhere). A hand-built spec that smuggles one in gets an explicit
/// error here rather than a planner panic.
pub fn in_filter_expr<M, U>(
    path: Path<M, U>,
    values: &[Value],
    field: &'static str,
    model: &'static str,
) -> Result<Expr<bool>>
where
    U: FromValue + IntoExpr<U>,
{
    if values.is_empty() {
        return Err(Error::internal(format!(
            "an empty IN () reached the `{model}` query bridge for `{field}` — \
             `Query` folds empty `is_in` lists to match-nothing before execution; \
             hand-built QuerySpecs must do the same"
        )));
    }
    let mut items: Vec<U> = Vec::with_capacity(values.len());
    for value in values {
        items.push(U::from_value(value).map_err(filter_value_err(model, field))?);
    }
    Ok(path.in_list(items))
}

#[cfg(test)]
mod escape_like_tests {
    use super::escape_like;

    #[test]
    fn escapes_backslash_percent_and_underscore() {
        assert_eq!(escape_like("plain"), "plain");
        assert_eq!(escape_like("50%"), "50\\%");
        assert_eq!(escape_like("a_b"), "a\\_b");
        assert_eq!(escape_like("a\\b"), "a\\\\b");
        assert_eq!(escape_like("\\%_"), "\\\\\\%\\_");
        assert_eq!(escape_like("żółw"), "żółw");
        assert_eq!(escape_like(""), "");
    }
}
