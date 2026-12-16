//! Declared invariants (`#[invariant(..)]` inside `#[onrush::actions]`): data rules that bind
//! **every writer**, `System` and the trusted [`Repo`](crate::Repo) included (ADR 0053).
//!
//! A `#[policy]` answers "who may". `Actor::System` skips it, and rightly so. An invariant
//! answers "what must be true". "No payment on a paid order" is not a permission: it must hold
//! for a job, a webhook and a seed as well.
//!
//! * `#[invariant(create, update, destroy)] fn(row: &R) -> Result<()>` judges one row.
//! * On a `#[rush(parent)]` child, `fn(row: &R, parent: &Parent) -> Result<()>` also gets the
//!   parent row. The engine locks the parent (`FOR UPDATE` on PostgreSQL) **before** the write
//!   and judges the row against it, so a race with the write of the parent cannot slip
//!   between the check and the write.
//! * The rule runs in the single write funnel (`write::create`, `update`, `delete`, `purge`,
//!   `restore`), so every edge and every Rust path meets it. `create` and `update` judge the
//!   row as the write leaves it. `destroy` judges the stored row. A refusal is an
//!   [`Error`] that the rule returns: `Error::invalid(..)` is the `_base` `422` on every edge.
//! * A bulk write over a resource with an invariant for its operation is refused: a rule
//!   cannot judge each row of one statement. Use [`TxRepo::without_invariants`](crate::TxRepo::without_invariants) for a repair.

use std::any::{Any, TypeId};

use onrush_core::{Error, Result};

use crate::aggregate::{LockFor, RowLocker};
use crate::changes::Outbox;
use crate::policy::{RuleFuture, key_node, parent_key, spec};
use crate::resource::{Changes, Resource};
use crate::value::Value;

/// The operation bit of `create`.
pub const CREATE: u8 = 1;
/// The operation bit of `update` (an action, a restore and an attachment-free `update_with`
/// are updates of the row).
pub const UPDATE: u8 = 2;
/// The operation bit of `destroy` (a soft delete, a purge and a hard delete).
pub const DESTROY: u8 = 4;

/// A parent row, type-erased.
type ParentRow = Box<dyn Any + Send + Sync>;

/// The loaders of the parent model of a parent-aware invariant.
#[doc(hidden)]
pub struct ParentBody<R: 'static> {
    parent_type: fn() -> TypeId,
    decide: fn(&R, &(dyn Any + Send + Sync)) -> Result<()>,
    load: for<'a> fn(
        &'a mut dyn toasty::Executor,
        bool,
        &'a Value,
    ) -> RuleFuture<'a, Option<ParentRow>>,
    lock: for<'a> fn(&'a mut dyn toasty::Executor, &'a RowLocker, &'a Value) -> RuleFuture<'a, ()>,
}

impl<R> Clone for ParentBody<R> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R> Copy for ParentBody<R> {}

enum Body<R: 'static> {
    Row(fn(&R) -> Result<()>),
    Parent(ParentBody<R>),
}

impl<R> Clone for Body<R> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R> Copy for Body<R> {}

/// One declared invariant. Not public API: `#[onrush::actions]` builds it.
#[doc(hidden)]
pub struct InvariantRule<R: 'static> {
    ops: u8,
    body: Body<R>,
}

impl<R> Clone for InvariantRule<R> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R> Copy for InvariantRule<R> {}

impl<R: 'static> InvariantRule<R> {
    /// A rule of the row alone, for the operations in `ops`.
    pub const fn row(ops: u8, rule: fn(&R) -> Result<()>) -> Self {
        InvariantRule {
            ops,
            body: Body::Row(rule),
        }
    }

    /// A rule of the row and its parent `P`, for the operations in `ops`.
    pub const fn parented<P: Resource>(
        ops: u8,
        decide: fn(&R, &(dyn Any + Send + Sync)) -> Result<()>,
    ) -> Self {
        InvariantRule {
            ops,
            body: Body::Parent(ParentBody {
                parent_type: TypeId::of::<P>,
                decide,
                load: load_parent::<P>,
                lock: lock_parent::<P>,
            }),
        }
    }
}

