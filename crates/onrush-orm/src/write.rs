//! The one write funnel.
//!
//! Every row write the ORM makes goes through a function in this file, and nowhere else: the
//! derive-generated bridges (`rush_create`/`rush_update`/`rush_delete`/`rush_purge`/
//! `rush_restore`) and the bulk executors (`execute_update_all`/`execute_delete_all`/
//! `execute_delete_unless_last`) are called here and only here. Each funnel function runs
//! the write, and on success records a [`ChangeNotice`] on the caller's [`Outbox`]: published
//! straight away for an autocommit write, buffered on the `TxRepo` for a write inside a
//! transaction (see [`crate::changes`]).
//!
//! That is what makes "a new write path forgot to notify" a failing test instead of a stale
//! view: `write_funnel_is_the_only_caller_of_the_bridges` (in this file) scans the source
//! tree and fails if a bridge is called from anywhere else.

use onrush_core::AnyId;
use toasty::Executor;

use crate::audit::{self, AuditChange, AuditTarget, AuditWho};

use crate::aggregate::{
    Cascaded, Conn, Touched, ensure_unreferenced, execute_delete_all, execute_delete_unless_last,
    execute_update_all, read_cascade, read_parent_key,
};
use crate::changes::{
    BulkOp, ChangeKind, ChangeNotice, NoticeBuf, Outbox, parent_of, public_fields, table_key,
};
use crate::query::{FilterNode, SiblingGuard};
use crate::repo::fk_delete_conflict;
use crate::resource::{Changes, Resource};
use crate::value::Value;
use onrush_core::{Error, Result};

/// The guard of the audit trail (ADR 0033): a write to an audited resource must run in a
/// transaction, so the audit row and the write commit or roll back together. The repo and the
/// bulk executors route every audited write into one. This is the net under them: a path that
/// forgot to is a loud error, not a write with no row.
fn require_audit_tx<R: Resource>(out: &Outbox<'_>) -> Result<()> {
    if R::RUSH_AUDITED && !out.in_transaction() {
        return Err(Error::internal(format!(
            "`{}` is `#[rush(audited)]`: a write to it must run in a transaction, so that the \
             audit row and the write commit together. This write path has none",
            R::resource_schema().name
        )));
    }
    Ok(())
}

/// Append the audit row of a one-row write, when `R` is audited.
async fn audit_row<R: Resource>(
    exec: &mut dyn Executor,
    out: &Outbox<'_>,
    id: R::Id,
    parent: Option<AnyId>,
    operation: &str,
    changes: &[AuditChange],
    revision: Option<audit::Revision>,
) -> Result<()> {
    if !R::RUSH_AUDITED {
        return Ok(());
    }
    let id: AnyId = id.into();
    let keys =
        audit::WorkspaceKeys::resolve(exec, R::rush_model_id(), parent.into_iter().collect())
            .await?;
    audit::record_version(
        exec,
        &out.who(),
        table_key::<R>(),
        keys.target(id, parent),
        operation,
        1,
        changes,
        revision,
    )
    .await
}

/// A notice for one row of `R`.
fn row_notice<R: Resource>(
    kind: ChangeKind,
    id: R::Id,
    fields: Vec<String>,
    action: Option<&'static str>,
) -> ChangeNotice {
    let mut notice = ChangeNotice::new(table_key::<R>(), kind);
    notice.ids = vec![id.into()];
    notice.count = 1;
    notice.fields = fields;
    notice.action = action.map(str::to_string);
    notice
}

/// Insert a row. Notice: `Created`, the written columns, the parent key read off the new row,
/// and `action` for a collection action.
/// Runs [`create_in_clock`] with the clock of the repo, so every stamp inside reads it.
pub(crate) async fn create<R: Resource>(
    exec: &mut dyn Executor,
    out: Outbox<'_>,
    changes: &Changes,
    action: Option<&'static str>,
) -> Result<R> {
    let clock = out.hub().clock();
    crate::with_clock(clock, create_in_clock::<R>(exec, out, changes, action)).await
}

async fn create_in_clock<R: Resource>(
    exec: &mut dyn Executor,
    out: Outbox<'_>,
    changes: &Changes,
    action: Option<&'static str>,
) -> Result<R> {
    require_audit_tx::<R>(&out)?;
    crate::invariant::before_create::<R>(exec, &out, changes).await?;
    if crate::invariant::judges::<R>(&out, crate::invariant::CREATE)? {
        // The rule judges the row after the insert. The insert runs in a savepoint that a
        // refusal rolls back, so a caller that catches the error and commits its transaction
        // commits no row that breaks the rule (ADR 0053).
        let mut savepoint = exec
            .transaction()
            .await
            .map_err(crate::repo::map_toasty_err)?;
        let created = create_row::<R>(&mut savepoint, out, changes, action).await;
        return close_savepoint(savepoint, created).await;
    }
    create_row::<R>(exec, out, changes, action).await
}

/// Release `savepoint` on `Ok`, roll it back on `Err`, and return `result`.
async fn close_savepoint<T>(
    savepoint: toasty::db::Transaction<'_>,
    result: Result<T>,
) -> Result<T> {
    match result {
        Ok(value) => {
            savepoint
                .commit()
                .await
                .map_err(crate::repo::map_toasty_err)?;
            Ok(value)
        }
        Err(e) => {
            if let Err(rb) = savepoint.rollback().await {
                tracing::error!(error = %rb, "savepoint rollback of a refused write failed");
            }
            Err(e)
        }
    }
}

