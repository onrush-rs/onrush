//! A many-to-many field reads through Toasty. Mutations always write the join
//! resource, so its policies, hooks, audit rows and commit notices still apply.
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;

use onrush_core::{Actor, AnyId, Error, Result};
use serde::Serialize;

use crate::{
    Action, ActorRepo, CHOICES_MAX, Changeset, FieldRef, FromValue, ManyRel, Query, RelationRef,
    Repo, Resource, TxRepo,
};

/// Proof generated for a pair of belongs_to fields with a unique index.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` must link `{R}` and `{T}` with a unique pair",
    note = "use two conventional #[belongs_to] relations, #[unique(left_id, right_id)] and hard deletes on the join"
)]
pub trait JoinPair<R, T> {}

/// A relation and the two non-null, writable foreign keys on its join model.
pub struct ManyToManyRef<R: Resource, T: Resource, J> {
    rel: RelationRef<R, T, ManyRel>,
    pub(super) source: FieldRef<J, R::Id>,
    target: FieldRef<J, T::Id>,
}

impl<R: Resource, T: Resource, J> Copy for ManyToManyRef<R, T, J> {}
impl<R: Resource, T: Resource, J> Clone for ManyToManyRef<R, T, J> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R: Resource, T: Resource, J> std::ops::Deref for ManyToManyRef<R, T, J> {
    type Target = RelationRef<R, T, ManyRel>;
    fn deref(&self) -> &Self::Target {
        &self.rel
    }
}
impl<R: Resource, T: Resource, J> From<ManyToManyRef<R, T, J>> for RelationRef<R, T, ManyRel> {
    fn from(value: ManyToManyRef<R, T, J>) -> Self {
        value.rel
    }
}

/// Visible target keys in the JSON and MCP response.
#[derive(Serialize)]
pub struct Selection {
    /// Keys in stable order.
    pub ids: Vec<AnyId>,
}

type SelectionFuture<'a> = Pin<Box<dyn Future<Output = Result<Selection>> + Send + 'a>>;

/// Operation selected by an edge.
pub enum SelectionRequest {
    /// Return the current IDs.
    Read,
    /// Replace the selection with these IDs.
    Replace(Vec<AnyId>),
    /// Reject a stale selection after locking the original links.
    Compare {
        original: Vec<AnyId>,
        ids: Vec<AnyId>,
    },
}

/// One explicitly editable relationship. The caller must enforce the parent
/// route's show or update permission, as it would for a scalar field.
pub struct Association<R: Resource> {
    /// Field name in forms and on the wire.
    pub name: &'static str,
    /// The target of the form's reference picker.
    pub target: &'static str,
    /// Key type of the opposite endpoint.
    pub target_kind: crate::IdKind,
    /// Read the selection or replace it atomically.
    pub run: for<'a> fn(&'a Repo, Actor, R::Id, SelectionRequest) -> SelectionFuture<'a>,
}

pub(super) fn key<R: Resource>(row: &R) -> Result<R::Id> {
    row.rush_key()
        .ok_or_else(|| Error::internal("missing relationship key"))
}

// Unscoped resources follow the same convention as ordinary FK choices.
// A parent-scoped child needs a specific parent and must never fall back to this.
fn reader<R: Resource>(actor: Actor) -> Result<Actor> {
    if !actor.is_system() {
        crate::repo::sign_in_gate::<R>(&actor)?;
        if R::parent_field().is_some() || R::eager_actor_exposure().is_some() {
            return Err(Error::forbidden("relationship needs an explicit scope"));
        }
    }
    Ok(if R::rush_actor_aware() {
        actor
    } else {
        Actor::System
    })
}

pub(super) fn read<R: Resource>(repo: &Repo, actor: Actor) -> Result<Query<'_, R>> {
    repo.as_actor(reader::<R>(actor)?).query::<R>()
}

enum Edit<T: Resource, J> {
    Attach(T::Id, Changeset<J>),
    Detach(T::Id),
    Sync(BTreeSet<T::Id>, Option<BTreeSet<T::Id>>),
}

