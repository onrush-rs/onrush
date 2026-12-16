//! The audit trail (ADR 0033): who changed what, and when.
//!
//! A resource that carries `#[rush(audited)]` appends one **audit row** for every write. The row
//! goes into the table `onrush_audit` in the **same transaction** as the write, so a rolled-back
//! write leaves no row and a committed write always has one. The funnel in `write.rs` is the only
//! place that records a row, so every write path is covered: `create`, `update`, `destroy`,
//! `purge`, `restore`, typed actions (member, many and collection), bulk writes and cascades.
//!
//! Do not confuse the trail with the `onrush::admin::audit` log target. That target is a
//! `tracing` event for each admin write made **while impersonating**. It is a log line that you
//! can lose. The audit trail is a table that you can query. A write that the admin makes while
//! impersonating, on an audited resource, produces both. The audit row names the acting user
//! (`actor`) and the real operator ([`AuditEntry::impersonator`]).
//!
//! The table is append-only from the API of the app: nothing in onrush updates or deletes a row.
//! The database does not enforce this. To protect the table from a database user, revoke
//! `UPDATE` and `DELETE` on `onrush_audit` from the role that the app uses.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use onrush_core::{Actor, AnyId, Error, Result};
use serde_json::Value as Json;
use toasty::Executor;

use crate::repo::{Repo, map_toasty_err};
use crate::resource::{Changes, Resource};
use crate::value::Value;
mod history;
pub use history::*;

/// The audit table. Owned by onrush: `Repo::builder().register_all()` registers it when a
/// resource is audited, and `sync_schema`, `rush db baseline` and `rush db diff` then handle it
/// like any model table. The struct is not public, so an app cannot write a row.
#[derive(Debug, Clone, toasty::Model)]
#[table = "onrush_audit"]
pub(crate) struct AuditRow {
    #[key]
    #[auto]
    id: i64,
    /// The table key of the resource (`posts`).
    #[index]
    resource: String,
    /// The row id, or `*` for a summary of a bulk write.
    #[index]
    row_id: String,
    /// `create`, `update`, `destroy`, `purge`, `restore` or the name of a typed action.
    operation: String,
    /// `user`, `system` or `anonymous`.
    actor_kind: String,
    actor_id: Option<String>,
    #[index]
    workspace: Option<String>,
    impersonator_id: Option<String>,
    /// Unix seconds.
    at: i64,
    /// How many rows the entry stands for: 1, or the count of a bulk summary.
    rows: i64,
    /// A legacy array or an envelope with changes, optional metadata and optional private history.
    changes: String,
}

tokio::task_local! {
    /// The real operator, while code acts on behalf of another user.
    static IMPERSONATOR: Actor;
    static METADATA: AuditMetadata;
}

/// Server-supplied context for an audited write. Never include secrets.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AuditMetadata {
    pub reason: Option<String>,
    pub employee_id: Option<String>,
    pub device_id: Option<String>,
}

impl AuditMetadata {
    /// Maximum UTF-8 byte length of a reason.
    pub const MAX_REASON_BYTES: usize = 2048;
    /// Maximum UTF-8 byte length of each employee or device id.
    pub const MAX_ID_BYTES: usize = 128;

    /// Use as a form field validator before showing a preview.
    pub fn validate_reason(reason: &str) -> Result<()> {
        if reason.len() > Self::MAX_REASON_BYTES {
            return Err(Error::invalid("Audit metadata is too long."));
        }
        Ok(())
    }

    /// Check the same limits as [`with_metadata`] without starting a write.
    pub fn validate(&self) -> Result<()> {
        if let Some(reason) = &self.reason {
            Self::validate_reason(reason)?;
        }
        if [&self.employee_id, &self.device_id]
            .into_iter()
            .flatten()
            .any(|id| id.len() > Self::MAX_ID_BYTES)
        {
            return Err(Error::invalid("Audit metadata is too long."));
        }
        Ok(())
    }
}

/// Annotate writes during this future. Nested scopes restore the outer values and
/// tasks spawned by the future do not inherit them. Validate before polling.
pub async fn with_metadata<T>(
    metadata: AuditMetadata,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    metadata.validate()?;
    METADATA.scope(metadata, fut).await
}

#[derive(serde::Deserialize)]
struct StoredChanges<R> {
    changes: Vec<AuditChange>,
    metadata: Option<AuditMetadata>,
    revision: Option<R>,
}

