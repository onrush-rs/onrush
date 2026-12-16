//! Declared policies (`#[policy(..)]` inside `#[onrush::actions]`): authorization in the data
//! layer, decided once for every edge.
//!
//! A resource declares, per operation, who may do it:
//!
//! * `#[policy(read)] fn(&Actor) -> Filter<R>` scopes **every** actor-scoped read (list, count,
//!   fetch, find_by, query, aggregates, the record an update/destroy/action loads). It is pushed
//!   to SQL and ANDed in where no builder method can drop it; a hidden row is a `404`.
//! * `#[policy(update | destroy | action = x | create)]` is by default the same
//!   `fn(&Actor) -> Filter<R>` shape, checked **inside the write's transaction** against the row
//!   already locked (the pre-image; for `create`, the inserted row, rolled back on a miss), so a
//!   concurrent change cannot slip between the check and the write.
//! * The escape hatch for a record-level rule is `fn(&Actor, &R) -> Access`. On a
//!   `#[rush(parent)]` child it may take the parent row as a third argument,
//!   `fn(&Actor, &R, &Parent) -> Access`: the engine locks the parent in the transaction of
//!   the write (ADR 0046).
//!
//! Precedence, per operation: a declared `#[policy]` **replaces** the owner default, which in
//! turn is what a `#[rush(actor)]` resource gets without one. The edge
//! `onrush_web::authz::Policy` stays a coarse gate in front of all of it.

use onrush_core::error::MessageKey;
use onrush_core::{Action, Actor, Error, Result};

use crate::query::{Filter, FilterNode, FilterOp, FilterSpec, QuerySpec};
use crate::resource::Resource;

/// A record-level decision, the return type of a `fn(&Actor, &R) -> Access` policy.
///
/// ```
/// use onrush_orm::Access;
/// assert!(Access::allow().is_allowed());
/// assert!(!Access::deny().is_allowed());
/// assert!(!Access::deny_with("the order is closed").is_allowed());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "an `Access` decides nothing until a policy returns it"]
pub struct Access(AccessKind);

#[derive(Debug, Clone, PartialEq, Eq)]
enum AccessKind {
    Allow,
    /// A `403`, with the client-safe reason when one was given.
    Deny(Option<String>),
    /// A `403` with a translatable reason.
    DenyKey(MessageKey),
    DenyAsNotFound,
}

impl Access {
    /// Permit the operation.
    pub const fn allow() -> Self {
        Access(AccessKind::Allow)
    }

    /// Refuse it with `403`. Use it for a record the actor can already see: telling them they
    /// may not edit it leaks nothing.
    pub const fn deny() -> Self {
        Access(AccessKind::Deny(None))
    }

    /// Refuse it with `403` and tell the client why. `reason` is **public**: it reaches the
    /// browser (an error flash), the JSON `error` text, the MCP tool error and the
    /// [`Error::Forbidden`] message. Write it for the end user and keep secrets out of it.
    /// A filter policy (`fn(&Actor) -> Filter<_>`) cannot carry a reason: only this
    /// `fn(&Actor, &R) -> Access` shape can.
    ///
    /// ```
    /// use onrush_orm::Access;
    /// let refusal = Access::deny_with("A closed order cannot change.");
    /// assert!(!refusal.is_allowed());
    /// ```
    pub fn deny_with(reason: impl std::fmt::Display) -> Self {
        Access(AccessKind::Deny(Some(reason.to_string())))
    }

    /// [`deny_with`](Access::deny_with) with a translatable reason. `message` holds the catalogue
    /// key, the English default and the arguments (see [`MessageKey`]). The derived pages and
    /// the admin resolve the key in the locale of the request and flash the translation. JSON
    /// and MCP print the English default, with the same `403` and the same `code`. A locale
    /// whose catalogue lacks the key prints the default.
    ///
    /// ```
    /// use onrush_orm::{Access, MessageKey};
    /// let refusal = Access::deny_with_key(MessageKey::new(
    ///     "orders-refund-manager-only",
    ///     "Only a manager can refund an order.",
    /// ));
    /// assert!(!refusal.is_allowed());
    /// ```
    pub fn deny_with_key(message: MessageKey) -> Self {
        Access(AccessKind::DenyKey(message))
    }