/// The insert of [`create_in_clock`]: the sequence number, the row, the invariants, the audit
/// row and the notice.
async fn create_row<R: Resource>(
    exec: &mut dyn Executor,
    mut out: Outbox<'_>,
    changes: &Changes,
    action: Option<&'static str>,
) -> Result<R> {
    if R::rush_sequence().is_some() && !out.in_transaction() {
        return Err(Error::internal(format!(
            "`{}` has a `#[rush(sequence)]` column: a create must run in a transaction, so \
             that the counter and the insert commit together. This write path has none",
            R::resource_schema().name
        )));
    }
    crate::references::check_workspace::<R>(exec, out.in_transaction(), None, changes).await?;
    // A `#[rush(sequence)]` number is taken here, on the same executor as the insert. Every
    // caller that can reach a sequenced resource passes a transaction (see `autocommit_create`).
    let numbered;
    let changes = match R::rush_sequence() {
        Some(spec) => {
            numbered = crate::sequence::assign::<R>(exec, spec, changes).await?;
            &numbered
        }
        None => changes,
    };
    let created = R::rush_create(exec, changes).await?;
    crate::invariant::after_write::<R>(exec, &out, crate::invariant::CREATE, &created).await?;
    if R::RUSH_AUDITED
        && let Some(id) = created.rush_key()
    {
        let fields = audit::diff::<R>(None, changes, true);
        audit_row::<R>(
            exec,
            &out,
            id,
            parent_of(&created),
            action.unwrap_or("create"),
            &fields,
            created.rush_snapshot()?.map(|after| audit::Revision {
                before: None,
                after,
            }),
        )
        .await?;
    }
    if out.active()
        && let Some(id) = created.rush_key()
    {
        let mut notice = row_notice::<R>(
            ChangeKind::Created,
            id,
            public_fields::<R>(changes.keys()),
            action,
        );
        notice.parent = parent_of(&created);
        out.record(notice);
    }
    Ok(created)
}

/// Refuse a write that changes the `#[rush(sequence)]` number of a stored row, or its scope
/// column. A moved number (or a row moved to another scope) could equal a number that the
/// counter hands out later: the unique index would then refuse every later create of that
/// scope, because the refused create rolls the counter back to the same number.
fn refuse_sequence_change<'a, R: Resource>(
    mut fields: impl Iterator<Item = &'a String>,
) -> Result<()> {
    let Some(spec) = R::rush_sequence() else {
        return Ok(());
    };
    match fields.find(|name| *name == spec.field || Some(name.as_str()) == spec.scope) {
        None => Ok(()),
        Some(name) => Err(Error::internal(format!(
            "`{}.{name}` is fixed when the row is created (`#[rush(sequence)]` numbers `{}`): \
             an update cannot change it",
            R::resource_schema().name,
            spec.field,
        ))),
    }
}

/// Refuse reassignment even on trusted writes, hooks and bulk updates.
fn refuse_workspace_move<'a, R: Resource>(fields: impl Iterator<Item = &'a String>) -> Result<()> {
    if R::rush_workspace_parent().is_some() && moves_parent::<R>(fields) {
        return Err(Error::invalid("a workspace key cannot change"));
    }
    Ok(())
}

fn moves_parent<'a, R: Resource>(mut fields: impl Iterator<Item = &'a String>) -> bool {
    R::RUSH_PARENT.is_some_and(|link| fields.any(|name| name == link.field))
}

/// Update a row. Notice: `Updated`, the written columns (private ones removed), the parent
/// key read off the updated row, and `action` for a member action. An update with no
/// changes records nothing. An update that moves the row to another parent records a second
/// notice for the old parent (read before the write, one extra `SELECT` only then), so the
/// old parent's list drops the row.
/// Runs [`update_in_clock`] with the clock of the repo, so every stamp inside reads it.
///
/// `trashed` writes a soft-deleted row (`with_trashed`, ADR 0052): the row is found with the
/// soft-delete column set, and stays soft-deleted. Without it, a soft-deleted row is the plain
/// `404`, with a log line for the developer ([`crate::repo::missing_row`]).
pub(crate) async fn update<R: Resource>(
    exec: &mut dyn Executor,
    out: Outbox<'_>,
    id: R::Id,
    changes: &Changes,
    action: Option<&'static str>,
    trashed: bool,
) -> Result<R> {
    let clock = out.hub().clock();
    crate::with_clock(
        clock,
        update_in_clock::<R>(exec, out, id, changes, action, trashed),
    )
    .await
}

async fn update_in_clock<R: Resource>(
    exec: &mut dyn Executor,
    out: Outbox<'_>,
    id: R::Id,
    changes: &Changes,
    action: Option<&'static str>,
    trashed: bool,
) -> Result<R> {
    require_audit_tx::<R>(&out)?;
    refuse_sequence_change::<R>(changes.keys())?;
    crate::invariant::before_update::<R>(exec, &out, id, changes).await?;
    if crate::invariant::judges::<R>(&out, crate::invariant::UPDATE)? {
        // As in `create_in_clock`: a refusal rolls the update back to the savepoint.
        let mut savepoint = exec
            .transaction()
            .await
            .map_err(crate::repo::map_toasty_err)?;
        let updated = update_row::<R>(&mut savepoint, out, id, changes, action, trashed).await;
        return close_savepoint(savepoint, updated).await;
    }
    update_row::<R>(exec, out, id, changes, action, trashed).await
}