impl<R: serde::de::DeserializeOwned> StoredChanges<R> {
    fn decode(text: &str) -> serde_json::Result<Self> {
        // Older rows store only the array of field changes.
        if text.trim_start().starts_with('[') {
            return Ok(Self {
                changes: serde_json::from_str(text)?,
                metadata: None,
                revision: None,
            });
        }
        serde_json::from_str(text)
    }
}

/// Run `fut` as an operator who acts on behalf of another user. Every audit row that a write in
/// `fut` produces names `real` as the [`impersonator`](AuditEntry::impersonator).
///
/// The admin does this for a write made while it impersonates. Call it yourself if your own code
/// acts on behalf of a user, for example a support console.
///
/// The value lives in the task that polls `fut`. A `tokio::spawn` inside `fut` does not inherit
/// it.
pub async fn impersonating<F: Future>(real: Actor, fut: F) -> F::Output {
    IMPERSONATOR.scope(real, fut).await
}

/// Who a write is made by: the actor, and the real operator when the actor is impersonated.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AuditWho {
    pub(crate) actor: Actor,
    pub(crate) impersonator: Option<Actor>,
}

impl AuditWho {
    /// `actor`, plus the operator that [`impersonating`] set, if any. A real operator who is the
    /// actor himself is no impersonator.
    pub(crate) fn of(actor: Actor) -> Self {
        let impersonator = IMPERSONATOR
            .try_with(|real| *real)
            .ok()
            .filter(|real| *real != actor);
        AuditWho {
            actor,
            impersonator,
        }
    }

    /// A trusted write with no actor.
    pub(crate) fn system() -> Self {
        AuditWho {
            actor: Actor::System,
            impersonator: None,
        }
    }
}

impl Default for AuditWho {
    fn default() -> Self {
        AuditWho::system()
    }
}

/// The actor of an audit entry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AuditActor {
    /// A signed-in user. The text is the user id (an integer or a hyphenated uuid).
    User(String),
    /// A trusted caller: a job, a seed, or code that used the repo without an actor.
    System,
    /// A visitor who is not signed in.
    Anonymous,
}

impl AuditActor {
    fn of(actor: &Actor) -> Self {
        match actor {
            Actor::User { id, .. } => AuditActor::User(id.to_string()),
            Actor::System => AuditActor::System,
            _ => AuditActor::Anonymous,
        }
    }

    /// The user id, when the actor is a user.
    pub fn user_id(&self) -> Option<&str> {
        match self {
            AuditActor::User(id) => Some(id),
            _ => None,
        }
    }
}

/// One changed field of an audit entry.
///
/// Private fields and attachments have `redacted` set and no values here.
/// Explicit document history is separate. Only trusted history queries read those copies.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AuditChange {
    /// The column name.
    pub field: String,
    /// The value before the write. `None` when the write has no before value: a create, and a
    /// bulk write. `Some(Null)` means the field was null.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub before: Option<Json>,
    /// The value after the write. `None` for a redacted field.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub after: Option<Json>,
    /// `true` for a `private` or attachment field: this change omits both values.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redacted: bool,
}

/// A value that is present in the stored JSON, `null` included: `Some(Null)`. An absent key is
/// `None` (the `default`). Plain `Option` would read a stored `null` back as `None`, so a field
/// that was null, or was set to null, would read as "no value".
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<Json>, D::Error> {
    <Json as serde::Deserialize>::deserialize(d).map(Some)
}

/// One row of the audit trail. Read it with [`Repo::audit_log`] or [`Repo::audit_entries`].
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[non_exhaustive]
pub struct AuditEntry {
    /// The sequence number. A later write has a higher number.
    pub id: i64,
    /// The table key of the resource (`posts`).
    pub resource: String,
    /// The row id as text, or `*` for the summary of a bulk write.
    pub row_id: String,
    /// `create`, `update`, `destroy`, `purge`, `restore`, or the name of a typed action
    /// (`publish`).
    pub operation: String,
    /// Who made the write.
    pub actor: AuditActor,
    /// Qualified workspace key (`table/id`) of the root or a descendant, when known.
    pub workspace: Option<String>,
    /// The real operator, when the actor was impersonated (see [`impersonating`]).
    pub impersonator: Option<String>,
    /// When the write happened, in Unix seconds.
    pub at: i64,
    /// How many rows the entry stands for: 1, or the row count of a bulk summary.
    pub rows: u64,
    /// The fields that changed.
    pub changes: Vec<AuditChange>,
    /// Trusted reads only. A non-system viewer loses this context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<AuditMetadata>,
}