    /// Refuse it as if the record did not exist (`404`), for a record whose existence the
    /// actor must not learn from the refusal.
    pub const fn deny_as_not_found() -> Self {
        Access(AccessKind::DenyAsNotFound)
    }

    /// Permit the operation when `allowed`, else refuse it with `403` (a bare
    /// [`deny`](Access::deny)). It reads better than `if .. { allow() } else { deny() }`.
    pub const fn allow_if(allowed: bool) -> Self {
        if allowed {
            Access::allow()
        } else {
            Access::deny()
        }
    }

    /// Permit the operation when `allowed`, else refuse it with `403` and the public `reason`
    /// (see [`deny_with`](Access::deny_with)). It is the one-line form of
    /// `if .. { allow() } else { deny_with(..) }`.
    pub fn require(allowed: bool, reason: impl std::fmt::Display) -> Self {
        if allowed {
            Access::allow()
        } else {
            Access::deny_with(reason)
        }
    }

    /// [`require`](Access::require) with a translatable reason: permit the operation when
    /// `allowed`, else refuse it with `403` and `message` (see
    /// [`deny_with_key`](Access::deny_with_key) and [`MessageKey`]).
    ///
    /// ```
    /// use onrush_orm::{Access, MessageKey};
    /// let is_manager = false;
    /// let access = Access::require_key(
    ///     is_manager,
    ///     MessageKey::new("orders-refund-manager-only", "Only a manager can refund an order."),
    /// );
    /// assert!(!access.is_allowed());
    /// assert!(Access::require_key(true, MessageKey::new("k", "No.")).is_allowed());
    /// ```
    pub fn require_key(allowed: bool, message: MessageKey) -> Self {
        if allowed {
            Access::allow()
        } else {
            Access::deny_with_key(message)
        }
    }

    /// Permit the operation when `actor` is the user `owner`: "the actor owns this row".
    /// Pass the owner column of the row, for example `Access::owner(actor, order.cashier_id)`.
    /// Anything else is a bare [`deny`](Access::deny), also an owner id of the other kind.
    /// Chain a role check with `||` and the plain constructors:
    ///
    /// ```
    /// use onrush_orm::{Access, Actor};
    /// let owner = 7_i64;
    /// assert!(Access::owner(&Actor::user(7), owner).is_allowed());
    /// assert!(!Access::owner(&Actor::user(8), owner).is_allowed());
    /// assert!(!Access::owner(&Actor::Anonymous, owner).is_allowed());
    /// ```
    pub fn owner(actor: &onrush_core::Actor, owner: impl Into<onrush_core::AnyId>) -> Self {
        Access::allow_if(actor.is(owner))
    }

    /// Whether this permits the operation.
    pub const fn is_allowed(&self) -> bool {
        matches!(self.0, AccessKind::Allow)
    }
}

impl From<bool> for Access {
    /// `true` is [`allow`](Access::allow), `false` is [`deny`](Access::deny).
    fn from(allowed: bool) -> Self {
        if allowed {
            Access::allow()
        } else {
            Access::deny()
        }
    }
}

/// The `403` of a refusal: the policy's public reason, else the bare "not permitted".
fn deny_error(reason: Option<String>) -> Error {
    Error::forbidden(
        reason
            .as_deref()
            .unwrap_or(onrush_core::error::NOT_PERMITTED),
    )
}

/// How a write operation is decided: a SQL filter checked against the row inside the write's
/// transaction, or a per-record function. Not public API: `#[onrush::actions]` builds it.
#[doc(hidden)]
pub enum WriteRule<R> {
    /// `fn(&Actor) -> Filter<R>`.
    Filter(fn(&Actor) -> Filter<R>),
    /// `fn(&Actor, &R) -> Access`.
    Access(fn(&Actor, &R) -> Access),
    /// `fn(&Actor, &R, &Parent) -> Access` on a `#[rush(parent)]` child: the parent row is
    /// locked in the write's transaction and passed in (ADR 0046).
    Parented(ParentedRule<R>),
}

/// The boxed future that a [`ParentedRule`] loader returns.
#[doc(hidden)]
pub type RuleFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>>;

