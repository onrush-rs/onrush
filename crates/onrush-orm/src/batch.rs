//! Batch relationship reads. The result is a separate map so an incomplete
//! actor view never gets installed in a model's unscoped Toasty cache.
use crate::{
    ActorRepo, CHOICES_MAX, FilterNode, FromValue, ManyRel, ManyToManyRef, RelKind, RelationRef,
    Repo, Resource, Value,
    many::{key, read},
};
use onrush_core::{Actor, Error, Result};
use std::collections::{BTreeMap, BTreeSet};

/// Visible rows grouped by the ID of each source, including empty groups.
pub type Groups<R, T> = BTreeMap<<R as Resource>::Id, Vec<T>>;

/// Two consecutive collections, for example author → books → reviews.
pub struct Through<R, C, T>(RelationRef<R, C, ManyRel>, RelationRef<C, T, ManyRel>);

impl<R, C, T> Copy for Through<R, C, T> {}
impl<R, C, T> Clone for Through<R, C, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<R, C> RelationRef<R, C, ManyRel> {
    /// Follow a second has_many field in a batched read.
    pub fn through<T>(self, next: RelationRef<C, T, ManyRel>) -> Through<R, C, T> {
        Through(self, next)
    }
}

// Only preload_many can construct a scope after checking the parent IDs.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct BatchScope<'a> {
    repo: &'a Repo,
    actor: Actor,
}

/// A collection accepted by [`Repo::preload_many`].
pub trait BatchRelation<R: Resource>: Sized + Send {
    /// The rows at the end of the path.
    type Target: Resource;
    #[doc(hidden)]
    fn load(
        self,
        scope: BatchScope<'_>,
        ids: Vec<R::Id>,
    ) -> impl Future<Output = Result<Groups<R, Self::Target>>> + Send;
}

fn foreign_key<R: Resource, C: Resource>(
    rel: RelationRef<R, C, ManyRel>,
    actor: Actor,
) -> Result<&'static str> {
    let source = R::resource_schema();
    let child = C::resource_schema();
    let mut keys = child
        .relationships
        .iter()
        .filter(|f| f.kind == RelKind::BelongsTo && f.target == source.name)
        .filter_map(|f| f.foreign_key);
    let valid = source
        .relationships
        .iter()
        .any(|f| f.name == rel.name() && f.kind == RelKind::HasMany && f.target == child.name);
    let Some(fk) = keys.next().filter(|_| valid && keys.next().is_none()) else {
        return Err(Error::internal(format!(
            "{}.{} needs one unambiguous belongs_to on {}",
            source.name,
            rel.name(),
            child.name
        )));
    };
    if child.hidden_for(&actor).contains(&fk) {
        return Err(Error::forbidden("relationship is hidden"));
    }
    Ok(fk)
}

fn groups<R: Resource, C>(ids: &[R::Id]) -> Groups<R, C> {
    ids.iter().map(|id| (*id, Vec::new())).collect()
}

async fn by_ids<R: Resource>(repo: &Repo, actor: Actor, ids: &[R::Id]) -> Result<Vec<R>> {
    let mut rows = Vec::new();
    for chunk in ids.chunks(CHOICES_MAX) {
        rows.extend(
            read::<R>(repo, actor)?
                .filter_dyn(in_list("id", chunk))
                .all()
                .await?,
        );
    }
    Ok(rows)
}

fn in_list<I: Copy + Into<crate::Value>>(field: &'static str, ids: &[I]) -> FilterNode {
    FilterNode::InList {
        field,
        values: ids.iter().copied().map(Into::into).collect(),
        not: false,
    }
}

fn value<I: FromValue>(row: &impl Resource, field: &str) -> Result<I> {
    I::from_value(
        &row.rush_column_value(field)
            .ok_or_else(|| Error::internal("missing relationship key"))?,
    )
}

fn children<'a, R: Resource, C: Resource>(
    repo: &'a Repo,
    actor: Actor,
    fk: &'static str,
) -> Result<crate::Query<'a, C>> {
    // The IDs are from the preceding authorized read. A scoped child
    // must use exactly this parent and this FK.
    let query = if let Some(link) = C::RUSH_PARENT {
        if (link.parent_type)() != std::any::TypeId::of::<R>() || link.field != fk {
            return Err(Error::forbidden("wrong parent for this relationship"));
        }
        crate::repo::sign_in_gate::<C>(&actor)?;
        let q = repo.query::<C>();
        if C::rush_actor_aware() {
            match crate::policy::read_scope::<C>(&actor)? {
                Some(scope) => q.filter_dyn(scope),
                None => q,
            }
        } else {
            if !actor.is_system() {
                crate::parent::trusted_gate::<C>("preloading")?;
            }
            q
        }
    } else {
        read::<C>(repo, actor)?
    };
    Ok(query)
}