/// The invariants of a resource. Not public API.
#[doc(hidden)]
pub struct InvariantSet<R: 'static> {
    /// Every declared rule. All of them must pass.
    pub rules: &'static [InvariantRule<R>],
}

/// The hidden trait that `#[onrush::actions]` implements for a resource with `#[invariant]`
/// fns.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` declares no `#[invariant]`",
    note = "declare invariants with `#[invariant(create)]` inside an `#[onrush::actions] impl`"
)]
pub trait __OnrushInvariants: Resource {
    /// The declared invariants.
    fn invariant_set() -> &'static InvariantSet<Self>;
}

/// The autoref probe that the derive uses to ask "does this resource declare invariants?".
/// Not public API.
#[doc(hidden)]
pub mod probe {
    use super::*;
    use crate::action::typed::Probe;

    /// Winning side: `R: __OnrushInvariants`.
    pub trait ViaInvariants {
        /// The resource type.
        type Rec: Resource;
        /// The declared invariants.
        fn invariant_set(&self) -> Option<&'static InvariantSet<Self::Rec>>;
    }
    impl<R: __OnrushInvariants> ViaInvariants for Probe<R> {
        type Rec = R;
        fn invariant_set(&self) -> Option<&'static InvariantSet<R>> {
            Some(R::invariant_set())
        }
    }

    /// Fallback side: no invariants.
    pub trait NoInvariants {
        /// The resource type.
        type Rec: Resource;
        /// Always `None`.
        fn invariant_set(&self) -> Option<&'static InvariantSet<Self::Rec>>;
    }
    impl<R: Resource> NoInvariants for &Probe<R> {
        type Rec = R;
        fn invariant_set(&self) -> Option<&'static InvariantSet<R>> {
            None
        }
    }
}

/// The parent row with `key`, read on `exec`. A soft-deleted parent is still a parent: the
/// invariant judges it.
fn load_parent<'a, P: Resource>(
    exec: &'a mut dyn toasty::Executor,
    sqlite: bool,
    key: &'a Value,
) -> RuleFuture<'a, Option<ParentRow>> {
    Box::pin(async move {
        let id = parent_key::<P>(key)?;
        let found =
            crate::query::select_on::<P>(exec, sqlite, spec(vec![key_node::<P>(id)?], true))
                .await?
                .into_iter()
                .next();
        Ok(found.map(|p| Box::new(p) as ParentRow))
    })
}

/// Lock the parent row with `key` (`FOR UPDATE` on PostgreSQL).
fn lock_parent<'a, P: Resource>(
    exec: &'a mut dyn toasty::Executor,
    locker: &'a RowLocker,
    key: &'a Value,
) -> RuleFuture<'a, ()> {
    Box::pin(async move {
        let id = parent_key::<P>(key)?;
        locker.lock_row::<P>(exec, id, LockFor::Invariant).await
    })
}

/// The rules of `R` that apply to `op`.
fn rules<R: Resource>(op: u8) -> impl Iterator<Item = &'static InvariantRule<R>> {
    R::rush_invariants()
        .into_iter()
        .flat_map(|set| set.rules.iter())
        .filter(move |rule| rule.ops & op != 0)
}

/// Whether `R` declares an invariant for `op`.
pub(crate) fn declared<R: Resource>(op: u8) -> bool {
    rules::<R>(op).next().is_some()
}

/// The parent loaders of the first parent-aware rule for `op`.
fn parent_body<R: Resource>(op: u8) -> Option<ParentBody<R>> {
    rules::<R>(op).find_map(|rule| match rule.body {
        Body::Parent(p) => Some(p),
        Body::Row(_) => None,
    })
}

/// Whether this write must be judged: `R` declares a rule for `op` and the write does not
/// skip them. A rule needs a transaction (the lock and the check are one unit): a write
/// outside one is a bug of the caller, not a silent pass.
pub(crate) fn judges<R: Resource>(out: &Outbox<'_>, op: u8) -> Result<bool> {
    if !declared::<R>(op) || out.skips_invariants() {
        return Ok(false);
    }
    if out.locker().is_none() {
        return Err(Error::internal(format!(
            "`{}` declares an `#[invariant]`, so this write must run in a transaction. Use \
             `repo.transaction(..)`, or a `Repo` verb (which opens one)",
            R::resource_schema().name
        )));
    }
    Ok(true)
}