impl AuditEntry {
    fn from_row(row: AuditRow) -> Self {
        // Skip the private document even when reading an annotated row.
        let stored = StoredChanges::<serde::de::IgnoredAny>::decode(&row.changes);
        let (changes, metadata) = stored.map(|s| (s.changes, s.metadata)).unwrap_or_default();
        Self::from_parts(row, changes, metadata)
    }

    fn from_parts(
        row: AuditRow,
        changes: Vec<AuditChange>,
        metadata: Option<AuditMetadata>,
    ) -> Self {
        let actor = match (row.actor_kind.as_str(), row.actor_id) {
            ("user", Some(id)) => AuditActor::User(id),
            ("system", _) => AuditActor::System,
            _ => AuditActor::Anonymous,
        };
        AuditEntry {
            id: row.id,
            resource: row.resource,
            row_id: row.row_id,
            operation: row.operation,
            actor,
            workspace: row.workspace,
            impersonator: row.impersonator_id,
            at: row.at,
            rows: u64::try_from(row.rows).unwrap_or(0),
            changes,
            metadata,
        }
    }

    /// This entry as `viewer` may read it: a change to a column that `viewer` may not read
    /// (`#[rush(read_if = ..)]`, ADR 0042) keeps its field name and `redacted` flag and loses its
    /// values, as a `private` column does. `System` sees every value. Call it for the entries of
    /// `R` only: the column names are `R`'s.
    #[must_use]
    pub fn readable_by<R: Resource>(mut self, viewer: &Actor) -> Self {
        if !viewer.is_system() {
            self.metadata = None;
        }
        let schema = R::resource_schema();
        for change in &mut self.changes {
            if !schema.can_read(&change.field, viewer) {
                change.before = None;
                change.after = None;
                change.redacted = true;
            }
        }
        self
    }

    /// The change of `field`, if the entry has one.
    pub fn change(&self, field: &str) -> Option<&AuditChange> {
        self.changes.iter().find(|c| c.field == field)
    }
}

// ---------------------------------------------------------------------------
// Recording
// ---------------------------------------------------------------------------

/// Whether column `name` of `R` is kept out of the trail: a `private` or attachment column.
fn is_redacted<R: Resource>(name: &str) -> bool {
    R::resource_schema().private.contains(&name) || R::attachment_fields().contains(&name)
}

/// The fields of `after` that differ from `before`, as audit changes.
///
/// `before` is the stored row (`None` for a create and for a bulk write). Managed columns (the
/// key, the timestamps, the soft-delete marker) are not fields of the trail: the operation says
/// what happened to them. A write that changes nothing gives an empty list. A create
/// (`create`) leaves out the fields that it sets to null: they changed nothing.
pub(crate) fn diff<R: Resource>(
    before: Option<&Changes>,
    after: &Changes,
    create: bool,
) -> Vec<AuditChange> {
    let managed = R::rush_managed_columns();
    let mut changes = Vec::new();
    for (name, value) in after {
        if managed.iter().any(|(column, _)| *column == name.as_str()) {
            continue;
        }
        if create && value.is_null() {
            continue;
        }
        if is_redacted::<R>(name) {
            changes.push(AuditChange {
                field: name.clone(),
                before: None,
                after: None,
                redacted: true,
            });
            continue;
        }
        let after_json = Json::from(value);
        let before_json = before.map(|row| row.get(name).map_or(Json::Null, Json::from));
        let unchanged = match before.map(|row| row.get(name)) {
            // `2.2` and `2.20` are one number.
            Some(Some(Value::Decimal(old))) => matches!(value, Value::Decimal(new) if new == old),
            _ => before_json.as_ref() == Some(&after_json),
        };
        if unchanged {
            continue;
        }
        changes.push(AuditChange {
            field: name.clone(),
            before: before_json,
            after: Some(after_json),
            redacted: false,
        });
    }
    changes
}

/// Row identity and durable workspace context, captured before a delete.
pub(crate) struct AuditTarget {
    pub row: String,
    pub workspace: Option<String>,
}