impl<R: Resource, C: Resource> BatchRelation<R> for RelationRef<R, C, ManyRel> {
    type Target = C;
    async fn load(self, scope: BatchScope<'_>, ids: Vec<R::Id>) -> Result<Groups<R, C>> {
        let BatchScope { repo, actor } = scope;
        let fk = foreign_key(self, actor)?;
        let mut out = groups::<R, C>(&ids);
        for chunk in ids.chunks(CHOICES_MAX) {
            let query = children::<R, C>(repo, actor, fk)?;
            for row in query.filter_dyn(in_list(fk, chunk)).all().await? {
                let id: R::Id = value(&row, fk)?;
                if let Some(group) = out.get_mut(&id) {
                    group.push(row);
                }
            }
        }
        Ok(out)
    }
}

impl<R: Resource, C: Resource, T: Resource> BatchRelation<R> for Through<R, C, T> {
    type Target = T;
    async fn load(self, scope: BatchScope<'_>, ids: Vec<R::Id>) -> Result<Groups<R, T>> {
        let first = self.0.load(scope, ids).await?;
        let middle = first
            .values()
            .flatten()
            .map(key)
            .collect::<Result<Vec<_>>>()?;
        let mut last = self.1.load(scope, middle).await?;
        let mut out = BTreeMap::new();
        for (id, children) in first {
            let mut rows = Vec::new();
            for child in children {
                if let Some(group) = last.remove(&key(&child)?) {
                    rows.extend(group);
                }
            }
            out.insert(id, rows);
        }
        Ok(out)
    }
}

impl<R: Resource, T: Resource + Clone, J: Resource> BatchRelation<R> for ManyToManyRef<R, T, J> {
    type Target = T;
    async fn load(self, scope: BatchScope<'_>, ids: Vec<R::Id>) -> Result<Groups<R, T>> {
        let BatchScope { repo, actor } = scope;
        self.check(actor)?;
        let mut out = groups::<R, T>(&ids);
        let mut parents = BTreeMap::<T::Id, Vec<R::Id>>::new();
        for chunk in ids.chunks(CHOICES_MAX) {
            let rows = read::<J>(repo, actor)?
                .filter_dyn(in_list(self.source.name(), chunk))
                .all()
                .await?;
            for row in rows {
                parents
                    .entry(self.target_key(&row)?)
                    .or_default()
                    .push(value(&row, self.source.name())?);
            }
        }
        let targets: Vec<_> = parents.keys().copied().collect();
        for row in by_ids::<T>(repo, actor, &targets).await? {
            for id in &parents[&key(&row)?] {
                if let Some(group) = out.get_mut(id) {
                    group.push(row.clone());
                }
            }
        }
        Ok(out)
    }
}

impl Repo {
    /// Load a collection for a whole page. Use `as_actor` for policy checks.
    pub async fn preload_many<R: Resource, L: BatchRelation<R>>(
        &self,
        rows: &[R],
        rel: L,
    ) -> Result<Groups<R, L::Target>> {
        self.as_actor(Actor::System).preload_many(rows, rel).await
    }
}
impl ActorRepo<'_> {
    fn source_ids<R: Resource>(rows: &[R]) -> Result<Vec<R::Id>> {
        Ok(rows
            .iter()
            .map(key)
            .collect::<Result<BTreeSet<_>>>()?
            .into_iter()
            .collect())
    }

    async fn check_ids<R: Resource>(&self, ids: &[R::Id]) -> Result<()> {
        for group in ids.chunks(CHOICES_MAX) {
            if self
                .query::<R>()?
                .filter_dyn(in_list("id", group))
                .count()
                .await?
                != group.len() as u64
            {
                return Err(crate::repo::not_found::<R>());
            }
        }
        Ok(())
    }
    /// Recheck the source rows and apply each resource's own read rules.
    /// Missing and hidden parents both give a 404.
    pub async fn preload_many<R: Resource, L: BatchRelation<R>>(
        &self,
        rows: &[R],
        rel: L,
    ) -> Result<Groups<R, L::Target>> {
        let ids = Self::source_ids(rows)?;
        self.check_ids::<R>(&ids).await?;
        rel.load(
            BatchScope {
                repo: self.repo(),
                actor: self.actor(),
            },
            ids,
        )
        .await
    }
}