fn restricted<R: Resource>() -> bool {
    R::rush_actor_aware()
        || R::rush_sign_in_required()
        || R::parent_field().is_some()
        || !R::resource_schema().read_rules.is_empty()
}

impl<R: Resource, T: Resource, J: Resource> ManyToManyRef<R, T, J> {
    /// Used by the resource macro. Both columns must have the corresponding key type.
    #[doc(hidden)]
    pub const fn new(
        name: &'static str,
        source: FieldRef<J, R::Id>,
        target: FieldRef<J, T::Id>,
    ) -> Self
    where
        J: JoinPair<R, T>,
    {
        Self {
            rel: RelationRef::new(name).with_target_actor_checks(
                || restricted::<J>() || restricted::<T>(),
                || restricted::<J>() || restricted::<T>() || T::eager_actor_exposure().is_some(),
            ),
            source,
            target,
        }
    }

    pub(super) fn check(&self, actor: Actor) -> Result<()> {
        let hidden = J::resource_schema().hidden_for(&actor);
        if hidden.contains(&self.source.name()) || hidden.contains(&self.target.name()) {
            return Err(Error::forbidden("relationship is hidden"));
        }
        Ok(())
    }

    pub(super) fn target_key(&self, link: &J) -> Result<T::Id> {
        T::Id::from_value(
            &link
                .rush_column_value(self.target.name())
                .ok_or_else(|| Error::internal("missing target key on join"))?,
        )
    }

    async fn edit(self, repo: &Repo, actor: Actor, id: R::Id, edit: Edit<T, J>) -> Result<()> {
        self.check(actor)?;
        let owner = reader::<R>(actor)?;
        repo.transaction_as(actor, async move |tx| {
            // Serialize concurrent edits on the source, including empty selections.
            let row = tx
                .as_actor(owner)
                .fetch_locked::<R>(id)
                .await?
                .ok_or_else(crate::repo::not_found::<R>)?;
            if !owner.is_system() {
                if R::rush_policies().is_some() {
                    crate::policy::decide::<R>(
                        &mut tx.tx,
                        tx.sqlite,
                        &actor,
                        crate::policy::Op::Update,
                        id,
                        &row,
                        false,
                    )
                    .await?;
                } else {
                    R::rush_authorize(&actor, Action::Update, Some(&row))?;
                }
            }
            self.apply(tx, id, actor, edit).await
        })
        .await
    }

    async fn apply(
        self,
        tx: &mut TxRepo<'_>,
        id: R::Id,
        actor: Actor,
        edit: Edit<T, J>,
    ) -> Result<()> {
        let join = reader::<J>(actor)?;
        let target = reader::<T>(actor)?;
        let mut current = BTreeMap::new();
        let only = match &edit {
            Edit::Attach(k, _) | Edit::Detach(k) => Some(*k),
            Edit::Sync(..) => None,
        };
        let filter = || match only {
            Some(k) => self.source.eq(id).and(self.target.eq(k)),
            None => self.source.eq(id),
        };
        // Lock before deciding which link rows to delete. Recheck actor visibility
        // inside the same transaction. Hidden links are never removed by sync.
        tx.as_actor(join)
            .query::<J>()?
            .filter(filter())
            .lock_rows()
            .await?;
        for link in tx
            .as_actor(join)
            .query::<J>()?
            .filter(filter())
            .all()
            .await?
        {
            if current
                .insert(self.target_key(&link)?, key(&link)?)
                .is_some()
            {
                return Err(Error::internal(
                    "duplicate links: declare a unique index on the pair",
                ));
            }
        }

        let mut extra = None;
        let mut desired = match edit {
            Edit::Attach(k, cs) => {
                extra = Some(cs);
                BTreeSet::from([k])
            }
            Edit::Detach(_) => BTreeSet::new(),
            Edit::Sync(ids, original) => {
                if original.is_some_and(|keys| !keys.iter().eq(current.keys())) {
                    return Err(Error::conflict(
                        "These links changed. Reload the page before saving.",
                    ));
                }
                ids
            }
        };
        let mut check = desired.clone();
        check.extend(current.keys().copied());
        check.extend(only);
        let target_id = FieldRef::<T, T::Id>::new("id");
        for group in check.into_iter().collect::<Vec<_>>().chunks(CHOICES_MAX) {
            let count = tx
                .as_actor(target)
                .query::<T>()?
                .filter(target_id.is_in(group.iter().copied()))
                .lock_rows()
                .await?;
            if count != group.len() as u64 {
                return Err(Error::invalid("is not a valid choice"));
            }
        }
        for (k, link_id) in current {
            if !desired.remove(&k) && !tx.as_actor(join).destroy::<J>(link_id).await? {
                return Err(Error::forbidden("cannot remove this link"));
            }
        }
        for k in desired {
            let cs = extra
                .take()
                .unwrap_or_else(Changeset::new)
                .put(self.source, id)
                .put(self.target, k);
            // Even a trusted join may have extra client-supplied foreign keys.
            // Check them as the caller, preserving the transaction's audit actor.
            let changes = crate::resource::drop_hidden_input::<J>(cs.into_raw(), &actor);
            let link =
                crate::repo::create_in_tx_as::<J>(tx, &join, &actor, None, changes, None).await?;
            // A join hook may validate or fill extra columns, but cannot redirect a link.
            if self.target_key(&link)? != k
                || link.rush_column_value(self.source.name()) != Some(id.into())
            {
                return Err(Error::invalid("a join hook changed the relationship"));
            }
        }
        Ok(())
    }