fn sqlite(locker: &RowLocker) -> bool {
    locker.backend() == Ok(crate::repo::SqlBackend::Sqlite)
}

/// Lock the parent that `key` names, if a parent-aware rule applies to `op`.
async fn lock_key<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    op: u8,
    key: &Value,
) -> Result<()> {
    if let (Some(body), Some(locker)) = (parent_body::<R>(op), out.locker()) {
        (body.lock)(exec, locker, key).await?;
    }
    Ok(())
}

/// The stored row `id`, trashed included, read on `exec`.
async fn stored<R: Resource>(
    exec: &mut dyn toasty::Executor,
    locker: &RowLocker,
    id: R::Id,
) -> Result<Option<R>> {
    let rows =
        crate::query::select_on::<R>(exec, sqlite(locker), spec(vec![key_node::<R>(id)?], true))
            .await?;
    Ok(rows.into_iter().next())
}

/// Before an insert: lock the parent row that the new row names.
///
/// The insert takes a share lock on the parent through its foreign key. Locking after the
/// insert would let two creates each hold a share lock and wait for the lock of the other.
pub(crate) async fn before_create<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    changes: &Changes,
) -> Result<()> {
    agg_before_create::<R>(exec, out, changes).await?;
    if !judges::<R>(out, CREATE)? {
        return Ok(());
    }
    if let Some(link) = R::RUSH_PARENT
        && let Some(key) = changes.get(link.field)
    {
        lock_key::<R>(exec, out, CREATE, key).await?;
    }
    Ok(())
}

/// Before an update: lock the stored parent, and the new parent when the write moves the row.
pub(crate) async fn before_update<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    id: R::Id,
    changes: &Changes,
) -> Result<()> {
    agg_before_update::<R>(exec, out, id, changes).await?;
    if !judges::<R>(out, UPDATE)? {
        return Ok(());
    }
    if parent_body::<R>(UPDATE).is_none() {
        return Ok(());
    }
    let Some(locker) = out.locker() else {
        return Ok(());
    };
    if let Some(row) = stored::<R>(exec, locker, id).await?
        && let Some(key) = row.rush_parent_key()
    {
        lock_key::<R>(exec, out, UPDATE, &key).await?;
    }
    if let Some(link) = R::RUSH_PARENT
        && let Some(key) = changes.get(link.field)
    {
        lock_key::<R>(exec, out, UPDATE, key).await?;
    }
    Ok(())
}

/// Before the caller locks the child row (`lock_for_hook`, `lock_for_action`): lock the parent
/// of a member write first. The order is always parent, then child. The parent key never
/// changes (no write moves a child).
pub(crate) async fn lock_parent_first<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    id: R::Id,
) -> Result<()> {
    agg_lock_parent_first::<R>(exec, out, id).await?;
    let ops = UPDATE | DESTROY;
    if out.skips_invariants() || parent_body::<R>(ops).is_none() {
        return Ok(());
    }
    let Some(locker) = out.locker() else {
        return Ok(());
    };
    if let Some(row) = stored::<R>(exec, locker, id).await?
        && let Some(key) = row.rush_parent_key()
    {
        lock_key::<R>(exec, out, ops, &key).await?;
    }
    Ok(())
}

/// Before a destroy, purge or restore: lock the parent, then the row, then judge the row as
/// stored. The parent comes first, as in every write path (ADR 0046).
///
/// The returned [`Touches`] name the subjects of aggregate rules that the write touches. The
/// caller records them only when the write changed a row, so a refused or empty write leaves
/// no touch behind.
pub(crate) async fn before_member<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    id: R::Id,
    op: u8,
) -> Result<Touches> {
    let touches = agg_before_member::<R>(exec, out, id, op).await?;
    if !judges::<R>(out, op)? {
        return Ok(touches);
    }
    let Some(locker) = out.locker() else {
        return Ok(touches);
    };
    if parent_body::<R>(op).is_some()
        && let Some(row) = stored::<R>(exec, locker, id).await?
        && let Some(key) = row.rush_parent_key()
    {
        lock_key::<R>(exec, out, op, &key).await?;
    }
    locker.lock_row::<R>(exec, id, LockFor::Invariant).await?;
    // Read after the lock: the row cannot change before the write.
    if let Some(row) = stored::<R>(exec, locker, id).await? {
        judge::<R>(exec, out, op, &row).await?;
    }
    Ok(touches)
}