/// Workspace attribution for a batch of rows from one model. Keep the immediate
/// parent on notices, even when the audit trail needs a different ancestor.
#[derive(Default)]
pub(crate) enum WorkspaceKeys {
    #[default]
    Unscoped,
    Root(&'static str),
    Direct(&'static str),
    Nested(&'static str, BTreeMap<AnyId, AnyId>),
}

impl WorkspaceKeys {
    /// Walk model metadata first. Unrelated resources and direct children need no SQL.
    /// A cascade must call this while all of the intermediate rows still exist.
    pub(crate) async fn resolve(
        exec: &mut dyn Executor,
        model: Option<toasty::schema::app::ModelId>,
        parents: BTreeSet<AnyId>,
    ) -> Result<Self> {
        let Some(mut meta) = model.and_then(crate::resource::registered_meta) else {
            return Ok(Self::Unscoped);
        };
        if let Some(table) = (meta.workspace)() {
            return Ok(Self::Root(table));
        }
        let mut path = Vec::new();
        for _ in 0..crate::parent::MAX_PARENT_DEPTH {
            let Some(parent) = (meta.parent_model)().and_then(crate::resource::registered_meta)
            else {
                break;
            };
            if let Some(table) = (parent.workspace)() {
                if path.is_empty() {
                    return Ok(Self::Direct(table));
                }
                let keys = crate::aggregate::workspace_ancestors(exec, &path, parents).await?;
                return Ok(Self::Nested(table, keys));
            }
            path.push(parent);
            meta = parent;
        }
        Ok(Self::Unscoped)
    }

    pub(crate) fn key(&self, id: Option<AnyId>, parent: Option<AnyId>) -> Option<String> {
        let (table, root) = match self {
            Self::Unscoped => return None,
            Self::Root(table) => (table, id?),
            Self::Direct(table) => (table, parent?),
            Self::Nested(table, keys) => (table, *keys.get(&parent?)?),
        };
        Some(format!("{table}/{root}"))
    }

    pub(crate) fn target(&self, id: AnyId, parent: Option<AnyId>) -> AuditTarget {
        AuditTarget {
            row: id.to_string(),
            workspace: self.key(Some(id), parent),
        }
    }
}

pub(crate) async fn record(
    exec: &mut dyn Executor,
    who: &AuditWho,
    resource: &str,
    target: AuditTarget,
    operation: &str,
    rows: u64,
    changes: &[AuditChange],
) -> Result<()> {
    record_version(exec, who, resource, target, operation, rows, changes, None).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_version(
    exec: &mut dyn Executor,
    who: &AuditWho,
    resource: &str,
    target: AuditTarget,
    operation: &str,
    rows: u64,
    changes: &[AuditChange],
    revision: Option<Revision>,
) -> Result<()> {
    let (actor_kind, actor_id) = match &who.actor {
        Actor::User { id, .. } => ("user", Some(id.to_string())),
        Actor::System => ("system", None),
        _ => ("anonymous", None),
    };
    let impersonator_id = who.impersonator.as_ref().and_then(|real| match real {
        Actor::User { id, .. } => Some(id.to_string()),
        _ => None,
    });
    #[derive(serde::Serialize)]
    struct Annotated<'a> {
        changes: &'a [AuditChange],
        metadata: Option<AuditMetadata>,
        #[serde(skip_serializing_if = "Option::is_none")]
        revision: Option<Revision>,
    }
    let metadata = METADATA.try_with(Clone::clone).ok();
    let changes = if metadata.is_some() || revision.is_some() {
        serde_json::to_string(&Annotated {
            changes,
            metadata,
            revision,
        })
    } else {
        serde_json::to_string(changes)
    }
    .map_err(|e| Error::internal(format!("audit changes do not serialize: {e}")))?;
    AuditRow::create()
        .resource(resource.to_string())
        .row_id(target.row)
        .workspace(target.workspace)
        .operation(operation.to_string())
        .actor_kind(actor_kind.to_string())
        .actor_id(actor_id)
        .impersonator_id(impersonator_id)
        .at(crate::current_timestamp())
        .rows(i64::try_from(rows).unwrap_or(i64::MAX))
        .changes(changes)
        .exec(exec)
        .await
        .map_err(map_toasty_err)?;
    Ok(())
}

/// Whether the process declares an audited resource. A cascade reads the rows it reaches only
/// when notices are on or this is true.
pub(crate) fn any_audited() -> bool {
    static ANY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ANY.get_or_init(|| {
        inventory::iter::<crate::resource::RegisteredMeta>
            .into_iter()
            .any(|meta| meta.audited)
    })
}

/// The `TypeId` of the audit table model, for the registered-model check.
pub(crate) fn model_type_id() -> std::any::TypeId {
    std::any::TypeId::of::<AuditRow>()
}

/// Register the audit table with a model set.
pub(crate) fn register(models: &mut toasty::schema::ModelSet) {
    <AuditRow as toasty::schema::Model>::register(models);
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// A stored audit operation. Use the existing string filter for dynamic action names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuditOperation {
    Create,
    Update,
    Destroy,
    Restore,
    Purge,
    CascadeDestroy,
    CascadeDetach,
    Action(&'static str),
}

impl AuditOperation {
    fn name(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Destroy => "destroy",
            Self::Restore => "restore",
            Self::Purge => "purge",
            Self::CascadeDestroy => "cascade_destroy",
            Self::CascadeDetach => "cascade_detach",
            Self::Action(name) => name,
        }
    }
}

/// A page of audit events in the requested order.
#[derive(Debug, serde::Serialize)]
pub struct AuditPage {
    /// At most the requested number of rows.
    pub entries: Vec<AuditEntry>,
    /// Pass this to the next call with the same filters and order.
    pub next: Option<i64>,
}

/// A query over the audit trail: [`Repo::audit_entries`].
///
/// Filters combine with AND. The result is oldest first, unless [`newest_first`](Self::newest_first)
/// asks for the reverse.
#[derive(Clone)]
#[must_use = "an audit query does nothing until you call `.all()`"]
pub struct AuditQuery<'a> {
    repo: &'a Repo,
    resource: Option<String>,
    row_id: Option<String>,
    workspace: Option<String>,
    operation: Option<String>,
    actor: Option<(String, Option<String>)>,
    since: Option<i64>,
    until: Option<i64>,
    newest_first: bool,
    cursor: Option<i64>,
    limit: Option<u64>,
    /// `Some` after [`AuditQuery::readable_by`]: who reads the entries.
    viewer: Option<Actor>,
    /// Set by [`AuditQuery::resource`]: hides the columns of that resource.
    redactor: Option<fn(AuditEntry, &Actor) -> AuditEntry>,
}

impl Repo {
    /// The history of one row of an audited resource, oldest first: every write, who made it, and
    /// the fields that changed. The rows stay after the row is destroyed or purged.
    ///
    /// An empty list means no write was recorded: the resource may not be audited, or the row
    /// may predate `#[rush(audited)]`.
    ///
    /// ```ignore
    /// for entry in repo.audit_log::<Product>(product.id).await? {
    ///     println!("{} {} {:?}", entry.at, entry.operation, entry.actor);
    /// }
    /// ```
    pub async fn audit_log<R: Resource>(&self, id: R::Id) -> Result<Vec<AuditEntry>> {
        self.audit_entries().resource::<R>().row(id).all().await
    }

    /// A query over the whole audit trail. Narrow it by resource, row, operation, actor or time.
    ///
    /// ```ignore
    /// let refunds = repo
    ///     .audit_entries()
    ///     .resource::<Order>()
    ///     .operation("refund")
    ///     .since(week_start)
    ///     .newest_first()
    ///     .limit(50)
    ///     .all()
    ///     .await?;
    /// ```
    pub fn audit_entries(&self) -> AuditQuery<'_> {
        AuditQuery {
            repo: self,
            resource: None,
            row_id: None,
            workspace: None,
            operation: None,
            actor: None,
            since: None,
            until: None,
            newest_first: false,
            cursor: None,
            limit: None,
            viewer: None,
            redactor: None,
        }
    }
}

impl<'a> AuditQuery<'a> {
    /// Entries recorded for a workspace root and its descendants. This is a trusted
    /// history filter. Authorize the reader separately, as for any audit query.
    pub fn workspace<W: Resource>(mut self, id: W::Id) -> Self {
        let id: AnyId = id.into();
        self.workspace = Some(format!("{}/{id}", crate::changes::table_key::<W>()));
        self
    }