    // A scoped preload cannot express independent policies on the join and the
    // target. Read both through their own scopes, batching keys for SQLite.
    async fn linked_keys(
        self,
        repo: &Repo,
        actor: Actor,
        id: R::Id,
        bounded: bool,
    ) -> Result<BTreeSet<T::Id>> {
        self.check(actor)?;
        read::<R>(repo, actor)?
            .filter_dyn(crate::policy::key_node::<R>(id)?)
            .first()
            .await?
            .ok_or_else(crate::repo::not_found::<R>)?;
        let links = read::<J>(repo, actor)?.filter(self.source.eq(id));
        let links = if bounded {
            links.limit(CHOICES_MAX + 1)
        } else {
            links
        };
        links
            .all()
            .await?
            .iter()
            .map(|link| self.target_key(link))
            .collect()
    }

    async fn related(self, repo: &Repo, actor: Actor, id: R::Id) -> Result<Vec<T>> {
        let keys = self.linked_keys(repo, actor, id, false).await?;
        let mut rows = Vec::new();
        for group in keys.into_iter().collect::<Vec<_>>().chunks(CHOICES_MAX) {
            rows.extend(
                read::<T>(repo, actor)?
                    .filter(FieldRef::<T, T::Id>::new("id").is_in(group.iter().copied()))
                    .all()
                    .await?,
            );
        }
        Ok(rows)
    }

    /// The common implementation for generated forms, JSON and MCP.
    #[doc(hidden)]
    pub async fn selection(
        self,
        repo: &Repo,
        actor: Actor,
        id: R::Id,
        input: SelectionRequest,
    ) -> Result<Selection> {
        self.check(actor)?;
        let parse = |keys: Vec<AnyId>| -> Result<BTreeSet<T::Id>> {
            if keys.len() > CHOICES_MAX {
                return Err(Error::bad_request("too many choices"));
            }
            keys.into_iter()
                .map(|k| {
                    T::Id::try_from(k).map_err(|_| Error::bad_request("invalid relationship id"))
                })
                .collect()
        };
        let change = match input {
            SelectionRequest::Read => None,
            SelectionRequest::Replace(keys) => Some((parse(keys)?, None)),
            SelectionRequest::Compare { original, ids } => {
                Some((parse(ids)?, Some(parse(original)?)))
            }
        };
        if let Some((ids, original)) = change {
            let selected = ids.iter().copied().map(Into::into).collect();
            self.edit(repo, actor, id, Edit::Sync(ids, original))
                .await?;
            return Ok(Selection { ids: selected });
        }
        let keys = self.linked_keys(repo, actor, id, true).await?;
        if keys.len() > CHOICES_MAX {
            return Err(Error::bad_request("too many links to edit"));
        }
        let rows = read::<T>(repo, actor)?
            .filter(FieldRef::<T, T::Id>::new("id").is_in(keys))
            .all()
            .await?;
        let mut ids = rows
            .iter()
            .map(|row| key(row).map(Into::into))
            .collect::<Result<Vec<_>>>()?;
        ids.sort();
        Ok(Selection { ids })
    }
}