/// A parent row, type-erased.
#[doc(hidden)]
pub type ParentRow = Box<dyn std::any::Any + Send + Sync>;

/// A parent-aware rule, `fn(&Actor, &R, &Parent) -> Access`, with the typed loaders that
/// `#[onrush::actions]` builds for the parent model. Not public API.
#[doc(hidden)]
pub struct ParentedRule<R> {
    /// The type of the parent model the rule names.
    pub parent_type: fn() -> std::any::TypeId,
    /// The user's rule, with the parent row downcast to its type.
    pub decide: fn(&Actor, &R, &(dyn std::any::Any + Send + Sync)) -> Access,
    /// Read the parent row with this key on the executor (`None` when it does not exist).
    pub load: for<'a> fn(
        &'a mut dyn toasty::Executor,
        bool,
        &'a crate::value::Value,
    ) -> RuleFuture<'a, Option<ParentRow>>,
    /// Lock the parent row with this key (`FOR UPDATE` on PostgreSQL).
    pub lock: for<'a, 't> fn(
        &'a mut crate::tx::TxRepo<'t>,
        &'a crate::value::Value,
    ) -> RuleFuture<'a, ()>,
}

impl<R> Clone for ParentedRule<R> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R> Copy for ParentedRule<R> {}

impl<R> ParentedRule<R> {
    /// The rule for parent model `P`, deciding with `decide`.
    pub const fn new<P: Resource>(
        decide: fn(&Actor, &R, &(dyn std::any::Any + Send + Sync)) -> Access,
    ) -> Self {
        ParentedRule {
            parent_type: std::any::TypeId::of::<P>,
            decide,
            load: load_parent_for_rule::<P>,
            lock: lock_parent_for_rule::<P>,
        }
    }
}

/// The parent key as the id of `P`.
pub(crate) fn parent_key<P: Resource>(key: &crate::value::Value) -> Result<P::Id> {
    use crate::value::Value;
    let raw = match key {
        Value::Uuid(u) => u.to_string(),
        Value::Int(i) => i.to_string(),
        _ => {
            return Err(Error::internal(
                "a parent-aware policy needs a row with a readable parent key",
            ));
        }
    };
    raw.parse::<P::Id>().map_err(|_| {
        Error::internal(format!(
            "the parent key of a child is not a key of `{}`",
            P::resource_schema().name
        ))
    })
}

#[doc(hidden)]
pub fn load_parent_for_rule<'a, P: Resource>(
    exec: &'a mut dyn toasty::Executor,
    sqlite: bool,
    key: &'a crate::value::Value,
) -> RuleFuture<'a, Option<ParentRow>> {
    Box::pin(async move {
        let id = parent_key::<P>(key)?;
        let found =
            crate::query::select_on::<P>(exec, sqlite, spec(vec![key_node::<P>(id)?], false))
                .await?
                .into_iter()
                .next();
        Ok(found.map(|p| Box::new(p) as ParentRow))
    })
}

#[doc(hidden)]
pub fn lock_parent_for_rule<'a, 't, P: Resource>(
    tx: &'a mut crate::tx::TxRepo<'t>,
    key: &'a crate::value::Value,
) -> RuleFuture<'a, ()> {
    Box::pin(async move {
        let id = parent_key::<P>(key)?;
        tx.lock_row::<P>(id).await
    })
}

impl<R> Clone for WriteRule<R> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R> Copy for WriteRule<R> {}

/// The policies a resource declares. Not public API: `#[onrush::actions]` builds it and the
/// derive reads it through an autoref probe.
#[doc(hidden)]
pub struct PolicySet<R: 'static> {
    /// `#[policy(read)]`.
    pub read: Option<fn(&Actor) -> Filter<R>>,
    /// `#[policy(create)]`.
    pub create: Option<WriteRule<R>>,
    /// `#[policy(update)]`.
    pub update: Option<WriteRule<R>>,
    /// `#[policy(destroy)]`.
    pub destroy: Option<WriteRule<R>>,
    /// `#[policy(action = name)]`.
    pub actions: &'static [(&'static str, WriteRule<R>)],
    /// `#[policy(action = name)]` on a collection action: decided from the actor alone, and
    /// **added to** the create rule (never replacing it).
    pub collection: &'static [(&'static str, CollectionRule)],
}