/// The write of [`update_in_clock`]: the row, the invariants, the audit row and the notices.
async fn update_row<R: Resource>(
    exec: &mut dyn Executor,
    mut out: Outbox<'_>,
    id: R::Id,
    changes: &Changes,
    action: Option<&'static str>,
    trashed: bool,
) -> Result<R> {
    refuse_workspace_move::<R>(changes.keys())?;
    crate::references::check_workspace::<R>(exec, out.in_transaction(), Some(id), changes).await?;
    let moved_from = if moves_parent::<R>(changes.keys()) {
        parent_before::<R>(exec, &out, id).await
    } else {
        None
    };
    // The stored row, for the before values of the audit row (the caller locked it).
    let mut before = None;
    let stored = if R::RUSH_AUDITED {
        let row = if trashed {
            R::rush_get_trashed(exec, id).await?
        } else {
            R::rush_get(exec, id).await?
        };
        if let Some(row) = &row {
            before = row.rush_snapshot()?;
        }
        row.map(|row| row.rush_current_values())
    } else {
        None
    };
    let updated = if trashed {
        R::rush_update_trashed(exec, id, changes).await?
    } else {
        match R::rush_update(exec, id, changes).await {
            Err(Error::NotFound(_)) => return Err(crate::repo::missing_row::<R>(exec, id).await),
            other => other?,
        }
    };
    crate::invariant::after_write::<R>(exec, &out, crate::invariant::UPDATE, &updated).await?;
    if R::RUSH_AUDITED && !changes.is_empty() {
        let fields = audit::diff::<R>(stored.as_ref(), changes, false);
        if !fields.is_empty() || R::RUSH_HISTORY {
            audit_row::<R>(
                exec,
                &out,
                id,
                parent_of(&updated),
                action.unwrap_or("update"),
                &fields,
                updated
                    .rush_snapshot()?
                    .map(|after| audit::Revision { before, after }),
            )
            .await?;
        }
    }
    if out.active() && !changes.is_empty() {
        let mut notice = row_notice::<R>(
            ChangeKind::Updated,
            id,
            public_fields::<R>(changes.keys()),
            action,
        );
        notice.parent = parent_of(&updated);
        if moved_from.is_some() && moved_from != notice.parent {
            let mut left = notice.clone();
            left.parent = moved_from;
            out.record(left);
        }
        out.record(notice);
    }
    Ok(updated)
}

/// The parent key of a row about to be destroyed, purged or restored, read before the write
/// (a hard delete leaves nothing to read after it, and these writes return only a `bool`):
/// one extra `SELECT` for a parent-scoped resource, nothing for any other.
async fn parent_before<R: Resource>(
    exec: &mut dyn Executor,
    out: &Outbox<'_>,
    id: R::Id,
) -> Option<AnyId> {
    if R::RUSH_PARENT.is_some() && (out.active() || R::RUSH_AUDITED) {
        read_parent_key::<R>(exec, id, out.in_transaction()).await
    } else {
        None
    }
}

/// What a real `DELETE` of row `id` does to the children of `R`, read before it runs (the
/// engine plans the cascade inside the delete and reports nothing back). Nothing is read when
/// notices are off, or for a resource without relations.
async fn cascade_before<R: Resource>(
    exec: &mut dyn Executor,
    out: &Outbox<'_>,
    id: R::Id,
) -> Result<Vec<Cascaded>> {
    // The audit trail reads the cascade too, whether or not a notice would be sent.
    if out.active() || audit::any_audited() {
        read_cascade::<R>(exec, id, out.in_transaction()).await
    } else {
        Ok(Vec::new())
    }
}