// Both handles intentionally expose the same operations. A scoped handle must
// have an actor-aware source, just like ActorRepo::update.
macro_rules! link_methods {
    () => {
        /// Load the opposite endpoints. On an actor handle each of the three
        /// resources applies its own read rules.
        pub async fn related<R: Resource, T: Resource, J: Resource>(
            &self,
            row: &R,
            relation: ManyToManyRef<R, T, J>,
        ) -> Result<Vec<T>> {
            let (repo, actor) = self.link_actor(row)?;
            relation.related(repo, actor, key(row)?).await
        }

        /// Add a link once. An existing row keeps its extra fields.
        pub async fn attach<R: Resource, T: Resource, J: Resource>(
            &self,
            row: &R,
            relation: ManyToManyRef<R, T, J>,
            target: &T,
        ) -> Result<()> {
            self.attach_with(row, relation, target, Changeset::new())
                .await
        }
        /// Set additional join columns only when inserting a link.
        pub async fn attach_with<R: Resource, T: Resource, J: Resource>(
            &self,
            row: &R,
            relation: ManyToManyRef<R, T, J>,
            target: &T,
            changes: Changeset<J>,
        ) -> Result<()> {
            let (repo, actor) = self.link_actor(row)?;
            relation
                .edit(repo, actor, key(row)?, Edit::Attach(key(target)?, changes))
                .await
        }
        /// Remove one link. Both endpoints survive.
        pub async fn detach<R: Resource, T: Resource, J: Resource>(
            &self,
            row: &R,
            relation: ManyToManyRef<R, T, J>,
            target: &T,
        ) -> Result<()> {
            let (repo, actor) = self.link_actor(row)?;
            relation
                .edit(repo, actor, key(row)?, Edit::Detach(key(target)?))
                .await
        }
        /// Save scalar changes and replace links in one transaction. The
        /// source row supplies its original lock_version when it has one.
        pub async fn update_linked<R: Resource, T: Resource, J: Resource>(
            &self,
            row: &R,
            changes: Changeset<R>,
            relation: ManyToManyRef<R, T, J>,
            ids: impl IntoIterator<Item = T::Id>,
        ) -> Result<R> {
            let (repo, actor) = self.link_actor(row)?;
            let id = key(row)?;
            let version = row.rush_lock_version();
            let desired = Edit::Sync(ids.into_iter().collect(), None);
            relation.check(actor)?;
            repo.transaction_as(actor, async move |tx| {
                let updated = if let Some(version) = version {
                    tx.as_actor(actor)
                        .update_with_version(id, version, changes)
                        .await?
                } else {
                    tx.as_actor(actor).update_with(id, changes).await?
                };
                relation.apply(tx, id, actor, desired).await?;
                Ok(updated)
            })
            .await
        }

        /// Replace the set of linked IDs atomically. Retained rows keep their metadata.
        pub async fn sync<R: Resource, T: Resource, J: Resource>(
            &self,
            row: &R,
            relation: ManyToManyRef<R, T, J>,
            ids: impl IntoIterator<Item = T::Id>,
        ) -> Result<()> {
            let (repo, actor) = self.link_actor(row)?;
            relation
                .edit(
                    repo,
                    actor,
                    key(row)?,
                    Edit::Sync(ids.into_iter().collect(), None),
                )
                .await
        }
    };
}

impl Repo {
    fn link_actor<R: Resource>(&self, _: &R) -> Result<(&Repo, Actor)> {
        Ok((self, Actor::System))
    }
    link_methods!();
}
impl ActorRepo<'_> {
    fn link_actor<R: Resource>(&self, _: &R) -> Result<(&Repo, Actor)> {
        self.admit_read::<R>()?;
        Ok((self.repo(), self.actor()))
    }
    link_methods!();
}
