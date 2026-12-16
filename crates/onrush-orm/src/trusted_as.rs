//! A trusted write that still checks the foreign keys of its caller (ADR 0015).
//!
//! A resource that is not actor-aware is written trusted: no owner rule and no read scope
//! applies to its own rows, and the edge `Policy` is its gate. A key that the caller sends can
//! still name a row of an **actor-aware** target, and that row must be one the caller can read.
//! [`TrustedAs`] is the handle for this case. The edges (derived pages, JSON, MCP) use it for a
//! resource that is not actor-aware, so the rule holds whether the written resource has an owner
//! or not.

use std::collections::BTreeMap;

use onrush_core::{Actor, Result};

use crate::action::{
    ActionCall, ActionOutput, ActionRef, Actions, CollectionActionRef, run_collection, run_many,
    run_typed, run_typed_input,
};
use crate::changeset::{Changeset, RawChangeset};
use crate::references::{check_refs, client_refs, may_touch_refs, unchanged_removed};
use crate::repo::{
    Repo, conflict_to_validation, hook_view, not_found, require_owner_present, write_refs,
};
use crate::resource::Resource;
use crate::tx::TxRepo;

/// A trusted handle on a [`Repo`] that checks the client keys of an actor: see
/// [`Repo::trusted_as`].
#[derive(Clone, Copy)]
pub struct TrustedAs<'a> {
    repo: &'a Repo,
    actor: Actor,
}

impl std::fmt::Debug for TrustedAs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrustedAs")
            .field("actor", &self.actor)
            .finish_non_exhaustive()
    }
}

impl Repo {
    /// A trusted write handle that checks the foreign keys that `actor` sends.
    ///
    /// The writes are the trusted writes of [`Repo`]: no owner stamp, no read scope and no
    /// policy of the written resource. A `belongs_to` key from client input (a `cast` value,
    /// an action argument, a `#[rush(references = T)]` input) must name a row that `actor` can
    /// read, as on [`as_actor`](Self::as_actor). A failed key is the field error
    /// `is not a valid choice`. Use it for a resource that is not actor-aware, after your own
    /// gate. `System` checks nothing.
    pub fn trusted_as(&self, actor: Actor) -> TrustedAs<'_> {
        TrustedAs { repo: self, actor }
    }
}

impl<'a> TrustedAs<'a> {
    /// The actor whose keys are checked.
    pub fn actor(&self) -> Actor {
        self.actor
    }

    /// [`Repo::create`], with the keys checked in the transaction of the insert.
    pub async fn create<R: Resource>(&self, params: &BTreeMap<String, String>) -> Result<R> {
        let params = &*crate::resource::writable_params::<R>(params, &self.actor);
        if !R::RUSH_AUDITED && (self.actor.is_system() || !may_touch_refs::<R>(params.keys())) {
            return self.repo.create::<R>(params).await;
        }
        self.create_raw::<R>(R::changeset(params).into_raw()).await
    }

    /// [`Repo::create_with`], with the client keys of `changeset` checked.
    pub async fn create_with<R: Resource>(&self, changeset: Changeset<R>) -> Result<R> {
        let changeset = crate::resource::drop_hidden_input::<R>(changeset.into_raw(), &self.actor);
        if !R::RUSH_AUDITED && (self.actor.is_system() || client_refs::<R>(&changeset).is_empty()) {
            return self
                .repo
                .create_with::<R>(Changeset::from_raw(changeset))
                .await;
        }
        self.create_raw::<R>(changeset).await
    }