    /// Filter by a resource and its own key type together.
    pub fn for_row<R: Resource>(self, id: R::Id) -> Self {
        self.resource::<R>().row(id)
    }

    /// Filter by a known operation or a named action.
    pub fn kind(self, operation: AuditOperation) -> Self {
        self.operation(operation.name())
    }

    /// Only the entries of resource `R`.
    pub fn resource<R: Resource>(mut self) -> Self {
        self.resource = Some(crate::changes::table_key::<R>().to_string());
        self.redactor = Some(|entry, viewer| entry.readable_by::<R>(viewer));
        self
    }

    /// Show the entries as `viewer` may read them: a change to a column that `viewer` may not
    /// read (`#[rush(read_if = ..)]`) has no values (see [`AuditEntry::readable_by`]). Needs
    /// [`resource`](Self::resource): the column names are those of one resource. The plain query
    /// is trusted and shows every value that is not `private`.
    pub fn readable_by(mut self, viewer: Actor) -> Self {
        self.viewer = Some(viewer);
        self
    }

    /// Only the entries of the row `id`. Combine it with [`resource`](Self::resource).
    pub fn row(mut self, id: impl Into<AnyId>) -> Self {
        self.row_id = Some(id.into().to_string());
        self
    }

    /// Only the entries of one operation: `create`, `update`, `destroy`, `purge`, `restore` or the
    /// name of a typed action.
    pub fn operation(mut self, operation: &str) -> Self {
        self.operation = Some(operation.to_string());
        self
    }

