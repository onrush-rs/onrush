//! First-class model file attachments: store an [`UploadedFile`] as a record's
//! attachment (streaming to a [`Storage`] backend), read its URL, and purge a
//! record's blobs. Pairs with `#[rush(attachment)]` (see the `Resource` derive),
//! which marks an `Option<String>` storage-key column the client can't set.
//!
//! The ORM has no delete hooks, so [`purge`] is explicit — the generated
//! `destroy` action calls it, and hand-written delete paths should too.

use std::time::Duration;

use onrush_orm::{Action, Actor, Changeset, Error, FieldRef, RawChangeset, Repo, Resource};

use crate::storage::sanitize_storage_key;
use crate::{Result, Storage, UploadedFile};

/// Store `file` as the attachment for `field` on record `id` (the resource's key type,
/// `i64` or `Uuid`). Streams the bytes
/// to `storage` under `"{resource}/{id}/{field}/{rand}.bin"` (`id` as its canonical text), sets the column
/// to the new key, and purges the field's previous blob (replace lifecycle).
/// Returns the new storage key.
pub async fn store<R: Resource>(
    repo: &Repo,
    storage: &dyn Storage,
    id: R::Id,
    field: &str,
    file: &UploadedFile,
) -> Result<String> {
    if R::rush_actor_aware() {
        return Err(Error::internal(
            "actor-aware attachments require store_as_actor",
        ));
    }
    store_as_actor::<R>(repo, storage, Actor::System, id, field, file).await
}