    async fn create_raw<R: Resource>(&self, changeset: RawChangeset) -> Result<R> {
        self.repo.ensure_registered::<R>()?;
        let finished = changeset.finish_create::<R>();
        let refs = write_refs::<R>(&self.actor, &finished);
        let changes = finished.apply()?;
        require_owner_present::<R>(&changes)?;
        if refs.is_empty() && !R::RUSH_AUDITED {
            return crate::repo::autocommit_create::<R>(self.repo, &changes).await;
        }
        let actor = self.actor;
        self.repo
            .transaction_as(self.actor, async |tx| {
                check_refs(&mut tx.tx, tx.sqlite, &actor, &refs).await?;
                let (exec, out) = tx.split();
                crate::write::create::<R>(exec, out, &changes, None)
                    .await
                    .map_err(conflict_to_validation::<R>)
            })
            .await
    }

    /// Update only if the stored `#[rush(lock_version)]` still equals `version`.
    /// A stale edit returns a 409 and leaves the row unchanged. Use
    /// [`update_with`](Self::update_with) for an unconditional server-side write.
    pub async fn update_with_version<R: Resource>(
        &self,
        id: R::Id,
        version: i64,
        changeset: Changeset<R>,
    ) -> Result<R> {
        self.repo.ensure_registered::<R>()?;
        let actor = self.actor;
        let changeset = crate::resource::drop_hidden_input::<R>(changeset.into_raw(), &actor);
        self.repo
            .transaction_as(actor, async |tx| {
                update_in_tx::<R>(tx, &actor, id, changeset, false, Some(version)).await
            })
            .await
    }

    /// [`Repo::update`], with the keys checked on the locked row. A key that the row already
    /// holds is not checked.
    pub async fn update<R: Resource>(
        &self,
        id: R::Id,
        params: &BTreeMap<String, String>,
    ) -> Result<R> {
        let params = &*crate::resource::writable_params::<R>(params, &self.actor);
        if let Some(version) = crate::repo::submitted_version::<R>(params)? {
            return self
                .update_with_version(id, version, R::changeset(params))
                .await;
        }
        if !R::RUSH_AUDITED && (self.actor.is_system() || !may_touch_refs::<R>(params.keys())) {
            return self.repo.update::<R>(id, params).await;
        }
        self.repo.ensure_registered::<R>()?;
        let actor = self.actor;
        self.repo
            .transaction_as(self.actor, async |tx| {
                update_in_tx::<R>(tx, &actor, id, R::changeset(params).into_raw(), false, None)
                    .await
            })
            .await
    }

    /// [`Repo::destroy`] as the actor of this handle: an audit row names it. A trusted write
    /// otherwise: no owner rule and no policy of the resource applies.
    pub async fn destroy<R: Resource>(&self, id: R::Id) -> Result<bool> {
        self.repo.destroy_as::<R>(self.actor, id).await
    }

    /// [`Repo::purge`] as the actor of this handle (see [`destroy`](Self::destroy)).
    pub async fn purge<R: Resource>(&self, id: R::Id) -> Result<bool> {
        self.repo.purge_as::<R>(self.actor, id).await
    }

    /// [`Repo::restore`] as the actor of this handle (see [`destroy`](Self::destroy)).
    pub async fn restore<R: Resource>(&self, id: R::Id) -> Result<bool> {
        self.repo.restore_as::<R>(self.actor, id).await
    }

    /// [`Repo::update_with`], with the client keys of `changeset` checked on the locked row.
    pub async fn update_with<R: Resource>(&self, id: R::Id, changeset: Changeset<R>) -> Result<R> {
        let changeset = crate::resource::drop_hidden_input::<R>(changeset.into_raw(), &self.actor);
        if !R::RUSH_AUDITED && (self.actor.is_system() || client_refs::<R>(&changeset).is_empty()) {
            return self
                .repo
                .update_with::<R>(id, Changeset::from_raw(changeset))
                .await;
        }
        self.repo.ensure_registered::<R>()?;
        let actor = self.actor;
        self.repo
            .transaction_as(self.actor, async |tx| {
                update_in_tx::<R>(tx, &actor, id, changeset, false, None).await
            })
            .await
    }