    /// Only the entries that `actor` made. A user matches on the id, so the claims do not matter.
    pub fn actor(mut self, actor: Actor) -> Self {
        self.actor = Some(match AuditActor::of(&actor) {
            AuditActor::User(id) => ("user".to_string(), Some(id)),
            AuditActor::System => ("system".to_string(), None),
            AuditActor::Anonymous => ("anonymous".to_string(), None),
        });
        self
    }

    /// Only the entries at or after `epoch` seconds.
    pub fn since(mut self, epoch: i64) -> Self {
        self.since = Some(epoch);
        self
    }

    /// Only the entries before `epoch` seconds.
    pub fn until(mut self, epoch: i64) -> Self {
        self.until = Some(epoch);
        self
    }

    /// Newest first. The default is oldest first.
    pub fn newest_first(mut self) -> Self {
        self.newest_first = true;
        self
    }

    /// At most `n` entries.
    pub fn limit(mut self, n: u64) -> Self {
        self.limit = Some(n);
        self
    }

    /// Read 1 to 200 rows. A cursor excludes the last row of the previous
    /// page. The id order avoids repeats if a newer event arrives between reads.
    pub async fn page(self, cursor: Option<i64>, size: u16) -> Result<AuditPage> {
        let view = self.view()?;
        let (rows, next) = self.page_rows(cursor, size, 200).await?;
        let entries = rows.into_iter().map(view).collect();
        Ok(AuditPage { entries, next })
    }

    /// Read events and their optional private document revisions in one query, newest first.
    /// Authorize access to the full documents **before** calling this trusted method.
    /// `viewer` redacts only the event, exactly as [`Self::readable_by`] would.
    /// The revision is never redacted. Requires a single row and rejects `readable_by`.
    /// Pass the returned cursor to read the next 1 to 100 events.
    pub async fn trusted_history(
        self,
        viewer: Actor,
        cursor: Option<i64>,
        size: u16,
    ) -> Result<HistoryPage> {
        let redact = self.require_history_scope()?;
        let (rows, next) = self.newest_first().page_rows(cursor, size, 100).await?;
        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            let stored = StoredChanges::decode(&row.changes)
                .map_err(|_| Error::internal("Invalid stored document history."))?;
            let event = AuditEntry::from_parts(row, stored.changes, stored.metadata);
            entries.push(HistoryEntry {
                event: redact(event, &viewer),
                revision: stored.revision,
            });
        }
        Ok(HistoryPage { entries, next })
    }

    /// Read private document versions for one row, newest first. Authorize the caller
    /// before using this trusted API. Older entries without snapshots still advance the cursor.
    /// Use [`Self::trusted_history`] to see the event alongside each version.
    pub async fn revisions(self, cursor: Option<i64>, size: u16) -> Result<RevisionPage> {
        self.require_history_scope()?;
        let (rows, next) = self.newest_first().page_rows(cursor, size, 100).await?;
        let mut entries = Vec::new();
        for row in rows {
            #[derive(serde::Deserialize)]
            struct Envelope {
                revision: Option<Revision>,
            }
            // The original format is a bare array of field changes.
            if row.changes.trim_start().starts_with('[') {
                continue;
            }
            let stored: Envelope = serde_json::from_str(&row.changes)
                .map_err(|_| Error::internal("Invalid stored document history."))?;
            if let Some(rev) = stored.revision {
                entries.push(rev);
            }
        }
        Ok(RevisionPage { entries, next })
    }