/// Store an attachment after authorizing the actor to update its owning record.
pub async fn store_as_actor<R: Resource>(
    repo: &Repo,
    storage: &dyn Storage,
    actor: Actor,
    id: R::Id,
    field: &str,
    file: &UploadedFile,
) -> Result<String> {
    // `update_all` below bypasses the mass-assignment allowlist (`permitted()`), so
    // guard that `field` is a real attachment column — a non-literal field forwarded
    // by a future caller can then only ever touch attachment columns, never a stray one.
    if !R::attachment_fields().contains(&field) {
        return Err(Error::internal(format!(
            "`{field}` is not an attachment field"
        )));
    }

    refuse_parent_scoped::<R>(&actor, "store_as_actor")?;

    // Resource name for the key prefix and diagnostics. ResourceSchema::name is the
    // struct name verbatim (e.g. "Doc") — confirmed in crates/onrush-orm/src/resource.rs.
    let resource = R::resource_schema().name;

    // Fetch the record *before* writing any bytes: a missing row is a loud not-found
    // (like `fetch_or_404`/`rush_update`), and failing here — before `store_in` — means
    // a bad id can never orphan a blob. The `Option` also carries the old key so we can
    // purge it after a successful replace.
    //
    // A resource that declares `#[policy]`s is decided by them, exactly like `update`: the
    // read scope hides the row (`404`), the update rule refuses a readable one (`403`).
    let mut old_key = if declares_policies::<R>(&actor) {
        let record = repo
            .as_actor(actor)
            .authorize_write::<R>(id, Action::Update)
            .await?;
        record.attachment_key(field).map(str::to_string)
    } else {
        match repo.fetch::<R>(id).await? {
            Some(record) => {
                authorize_attachment::<R>(&actor, Action::Update, &record)?;
                record.attachment_key(field).map(str::to_string)
            }
            None => {
                return Err(record_not_found::<R>());
            }
        }
    };

    // 128 bits of entropy: when the blob is served from a public bucket the random
    // segment is the only thing making the key unguessable (resource/id/field are not).
    let rand = format!("{:032x}", rand::random::<u128>());
    // Never let an uploaded filename select an executable MIME type on static
    // storage. The opaque .bin suffix is served as application/octet-stream.
    let key = sanitize_storage_key(&format!("{resource}/{id}/{field}/{rand}.bin"));

    // Owner-scope the write with the same seeded query every actor read uses, so a foreign
    // (or anonymous) caller's `update_all` matches no row. (A resource with `#[policy]`s does
    // not use it: its write goes through `set_column_authorized` below.)
    let scoped =
        if !actor.is_system() && (R::owner_field().is_some() || R::rush_policies().is_some()) {
            repo.as_actor(actor).query::<R>().map_err(|e| {
                if matches!(e.status_code(), 401 | 403) {
                    record_not_found::<R>()
                } else {
                    e
                }
            })?
        } else {
            repo.query::<R>()
        };
    // The key column is the derive's `primary_key_fields()[0]` (a hand-written resource
    // has none and keeps the conventional `id`); `R::Id` types the comparison, so a
    // uuid key binds as a uuid on both backends.
    let key_field = R::primary_key_fields().first().copied().unwrap_or("id");
    let query = scoped.filter(FieldRef::<R, R::Id>::new(key_field).eq(id));

    // Stream the upload to storage (spooled files never re-buffer).
    let stored = file.store_in(storage, key).await?;

    // Point the column at the new key. A DB error here (connection lost, constraint
    // violation, a policy refusal that raced the pre-check, ...) must not orphan the blob we
    // just streamed to storage: clean it up (best-effort) before propagating the original
    // error, same as the `written == 0` case below.
    let result = if declares_policies::<R>(&actor) {
        // The update rule (a filter or an `Access` fn, which a bulk statement cannot evaluate)
        // is decided per record, on the row locked inside the write's own transaction, and the
        // column is written by key in that same transaction. `old_key` is the replaced blob
        // of the row actually overwritten, not of the earlier pre-check.
        repo.as_actor(actor)
            .set_column_authorized::<R>(id, field, stored.clone())
            .await
            .map(|previous| {
                old_key = previous.attachment_key(field).map(str::to_string);
                1
            })
    } else {
        query
            // A server-side write on an app-owned model: skip its `#[rush(validate)]` hook
            // (`update_all` refuses a hooked resource), per-field rules still apply.
            // The write is by key, so its change notice names the row (a precise `Updated`
            // listing the column), not a coarse bulk notice.
            //
            // The column name comes from the request path, so it has no compile-time handle:
            // the untyped `RawChangeset` is the right tool (`field` was checked against
            // `R::attachment_fields()` above).
            .update_all_by_key_skipping_hook(
                Changeset::<R>::from_raw(
                    RawChangeset::new().put(field.to_string(), stored.clone()),
                ),
                id,
            )
            .await
    };
    let written = match result {
        Ok(written) => written,
        Err(e) => {
            if let Err(cleanup_err) = storage.delete(&stored).await {
                tracing::warn!(
                    key = %stored,
                    error = %cleanup_err,
                    "attachments: failed to clean up orphaned blob after the column update errored"
                );
            }
            return Err(e);
        }
    };

    // The row can vanish between the pre-write fetch and here (a concurrent destroy):
    // `update_all` then writes nothing and returns 0. Don't report a false success that
    // leaves the just-written blob orphaned — clean it up (best-effort) and fail not-found.
    if written == 0 {
        if let Err(e) = storage.delete(&stored).await {
            tracing::warn!(
                key = %stored,
                error = %e,
                "attachments: failed to clean up orphaned blob after the record vanished"
            );
        }
        return Err(record_not_found::<R>());
    }

    // Best-effort purge of the replaced blob (never fail the store over cleanup).
    if let Some(old) = old_key
        && old != stored
        && let Err(e) = storage.delete(&old).await
    {
        tracing::warn!(
            key = %old,
            error = %e,
            "attachments: failed to purge replaced blob"
        );
    }
    Ok(stored)
}

/// The public URL for a record's attachment (`storage.url(key)`), or `None` if
/// the field is unset or the backend has no public URL. For presign-only
/// backends, use [`presigned`].
pub fn url<R: Resource>(storage: &dyn Storage, record: &R, field: &str) -> Option<String> {
    record.attachment_key(field).and_then(|k| storage.url(k))
}

/// A time-limited GET URL for a record's attachment (object-store backends).
/// `Ok(None)` when the field is unset or the backend can't presign.
pub async fn presigned<R: Resource>(
    storage: &dyn Storage,
    record: &R,
    field: &str,
    ttl: Duration,
) -> Result<Option<String>> {
    match record.attachment_key(field) {
        Some(k) => storage.presigned_url(k, ttl).await,
        None => Ok(None),
    }
}