impl<R: 'static> PolicySet<R> {
    /// The parent-aware rule of this set, if any rule is one. A resource has one parent, so
    /// every parent-aware rule names the same model.
    pub(crate) fn parented(&self) -> Option<ParentedRule<R>> {
        let own = [self.create, self.update, self.destroy];
        own.into_iter()
            .flatten()
            .chain(self.actions.iter().map(|(_, r)| *r))
            .find_map(|r| match r {
                WriteRule::Parented(p) => Some(p),
                _ => None,
            })
    }

    /// The parent-aware create rule, if the create rule is one.
    pub(crate) fn parented_create(&self) -> Option<ParentedRule<R>> {
        match self.create {
            Some(WriteRule::Parented(p)) => Some(p),
            _ => None,
        }
    }
}

/// A collection action's policy: the actor alone decides.
#[doc(hidden)]
pub type CollectionRule = fn(&Actor) -> Access;

/// The hidden trait `#[onrush::actions]` implements for a resource with `#[policy]` fns.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` declares no `#[policy]`",
    note = "declare policies with `#[policy(read)]` etc. inside an `#[onrush::actions] impl`"
)]
pub trait __OnrushPolicies: Resource {
    /// The declared policies.
    fn policy_set() -> &'static PolicySet<Self>;
}

/// The autoref probe the derive uses to ask "does this resource declare policies?" without a
/// flag (see [`typed`](crate::typed)). Not public API.
#[doc(hidden)]
pub mod probe {
    use super::*;
    use crate::action::typed::Probe;

    /// Winning side: `R: __OnrushPolicies`.
    pub trait ViaPolicies {
        /// The resource type.
        type Rec: Resource;
        /// The declared policies.
        fn policy_set(&self) -> Option<&'static PolicySet<Self::Rec>>;
    }
    impl<R: __OnrushPolicies> ViaPolicies for Probe<R> {
        type Rec = R;
        fn policy_set(&self) -> Option<&'static PolicySet<R>> {
            Some(R::policy_set())
        }
    }

    /// Fallback side: no policies.
    pub trait NoPolicies {
        /// The resource type.
        type Rec: Resource;
        /// Always `None`.
        fn policy_set(&self) -> Option<&'static PolicySet<Self::Rec>>;
    }
    impl<R: Resource> NoPolicies for &Probe<R> {
        type Rec = R;
        fn policy_set(&self) -> Option<&'static PolicySet<R>> {
            None
        }
    }
}

/// The `500` that a policy earns when it reads a role of an actor with unresolved claims.
pub(crate) const UNRESOLVED_CLAIMS: &str = "a `#[policy]` asked for the role of an actor whose \
     claims are unresolved, so it cannot decide. Resolve them first: `repo.resolve_actor(actor).await?` \
     (an actor from `conn.actor()` is already resolved). Resolution needs a claims source: \
     `Repo::builder().claims_from::<User>(|user| ..)`";

/// Run the sync policy call `f`. A read of an unresolved role fails the whole operation (loud,
/// closed) instead of turning into a silent "no".
fn guarded<T>(f: impl FnOnce() -> T) -> Result<T> {
    let (out, unresolved) = onrush_core::actor::track_unresolved_reads(f);
    if unresolved {
        Err(Error::internal(UNRESOLVED_CLAIMS))
    } else {
        Ok(out)
    }
}

/// The operation a write rule decides.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Op {
    Create,
    Update,
    Destroy,
    /// A typed action by name; falls back to the `update` rule.
    Action(&'static str),
    /// Un-hide a soft-deleted row (an update).
    Restore,
    /// Hard delete (a destroy).
    Purge,
}

impl Op {
    fn action(self) -> Action {
        match self {
            Op::Create => Action::Create,
            Op::Update | Op::Restore => Action::Update,
            Op::Destroy | Op::Purge => Action::Destroy,
            Op::Action(name) => Action::Custom(name),
        }
    }