    fn require_history_scope(&self) -> Result<fn(AuditEntry, &Actor) -> AuditEntry> {
        match (self.redactor, &self.row_id, &self.viewer) {
            (Some(redact), Some(_), None) => Ok(redact),
            _ => Err(Error::internal(
                "Document history needs a trusted for_row query.",
            )),
        }
    }

    async fn page_rows(
        mut self,
        cursor: Option<i64>,
        size: u16,
        max: u16,
    ) -> Result<(Vec<AuditRow>, Option<i64>)> {
        if !(1..=max).contains(&size) || cursor.is_some_and(|id| id <= 0) || self.limit.is_some() {
            return Err(Error::bad_request(format!(
                "Use a positive cursor and a page size of 1 to {max} without limit().",
            )));
        }
        self.cursor = cursor;
        let mut rows = self.limit(u64::from(size) + 1).rows().await?;
        // Count events before skipping any that lack a document.
        let next = if rows.len() > usize::from(size) {
            rows.pop();
            rows.last().map(|r| r.id)
        } else {
            None
        };
        Ok((rows, next))
    }

    async fn rows(self) -> Result<Vec<AuditRow>> {
        if !self.repo.registered.contains(&model_type_id()) {
            return Err(Error::internal(
                "the audit table is not registered with this Repo: no resource is audited \
                 (`#[rush(audited)]`), or the models were registered one by one. Use \
                 `Repo::builder().register_all()` or `.audit_trail()`",
            ));
        }
        let fields = AuditRow::fields();
        // `id >= 0` is the neutral start of the AND chain: every key is positive.
        let mut expr = fields.id().ge(0_i64);
        if let Some(cursor) = self.cursor {
            expr = expr.and(if self.newest_first {
                fields.id().lt(cursor)
            } else {
                fields.id().gt(cursor)
            });
        }
        if let Some(resource) = self.resource {
            expr = expr.and(fields.resource().eq(resource));
        }
        if let Some(workspace) = self.workspace {
            expr = expr.and(fields.workspace().eq(workspace));
        }
        if let Some(row_id) = self.row_id {
            expr = expr.and(fields.row_id().eq(row_id));
        }
        if let Some(operation) = self.operation {
            expr = expr.and(fields.operation().eq(operation));
        }
        if let Some((kind, id)) = self.actor {
            expr = expr.and(fields.actor_kind().eq(kind));
            if let Some(id) = id {
                expr = expr.and(fields.actor_id().eq(id));
            }
        }
        if let Some(since) = self.since {
            expr = expr.and(fields.at().ge(since));
        }
        if let Some(until) = self.until {
            expr = expr.and(fields.at().lt(until));
        }
        let mut query = AuditRow::all().filter(expr);
        query = query.order_by(if self.newest_first {
            fields.id().desc()
        } else {
            fields.id().asc()
        });
        if let Some(limit) = self.limit {
            query = query.limit(usize::try_from(limit).unwrap_or(usize::MAX));
        }
        let mut conn = self.repo.connection().await?;
        query.exec(&mut conn).await.map_err(map_toasty_err)
    }

    fn view(&self) -> Result<impl Fn(AuditRow) -> AuditEntry + use<>> {
        let view = match (self.viewer, self.redactor) {
            (None, _) => None,
            (Some(viewer), Some(redact)) => Some((viewer, redact)),
            (Some(_), None) => {
                return Err(Error::internal(
                    "`AuditQuery::readable_by` needs `.resource::<R>()`: the read rules belong to one resource",
                ));
            }
        };
        Ok(move |row| {
            let entry = AuditEntry::from_row(row);
            match &view {
                Some((viewer, redact)) => redact(entry, viewer),
                None => entry,
            }
        })
    }

    /// Run the query. Ordinary audit reads never decode private snapshots.
    pub async fn all(self) -> Result<Vec<AuditEntry>> {
        let view = self.view()?;
        Ok(self.rows().await?.into_iter().map(view).collect())
    }
}