/// Delete every attachment blob for record `id` (call before/while destroying the
/// row). Returns how many blobs were removed. Missing keys are skipped.
pub async fn purge<R: Resource>(repo: &Repo, storage: &dyn Storage, id: R::Id) -> Result<u64> {
    if R::rush_actor_aware() {
        return Err(Error::internal(
            "actor-aware attachments require purge_as_actor",
        ));
    }
    purge_as_actor::<R>(repo, storage, Actor::System, id).await
}

/// Purge blobs only after authorizing destruction of their owning record.
pub async fn purge_as_actor<R: Resource>(
    repo: &Repo,
    storage: &dyn Storage,
    actor: Actor,
    id: R::Id,
) -> Result<u64> {
    refuse_parent_scoped::<R>(&actor, "purge_as_actor")?;
    let record = if declares_policies::<R>(&actor) {
        // The destroy policy and the read scope decide, as for `destroy` (a hidden or missing
        // row is a `404`, a readable one the rule refuses a `403`).
        repo.as_actor(actor)
            .authorize_write::<R>(id, Action::Destroy)
            .await?
    } else {
        let Some(record) = repo.fetch::<R>(id).await? else {
            return Ok(0);
        };
        // A row the actor may not destroy is answered like a missing one (`Ok(0)`), the way
        // `ActorRepo::destroy` answers `Ok(false)` for both: a different outcome would tell a
        // caller which ids exist. Only an ownership denial (403) is concealed; any other
        // `authorize` error propagates.
        if !actor.is_system() {
            match R::rush_authorize(&actor, Action::Destroy, Some(&record)) {
                Ok(()) => {}
                Err(e) if e.status_code() == 403 => return Ok(0),
                Err(e) => return Err(e),
            }
        }
        record
    };
    let mut removed = 0;
    for field in R::attachment_fields() {
        if let Some(key) = record.attachment_key(field) {
            // Best-effort: a delete failure is logged but never fails the purge (the
            // caller is destroying the row — a stuck blob shouldn't block that).
            match storage.delete(key).await {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(
                        key = %key,
                        error = %e,
                        "attachments: failed to purge attachment blob"
                    );
                }
            }
        }
    }
    Ok(removed)
}

/// Whether `R`'s declared `#[policy]`s decide this actor's attachment writes (`System` is
/// trusted, and a resource without policies keeps its `authorize` rule).
fn declares_policies<R: Resource>(actor: &Actor) -> bool {
    !actor.is_system() && R::rush_policies().is_some()
}

/// The `404` of every hidden **and** every missing row: one message, the same the repo's own
/// member reads give (`"{Name} not found"`). The message is public (an error page's detail,
/// the JSON `error`), so a different one for a foreign row would tell a caller which ids exist.
fn record_not_found<R: Resource>() -> Error {
    Error::not_found(format!("{} not found", R::resource_schema().name))
}

/// A parent-scoped resource (`#[rush(parent)]`) is reached by an actor only under its parent
/// (`ActorRepo::under`), which these functions, keyed by the record's id alone, cannot check:
/// refused for any actor but `System`, like every other actor path to such a resource.
fn refuse_parent_scoped<R: Resource>(actor: &Actor, call: &str) -> Result<()> {
    match R::RUSH_PARENT {
        Some(link) if !actor.is_system() => Err(Error::internal(format!(
            "attachments::{call} refused: `{model}` is parent-scoped (`#[rush(parent)] {field}`) \
             and an actor reaches it only through its parent; check the record with \
             `repo.as_actor(actor).under::<{parent}>(id).await?` first, then call this with \
             `Actor::System`",
            model = R::resource_schema().name,
            field = link.field,
            parent = link.parent,
        ))),
        _ => Ok(()),
    }
}

fn authorize_attachment<R: Resource>(actor: &Actor, action: Action, record: &R) -> Result<()> {
    if actor.is_system() {
        return Ok(());
    }
    match R::rush_authorize(actor, action, Some(record)) {
        Err(error) if error.status_code() == 403 => Err(record_not_found::<R>()),
        result => result,
    }
}