    fn rule<R: Resource>(self, set: &PolicySet<R>) -> Option<WriteRule<R>> {
        match self {
            Op::Create => set.create,
            Op::Update | Op::Restore => set.update,
            Op::Destroy | Op::Purge => set.destroy,
            // An action is an update of the row unless it says otherwise.
            Op::Action(name) => set
                .actions
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, r)| *r)
                .or(set.update),
        }
    }
}

/// Primary-key equality as a filter node.
pub(crate) fn key_node<R: Resource>(id: R::Id) -> Result<FilterNode> {
    let key = R::primary_key_fields()
        .first()
        .copied()
        .ok_or_else(|| Error::internal("policies need a resource with a query bridge"))?;
    Ok(FilterNode::Cmp(FilterSpec {
        field: key,
        op: FilterOp::Eq,
        value: id.into(),
    }))
}

/// Whether `R` is a **parent-scoped resource with no owner column under a parent whose reads a
/// rule gates** (an actor-aware link up the chain). Such a child is as open to read as its
/// readable parent while it declares no policy. Declaring a `#[policy]` for one operation must
/// not close its **reads**, so the read default stays the parent gate (which the narrowed handle
/// always applies). The write defaults stay closed once any policy is declared: a silent
/// loosening of a write is not a default to take, so a write with no rule of its own is a `403`
/// that the log explains ([`no_write_rule`]).
///
/// A chain with no actor-aware link has no read rule to keep: its reads stay closed. Opening
/// them would let anyone read the child on a generated edge with no edge `Policy`, because a
/// declared policy makes the child actor-aware and the edges then trust the data layer.
pub(crate) fn parent_open<R: Resource>() -> bool {
    R::owner_field().is_none() && R::RUSH_PARENT.is_some_and(|link| (link.parent_gated)())
}

/// The owner rule as a node, for the default read scope.
pub(crate) fn owner_node<R: Resource>(actor: &Actor) -> Result<FilterNode> {
    if R::owner_field().is_none() {
        return Err(Error::forbidden(
            "this resource does not support actor-scoped listing (no owner column)",
        ));
    }
    let owner = actor
        .user_any_id()
        .ok_or_else(|| Error::unauthorized("authentication required"))?;
    let field = R::owner_field().expect("checked above");
    Ok(FilterNode::Cmp(FilterSpec {
        field,
        op: FilterOp::Eq,
        value: R::rush_owner_value(owner)?,
    }))
}

/// The read scope an actor-scoped read of `R` must AND in. `None` for [`Actor::System`].
///
/// Declared `#[policy(read)]` replaces the owner default; without one, an owner column scopes to
/// the actor's rows; with neither it is refused (fail closed).
pub(crate) fn read_scope<R: Resource>(actor: &Actor) -> Result<Option<FilterNode>> {
    if actor.is_system() {
        return Ok(None);
    }
    crate::repo::sign_in_gate::<R>(actor)?;
    crate::repo::admit_read::<R>()?;
    rule_scope::<R>(actor).map(Some)
}

/// Whether the read rule of `R` matches every row for `actor`: `Filter::always()`, also as the
/// branch of an `or`. A rule that fails to resolve counts as "not all".
pub(crate) fn reads_all<R: Resource>(actor: &Actor) -> bool {
    fn all(node: &FilterNode) -> bool {
        match node {
            FilterNode::InList {
                field: "",
                values,
                not: true,
            } => values.is_empty(),
            FilterNode::Any(children) => children.iter().any(all),
            FilterNode::All(children) => children.iter().all(all),
            _ => false,
        }
    }
    rule_scope::<R>(actor).is_ok_and(|node| all(&node))
}

/// [`read_scope`] without the eager-relation gate, for a check that returns no row of `R` (a
/// reference check counts rows: ADR 0015). `None` for [`Actor::System`].
pub(crate) fn count_scope<R: Resource>(actor: &Actor) -> Result<Option<FilterNode>> {
    if actor.is_system() {
        return Ok(None);
    }
    crate::repo::sign_in_gate::<R>(actor)?;
    crate::repo::admit::<R>()?;
    rule_scope::<R>(actor).map(Some)
}