/// The audit rows of the rows a cascade removed or detached, for each table that is audited.
/// A row that a cascade deleted is `cascade_destroy`, and one that it detached (a nullable
/// foreign key set to `NULL`) is `cascade_detach`. A table past the cap of ids gets one summary
/// row (`*`) with the row count.
async fn audit_cascade(
    exec: &mut dyn Executor,
    who: &AuditWho,
    cascade: &[Cascaded],
) -> Result<()> {
    for level in cascade.iter().filter(|level| level.audited) {
        let (operation, changes) = match &level.detached {
            Some(columns) => (
                "cascade_detach",
                columns
                    .iter()
                    .map(|column| AuditChange {
                        field: column.clone(),
                        before: None,
                        after: Some(serde_json::Value::Null),
                        redacted: false,
                    })
                    .collect::<Vec<_>>(),
            ),
            None => ("cascade_destroy", Vec::new()),
        };
        match &level.ids {
            Some(rows) => {
                for row in rows {
                    audit::record(
                        exec,
                        who,
                        &level.table,
                        level.workspaces.target(row.id, row.parent),
                        operation,
                        1,
                        &changes,
                    )
                    .await?;
                }
            }
            None => {
                audit::record(
                    exec,
                    who,
                    &level.table,
                    AuditTarget {
                        row: "*".to_string(),
                        workspace: None,
                    },
                    operation,
                    level.rows,
                    &changes,
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// The notices of the rows a cascade removed or detached, as a direct bulk write on each child
/// table would report them: precise ids and parent for a table within the cap, one coarse
/// `Bulk` notice above it. They join the notice of the row that caused them in the same outbox,
/// so a rolled-back transaction sends none.
fn cascade_notices(cascade: Vec<Cascaded>) -> Vec<ChangeNotice> {
    let mut notices = Vec::new();
    for row in cascade {
        let (op, fields) = if let Some(columns) = row.detached {
            (BulkOp::Update, columns)
        } else if row.soft_delete.is_some() {
            // The engine hard-deletes a cascaded row, even one that soft-deletes itself.
            (BulkOp::Purge, Vec::new())
        } else {
            (BulkOp::Destroy, Vec::new())
        };
        let touched = Touched {
            rows: row.rows,
            ids: row.ids,
        };
        notices.extend(bulk_notices_for(
            &row.table,
            touched,
            op,
            fields,
            BulkNotice::default(),
        ));
    }
    notices
}

/// The user whose read rules decide how much a refused delete may say about the blocking rows:
/// the actor of a transaction opened for a user. A trusted write (no actor, or `System`) gets
/// `None`, so the message never counts rows that a read rule hides.
fn blocker_viewer(out: &Outbox<'_>) -> Option<onrush_core::Actor> {
    Some(out.who().actor).filter(|actor| actor.user_any_id().is_some())
}

/// Destroy a row (a soft delete hides it). Notice: `Destroyed` with the row's parent key,
/// only when a row was removed.
/// Runs [`delete_in_clock`] with the clock of the repo, so every stamp inside reads it.
pub(crate) async fn delete<R: Resource>(
    exec: &mut dyn Executor,
    out: Outbox<'_>,
    id: R::Id,
) -> Result<bool> {
    let clock = out.hub().clock();
    crate::with_clock(clock, delete_in_clock::<R>(exec, out, id)).await
}

async fn delete_in_clock<R: Resource>(
    exec: &mut dyn Executor,
    mut out: Outbox<'_>,
    id: R::Id,
) -> Result<bool> {
    require_audit_tx::<R>(&out)?;
    let touches =
        crate::invariant::before_member::<R>(exec, &out, id, crate::invariant::DESTROY).await?;
    let parent = parent_before::<R>(exec, &out, id).await;
    // A soft delete stamps a column and cascades nowhere; only a real `DELETE` does.
    let cascade = if R::soft_delete_field().is_none() {
        cascade_before::<R>(exec, &out, id).await?
    } else {
        Vec::new()
    };
    if !out.in_transaction() && cascade.iter().any(|level| level.audited) {
        return Err(audit_cascade_outside_tx::<R>());
    }
    // A real `DELETE` can meet a foreign key that another table requires: say which one.
    if R::soft_delete_field().is_none() {
        ensure_unreferenced::<R>(
            exec,
            id,
            out.in_transaction(),
            blocker_viewer(&out).as_ref(),
        )
        .await?;
    }
    let removed = R::rush_delete(exec, id).await.map_err(fk_delete_conflict)?;
    if removed {
        touches.record(&out);
        audit_row::<R>(exec, &out, id, parent, "destroy", &[], None).await?;
        audit_cascade(exec, &out.who(), &cascade).await?;
    }
    if removed && out.active() {
        let mut notice = row_notice::<R>(ChangeKind::Destroyed, id, Vec::new(), None);
        notice.parent = parent;
        // One write, one batch: an autocommit delete publishes it as one envelope.
        let mut notices = vec![notice];
        notices.extend(cascade_notices(cascade));
        out.record_all(notices);
    }
    Ok(removed)
}

/// Hard-delete a row. Notice: `Purged` with the row's parent key, only when a row was removed.
/// Runs [`purge_in_clock`] with the clock of the repo, so every stamp inside reads it.
pub(crate) async fn purge<R: Resource>(
    exec: &mut dyn Executor,
    out: Outbox<'_>,
    id: R::Id,
) -> Result<bool> {
    let clock = out.hub().clock();
    crate::with_clock(clock, purge_in_clock::<R>(exec, out, id)).await
}

async fn purge_in_clock<R: Resource>(
    exec: &mut dyn Executor,
    mut out: Outbox<'_>,
    id: R::Id,
) -> Result<bool> {
    require_audit_tx::<R>(&out)?;
    let touches =
        crate::invariant::before_member::<R>(exec, &out, id, crate::invariant::DESTROY).await?;
    let parent = parent_before::<R>(exec, &out, id).await;
    let cascade = cascade_before::<R>(exec, &out, id).await?;
    if !out.in_transaction() && cascade.iter().any(|level| level.audited) {
        return Err(audit_cascade_outside_tx::<R>());
    }
    ensure_unreferenced::<R>(
        exec,
        id,
        out.in_transaction(),
        blocker_viewer(&out).as_ref(),
    )
    .await?;
    let removed = R::rush_purge(exec, id).await.map_err(fk_delete_conflict)?;
    if removed {
        touches.record(&out);
        audit_row::<R>(exec, &out, id, parent, "purge", &[], None).await?;
        audit_cascade(exec, &out.who(), &cascade).await?;
    }
    if removed && out.active() {
        let mut notice = row_notice::<R>(ChangeKind::Purged, id, Vec::new(), None);
        notice.parent = parent;
        // One write, one batch: an autocommit delete publishes it as one envelope.
        let mut notices = vec![notice];
        notices.extend(cascade_notices(cascade));
        out.record_all(notices);
    }
    Ok(removed)
}

/// Restore a soft-deleted row. Notice: `Restored` with the row's parent key, only when a row
/// came back.
/// Runs [`restore_in_clock`] with the clock of the repo, so every stamp inside reads it.
pub(crate) async fn restore<R: Resource>(
    exec: &mut dyn Executor,
    out: Outbox<'_>,
    id: R::Id,
) -> Result<bool> {
    let clock = out.hub().clock();
    crate::with_clock(clock, restore_in_clock::<R>(exec, out, id)).await
}

async fn restore_in_clock<R: Resource>(
    exec: &mut dyn Executor,
    mut out: Outbox<'_>,
    id: R::Id,
) -> Result<bool> {
    require_audit_tx::<R>(&out)?;
    let touches =
        crate::invariant::before_member::<R>(exec, &out, id, crate::invariant::UPDATE).await?;
    let parent = parent_before::<R>(exec, &out, id).await;
    let restored = R::rush_restore(exec, id).await?;
    if restored {
        touches.record(&out);
        audit_row::<R>(exec, &out, id, parent, "restore", &[], None).await?;
    }
    if restored && out.active() {
        let mut notice = row_notice::<R>(ChangeKind::Restored, id, Vec::new(), None);
        notice.parent = parent;
        out.record(notice);
    }
    Ok(restored)
}

/// A row notice of a parent-scoped `R` that does not know the parent key goes to the resource
/// topic and the record topics only. No parent topic gets it, so a parent view (a
/// `subscribe_child_changes` view, the index stream of a nested `live;` mount) would not hear it.
/// For such a notice, this records a coarse bulk notice too, with no parent. Every parent view
/// listens on the bulk topic, so it hears that one and reads again.
fn record_reaching_parent_views<R: Resource>(out: &mut Outbox<'_>, notice: ChangeNotice) {
    let unparented = R::RUSH_PARENT.is_some()
        && notice.parent.is_none()
        && !matches!(notice.kind, ChangeKind::Bulk(_));
    let coarse = unparented.then(|| {
        let op = match notice.kind {
            ChangeKind::Updated => BulkOp::Update,
            ChangeKind::Destroyed => BulkOp::Destroy,
            ChangeKind::Purged => BulkOp::Purge,
            _ => BulkOp::Mixed,
        };
        // A count of at least one: `Bulk(Mixed)` with a count of zero is a resync.
        bulk_notice::<R>(op, notice.count.max(1), notice.fields.clone())
    });
    out.record(notice);
    if let Some(coarse) = coarse {
        out.record(coarse);
    }
}

/// The manual escape hatch ([`Repo::notify_changed_now`], `TxRepo::notify_changed`): a notice
/// for a write the ORM did not make, with the ids the caller names and no columns.
pub(crate) fn manual<R: Resource>(
    mut out: Outbox<'_>,
    kind: ChangeKind,
    ids: impl IntoIterator<Item = R::Id>,
) {
    if !out.active() {
        return;
    }
    let mut notice = ChangeNotice::new(table_key::<R>(), kind);
    notice.ids = ids.into_iter().map(Into::into).collect();
    notice.count = (notice.ids.len() as u64).max(u64::from(matches!(kind, ChangeKind::Bulk(_))));
    if matches!(kind, ChangeKind::Bulk(_)) {
        notice.ids.clear();
    }
    record_reaching_parent_views::<R>(&mut out, notice);
}

/// What a bulk write reports when it removes or writes rows without naming them.
fn bulk_notice<R: Resource>(op: BulkOp, rows: u64, fields: Vec<String>) -> ChangeNotice {
    bulk_notice_for(table_key::<R>(), op, rows, fields)
}

/// [`bulk_notice`] for a table the caller knows by name (a cascaded child has no type here).
fn bulk_notice_for(table: &str, op: BulkOp, rows: u64, fields: Vec<String>) -> ChangeNotice {
    let mut notice = ChangeNotice::new(table, ChangeKind::Bulk(op));
    notice.count = rows;
    notice.fields = fields;
    notice
}

/// How a bulk write reports its rows: whether to collect the ids it touched, and the parent
/// the query was confined to (`ActorRepo::under`), which a coarse notice still names.
#[derive(Clone, Copy, Default)]
pub(crate) struct BulkNotice {
    /// Collect the touched ids with `RETURNING` (the default); `false` is
    /// [`Query::coarse_notice`](crate::Query::coarse_notice).
    pub(crate) ids: bool,
    pub(crate) parent: Option<AnyId>,
    /// The actor of a scoped query (`ActorRepo::query`, `ScopedTx::query`). `None`: the
    /// transaction's own, or `System` outside one.
    pub(crate) who: Option<AuditWho>,
}

/// The notices of a bulk write: one precise notice per parent group when the statement named
/// the rows (`kind` with their ids and `fields`), else one coarse [`ChangeKind::Bulk`]
/// notice with the row count and, for a parent-scoped query, its parent.
fn bulk_notices<R: Resource>(
    touched: Touched,
    op: BulkOp,
    fields: Vec<String>,
    bulk: BulkNotice,
) -> Vec<ChangeNotice> {
    bulk_notices_for(table_key::<R>(), touched, op, fields, bulk)
}

/// [`bulk_notices`] for a table the caller knows by name.
fn bulk_notices_for(
    table: &str,
    touched: Touched,
    op: BulkOp,
    fields: Vec<String>,
    bulk: BulkNotice,
) -> Vec<ChangeNotice> {
    let kind = match op {
        BulkOp::Update => ChangeKind::Updated,
        BulkOp::Destroy => ChangeKind::Destroyed,
        BulkOp::Purge => ChangeKind::Purged,
        BulkOp::Mixed => ChangeKind::Bulk(BulkOp::Mixed),
    };
    let Some(rows) = touched.ids.filter(|rows| !rows.is_empty()) else {
        let mut coarse = bulk_notice_for(table, op, touched.rows, fields);
        coarse.parent = bulk.parent;
        return vec![coarse];
    };
    // Rows are grouped by parent (first seen first), one notice each.
    let mut groups: Vec<(Option<AnyId>, Vec<AnyId>)> = Vec::new();
    for row in rows {
        match groups.iter_mut().find(|(parent, _)| *parent == row.parent) {
            Some((_, ids)) => ids.push(row.id),
            None => groups.push((row.parent, vec![row.id])),
        }
    }
    groups
        .into_iter()
        .map(|(parent, ids)| {
            let mut precise = ChangeNotice::new(table, kind);
            precise.count = ids.len() as u64;
            precise.ids = ids;
            precise.fields = fields.clone();
            precise.parent = parent;
            precise
        })
        .collect()
}

/// Who a bulk write is made by: the query's own actor (a scoped query), else the transaction's.
fn bulk_who(out: &Outbox<'_>, bulk: &BulkNotice) -> AuditWho {
    bulk.who.unwrap_or_else(|| out.who())
}

/// The audit rows of a bulk write: one for each row it touched when it named them (at most
/// [`MAX_BULK_IDS`](crate::changes::MAX_BULK_IDS)), else one summary row (`*`) with the row
/// count. A bulk write reads no row before it writes, so an update records the values it wrote
/// and no before values.
async fn audit_bulk<R: Resource>(
    exec: &mut dyn Executor,
    who: &AuditWho,
    operation: &str,
    touched: &Touched,
    parent: Option<AnyId>,
    changes: &[AuditChange],
) -> Result<()> {
    let table = table_key::<R>();
    let parents = touched
        .ids
        .iter()
        .flatten()
        .filter_map(|row| row.parent)
        .chain(parent)
        .collect();
    let keys = audit::WorkspaceKeys::resolve(exec, R::rush_model_id(), parents).await?;
    match &touched.ids {
        Some(rows) => {
            for row in rows {
                audit::record(
                    exec,
                    who,
                    table,
                    keys.target(row.id, row.parent.or(parent)),
                    operation,
                    1,
                    changes,
                )
                .await?;
            }
            Ok(())
        }
        None => {
            audit::record(
                exec,
                who,
                table,
                AuditTarget {
                    row: "*".to_string(),
                    workspace: keys.key(None, parent),
                },
                operation,
                touched.rows,
                changes,
            )
            .await
        }
    }
}

/// Run a bulk write of an audited resource in a transaction of its own, when the connection is
/// a pooled one: the audit rows commit with the write, or not at all. Inside the caller's
/// transaction this does nothing: the write joins it.
macro_rules! in_audit_tx {
    ($conn:expr, $out:expr, $bulk:expr, $run:ident($($arg:expr),* $(,)?)) => {{
        if R::RUSH_AUDITED && !$conn.in_tx() {
            let who = bulk_who(&$out, &$bulk);
            let backend = $conn.raw_backend();
            let mut tx = $conn.begin().await?;
            let mut buf = NoticeBuf::for_who(who);
            let hub = $out.hub();
            let done = {
                let mut inner = Conn::tx(&mut tx, backend);
                $run::<R>(&mut inner, Outbox::buffered(hub, &mut buf), $($arg),*).await
            };
            return match done {
                Ok(rows) => {
                    tx.commit().await.map_err(crate::repo::map_toasty_err)?;
                    $out.record_all(buf.into_batch());
                    Ok(rows)
                }
                Err(e) => {
                    let _ = tx.rollback().await;
                    Err(e)
                }
            };
        }
    }};
}

/// One bulk `UPDATE` (one statement, on a pooled connection or the caller's transaction). Notice: when the statement names its rows
/// (at most [`MAX_BULK_IDS`](crate::changes::MAX_BULK_IDS), `RETURNING`), a precise `Updated`
/// (or `Destroyed`, for a soft-delete `destroy_all`) with their ids; past the cap, or with ids
/// off, `Bulk(op)` with the row count and the written columns. Only when `rows > 0` -- or,
/// when the caller names the one row it wrote by key (`precise`, the attachments' pk-filtered
/// write), a precise `Updated`.
///
/// An audited resource writes its audit rows in the same transaction: a pooled connection opens
/// one for the write.
/// Runs [`bulk_update_in_clock`] with the clock of the repo, so every stamp inside reads it.
pub(crate) async fn bulk_update<R: Resource>(
    conn: &mut Conn<'_>,
    out: Outbox<'_>,
    filters: &[FilterNode],
    sets: &[(String, Value)],
    op: BulkOp,
    precise: Option<AnyId>,
    bulk: BulkNotice,
) -> Result<u64> {
    if precise.is_none() {
        // A pk-filtered write (an attachment column) is not an `update_all`.
        let (bit, what) = match op {
            BulkOp::Destroy => (crate::invariant::DESTROY, "destroy_all"),
            _ => (crate::invariant::UPDATE, "update_all"),
        };
        crate::invariant::refuse_bulk::<R>(&out, bit, what)?;
    }
    let clock = out.hub().clock();
    crate::with_clock(
        clock,
        bulk_update_in_clock::<R>(conn, out, filters, sets, op, precise, bulk),
    )
    .await
}

async fn bulk_update_in_clock<R: Resource>(
    conn: &mut Conn<'_>,
    mut out: Outbox<'_>,
    filters: &[FilterNode],
    sets: &[(String, Value)],
    op: BulkOp,
    precise: Option<AnyId>,
    bulk: BulkNotice,
) -> Result<u64> {
    in_audit_tx!(
        conn,
        out,
        bulk,
        bulk_update_in(filters, sets, op, precise, bulk)
    );
    bulk_update_in::<R>(conn, out, filters, sets, op, precise, bulk).await
}

async fn bulk_update_in<R: Resource>(
    conn: &mut Conn<'_>,
    mut out: Outbox<'_>,
    filters: &[FilterNode],
    sets: &[(String, Value)],
    op: BulkOp,
    precise: Option<AnyId>,
    bulk: BulkNotice,
) -> Result<u64> {
    // A bulk move to another parent cannot name the old parents (`RETURNING` reads the new
    // row), so it stays coarse and without a parent: the bulk topic reaches every parent view.
    refuse_sequence_change::<R>(sets.iter().map(|(name, _)| name))?;
    crate::references::check_workspace_bulk::<R>(sets)?;
    refuse_workspace_move::<R>(sets.iter().map(|(name, _)| name))?;
    let moves = moves_parent::<R>(sets.iter().map(|(name, _)| name));
    let collect = out.active() && precise.is_none() && bulk.ids && !moves;
    // The audit trail names every row, whatever the notice does.
    let collect_audit = R::RUSH_AUDITED;
    let mut touched =
        execute_update_all::<R>(conn, filters, sets, collect || collect_audit).await?;
    let rows = touched.rows;
    if rows > 0 && R::RUSH_AUDITED {
        let who = bulk_who(&out, &bulk);
        let (operation, changes) = match op {
            BulkOp::Destroy => ("destroy", Vec::new()),
            _ => {
                let written: crate::resource::Changes = sets.iter().cloned().collect();
                ("update", audit::diff::<R>(None, &written, false))
            }
        };
        if op == BulkOp::Destroy || !changes.is_empty() {
            audit_bulk::<R>(
                conn.exec(),
                &who,
                operation,
                &touched,
                bulk.parent,
                &changes,
            )
            .await?;
        }
    }
    if !collect {
        // Audit-only ids must not turn a coarse notice into a precise one.
        touched.ids = None;
    }
    if rows > 0 && out.active() {
        match precise {
            Some(id) => {
                let mut notice = ChangeNotice::new(table_key::<R>(), ChangeKind::Updated);
                notice.ids = vec![id];
                notice.count = 1;
                notice.fields = public_fields::<R>(sets.iter().map(|(name, _)| name));
                record_reaching_parent_views::<R>(&mut out, notice);
            }
            None => {
                let fields = match op {
                    BulkOp::Update => public_fields::<R>(sets.iter().map(|(name, _)| name)),
                    _ => Vec::new(),
                };
                let bulk = if moves {
                    BulkNotice {
                        parent: None,
                        ..bulk
                    }
                } else {
                    bulk
                };
                out.record_all(bulk_notices::<R>(touched, op, fields, bulk));
            }
        }
    }
    Ok(rows)
}

/// One bulk `DELETE` (one statement, or one transaction or savepoint for a cascade). Notice: a precise `Destroyed`/`Purged` with
/// the removed ids when the statement named them (`RETURNING`, at most
/// [`MAX_BULK_IDS`](crate::changes::MAX_BULK_IDS)), else `Bulk(op)` with the row count; only
/// when `rows > 0`.
/// Runs [`bulk_delete_in_clock`] with the clock of the repo, so every stamp inside reads it.
pub(crate) async fn bulk_delete<R: Resource>(
    conn: &mut Conn<'_>,
    out: Outbox<'_>,
    filters: &[FilterNode],
    op: BulkOp,
    bulk: BulkNotice,
) -> Result<u64> {
    let what = if op == BulkOp::Purge {
        "purge_all"
    } else {
        "destroy_all"
    };
    crate::invariant::refuse_bulk::<R>(&out, crate::invariant::DESTROY, what)?;
    let clock = out.hub().clock();
    crate::with_clock(
        clock,
        bulk_delete_in_clock::<R>(conn, out, filters, op, bulk),
    )
    .await
}

async fn bulk_delete_in_clock<R: Resource>(
    conn: &mut Conn<'_>,
    mut out: Outbox<'_>,
    filters: &[FilterNode],
    op: BulkOp,
    bulk: BulkNotice,
) -> Result<u64> {
    in_audit_tx!(conn, out, bulk, bulk_delete_in(filters, op, bulk));
    bulk_delete_in::<R>(conn, out, filters, op, bulk).await
}

async fn bulk_delete_in<R: Resource>(
    conn: &mut Conn<'_>,
    mut out: Outbox<'_>,
    filters: &[FilterNode],
    op: BulkOp,
    bulk: BulkNotice,
) -> Result<u64> {
    let audit_any = R::RUSH_AUDITED || audit::any_audited();
    let notice_ids = out.active() && bulk.ids;
    let (mut touched, cascade) = execute_delete_all::<R>(
        conn,
        filters,
        notice_ids || R::RUSH_AUDITED,
        out.active() || audit_any,
    )
    .await
    .map_err(fk_delete_conflict)?;
    let rows = touched.rows;
    if rows > 0 {
        let who = bulk_who(&out, &bulk);
        if !out.in_transaction() && cascade.iter().any(|level| level.audited) {
            return Err(audit_cascade_outside_tx::<R>());
        }
        if R::RUSH_AUDITED {
            let operation = if op == BulkOp::Purge {
                "purge"
            } else {
                "destroy"
            };
            audit_bulk::<R>(conn.exec(), &who, operation, &touched, bulk.parent, &[]).await?;
        }
        audit_cascade(conn.exec(), &who, &cascade).await?;
    }
    if !notice_ids {
        touched.ids = None;
    }
    if rows > 0 && out.active() {
        // The rows' own notices first, then the rows they took with them: one batch.
        let mut notices = bulk_notices::<R>(touched, op, Vec::new(), bulk);
        notices.extend(cascade_notices(cascade));
        out.record_all(notices);
    }
    Ok(rows)
}

/// The error of a write that would audit a cascaded child of an audited table outside a
/// transaction.
fn audit_cascade_outside_tx<R: Resource>() -> Error {
    Error::internal(format!(
        "deleting `{}` cascades into an audited resource, so the delete must run in a \
         transaction (`repo.transaction`), where the audit rows commit with it",
        R::resource_schema().name
    ))
}

/// The guarded single-row delete, which runs its own transaction (a savepoint inside the
/// caller's). Notice: `Destroyed` once the write is done, only when one row was removed (`Bulk(Destroy)` if the
/// row's key could not be read back as an id).
/// Runs [`delete_unless_last_in_clock`] with the clock of the repo, so every stamp inside reads it.
pub(crate) async fn delete_unless_last<R: Resource>(
    conn: &mut Conn<'_>,
    out: Outbox<'_>,
    filters: &[FilterNode],
    guard: SiblingGuard,
    sibling_field: &'static str,
    seed: Option<&FilterNode>,
    bulk: BulkNotice,
) -> Result<u64> {
    crate::invariant::refuse_bulk::<R>(&out, crate::invariant::DESTROY, "delete_unless_last")?;
    let clock = out.hub().clock();
    crate::with_clock(
        clock,
        delete_unless_last_in_clock::<R>(conn, out, filters, guard, sibling_field, seed, bulk),
    )
    .await
}

async fn delete_unless_last_in_clock<R: Resource>(
    conn: &mut Conn<'_>,
    mut out: Outbox<'_>,
    filters: &[FilterNode],
    guard: SiblingGuard,
    sibling_field: &'static str,
    seed: Option<&FilterNode>,
    bulk: BulkNotice,
) -> Result<u64> {
    in_audit_tx!(
        conn,
        out,
        bulk,
        delete_unless_last_in(filters, guard, sibling_field, seed, bulk)
    );
    delete_unless_last_in::<R>(conn, out, filters, guard, sibling_field, seed, bulk).await
}

async fn delete_unless_last_in<R: Resource>(
    conn: &mut Conn<'_>,
    mut out: Outbox<'_>,
    filters: &[FilterNode],
    guard: SiblingGuard,
    sibling_field: &'static str,
    seed: Option<&FilterNode>,
    bulk: BulkNotice,
) -> Result<u64> {
    let (rows, target, cascade) =
        execute_delete_unless_last::<R>(conn, filters, guard, sibling_field, seed)
            .await
            .map_err(fk_delete_conflict)?;
    let id = target.as_ref().map(|row| row.id);
    if rows > 0 {
        let who = bulk_who(&out, &bulk);
        if !out.in_transaction() && cascade.iter().any(|level| level.audited) {
            return Err(audit_cascade_outside_tx::<R>());
        }
        if R::RUSH_AUDITED {
            let touched = Touched {
                rows,
                ids: target.map(|row| vec![row]),
            };
            audit_bulk::<R>(conn.exec(), &who, "destroy", &touched, bulk.parent, &[]).await?;
        }
        audit_cascade(conn.exec(), &who, &cascade).await?;
    }
    if rows > 0 && out.active() {
        let mut notice = match id {
            Some(id) => {
                let mut notice = ChangeNotice::new(table_key::<R>(), ChangeKind::Destroyed);
                notice.ids = vec![id];
                notice.count = 1;
                notice
            }
            None => bulk_notice::<R>(BulkOp::Destroy, rows, Vec::new()),
        };
        notice.parent = None;
        record_reaching_parent_views::<R>(&mut out, notice);
        // The rows the delete took with it: one batch with the row's own notice.
        out.record_all(cascade_notices(cascade));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    /// Every source file under `dir`, recursively.
    fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("readable source dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                sources(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// A line that *uses* a write bridge or bulk executor (as opposed to defining it): any
    /// whole-identifier mention outside a comment that is not `fn <name>`. Deliberately not
    /// "followed by `(`": a function pointer, a call split across lines, a macro that pastes
    /// the name or a `use .. as` rename all reach the bridge without that shape.
    fn calls_a_write(line: &str) -> bool {
        const WRITES: [&str; 9] = [
            "rush_create",
            "rush_update",
            "rush_update_trashed",
            "rush_delete",
            "rush_purge",
            "rush_restore",
            "execute_update_all",
            "execute_delete_all",
            "execute_delete_unless_last",
        ];
        let ident = |c: char| c.is_alphanumeric() || c == '_';
        let code = line.split("//").next().unwrap_or("");
        WRITES.iter().any(|name| {
            code.match_indices(name).any(|(at, _)| {
                let before = &code[..at];
                let after = &code[at + name.len()..];
                let whole = !before.ends_with(ident) && !after.starts_with(ident);
                let defined = before.trim_end().ends_with("fn");
                whole && !defined
            })
        })
    }

    #[test]
    fn the_scan_sees_through_the_ways_to_dodge_it() {
        // Each of these reaches a bridge without the `name(` shape the scan once required.
        for dodge in [
            "let write = R::rush_create;",    // a function pointer, called later
            "R::rush_update",                 // the call's `(` on the next line
            "bridge!(rush_delete, exec, id)", // a macro that pastes the name
            "use crate::aggregate::execute_update_all as bulk;", // a rename
            "<R as Resource>::rush_purge (exec, id)", // spacing
        ] {
            assert!(calls_a_write(dodge), "missed: {dodge}");
        }
        // Definitions, comments and longer identifiers are not uses.
        for fine in [
            "async fn rush_create(",
            "pub(crate) async fn execute_delete_all<R: Resource>(",
            "let (rush_delete_body, rush_restore_body) = x;",
            "// R::rush_create(exec, changes)",
        ] {
            assert!(!calls_a_write(fine), "flagged: {fine}");
        }
    }

    #[test]
    fn write_funnel_is_the_only_caller_of_the_bridges() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = Vec::new();
        // The framework crates, and the example apps (which import like any app).
        for root in [crates.clone(), crates.join("../examples")] {
            let Ok(entries) = std::fs::read_dir(&root) else {
                continue;
            };
            for entry in entries {
                let src = entry.expect("crate dir").path().join("src");
                if src.is_dir() {
                    sources(&src, &mut files);
                }
            }
        }
        assert!(files.len() > 50, "the scan must actually find the sources");
        let mut offenders = Vec::new();
        for file in files {
            if file.ends_with("onrush-orm/src/write.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&file).expect("readable source");
            for (n, line) in text.lines().enumerate() {
                if calls_a_write(line) {
                    offenders.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "a write bridge is called outside the write funnel (onrush-orm/src/write.rs), so \
             its notice would be missed:\n{}",
            offenders.join("\n")
        );
    }
}
