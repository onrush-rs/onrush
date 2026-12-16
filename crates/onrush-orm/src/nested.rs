//! An index identifies a control in the submitted form. Only the typed ID
//! identifies a stored row. A missing row is never a request to delete it.
use std::collections::{BTreeMap, BTreeSet};

use crate::{__ChildOf, ActorRepo, Changeset, Repo, Resource, ScopedTx, many::key};
use onrush_core::{Actor, Error, Result};

/// One explicit change to a child of a nested form. Pass the revision shown
/// to the editor for versioned resources and `None` for unversioned ones.
pub enum NestedEdit<C: Resource> {
    /// Insert a new row under the current parent.
    Create(Changeset<C>),
    /// Change fields on an existing row.
    Update {
        id: C::Id,
        version: Option<i64>,
        changes: Changeset<C>,
    },
    /// Remove an existing row using its normal destroy policy.
    Remove { id: C::Id, version: Option<i64> },
}

fn require_version<R: Resource>(version: Option<i64>) -> Result<()> {
    match (R::resource_schema().lock_version, version) {
        (Some(_), Some(v)) if v > 0 => Ok(()),
        (None, None) => Ok(()),
        (Some(_), _) => Err(Error::invalid(
            "Missing or invalid revision. Reload before saving.",
        )),
        (None, Some(_)) => Err(Error::invalid("Unexpected revision.")),
    }
}

async fn change<R: Resource>(
    tx: &mut ScopedTx<'_, '_, '_>,
    id: R::Id,
    version: Option<i64>,
    changes: Changeset<R>,
) -> Result<R> {
    require_version::<R>(version)?;
    match version {
        Some(v) => tx.update_with_version(id, v, changes).await,
        None => tx.update_with(id, changes).await,
    }
}

async fn apply<C: Resource>(
    scope: &mut ScopedTx<'_, '_, '_>,
    edit: NestedEdit<C>,
) -> Result<Option<C>> {
    match edit {
        NestedEdit::Create(changes) => scope.create_with(changes).await.map(Some),
        NestedEdit::Update {
            id,
            version,
            changes,
        } => change(scope, id, version, changes).await.map(Some),
        NestedEdit::Remove { id, version } => {
            require_version::<C>(version)?;
            if version.is_some() {
                let current = scope
                    .fetch_locked::<C>(id)
                    .await?
                    .ok_or_else(crate::repo::not_found::<C>)?;
                crate::repo::check_version(&current, version)?;
            }
            if !scope.destroy::<C>(id).await? {
                return Err(crate::repo::not_found::<C>());
            }
            Ok(None)
        }
    }
}

impl ActorRepo<'_> {
    /// Insert a parent and its children, retaining sparse form indexes on
    /// successes and field errors (for example `lines[7][qty]`).
    pub async fn create_nested_rows<P: Resource, C: Resource + __ChildOf<P>>(
        &self,
        parent: Changeset<P>,
        group: &str,
        rows: BTreeMap<usize, Changeset<C>>,
    ) -> Result<(P, BTreeMap<usize, C>)> {
        self.transaction(async move |tx| {
            let row = tx.create_with(parent).await?;
            let mut scope = tx.under::<P>(key(&row)?).await?;
            let mut saved = BTreeMap::new();
            for (index, child) in rows {
                let child = scope
                    .create_with(child)
                    .await
                    .map_err(|e| e.in_row(group, index))?;
                saved.insert(index, child);
            }
            Ok((row, saved))
        })
        .await
    }

    /// Save a parent edit and the listed child operations atomically.
    /// The parent is locked first. Each child write checks its parent, actor
    /// and revision in the same transaction. Returns created or updated rows
    /// by form index. Omitted children are untouched.
    pub async fn update_nested<P: Resource, C: Resource + __ChildOf<P>>(
        &self,
        id: P::Id,
        version: Option<i64>,
        parent: Changeset<P>,
        group: &str,
        edits: BTreeMap<usize, NestedEdit<C>>,
    ) -> Result<(P, BTreeMap<usize, C>)> {
        let mut ids = BTreeSet::new();
        for (index, edit) in &edits {
            if let NestedEdit::Update { id, .. } | NestedEdit::Remove { id, .. } = edit
                && !ids.insert(*id)
            {
                return Err(Error::invalid("This row occurs twice.").in_row(group, *index));
            }
        }
        self.transaction(async move |tx| {
            let row = change(tx, id, version, parent).await?;
            let mut scope = tx.under::<P>(id).await?;
            let mut saved = BTreeMap::new();
            for (index, edit) in edits {
                if let Some(child) = apply(&mut scope, edit)
                    .await
                    .map_err(|e| e.in_row(group, index))?
                {
                    saved.insert(index, child);
                }
            }
            Ok((row, saved))
        })
        .await
    }
}

impl Repo {
    /// Trusted version of [`ActorRepo::create_nested_rows`].
    pub async fn create_nested_rows<P: Resource, C: Resource + __ChildOf<P>>(
        &self,
        parent: Changeset<P>,
        group: &str,
        rows: BTreeMap<usize, Changeset<C>>,
    ) -> Result<(P, BTreeMap<usize, C>)> {
        self.as_actor(Actor::System)
            .create_nested_rows(parent, group, rows)
            .await
    }

    /// Trusted version of [`ActorRepo::update_nested`].
    pub async fn update_nested<P: Resource, C: Resource + __ChildOf<P>>(
        &self,
        id: P::Id,
        version: Option<i64>,
        parent: Changeset<P>,
        group: &str,
        edits: BTreeMap<usize, NestedEdit<C>>,
    ) -> Result<(P, BTreeMap<usize, C>)> {
        self.as_actor(Actor::System)
            .update_nested(id, version, parent, group, edits)
            .await
    }
}