/// The read rule of `R` for `actor`: the declared `#[policy(read)]`, else the owner default.
fn rule_scope<R: Resource>(actor: &Actor) -> Result<FilterNode> {
    if let Some(read) = R::rush_policies().and_then(|set| set.read) {
        return Ok(guarded(|| read(actor))?.into_node());
    }
    if parent_open::<R>() {
        return Ok(Filter::<R>::always().into_node());
    }
    // The owner default: today's rule exactly (`authorize(List)` first, 401 for anonymous).
    R::rush_authorize(actor, Action::List, None)?;
    owner_node::<R>(actor)
}

/// The extra condition a bulk update / bulk destroy of `R` must satisfy for `actor`, so a bulk
/// write never reaches a row the per-record write would refuse.
pub(crate) fn bulk_scopes<R: Resource>(
    actor: &Actor,
) -> (crate::query::BulkScope, crate::query::BulkScope) {
    use crate::query::BulkScope;
    let Some(set) = R::rush_policies() else {
        return (BulkScope::Plain, BulkScope::Plain);
    };
    let scope = |op: Op| match op.rule(set) {
        Some(WriteRule::Filter(f)) => match guarded(|| f(actor)) {
            Ok(filter) => BulkScope::And(filter.into_node()),
            Err(_) => BulkScope::Failed(UNRESOLVED_CLAIMS.to_string()),
        },
        Some(WriteRule::Access(_) | WriteRule::Parented(_)) => BulkScope::Refused(
            "a bulk write cannot run a per-record `Access` policy; use a filter policy \
             (`fn(&Actor) -> Filter<_>`) or write the rows one by one"
                .to_string(),
        ),
        None => match owner_node::<R>(actor) {
            Ok(node) => BulkScope::And(node),
            Err(_) => BulkScope::Refused("not permitted".to_string()),
        },
    };
    (scope(Op::Update), scope(Op::Destroy))
}

pub(crate) fn spec(filters: Vec<FilterNode>, include_trashed: bool) -> QuerySpec {
    QuerySpec {
        filters,
        include_trashed,
        limit: Some(1),
        ..QuerySpec::default()
    }
}

/// Load row `id` through the read scope, then decide `op` on it, all on `exec` (an open
/// transaction whose row the caller has locked). Only for a resource that declares policies.
///
/// * not visible through the read scope (or missing) → `404`;
/// * visible but refused by the write rule → `403` (`Access::deny_as_not_found` → `404`).
///
/// A `403` for a row the actor can read tells them nothing new, and lets a client say "you may
/// not edit this" rather than "it does not exist". A row the actor cannot read is never `403`.
pub(crate) async fn check_member<R: Resource>(
    exec: &mut dyn toasty::Executor,
    sqlite: bool,
    actor: &Actor,
    op: Op,
    id: R::Id,
    include_trashed: bool,
) -> Result<R> {
    let mut filters = vec![key_node::<R>(id)?];
    if let Some(scope) = read_scope::<R>(actor)? {
        filters.push(scope);
    }
    let Some(record) = crate::query::select_on::<R>(exec, sqlite, spec(filters, include_trashed))
        .await?
        .into_iter()
        .next()
    else {
        return Err(crate::repo::not_found::<R>());
    };
    decide::<R>(exec, sqlite, actor, op, id, &record, include_trashed).await?;
    Ok(record)
}