/// After an insert or an update: judge the row as the write left it. The parent is locked.
pub(crate) async fn after_write<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    op: u8,
    row: &R,
) -> Result<()> {
    if judges::<R>(out, op)? {
        judge::<R>(exec, out, op, row).await?;
    }
    // Only a write that the plain rules let through touches a subject: a refusal rolls the
    // write back, and must not leave a judgement of an untouched subject behind.
    agg_after_write::<R>(out, op, row);
    Ok(())
}

/// Run every rule for `op` against `row`, with its parent row when a rule asks for it.
async fn judge<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    op: u8,
    row: &R,
) -> Result<()> {
    let sqlite = out.locker().is_some_and(sqlite);
    let mut parent: Option<ParentRow> = None;
    for rule in rules::<R>(op) {
        match rule.body {
            Body::Row(f) => f(row)?,
            Body::Parent(body) => {
                let link = R::RUSH_PARENT.ok_or_else(|| {
                    Error::internal(format!(
                        "`{}` has a parent-aware `#[invariant]` but no `#[rush(parent)]` column",
                        R::resource_schema().name
                    ))
                })?;
                if (body.parent_type)() != (link.parent_type)() {
                    return Err(Error::internal(format!(
                        "the parent-aware `#[invariant]` of `{}` names another model than the \
                         parent of its `#[rush(parent)]` column (`{}`)",
                        R::resource_schema().name,
                        link.parent
                    )));
                }
                if parent.is_none() {
                    let key = row.rush_parent_key().ok_or_else(|| {
                        Error::internal(
                            "a parent-aware `#[invariant]` needs a row with a readable parent key",
                        )
                    })?;
                    parent = (body.load)(exec, sqlite, &key).await?;
                    if parent.is_none() {
                        return Err(crate::repo::not_found::<R>());
                    }
                }
                if let Some(p) = &parent {
                    (body.decide)(row, &**p)?;
                }
            }
        }
    }
    Ok(())
}