    /// [`Repo::run_with_args`], with the keys of the arguments checked.
    pub async fn run_with_args<R: Actions>(
        &self,
        action: ActionRef<R, impl Sized>,
        id: R::Id,
        args: &BTreeMap<String, String>,
    ) -> Result<R> {
        run_typed::<R>(
            self.repo,
            &Actor::System,
            &self.actor,
            action.name(),
            id,
            args,
            None,
        )
        .await
    }

    /// [`Repo::run_collection_with_args`], with the keys of the arguments checked.
    pub async fn run_collection_with_args<R: Actions, O>(
        &self,
        action: CollectionActionRef<R, O, impl Sized>,
        args: &BTreeMap<String, String>,
    ) -> Result<R> {
        run_collection::<R>(
            self.repo,
            &Actor::System,
            &self.actor,
            action.name(),
            args,
            None,
        )
        .await
    }

    /// [`Repo::run_many_with_args`], with the keys of the arguments checked once for the call.
    pub async fn run_many_with_args<R: Actions>(
        &self,
        action: ActionRef<R, impl Sized>,
        ids: &[R::Id],
        args: &BTreeMap<String, String>,
    ) -> Result<Vec<R>> {
        run_many::<R>(
            self.repo,
            &Actor::System,
            &self.actor,
            action.name(),
            ids,
            args,
            None,
        )
        .await
    }

    /// [`Actions::run`] by name, with the keys checked: what [`Actions::run_as`] calls for a
    /// resource that is not actor-aware. Not public API.
    #[doc(hidden)]
    pub async fn run_call<R: Actions>(
        &self,
        action: &str,
        input: ActionCall<R::Id>,
    ) -> Result<ActionOutput<R>> {
        if self.actor.is_system() {
            return R::run(self.repo, action, input).await;
        }
        if R::__typed_specs().iter().any(|s| s.name == action) {
            return run_typed_input::<R>(self.repo, &Actor::System, &self.actor, action, input)
                .await;
        }
        match action {
            "create" => Ok(ActionOutput::Record(self.create::<R>(&input.params).await?)),
            "update" => {
                let id = input
                    .id
                    .ok_or_else(|| onrush_core::Error::bad_request("`update` requires an id"))?;
                Ok(ActionOutput::Record(
                    self.update::<R>(id, &input.params).await?,
                ))
            }
            "destroy" => {
                let id = input
                    .id
                    .ok_or_else(|| onrush_core::Error::bad_request("`destroy` requires an id"))?;
                if self.destroy::<R>(id).await? {
                    Ok(ActionOutput::Unit)
                } else {
                    Err(onrush_core::Error::not_found("record not found"))
                }
            }
            _ => R::run(self.repo, action, input).await,
        }
    }
}

/// A trusted update of `id` inside `tx`, with the client keys that `actor` sends checked on the
/// locked row: lock, read, finish (hook included), drop the keys the row already holds, check
/// the rest, write. Shared by [`TrustedAs`] and the trusted writes of a child under its parent.
pub(crate) async fn update_in_tx<R: Resource>(
    tx: &mut TxRepo<'_>,
    actor: &Actor,
    id: R::Id,
    changeset: RawChangeset,
    trashed: bool,
    expected: Option<i64>,
) -> Result<R> {
    tx.lock_for_action::<R>(id).await?;
    let found = if trashed {
        R::rush_get_trashed(&mut tx.tx, id).await?
    } else {
        R::rush_get(&mut tx.tx, id).await?
    };
    let current = found.ok_or_else(not_found::<R>)?;
    crate::repo::check_version(&current, expected)?;
    let finished = changeset.finish_update::<R>(hook_view(&current));
    let refs = unchanged_removed(write_refs::<R>(actor, &finished), &current);
    let changes = finished.apply()?;
    check_refs(&mut tx.tx, tx.sqlite, actor, &refs).await?;
    let (exec, out) = tx.split();
    crate::write::update::<R>(exec, out, id, &changes, None, trashed)
        .await
        .map_err(conflict_to_validation::<R>)
}