/// The write rule of `op` against `record` (already loaded under the read scope).
pub(crate) async fn decide<R: Resource>(
    exec: &mut dyn toasty::Executor,
    sqlite: bool,
    actor: &Actor,
    op: Op,
    id: R::Id,
    record: &R,
    include_trashed: bool,
) -> Result<()> {
    let set = R::rush_policies().ok_or_else(|| Error::internal("no policies declared"))?;
    match op.rule(set) {
        Some(WriteRule::Filter(f)) => {
            let filters = vec![key_node::<R>(id)?, guarded(|| f(actor))?.into_node()];
            let hit =
                crate::query::select_on::<R>(exec, sqlite, spec(filters, include_trashed)).await?;
            if hit.is_empty() {
                Err(Error::forbidden("not permitted"))
            } else {
                Ok(())
            }
        }
        Some(WriteRule::Access(f)) => match guarded(|| f(actor, record))?.0 {
            AccessKind::Allow => Ok(()),
            AccessKind::Deny(reason) => Err(deny_error(reason)),
            AccessKind::DenyKey(message) => Err(Error::forbidden_key(message)),
            AccessKind::DenyAsNotFound => Err(crate::repo::not_found::<R>()),
        },
        Some(WriteRule::Parented(rule)) => {
            let link = R::RUSH_PARENT.ok_or_else(|| {
                Error::internal(format!(
                    "`{}` has a parent-aware `#[policy]` but no `#[rush(parent)]` column",
                    R::resource_schema().name
                ))
            })?;
            let key = record.rush_parent_key().ok_or_else(|| {
                Error::internal("a parent-aware policy needs a row with a readable parent key")
            })?;
            // The row's parent, read on this transaction. The write locked it before the
            // child (see `lock_parent_first` and `lock_parent_for_create`), so the decision
            // rests on the parent as it stays until the commit.
            let Some(parent) = (rule.load)(exec, sqlite, &key).await? else {
                return Err(crate::repo::not_found::<R>());
            };
            if (rule.parent_type)() != (link.parent_type)() {
                return Err(Error::internal(format!(
                    "the parent-aware `#[policy]` of `{}` names another model than the parent of \
                     its `#[rush(parent)]` column (`{}`)",
                    R::resource_schema().name,
                    link.parent
                )));
            }
            match guarded(|| (rule.decide)(actor, record, &*parent))?.0 {
                AccessKind::Allow => Ok(()),
                AccessKind::Deny(reason) => Err(deny_error(reason)),
                AccessKind::DenyKey(message) => Err(Error::forbidden_key(message)),
                AccessKind::DenyAsNotFound => Err(crate::repo::not_found::<R>()),
            }
        }
        // No rule declared for this operation: the owner default (a derived `#[rush(actor)]`
        // resource), else nobody. The row is readable here, so a refusal is a plain 403.
        None if R::owner_field().is_some() => {
            match R::rush_authorize(actor, op.action(), Some(record)) {
                Ok(()) => Ok(()),
                Err(e) if e.status_code() == 403 => Err(Error::forbidden("not permitted")),
                Err(e) => Err(e),
            }
        }
        None => Err(no_write_rule::<R>(op)),
    }
}

/// Before a member write of `R` locks its row: lock the parent row of a resource that declares
/// a parent-aware rule. The order is always parent, then child, so a write that decides on the
/// parent never waits for a lock that an action on the parent holds while it waits for this
/// one. The parent key never changes (no write moves a child), so reading it before the lock
/// is safe. A resource with no parent-aware rule locks nothing.
pub(crate) async fn lock_parent_first<R: Resource>(
    tx: &mut crate::tx::TxRepo<'_>,
    id: R::Id,
) -> Result<()> {
    let Some(rule) = R::rush_policies().and_then(PolicySet::parented) else {
        return Ok(());
    };
    let Some(row) =
        crate::query::select_on::<R>(&mut tx.tx, tx.sqlite, spec(vec![key_node::<R>(id)?], true))
            .await?
            .into_iter()
            .next()
    else {
        return Ok(());
    };
    let Some(key) = row.rush_parent_key() else {
        return Ok(());
    };
    (rule.lock)(tx, &key).await
}

/// Before the insert of a child whose create rule is parent-aware: lock the parent row that
/// the new row names. The insert takes a share lock on the parent through its foreign key, so
/// locking after the insert would let two creates each hold a share lock and wait for the
/// other's exclusive lock.
pub(crate) async fn lock_parent_for_create<R: Resource>(
    tx: &mut crate::tx::TxRepo<'_>,
    changes: &crate::resource::Changes,
) -> Result<()> {
    let Some(rule) = R::rush_policies().and_then(PolicySet::parented_create) else {
        return Ok(());
    };
    let Some(link) = R::RUSH_PARENT else {
        return Ok(());
    };
    match changes.get(link.field) {
        Some(key) => (rule.lock)(tx, key).await,
        None => Ok(()),
    }
}