/// Refuse a bulk write over a resource with an invariant for `op`: one statement has no row
/// to judge. `without_invariants` is the explicit way through.
pub(crate) fn refuse_bulk<R: Resource>(out: &Outbox<'_>, op: u8, what: &str) -> Result<()> {
    if (declared::<R>(op) || aggregate_involves::<R>(op)) && !out.skips_invariants() {
        return Err(Error::internal(format!(
            "`{what}` of `{}` is refused: the resource declares an `#[invariant]` for this \
             operation, and one statement cannot judge each row. Write the rows one by one, or \
             run the repair in `tx.without_invariants(..)`",
            R::resource_schema().name
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Aggregate invariants (`#[invariant(aggregate, ..)]`, ADR 0060)
// ---------------------------------------------------------------------------------------------

/// The read-only view of the write's own transaction that an aggregate invariant gets.
///
/// `ctx.query::<OrderLine>()` reads on the same transaction as the write, so it sees every
/// write that the transaction made so far, and nothing that another open transaction wrote.
/// The view has no write verb. The rows of other writers are stable, because the engine holds
/// the lock of the judged row (see [`AggregateRule`]).
pub struct InvariantCtx<'a> {
    tx: &'a mut dyn crate::query::TxAccess,
}

impl<'a> InvariantCtx<'a> {
    pub(crate) fn new(tx: &'a mut dyn crate::query::TxAccess) -> Self {
        InvariantCtx { tx }
    }

    /// A read-only query over `R` on the transaction. Soft-deleted rows are hidden, as in every
    /// default read: call [`with_trashed`](InvariantQuery::with_trashed) to see them.
    pub fn query<R: Resource>(&mut self) -> InvariantQuery<'_, R> {
        InvariantQuery(crate::query::Query::new(crate::query::Target::Tx(
            &mut *self.tx,
        )))
    }

    /// The `i64` epoch seconds of the clock of the app.
    pub fn now(&self) -> i64 {
        self.tx.clock().now_secs()
    }
}

/// The read half of [`Query`](crate::Query): what an [`InvariantCtx`] hands out.
#[must_use = "a query does nothing until you call `.all()`, `.first()` or `.count()`"]
pub struct InvariantQuery<'a, R: Resource>(crate::query::Query<'a, R>);

impl<'a, R: Resource> InvariantQuery<'a, R> {
    /// AND `filter` into the query.
    pub fn filter(self, filter: crate::Filter<R>) -> Self {
        InvariantQuery(self.0.filter(filter))
    }

    /// Include soft-deleted rows.
    pub fn with_trashed(self) -> Self {
        InvariantQuery(self.0.with_trashed())
    }

    /// Every matching row.
    pub async fn all(self) -> Result<Vec<R>> {
        self.0.all().await
    }

    /// The first matching row.
    pub async fn first(self) -> Result<Option<R>> {
        self.0.first().await
    }

    /// How many rows match.
    pub async fn count(self) -> Result<u64> {
        self.0.count().await
    }

    /// `SUM(field)`. `None` when no row contributed a value.
    pub async fn sum<T: crate::SummableField, W>(
        self,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Option<T::Sum>> {
        self.0.sum(field).await
    }

    /// `MIN(field)`.
    pub async fn min<T: crate::MinMaxField, W>(
        self,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Option<T::Value>> {
        self.0.min(field).await
    }

    /// `MAX(field)`.
    pub async fn max<T: crate::MinMaxField, W>(
        self,
        field: crate::FieldRef<R, T, W>,
    ) -> Result<Option<T::Value>> {
        self.0.max(field).await
    }
}

/// The body of one aggregate rule: the user's `async fn(&S, &mut InvariantCtx) -> Result<()>`.
/// `#[onrush::actions]` implements it on a private marker type. Not public API.
#[doc(hidden)]
pub trait AggregateBody<S: Resource>: 'static {
    /// Judge `row` (the subject, as stored now) against the state that `ctx` reads.
    fn judge<'a, 'b>(row: &'a S, ctx: &'a mut InvariantCtx<'b>) -> RuleFuture<'a, ()>;
}

type JudgeFn = for<'a, 'b> fn(&'a mut InvariantCtx<'b>, &'a Value) -> RuleFuture<'a, ()>;

/// One declared aggregate invariant, type-erased. `#[onrush::actions]` submits it to
/// [`inventory`]. Not public API.
///
/// The rule belongs to a **subject** `S` (the `Order`). It is judged for a touched subject
/// row, once, at the end of the outermost transaction and before the commit. A subject row is
/// touched when
///
/// * the transaction creates or updates it (also a restore), or
/// * the transaction creates, updates or destroys a row of a resource in `touched_by`, whose
///   `#[rush(parent)]` key names it.
///
/// The engine locks the subject row (`FOR UPDATE` on PostgreSQL) **before** the write that
/// touches it, so two writers of the same subject run one after the other. The second one
/// reads the committed work of the first one when it judges.
#[doc(hidden)]
pub struct AggregateRule {
    name: &'static str,
    subject: fn() -> TypeId,
    touched_by: &'static [fn() -> TypeId],
    scope: Option<&'static str>,
    judge: JudgeFn,
    lock: for<'a> fn(&'a mut dyn toasty::Executor, &'a RowLocker, &'a Value) -> RuleFuture<'a, ()>,
}

inventory::collect!(AggregateRule);

impl AggregateRule {
    /// The rule `B` of subject `S`.
    pub const fn new<S: Resource, B: AggregateBody<S>>(
        name: &'static str,
        touched_by: &'static [fn() -> TypeId],
        scope: Option<&'static str>,
    ) -> Self {
        AggregateRule {
            name,
            subject: TypeId::of::<S>,
            touched_by,
            scope,
            judge: judge_subject::<S, B>,
            lock: lock_parent::<S>,
        }
    }
}

/// Read the subject with `key` and judge it. A subject that is gone (a destroy) needs no rule.
fn judge_subject<'a, 'b, S: Resource, B: AggregateBody<S>>(
    ctx: &'a mut InvariantCtx<'b>,
    key: &'a Value,
) -> RuleFuture<'a, ()> {
    Box::pin(async move {
        let id = parent_key::<S>(key)?;
        let backend = ctx.tx.backend() == Ok(crate::repo::SqlBackend::Sqlite);
        let row = {
            let crate::query::TxParts { exec, .. } = ctx.tx.parts();
            crate::query::select_on::<S>(exec, backend, spec(vec![key_node::<S>(id)?], true))
                .await?
                .into_iter()
                .next()
        };
        match row {
            Some(row) => B::judge(&row, ctx).await,
            None => Ok(()),
        }
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    /// The write is of the subject itself.
    Subject,
    /// The write is of a resource in `touched_by`.
    Toucher,
}

struct Link {
    rule: &'static AggregateRule,
    role: Role,
}

/// The rules that a write of a resource type meets, found once from the `inventory`.
fn links_of(ty: TypeId) -> &'static [Link] {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static MAP: OnceLock<HashMap<TypeId, Vec<Link>>> = OnceLock::new();
    let map = MAP.get_or_init(|| {
        let mut map: HashMap<TypeId, Vec<Link>> = HashMap::new();
        for rule in inventory::iter::<AggregateRule> {
            map.entry((rule.subject)()).or_default().push(Link {
                rule,
                role: Role::Subject,
            });
            for toucher in rule.touched_by {
                map.entry(toucher()).or_default().push(Link {
                    rule,
                    role: Role::Toucher,
                });
            }
        }
        map
    });
    map.get(&ty).map_or(&[], Vec::as_slice)
}

fn links<R: Resource>() -> &'static [Link] {
    links_of(TypeId::of::<R>())
}

/// Whether a write of `R` is judged by an aggregate rule for `op` (`create`, `update`,
/// `destroy`): `R` is a subject (create, update) or a toucher (every operation).
pub(crate) fn aggregate_involves<R: Resource>(op: u8) -> bool {
    links::<R>().iter().any(|l| match l.role {
        Role::Subject => op & (CREATE | UPDATE) != 0,
        Role::Toucher => true,
    })
}

/// Whether a write of `R` runs in a transaction because an `#[invariant]` binds it.
pub(crate) fn guarded<R: Resource>() -> bool {
    R::rush_invariants().is_some() || !links::<R>().is_empty()
}

/// One subject row to judge at the end of the transaction.
pub(crate) struct Touch {
    rule: &'static AggregateRule,
    key: Value,
}

/// The rows that a transaction touched, in the order of the first touch. Held by the notice
/// buffer, so a savepoint that rolls back drops its touches.
#[derive(Default)]
pub(crate) struct Touched(std::sync::Mutex<TouchSet>);

/// The touches, and a set of their `(rule, key)` for a dedup that stays cheap when one
/// transaction touches many subjects (a seed).
#[derive(Default)]
pub(crate) struct TouchSet {
    items: Vec<Touch>,
    seen: std::collections::HashSet<(usize, String)>,
}

impl Touched {
    pub(crate) fn add(&self, rule: &'static AggregateRule, key: Value) {
        let mut set = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let id = (std::ptr::from_ref(rule) as usize, format!("{key:?}"));
        if set.seen.insert(id) {
            set.items.push(Touch { rule, key });
        }
    }

    pub(crate) fn merge(&mut self, inner: Touched) {
        let inner = inner.0.into_inner().unwrap_or_else(|e| e.into_inner());
        for touch in inner.items {
            self.add(touch.rule, touch.key);
        }
    }

    pub(crate) fn take(&mut self) -> Vec<Touch> {
        let set = std::mem::take(self.0.get_mut().unwrap_or_else(|e| e.into_inner()));
        set.items
    }
}

/// The subject rows that a member write (destroy, purge, restore) touches, recorded only once
/// the write changed a row.
#[must_use = "record the touches once the write changed a row"]
pub(crate) struct Touches(Vec<(&'static AggregateRule, Value)>);

impl Touches {
    /// Record the touches in the transaction of `out`.
    pub(crate) fn record(self, out: &Outbox<'_>) {
        for (rule, key) in self.0 {
            out.touch(rule, key);
        }
    }
}

/// Judge the touched subjects of a transaction that is about to commit. A refusal is the
/// `Error` of the rule: the caller rolls the transaction back.
pub(crate) async fn settle(ctx: &mut InvariantCtx<'_>, mut touched: Vec<Touch>) -> Result<()> {
    // One order for every transaction, so the reads of two of them never depend on each other.
    touched.sort_by(|a, b| {
        (a.rule.name, format!("{:?}", a.key)).cmp(&(b.rule.name, format!("{:?}", b.key)))
    });
    for touch in touched {
        (touch.rule.judge)(ctx, &touch.key).await?;
    }
    Ok(())
}

/// Before an insert: lock what the new row touches. The parent row first, so two writers of one
/// subject queue up before they share-lock it through the foreign key.
pub(crate) async fn agg_before_create<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    changes: &Changes,
) -> Result<()> {
    agg_lock::<R>(exec, out, CREATE, None, Some(changes)).await
}

/// Before an update: the same, for the stored row (and the new key, when the write moves it).
pub(crate) async fn agg_before_update<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    id: R::Id,
    changes: &Changes,
) -> Result<()> {
    lock_scoped_subject::<R>(exec, out, UPDATE, id).await?;
    let stored = agg_stored::<R>(exec, out, UPDATE, id).await?;
    agg_lock::<R>(exec, out, UPDATE, stored.as_ref(), Some(changes)).await
}

/// A write of a subject with a `scope` locks the subject row **before** the scope lock. A typed
/// action and a hooked update lock the row first too, and a write of a `touched_by` child locks
/// the row only. So every writer takes the row, then the scope, and two of them never wait for
/// each other in opposite orders.
async fn lock_scoped_subject<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    op: u8,
    id: R::Id,
) -> Result<()> {
    if out.skips_invariants() || op & (CREATE | UPDATE) == 0 {
        return Ok(());
    }
    let scoped = links::<R>()
        .iter()
        .any(|l| l.role == Role::Subject && l.rule.scope.is_some());
    match out.locker() {
        Some(locker) if scoped => locker.lock_row::<R>(exec, id, LockFor::Invariant).await,
        _ => Ok(()),
    }
}

/// Whether a write of `R` for `op` needs the stored row: a `touched_by` child locks and touches
/// the subject that its stored row names, and a subject with a `scope` locks its stored value.
/// A subject without a `scope` needs nothing of it: its key is the id of the write.
fn needs_stored<R: Resource>(op: u8) -> bool {
    links::<R>().iter().any(|l| match l.role {
        Role::Toucher => true,
        Role::Subject => op & (CREATE | UPDATE) != 0 && l.rule.scope.is_some(),
    })
}

/// The stored row, read only when an aggregate rule needs it.
async fn agg_stored<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    op: u8,
    id: R::Id,
) -> Result<Option<R>> {
    if out.skips_invariants() || !needs_stored::<R>(op) {
        return Ok(None);
    }
    match out.locker() {
        Some(locker) => stored::<R>(exec, locker, id).await,
        None => Ok(None),
    }
}

async fn agg_lock<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    op: u8,
    stored: Option<&R>,
    changes: Option<&Changes>,
) -> Result<()> {
    if out.skips_invariants() || !aggregate_involves::<R>(op) {
        return Ok(());
    }
    let Some(locker) = out.locker() else {
        return Err(no_transaction::<R>());
    };
    for link in links::<R>() {
        match link.role {
            Role::Toucher => {
                // The parent key never changes after the create; lock the stored one, and the
                // new one when a repair moves the row.
                let mut keys: Vec<Value> = Vec::new();
                if let Some(key) = stored.and_then(|row| row.rush_parent_key()) {
                    keys.push(key);
                }
                if let Some(link) = R::RUSH_PARENT
                    && let Some(key) = changes.and_then(|c| c.get(link.field))
                    && !keys.contains(key)
                {
                    keys.push(key.clone());
                }
                for key in &keys {
                    (link.rule.lock)(exec, locker, key).await?;
                }
            }
            Role::Subject => {
                if op & (CREATE | UPDATE) == 0 {
                    continue;
                }
                let Some(column) = link.rule.scope else {
                    continue;
                };
                let mut values: Vec<Value> = Vec::new();
                if let Some(v) = stored.and_then(|row| row.rush_column_value(column)) {
                    values.push(v);
                }
                if let Some(v) = changes.and_then(|c| c.get(column))
                    && !values.contains(v)
                {
                    values.push(v.clone());
                }
                // One order for every writer: two writers that move a row between two scopes
                // must not take them in opposite orders.
                values.sort_by_key(|v| format!("{v:?}"));
                for value in &values {
                    let key = format!(
                        "{}.{}.{}={value:?}",
                        R::resource_schema().name,
                        link.rule.name,
                        column
                    );
                    locker.lock_scope(exec, &key).await?;
                }
            }
        }
    }
    Ok(())
}