impl Repo {
    /// Insert a parent and its parent-scoped children in a single transaction.
    pub async fn create_nested<P: Resource, C: Resource + crate::__ChildOf<P>>(
        &self,
        parent: crate::Changeset<P>,
        children: Vec<crate::Changeset<C>>,
    ) -> Result<(P, Vec<C>)> {
        self.as_actor(Actor::System)
            .create_nested(parent, children)
            .await
    }
}
impl ActorRepo<'_> {
    /// Insert nested form rows. Each child inherits the new parent ID.
    /// Any validation or policy failure rolls back the entire form.
    pub async fn create_nested<P: Resource, C: Resource + crate::__ChildOf<P>>(
        &self,
        parent: crate::Changeset<P>,
        children: Vec<crate::Changeset<C>>,
    ) -> Result<(P, Vec<C>)> {
        self.transaction(async move |tx| {
            let row = tx.create_with(parent).await?;
            let mut scope = tx.under::<P>(key(&row)?).await?;
            let mut saved = Vec::with_capacity(children.len());
            for child in children {
                saved.push(scope.create_with(child).await?);
            }
            Ok((row, saved))
        })
        .await
    }
}

/// SQL aggregates for a page of parents and a direct has_many relationship.
/// No child models are loaded. Each result contains every parent ID.
pub struct RelatedGroups<'a, R: Resource, C> {
    db: ActorRepo<'a>,
    ids: Vec<R::Id>,
    fk: crate::FieldRef<C, R::Id>,
}
impl Repo {
    /// Group visible children by the parent IDs on this page.
    pub fn group_related<R: Resource, C: Resource>(
        &self,
        rows: &[R],
        rel: RelationRef<R, C, ManyRel>,
    ) -> Result<RelatedGroups<'_, R, C>> {
        self.as_actor(Actor::System).group_related(rows, rel)
    }
}
impl<'a> ActorRepo<'a> {
    /// Recheck the page before computing counts, totals or averages as the viewer.
    pub fn group_related<R: Resource, C: Resource>(
        &self,
        rows: &[R],
        rel: RelationRef<R, C, ManyRel>,
    ) -> Result<RelatedGroups<'a, R, C>> {
        let ids = Self::source_ids(rows)?;
        let fk = crate::FieldRef::new(foreign_key(rel, self.actor())?);
        let db = self
            .repo()
            .as_actor_under(self.actor(), self.child_guard::<R>()?.cloned());
        Ok(RelatedGroups { db, ids, fk })
    }
}
impl<R: Resource, C: Resource> RelatedGroups<'_, R, C>
where
    R::Id: crate::GroupableField<Key = R::Id>,
{
    fn query(&self, chunk: &[R::Id]) -> Result<crate::Query<'_, C>> {
        Ok(
            children::<R, C>(self.db.repo(), self.db.actor(), self.fk.name())?
                .filter_dyn(in_list(self.fk.name(), chunk)),
        )
    }
    fn check(&self, field: &str) -> Result<()> {
        if !C::resource_schema()
            .queryable_fields
            .iter()
            .any(|f| f.name == field)
            || C::resource_schema()
                .hidden_for(&self.db.actor())
                .contains(&field)
        {
            return Err(Error::forbidden("aggregate field is hidden"));
        }
        Ok(())
    }
    /// Count children. A parent without visible children gets zero.
    pub async fn count(&self) -> Result<BTreeMap<R::Id, u64>> {
        self.db.check_ids::<R>(&self.ids).await?;
        let mut out: BTreeMap<_, _> = self.ids.iter().map(|id| (*id, 0)).collect();
        for chunk in self.ids.chunks(CHOICES_MAX) {
            out.extend(self.query(chunk)?.group_count(self.fk).await?);
        }
        Ok(out)
    }
    /// Sum visible values. Empty and all-null groups give None.
    pub async fn sum<T: crate::SummableField, W>(
        &self,
        field: crate::FieldRef<C, T, W>,
    ) -> Result<BTreeMap<R::Id, Option<T::Sum>>> {
        self.check(field.name())?;
        self.db.check_ids::<R>(&self.ids).await?;
        let mut out: BTreeMap<_, _> = self.ids.iter().map(|id| (*id, None)).collect();
        for chunk in self.ids.chunks(CHOICES_MAX) {
            out.extend(self.query(chunk)?.group_sum(self.fk, field).await?);
        }
        Ok(out)
    }
    /// Average visible values. Decimal fields keep decimal arithmetic.
    pub async fn avg<T: crate::SummableField, W>(
        &self,
        field: crate::FieldRef<C, T, W>,
    ) -> Result<BTreeMap<R::Id, Option<T::Avg>>> {
        self.check(field.name())?;
        self.db.check_ids::<R>(&self.ids).await?;
        let mut out: BTreeMap<_, _> = self.ids.iter().map(|id| (*id, None)).collect();
        for chunk in self.ids.chunks(CHOICES_MAX) {
            out.extend(self.query(chunk)?.group_avg(self.fk, field).await?);
        }
        Ok(out)
    }
}