/// The refusal of a write that has no rule: the resource declares policies, has no owner column
/// and none of them covers `op`. The client sees the bare `403`. The log names the fix.
fn no_write_rule<R: Resource>(op: Op) -> Error {
    tracing::warn!(
        resource = R::resource_schema().name,
        operation = ?op,
        "refused: `{name}` declares `#[policy]` fns but none for this operation, and it has no \
         `#[rush(actor)]` column, so nobody may do it. Add a `#[policy(..)]` for it \
         (`Filter::always()` or `Access::allow()` keeps it open)",
        name = R::resource_schema().name,
    );
    Error::forbidden("not permitted")
}

/// The create rule against the freshly inserted `record`, inside the insert's transaction (the
/// caller rolls back on `Err`). `Ok(())` when the resource declares no create policy: the
/// default (`authorize(Create)`) ran before the insert.
pub(crate) async fn check_created<R: Resource>(
    exec: &mut dyn toasty::Executor,
    sqlite: bool,
    actor: &Actor,
    record: &R,
) -> Result<()> {
    let Some(set) = R::rush_policies() else {
        return Ok(());
    };
    if set.create.is_none() {
        return Ok(());
    }
    let id = record
        .rush_key()
        .ok_or_else(|| Error::internal("create policies need a derived resource"))?;
    decide::<R>(exec, sqlite, actor, Op::Create, id, record, false).await
}

/// Whether the actor's create is permitted before the insert: a declared create policy decides
/// after (see [`check_created`]); otherwise the legacy/default rule.
pub(crate) fn precheck_create<R: Resource>(actor: &Actor) -> Result<()> {
    crate::repo::sign_in_gate::<R>(actor)?;
    match R::rush_policies() {
        Some(set) if set.create.is_some() => Ok(()),
        Some(_) if R::owner_field().is_none() => Err(no_write_rule::<R>(Op::Create)),
        _ => R::rush_authorize(actor, Action::Create, None),
    }
}

/// The actor-only gate of collection action `name`, run **before** its body: the create
/// pre-check (so an action never creates what a plain create could not: an anonymous caller on
/// an owner resource is `401`) and then the action's own `fn(&Actor) -> Access` when declared
/// (`403`, or `404` for [`Access::deny_as_not_found`]). The inserted row is still judged by the
/// create rule afterwards ([`check_created`]).
pub(crate) fn precheck_collection<R: Resource>(actor: &Actor, name: &str) -> Result<()> {
    precheck_create::<R>(actor)?;
    if R::owner_field().is_some() {
        // The owner stamp needs an authenticated user of the column's kind: refuse here, not
        // after the body has run.
        crate::repo::owner_stamp_for::<R>(actor)?;
    }
    let rule = R::rush_policies()
        .and_then(|set| set.collection.iter().find(|(n, _)| *n == name))
        .map(|(_, f)| *f);
    match guarded(|| rule.map(|f| f(actor).0))? {
        None | Some(AccessKind::Allow) => Ok(()),
        Some(AccessKind::Deny(reason)) => Err(deny_error(reason)),
        Some(AccessKind::DenyKey(message)) => Err(Error::forbidden_key(message)),
        Some(AccessKind::DenyAsNotFound) => Err(crate::repo::not_found::<R>()),
    }
}

/// Panic when `#[rush(sign_in_required)]` is set on a resource that no actor scope reaches: it
/// is not actor-aware (no `#[rush(actor)]` column, no `#[policy]`) and has no
/// `#[rush(parent)]`. The generated edges (derived HTML, JSON, MCP, admin) serve such a resource
/// through the trusted repo, so the flag would hold nowhere. A mount calls it, so the mistake is
/// a startup panic, not an open page. Not public API.
#[doc(hidden)]
pub fn assert_sign_in_enforced<R: Resource>(mount: &str) {
    assert!(
        !R::rush_sign_in_required() || R::rush_actor_aware() || R::RUSH_PARENT.is_some(),
        "{mount}: `{}` has #[rush(sign_in_required)] but is not actor-aware (no \
         #[rush(actor)] column and no #[policy]), so this edge reads and writes it trusted and \
         the flag would refuse nobody. Add a #[policy(read)] (for example `Filter::always()`) \
         or an owner column",
        R::resource_schema().name
    );
}