fn no_transaction<R: Resource>() -> Error {
    Error::internal(format!(
        "`{}` is bound by an aggregate `#[invariant]`, so this write must run in a transaction. \
         Use `repo.transaction(..)`, or a `Repo` verb (which opens one)",
        R::resource_schema().name
    ))
}

/// After an insert or update: remember which subject rows the write touched.
pub(crate) fn agg_after_write<R: Resource>(out: &Outbox<'_>, op: u8, row: &R) {
    if out.skips_invariants() || !aggregate_involves::<R>(op) {
        return;
    }
    agg_record::<R>(out, op, row);
}

fn agg_record<R: Resource>(out: &Outbox<'_>, op: u8, row: &R) {
    for link in links::<R>() {
        let key = match link.role {
            Role::Subject if op & (CREATE | UPDATE) != 0 => row.rush_key().map(Into::into),
            Role::Subject => None,
            Role::Toucher => row.rush_parent_key(),
        };
        if let Some(key) = key {
            out.touch(link.rule, key);
        }
    }
}

/// Before a destroy, purge or restore: lock the parent, and name what the write touches.
/// The row itself is locked by the caller (`before_member`).
pub(crate) async fn agg_before_member<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    id: R::Id,
    op: u8,
) -> Result<Touches> {
    if out.skips_invariants() || !aggregate_involves::<R>(op) {
        return Ok(Touches(Vec::new()));
    }
    lock_scoped_subject::<R>(exec, out, op, id).await?;
    let stored = agg_stored::<R>(exec, out, op, id).await?;
    agg_lock::<R>(exec, out, op, stored.as_ref(), None).await?;
    let mut touches = Vec::new();
    for link in links::<R>() {
        let key = match link.role {
            // A restore of the subject: its key is the id of the write.
            Role::Subject if op & (CREATE | UPDATE) != 0 => Some(id.into()),
            Role::Subject => None,
            Role::Toucher => stored.as_ref().and_then(|row| row.rush_parent_key()),
        };
        if let Some(key) = key {
            touches.push((link.rule, key));
        }
    }
    Ok(Touches(touches))
}

/// Before a hooked or action write locks the member row: lock its subject first.
pub(crate) async fn agg_lock_parent_first<R: Resource>(
    exec: &mut dyn toasty::Executor,
    out: &Outbox<'_>,
    id: R::Id,
) -> Result<()> {
    if out.skips_invariants() || !links::<R>().iter().any(|l| l.role == Role::Toucher) {
        return Ok(());
    }
    let stored = agg_stored::<R>(exec, out, UPDATE | DESTROY, id).await?;
    let Some(row) = stored else {
        return Ok(());
    };
    let Some(locker) = out.locker() else {
        return Ok(());
    };
    for link in links::<R>() {
        if link.role == Role::Toucher
            && let Some(key) = row.rush_parent_key()
        {
            (link.rule.lock)(exec, locker, &key).await?;
        }
    }
    Ok(())
}