/// Rank a direct collection in SQL. Only the requested page of IDs is
/// brought back to the app, then the viewer's scope is checked again.
#[must_use]
pub struct RelatedOrder<'a, R: Resource, T> {
    db: &'a ActorRepo<'a>,
    spec: Result<crate::aggregate::ranking::Spec>,
    bound: fn(T) -> Option<Value>,
    direction: crate::SortDir,
    min: Option<T>,
    max: Option<T>,
    offset: usize,
    limit: usize,
    model: std::marker::PhantomData<R>,
}

impl<'a, R: Resource, T: Ord> RelatedOrder<'a, R, T> {
    fn new<C: Resource>(
        db: &'a ActorRepo<'a>,
        rel: RelationRef<R, C, ManyRel>,
        direction: crate::SortDir,
        sum: Option<&'static str>,
        bound: fn(T) -> Option<Value>,
    ) -> Self
    where
        R::Id: crate::GroupableField<Key = R::Id>,
    {
        let spec = (|| {
            let groups = db.group_related(&[], rel)?;
            if let Some(field) = sum {
                groups.check(field)?;
            }
            let fk = groups.fk.name();
            let children = children::<R, C>(db.repo(), db.actor(), fk)?.parent_filters()?;
            Ok(crate::aggregate::ranking::Spec {
                child: C::rush_model_id().ok_or_else(|| Error::internal("missing child model"))?,
                children,
                fk,
                sum,
            })
        })();
        Self {
            db,
            spec,
            bound,
            direction,
            min: None,
            max: None,
            offset: 0,
            limit: usize::MAX,
            model: std::marker::PhantomData,
        }
    }

    /// Keep values at or above this threshold. Empty sums do not match.
    pub fn at_least(mut self, min: T) -> Self {
        self.min = Some(min);
        self
    }
    /// Keep values at or below this threshold. Empty sums do not match.
    pub fn at_most(mut self, max: T) -> Self {
        self.max = Some(max);
        self
    }
    /// Skip the first matching parents.
    pub fn offset(mut self, n: usize) -> Self {
        self.offset = n;
        self
    }
    /// Fetch at most this many parent records.
    pub fn limit(mut self, n: usize) -> Self {
        self.limit = n;
        self
    }

    /// Return matching parents, with ties in key order and empty sums last.
    pub async fn all(self) -> Result<Vec<R>> {
        let spec = self.spec?;
        let Some(filters) = self.db.query::<R>()?.parent_filters()? else {
            return Ok(Vec::new());
        };
        let min = self.min.map(self.bound);
        // COUNT returns signed 64-bit values. A larger minimum can never match.
        if matches!(min, Some(None)) || self.limit == 0 {
            return Ok(Vec::new());
        }
        let window = crate::aggregate::ranking::Window {
            min: min.flatten(),
            max: self.max.and_then(self.bound),
            direction: self.direction,
            limit: self.limit,
            offset: self.offset,
        };
        let ids = spec.ids::<R>(self.db.repo(), &filters, window).await?;
        let mut rows = BTreeMap::new();
        for chunk in ids.chunks(CHOICES_MAX) {
            for row in self
                .db
                .query::<R>()?
                .filter_dyn(in_list("id", chunk))
                .all()
                .await?
            {
                rows.insert(key(&row)?, row);
            }
        }
        Ok(ids.into_iter().filter_map(|id| rows.remove(&id)).collect())
    }
}

impl ActorRepo<'_> {
    /// Rank visible parents by visible child count. Empty collections count as zero.
    pub fn order_by_count<R: Resource, C: Resource>(
        &self,
        rel: RelationRef<R, C, ManyRel>,
        dir: crate::SortDir,
    ) -> RelatedOrder<'_, R, u64>
    where
        R::Id: crate::GroupableField<Key = R::Id>,
    {
        RelatedOrder::new(self, rel, dir, None, |n| {
            i64::try_from(n).ok().map(Value::Int)
        })
    }

    /// Rank visible parents by an integer or exact decimal total. Empty sums sort last.
    pub fn order_by_sum<'a, R: Resource, C: Resource, T: crate::SummableField + 'a, W: 'a>(
        &'a self,
        rel: RelationRef<R, C, ManyRel>,
        field: crate::FieldRef<C, T, W>,
        dir: crate::SortDir,
    ) -> RelatedOrder<'a, R, T::Sum>
    where
        R::Id: crate::GroupableField<Key = R::Id>,
        T::Sum: Ord + Send + Into<Value>,
    {
        RelatedOrder::new(self, rel, dir, Some(field.name()), |n| Some(n.into()))
    }
}
