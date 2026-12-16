//! After-commit **change notices**.
//!
//! Every write the ORM commits produces a change notice: which resource, what kind of
//! change, the id(s), the names of the changed (non-private) columns, the parent key of a
//! parent-scoped resource and the typed action that made the write. A notice carries **no
//! row data and no actor**: it says "something you may be showing changed", and a
//! subscriber re-reads through its own actor scope. See the *Live data* section of the
//! live-views guide for the subscriber side and for the delivery guarantees (at most once,
//! unordered across topics and nodes).
//!
//! Notices are recorded by one crate-private write funnel (`write.rs`), so a write path
//! cannot forget to notify. A write inside [`Repo::transaction`](crate::Repo::transaction)
//! is buffered on the [`TxRepo`](crate::TxRepo) and published only after the outermost
//! `COMMIT` returned `Ok`; a savepoint has its own buffer that merges into its parent on
//! release and is dropped on rollback. A write outside a transaction publishes right after
//! its statement returns. Nothing here can veto, mutate or enrich a write: it is
//! notification, not a model callback.
//!
//! Topics are keyed on the resource's **table name** (not the struct name), so two
//! resources named `Post` in different modules never share a topic. They are built here and
//! nowhere else; the `rush:changed:` prefix is reserved ([`CHANGE_TOPIC_PREFIX`]).

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use onrush_core::AnyId;
pub use onrush_core::reserved::{CHANGE_BATCH_TOPIC, CHANGE_TOPIC_PREFIX, is_change_topic};

use crate::resource::Resource;
use crate::value::Value;

/// The wire format version of a serialized notice. Bumped only for an incompatible change;
/// [`Changed::from_info`] ignores a version it does not know.
pub const WIRE_VERSION: u8 = 1;

/// The version of the cluster **batch** container ([`ChangeNotice::encode_batch`]).
/// It is separate from [`WIRE_VERSION`]. The notices inside keep their own version.
/// Change it only for an incompatible change to the container.
/// [`ChangeNotice::decode_batch`] ignores a version it does not know.
pub const BATCH_WIRE_VERSION: u8 = 1;

/// The size limit of one batch payload, in bytes. A larger batch splits into more envelopes.
/// The limit is well under the frame limit of the cluster (512 KiB).
pub const MAX_BATCH_BYTES: usize = 192 * 1024;

/// The most ids that a bulk write names. A bulk write over more rows publishes a coarse
/// [`ChangeKind::Bulk`] notice.
pub const MAX_BULK_IDS: usize = 1000;

/// More notices than this for one resource in one transaction collapse into a single
/// [`ChangeKind::Bulk`] notice, which bounds buffer memory and cluster traffic for seeds and
/// imports. It names no ids; it keeps the row count, the union of the changed columns, and the
/// action name when every collapsed write came from that one action.
pub const MAX_NOTICES_PER_RESOURCE: usize = 256;

/// What kind of change a notice reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChangeKind {
    /// A row was inserted (a collection action is `Created` with an action name).
    Created,
    /// A row was updated (a member action is `Updated` with an action name).
    Updated,
    /// A row was destroyed (hidden, for a `soft_delete` resource).
    Destroyed,
    /// A soft-deleted row was restored.
    Restored,
    /// A row was hard-deleted.
    Purged,
    /// A bulk write (`update_all`/`destroy_all`/`purge_all`) or a collapsed transaction:
    /// no ids, only a row count.
    Bulk(BulkOp),
}

/// Which bulk operation a [`ChangeKind::Bulk`] notice reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BulkOp {
    /// `update_all`.
    Update,
    /// `destroy_all` (a soft delete on a `soft_delete` resource).
    Destroy,
    /// `purge_all`.
    Purge,
    /// Several kinds collapsed into one notice (a transaction past
    /// [`MAX_NOTICES_PER_RESOURCE`], or a resync after a lagged subscription).
    Mixed,
}

impl ChangeKind {
    fn wire(self) -> &'static str {
        match self {
            ChangeKind::Created => "created",
            ChangeKind::Updated => "updated",
            ChangeKind::Destroyed => "destroyed",
            ChangeKind::Restored => "restored",
            ChangeKind::Purged => "purged",
            ChangeKind::Bulk(BulkOp::Update) => "bulk:update",
            ChangeKind::Bulk(BulkOp::Destroy) => "bulk:destroy",
            ChangeKind::Bulk(BulkOp::Purge) => "bulk:purge",
            ChangeKind::Bulk(BulkOp::Mixed) => "bulk:mixed",
        }
    }

    fn from_wire(s: &str) -> Option<Self> {
        Some(match s {
            "created" => ChangeKind::Created,
            "updated" => ChangeKind::Updated,
            "destroyed" => ChangeKind::Destroyed,
            "restored" => ChangeKind::Restored,
            "purged" => ChangeKind::Purged,
            "bulk:update" => ChangeKind::Bulk(BulkOp::Update),
            "bulk:destroy" => ChangeKind::Bulk(BulkOp::Destroy),
            "bulk:purge" => ChangeKind::Bulk(BulkOp::Purge),
            "bulk:mixed" => ChangeKind::Bulk(BulkOp::Mixed),
            _ => return None,
        })
    }
}

/// One change notice, untyped: what a [`ChangeSink`] receives. Ids and column names only.
/// Never the row, never the actor.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChangeNotice {
    /// The resource's table key (its table name; the topic key).
    pub resource: String,
    /// What happened.
    pub kind: ChangeKind,
    /// The ids written. Empty for [`ChangeKind::Bulk`].
    pub ids: Vec<AnyId>,
    /// `ids.len()`, or the row count of a bulk write.
    pub count: u64,
    /// The changed column names, `#[rush(private)]` ones removed.
    pub fields: Vec<String>,
    /// The `#[rush(parent)]` key of the row, when the resource has one and the write knows it.
    /// The write knows it for each row-level write, for a bulk write that names its ids, and for
    /// a coarse bulk write through `ActorRepo::under`.
    /// A coarse bulk write without one parent leaves it `None`.
    pub parent: Option<AnyId>,
    /// The typed action that made the write.
    pub action: Option<String>,
}

impl ChangeNotice {
    /// A notice for `resource` (its table key) of `kind`, with no ids.
    pub fn new(resource: impl Into<String>, kind: ChangeKind) -> Self {
        ChangeNotice {
            resource: resource.into(),
            kind,
            ids: Vec::new(),
            count: 0,
            fields: Vec::new(),
            parent: None,
            action: None,
        }
    }

    /// The notice as one JSON message: the payload published on every topic it reaches.
    pub fn encode(&self) -> Vec<u8> {
        let wire = serde_json::json!({
            "v": WIRE_VERSION,
            "r": self.resource,
            "k": self.kind.wire(),
            "ids": self.ids,
            "n": self.count,
            "f": self.fields,
            "p": self.parent,
            "a": self.action,
        });
        serde_json::to_vec(&wire).unwrap_or_default()
    }

    /// Parse a payload written by [`encode`](Self::encode); `None` for anything else,
    /// including a wire version this build does not know.
    pub fn decode(bytes: &[u8]) -> Option<ChangeNotice> {
        let wire: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        if wire.get("v")?.as_u64()? != u64::from(WIRE_VERSION) {
            return None;
        }
        Some(ChangeNotice {
            resource: wire.get("r")?.as_str()?.to_string(),
            kind: ChangeKind::from_wire(wire.get("k")?.as_str()?)?,
            ids: serde_json::from_value(wire.get("ids")?.clone()).ok()?,
            count: wire.get("n")?.as_u64()?,
            fields: serde_json::from_value(wire.get("f")?.clone()).ok()?,
            parent: match wire.get("p")? {
                serde_json::Value::Null => None,
                other => serde_json::from_value(other.clone()).ok()?,
            },
            action: match wire.get("a")? {
                serde_json::Value::Null => None,
                other => Some(other.as_str()?.to_string()),
            },
        })
    }

    /// A synthetic resync notice for the resource a change `topic` belongs to: what a live
    /// forwarder delivers in place of notices it lost to a lagged subscription. `None` when
    /// `topic` is not a change topic.
    pub fn resync_for_topic(topic: &str) -> Option<ChangeNotice> {
        let rest = topic.strip_prefix(CHANGE_TOPIC_PREFIX)?;
        let key = rest.split(':').next().filter(|k| !k.is_empty())?;
        Some(ChangeNotice::new(key, ChangeKind::Bulk(BulkOp::Mixed)))
    }

    /// The topics that receive this notice:
    /// - the resource topic;
    /// - the bulk topic, for a [`Bulk`](ChangeKind::Bulk) notice;
    /// - the parent topic, when the parent is known, for any other notice;
    /// - the record topic of each id, for any other notice.
    ///
    /// A bulk notice does not go to the parent topic, also when it names a parent: every parent
    /// subscription also listens on the bulk topic, so it hears the notice once.
    ///
    /// Only this function builds the list. The publishing node and a peer that expands a batch
    /// use the same list.
    pub fn topics(&self) -> Vec<String> {
        let mut topics = vec![topic_resource(&self.resource)];
        if matches!(self.kind, ChangeKind::Bulk(_)) {
            topics.push(topic_bulk(&self.resource));
            return topics;
        }
        if let Some(parent) = self.parent {
            topics.push(topic_parent(&self.resource, parent));
        }
        topics.extend(self.ids.iter().map(|id| topic_record(&self.resource, *id)));
        topics
    }

    /// Encode the notices of one commit as batch payloads for [`CHANGE_BATCH_TOPIC`].
    /// Each payload is one envelope. Usually there is one payload.
    /// A batch over [`MAX_BATCH_BYTES`] splits in write order, never inside a notice.
    /// No notices give no payload. The receiving node reads each payload with
    /// [`decode_batch`](Self::decode_batch).
    pub fn encode_batch(batch: &[ChangeNotice]) -> Vec<Vec<u8>> {
        let head = format!("{{\"v\":{BATCH_WIRE_VERSION},\"b\":[");
        let mut payloads = Vec::new();
        let mut current: Vec<u8> = Vec::new();
        for notice in batch {
            let bytes = notice.encode();
            if bytes.is_empty() {
                continue;
            }
            if !current.is_empty() && current.len() + bytes.len() + 3 > MAX_BATCH_BYTES {
                current.extend_from_slice(b"]}");
                payloads.push(std::mem::take(&mut current));
            }
            if current.is_empty() {
                current.extend_from_slice(head.as_bytes());
            } else {
                current.push(b',');
            }
            current.extend_from_slice(&bytes);
        }
        if !current.is_empty() {
            current.extend_from_slice(b"]}");
            payloads.push(current);
        }
        payloads
    }

    /// Parse a payload from [`encode_batch`](Self::encode_batch).
    /// Return `None` for any other payload, and for a batch version that this build does not know.
    /// Skip a notice that this build cannot read. The other notices stay.
    pub fn decode_batch(bytes: &[u8]) -> Option<Vec<ChangeNotice>> {
        let wire: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        if wire.get("v")?.as_u64()? != u64::from(BATCH_WIRE_VERSION) {
            return None;
        }
        let items = wire.get("b")?.as_array()?;
        Some(
            items
                .iter()
                .filter_map(|item| ChangeNotice::decode(&serde_json::to_vec(item).ok()?))
                .collect(),
        )
    }
}

/// The topic every notice of a resource reaches.
pub fn topic_resource(key: &str) -> String {
    format!("{CHANGE_TOPIC_PREFIX}{key}")
}

/// The topic of notices naming one record.
pub fn topic_record(key: &str, id: impl Into<AnyId>) -> String {
    format!("{CHANGE_TOPIC_PREFIX}{key}:{}", id.into())
}

/// The topic of the notices for the rows of a parent-scoped resource. The `#[rush(parent)]` key
/// of these rows is `parent`.
pub fn topic_parent(key: &str, parent: impl Into<AnyId>) -> String {
    format!("{CHANGE_TOPIC_PREFIX}{key}:in:{}", parent.into())
}

/// The topic of a resource's bulk notices. Record subscriptions listen on it too, since a
/// bulk write names no ids.
pub fn topic_bulk(key: &str) -> String {
    format!("{CHANGE_TOPIC_PREFIX}{key}:bulk")
}

/// A resource's topic key: its table name as the model declares it, else (a hand-written
/// `impl Resource`) its schema name.
pub fn table_key<R: Resource>() -> &'static str {
    R::rush_table_name()
        .filter(|name| !name.is_empty())
        .unwrap_or(R::resource_schema().name)
}

/// The topic of every notice of `R`.
pub fn resource_topic<R: Resource>() -> String {
    topic_resource(table_key::<R>())
}

/// The topic of notices naming record `id` of `R`.
pub fn record_topic<R: Resource>(id: R::Id) -> String {
    topic_record(table_key::<R>(), id)
}

/// The topic of the notices for the rows of parent-scoped `R` under `parent`.
pub fn parent_topic<R: Resource>(parent: impl Into<AnyId>) -> String {
    topic_parent(table_key::<R>(), parent)
}

/// The topic of `R`'s bulk notices.
pub fn bulk_topic<R: Resource>() -> String {
    topic_bulk(table_key::<R>())
}

/// A typed change notice for resource `R`, decoded from a pub/sub message with
/// [`from_info`](Self::from_info). Ids and column names only: never the row, never the actor.
/// The notice is a hint to re-read through the subscriber's own scope, never data to render.
#[non_exhaustive]
pub struct Changed<R: Resource> {
    /// What happened.
    pub kind: ChangeKind,
    /// The ids written; empty for a bulk notice.
    pub ids: Vec<R::Id>,
    /// `ids.len()`, or the row count of a bulk write.
    pub count: u64,
    /// The changed column names, `#[rush(private)]` ones removed.
    pub fields: Vec<String>,
    /// The `#[rush(parent)]` key, when known.
    pub parent: Option<AnyId>,
    /// The typed action that made the write.
    pub action: Option<String>,
}

impl<R: Resource> Changed<R> {
    /// Decode the message a subscription of `R`'s change topics delivered, or `None` when
    /// `topic` is not one of `R`'s change topics, the payload is not a notice of this
    /// version or resource, or an id does not fit `R::Id` (a kind mismatch is ignored, never
    /// mis-typed).
    pub fn from_info(topic: &str, message: &[u8]) -> Option<Changed<R>> {
        let key = table_key::<R>();
        let rest = topic.strip_prefix(CHANGE_TOPIC_PREFIX)?.strip_prefix(key)?;
        if !(rest.is_empty() || rest.starts_with(':')) {
            return None;
        }
        Self::decode(message)
    }

    /// Decode a raw payload (from a `PubSub` (onrush-pubsub) subscription
    /// outside a live view) as a notice of `R`; the same checks as
    /// [`from_info`](Self::from_info) minus the topic.
    pub fn decode(message: &[u8]) -> Option<Changed<R>> {
        let notice = ChangeNotice::decode(message)?;
        if notice.resource != table_key::<R>() {
            return None;
        }
        let ids = notice
            .ids
            .iter()
            .map(|id| R::Id::try_from(*id).ok())
            .collect::<Option<Vec<R::Id>>>()?;
        Some(Changed {
            kind: notice.kind,
            ids,
            count: notice.count,
            fields: notice.fields,
            parent: notice.parent,
            action: notice.action,
        })
    }

    /// Whether this is the synthetic notice a live forwarder delivers after a lagged
    /// subscription lost real ones: re-read everything.
    pub fn is_resync(&self) -> bool {
        self.kind == ChangeKind::Bulk(BulkOp::Mixed) && self.count == 0
    }

    /// Whether the notice can concern the rows of `parent`.
    /// It is `true` when the parent key is `parent`, or when the parent key is unknown (a bulk
    /// notice, a resync). A parent view re-reads on `true`.
    /// A parent subscription also hears the bulk topic. Use this function to ignore the coarse
    /// bulk notice of another parent.
    pub fn may_affect_parent(&self, parent: impl Into<AnyId>) -> bool {
        self.parent.is_none_or(|p| p == parent.into())
    }

    /// Whether the notice names record `id`: listed in `ids`, or a bulk/resync notice that
    /// might include it. A record view re-reads on `true`.
    pub fn may_affect(&self, id: R::Id) -> bool {
        matches!(self.kind, ChangeKind::Bulk(_)) || self.ids.contains(&id)
    }
}

impl<R: Resource> Clone for Changed<R> {
    fn clone(&self) -> Self {
        Changed {
            kind: self.kind,
            ids: self.ids.clone(),
            count: self.count,
            fields: self.fields.clone(),
            parent: self.parent,
            action: self.action.clone(),
        }
    }
}

impl<R: Resource> PartialEq for Changed<R> {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.ids == other.ids
            && self.count == other.count
            && self.fields == other.fields
            && self.parent == other.parent
            && self.action == other.action
    }
}

impl<R: Resource> std::fmt::Debug for Changed<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Changed")
            .field("resource", &table_key::<R>())
            .field("kind", &self.kind)
            .field("ids", &self.ids)
            .field("count", &self.count)
            .field("fields", &self.fields)
            .field("parent", &self.parent)
            .field("action", &self.action)
            .finish()
    }
}

/// Where committed notices go. Implemented by `onrush-web` (publishing on the app's pub/sub
/// hub) and by `onrush-test`'s `ChangeLog` (recording).
///
/// `publish` runs on the committing task right after the commit: it must be quick and must
/// not block. A panic is caught and logged (the write is already durable).
pub trait ChangeSink: Send + Sync + 'static {
    /// Receive one committed batch: one transaction's notices in write order, or one
    /// autocommit write's single notice.
    fn publish(&self, batch: &[ChangeNotice]);
}

/// An installed sink and its install key (see `ChangeHub::add_keyed`).
type KeyedSink = (Option<usize>, Arc<dyn ChangeSink>);

/// The sinks a [`Repo`](crate::Repo) publishes to, shared by every clone of it (so a repo
/// cloned before the app installed its sink still publishes), plus the kill switch.
pub(crate) struct ChangeHub {
    enabled: bool,
    any: AtomicBool,
    /// Each sink with its install key (see [`ChangeHub::add_keyed`]).
    sinks: RwLock<Vec<KeyedSink>>,
    /// The clock that every write through this repo stamps by.
    clock: RwLock<onrush_core::Clock>,
    /// The zone of the app, for the code that has a repo and no app state (a job).
    time_zone: RwLock<onrush_core::time::TimeZone>,
}

impl ChangeHub {
    pub(crate) fn new(enabled: bool) -> Self {
        ChangeHub {
            enabled,
            any: AtomicBool::new(false),
            sinks: RwLock::new(Vec::new()),
            clock: RwLock::new(onrush_core::Clock::system()),
            time_zone: RwLock::new(onrush_core::time::TimeZone::utc()),
        }
    }

    pub(crate) fn time_zone(&self) -> onrush_core::time::TimeZone {
        self.time_zone
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(crate) fn set_time_zone(&self, zone: onrush_core::time::TimeZone) {
        *self.time_zone.write().unwrap_or_else(|p| p.into_inner()) = zone;
    }

    pub(crate) fn clock(&self) -> onrush_core::Clock {
        self.clock.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(crate) fn set_clock(&self, clock: onrush_core::Clock) {
        *self.clock.write().unwrap_or_else(|p| p.into_inner()) = clock;
    }

    pub(crate) fn add(&self, sink: Arc<dyn ChangeSink>) {
        self.add_keyed(None, sink);
    }

    /// Install `sink`, unless one with the same `Some(key)` is already installed: a sink that
    /// stands for one destination (one pub/sub hub) is installed once however often the code
    /// that installs it runs, so a notice is never delivered twice to one destination.
    pub(crate) fn add_keyed(&self, key: Option<usize>, sink: Arc<dyn ChangeSink>) {
        let mut sinks = self.sinks.write().unwrap_or_else(|p| p.into_inner());
        if key.is_some() && sinks.iter().any(|(k, _)| *k == key) {
            return;
        }
        sinks.push((key, sink));
        self.any.store(true, Ordering::Release);
    }

    /// Whether anything would receive a notice: notices are enabled and a sink is installed.
    /// A write checks this before it builds a notice, so a repo with no sink pays one atomic
    /// load. An app always has one (`AppState::new` installs the pub/sub sink), which decides
    /// per topic whether anyone receives the notice.
    pub(crate) fn active(&self) -> bool {
        self.enabled && self.any.load(Ordering::Acquire)
    }

    pub(crate) fn publish(&self, batch: &[ChangeNotice]) {
        if batch.is_empty() || !self.active() {
            return;
        }
        let sinks: Vec<Arc<dyn ChangeSink>> = self
            .sinks
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(_, sink)| Arc::clone(sink))
            .collect();
        for sink in sinks {
            if std::panic::catch_unwind(AssertUnwindSafe(|| sink.publish(batch))).is_err() {
                tracing::error!("a change sink panicked; the write is already committed");
            }
        }
    }
}

/// Refuse two resources that map to one table: change-notice topics key on the table name, so
/// two such resources would hear each other's notices. [`RepoBuilder::connect`](crate::RepoBuilder::connect)
/// runs it on the registered models, before Toasty builds the schema; a table name is the
/// `snake_case` plural of the struct name unless `#[table = "..."]` overrides it, so the clash
/// is two same-named structs in different modules (or two explicit overrides) in one registry.
/// Toasty itself would panic on the pair ("TODO: handle mapping many models to one table"),
/// so this turns that panic into a named error.
pub(crate) fn check_unique_tables(models: &toasty::schema::ModelSet) -> onrush_core::Result<()> {
    use toasty::schema::app::Model;
    let metas: Vec<_> = inventory::iter::<crate::resource::RegisteredMeta>
        .into_iter()
        .map(|m| (m.model_id)())
        .collect();
    let mut by_table: HashMap<String, Vec<String>> = HashMap::new();
    for model in models {
        let Model::Root(root) = model else { continue };
        if !metas.contains(&root.id) {
            continue; // not a `#[derive(Resource)]` model: no topics to clash
        }
        by_table
            .entry(root.table_name.clone())
            .or_default()
            .push(root.name.upper_camel_case());
    }
    let mut clashes: Vec<String> = by_table
        .into_iter()
        .filter(|(_, models)| models.len() > 1)
        .map(|(table, models)| format!("`{}` share table `{table}`", models.join("` and `")))
        .collect();
    if clashes.is_empty() {
        return Ok(());
    }
    clashes.sort();
    Err(onrush_core::Error::internal(format!(
        "two resources map to one table: {}. Change-notice topics (`rush:changed:<table>`) are \
         keyed on the table name, so they would hear each other's notices. Give one of them its \
         own `#[table = \"...\"]`",
        clashes.join("; ")
    )))
}

/// One transaction's pending notices. Buffered on a [`TxRepo`](crate::TxRepo); a savepoint
/// gets its own and merges it into the parent's on release.
#[derive(Default)]
pub(crate) struct NoticeBuf {
    items: Vec<ChangeNotice>,
    counts: HashMap<String, usize>,
    /// Resources past [`MAX_NOTICES_PER_RESOURCE`]: one bulk notice each, at flush.
    collapsed: HashMap<String, Collapsed>,
    /// Who writes in this transaction: the actor that an audit row names (ADR 0033).
    pub(crate) who: crate::audit::AuditWho,
    /// How to lock a row on this transaction: what an `#[invariant]` needs to lock the parent
    /// of a write (ADR 0053). `None` outside a transaction.
    pub(crate) locker: Option<crate::aggregate::RowLocker>,
    /// Set inside [`TxRepo::without_invariants`](crate::TxRepo::without_invariants): the
    /// writes of this transaction skip the `#[invariant]` rules.
    pub(crate) skip_invariants: bool,
    /// The subject rows that an aggregate `#[invariant]` judges before the commit (ADR 0060).
    pub(crate) touched: crate::invariant::Touched,
}

/// What a collapsed resource's one bulk notice keeps of the notices it replaced: their row
/// count, the union of their column names, and the action name when every one of them came
/// from the same action (a `run_many` or a loop of one action), else none.
#[derive(Default)]
struct Collapsed {
    count: u64,
    fields: std::collections::BTreeSet<String>,
    /// `None` until a notice is absorbed; then the shared action, or `Some(None)` once two
    /// notices disagree.
    action: Option<Option<String>>,
}

impl Collapsed {
    fn absorb(&mut self, count: u64, fields: Vec<String>, action: Option<String>) {
        self.count += count;
        self.fields.extend(fields);
        self.action = match self.action.take() {
            None => Some(action),
            Some(seen) if seen == action => Some(seen),
            Some(_) => Some(None),
        };
    }

    fn absorb_notice(&mut self, notice: ChangeNotice) {
        self.absorb(notice.count.max(1), notice.fields, notice.action);
    }

    fn absorb_collapsed(&mut self, other: Collapsed) {
        if let Some(action) = other.action {
            self.absorb(other.count, other.fields.into_iter().collect(), action);
        } // `None`: it absorbed nothing
    }
}

impl NoticeBuf {
    /// An empty buffer for a transaction written by `who`.
    pub(crate) fn for_who(who: crate::audit::AuditWho) -> Self {
        NoticeBuf {
            who,
            ..NoticeBuf::default()
        }
    }

    pub(crate) fn push(&mut self, notice: ChangeNotice) {
        if let Some(collapsed) = self.collapsed.get_mut(&notice.resource) {
            collapsed.absorb_notice(notice);
            return;
        }
        let seen = self.counts.get(&notice.resource).copied().unwrap_or(0);
        if seen >= MAX_NOTICES_PER_RESOURCE {
            let resource = notice.resource.clone();
            let mut extra = Collapsed::default();
            extra.absorb_notice(notice);
            self.collapse(&resource, extra);
            return;
        }
        self.counts.insert(notice.resource.clone(), seen + 1);
        self.items.push(notice);
    }

    /// Replace everything buffered for `resource` with one running summary, `extra` included.
    fn collapse(&mut self, resource: &str, extra: Collapsed) {
        let mut summary = self.collapsed.remove(resource).unwrap_or_default();
        let items = std::mem::take(&mut self.items);
        for notice in items {
            if notice.resource == resource {
                summary.absorb_notice(notice);
            } else {
                self.items.push(notice);
            }
        }
        summary.absorb_collapsed(extra);
        self.counts.remove(resource);
        self.collapsed.insert(resource.to_string(), summary);
    }

    /// Fold a released savepoint's notices in, after this buffer's own.
    pub(crate) fn merge(&mut self, inner: NoticeBuf) {
        self.touched.merge(inner.touched);
        for notice in inner.items {
            self.push(notice);
        }
        for (resource, summary) in inner.collapsed {
            self.collapse(&resource, summary);
        }
    }

    /// The flush batch: notices in write order, then one bulk notice per collapsed resource.
    pub(crate) fn into_batch(self) -> Vec<ChangeNotice> {
        let mut batch = self.items;
        let mut collapsed: Vec<(String, Collapsed)> = self.collapsed.into_iter().collect();
        collapsed.sort_by(|a, b| a.0.cmp(&b.0));
        for (resource, summary) in collapsed {
            let mut notice = ChangeNotice::new(resource, ChangeKind::Bulk(BulkOp::Mixed));
            notice.count = summary.count;
            notice.fields = summary.fields.into_iter().collect();
            notice.action = summary.action.flatten();
            batch.push(notice);
        }
        batch
    }
}

/// Where a funnel write records its notice: straight to the sinks (an autocommit write whose
/// statement already committed), or into a transaction's buffer.
pub(crate) enum Outbox<'a> {
    Now(&'a ChangeHub),
    Buffer(&'a ChangeHub, &'a mut NoticeBuf),
}

impl<'a> Outbox<'a> {
    pub(crate) fn now(hub: &'a ChangeHub) -> Self {
        Outbox::Now(hub)
    }

    pub(crate) fn buffered(hub: &'a ChangeHub, buf: &'a mut NoticeBuf) -> Self {
        Outbox::Buffer(hub, buf)
    }

    pub(crate) fn active(&self) -> bool {
        match self {
            Outbox::Now(hub) | Outbox::Buffer(hub, _) => hub.active(),
        }
    }

    /// `true` inside a transaction: only a [`TxRepo`](crate::TxRepo) buffers its notices.
    pub(crate) fn in_transaction(&self) -> bool {
        matches!(self, Outbox::Buffer(..))
    }

    /// Who writes through this outbox. A write with no transaction has no actor: `System`.
    pub(crate) fn who(&self) -> crate::audit::AuditWho {
        match self {
            Outbox::Now(_) => crate::audit::AuditWho::system(),
            Outbox::Buffer(_, buf) => buf.who,
        }
    }

    /// The row locker of the transaction behind this outbox, if there is one.
    pub(crate) fn locker(&self) -> Option<&crate::aggregate::RowLocker> {
        match self {
            Outbox::Now(_) => None,
            Outbox::Buffer(_, buf) => buf.locker.as_ref(),
        }
    }

    /// Whether this write skips the `#[invariant]` rules (`without_invariants`).
    pub(crate) fn skips_invariants(&self) -> bool {
        match self {
            Outbox::Now(_) => false,
            Outbox::Buffer(_, buf) => buf.skip_invariants,
        }
    }

    /// Remember that this transaction touched the subject row `key` of an aggregate rule.
    pub(crate) fn touch(&self, rule: &'static crate::invariant::AggregateRule, key: Value) {
        if let Outbox::Buffer(_, buf) = self {
            buf.touched.add(rule, key);
        }
    }

    /// The hub that the notices of this outbox reach.
    pub(crate) fn hub(&self) -> &'a ChangeHub {
        match self {
            Outbox::Now(hub) | Outbox::Buffer(hub, _) => hub,
        }
    }

    /// Record several notices of one write as one batch (one publish, one cluster envelope).
    pub(crate) fn record_all(&mut self, notices: Vec<ChangeNotice>) {
        match self {
            Outbox::Now(hub) => hub.publish(&notices),
            Outbox::Buffer(hub, buf) => {
                if hub.active() {
                    for notice in notices {
                        buf.push(notice);
                    }
                }
            }
        }
    }

    pub(crate) fn record(&mut self, notice: ChangeNotice) {
        match self {
            Outbox::Now(hub) => hub.publish(std::slice::from_ref(&notice)),
            Outbox::Buffer(hub, buf) => {
                if hub.active() {
                    buf.push(notice);
                }
            }
        }
    }
}

/// The `#[rush(parent)]` key of `row` as an id, if it has one.
pub(crate) fn parent_of<R: Resource>(row: &R) -> Option<AnyId> {
    parent_id(row.rush_parent_key()?)
}

/// A parent key [`Value`](crate::value::Value) as an id.
pub(crate) fn parent_id(value: crate::value::Value) -> Option<AnyId> {
    use crate::value::Value;
    match value {
        Value::Int(n) => Some(AnyId::Int(n)),
        Value::Uuid(u) => Some(AnyId::Uuid(u)),
        Value::Text(t) => t.parse().ok(),
        _ => None,
    }
}

/// The changed column names a notice may list: the written columns, sorted, with
/// `#[rush(private)]` ones removed.
pub(crate) fn public_fields<'a, R: Resource>(
    columns: impl IntoIterator<Item = &'a String>,
) -> Vec<String> {
    let private = R::resource_schema().private;
    let mut fields: Vec<String> = columns
        .into_iter()
        .filter(|name| !private.contains(&name.as_str()))
        .cloned()
        .collect();
    fields.sort();
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(resource: &str, n: u64) -> ChangeNotice {
        let mut notice = ChangeNotice::new(resource, ChangeKind::Created);
        notice.ids = vec![AnyId::Int(n as i64)];
        notice.count = 1;
        notice
    }

    #[test]
    fn a_notice_round_trips_through_the_wire() {
        let mut n = ChangeNotice::new("posts", ChangeKind::Updated);
        n.ids = vec![AnyId::Uuid(onrush_core::uuid::Uuid::nil()), AnyId::Int(7)];
        n.count = 2;
        n.fields = vec!["title".into()];
        n.parent = Some(AnyId::Int(3));
        n.action = Some("publish".into());
        assert_eq!(ChangeNotice::decode(&n.encode()), Some(n));
        let bulk = ChangeNotice::new("posts", ChangeKind::Bulk(BulkOp::Purge));
        assert_eq!(ChangeNotice::decode(&bulk.encode()), Some(bulk));
    }

    #[test]
    fn an_unknown_version_or_garbage_decodes_to_none() {
        assert!(ChangeNotice::decode(b"nope").is_none());
        let text = String::from_utf8(ChangeNotice::new("posts", ChangeKind::Created).encode())
            .unwrap()
            .replace("\"v\":1", "\"v\":2");
        assert!(ChangeNotice::decode(text.as_bytes()).is_none());
    }

    #[test]
    fn topics_are_built_from_the_table_key() {
        assert_eq!(topic_resource("posts"), "rush:changed:posts");
        assert_eq!(topic_record("posts", 5), "rush:changed:posts:5");
        assert_eq!(topic_bulk("posts"), "rush:changed:posts:bulk");
        assert_eq!(
            ChangeNotice::resync_for_topic("rush:changed:posts:5")
                .unwrap()
                .resource,
            "posts"
        );
        assert!(ChangeNotice::resync_for_topic("room:1").is_none());
    }

    #[test]
    fn a_collapse_keeps_a_shared_action_and_the_union_of_the_columns() {
        let acted = |n: u64, action: Option<&str>, field: &str| {
            let mut notice = notice("posts", n);
            notice.kind = ChangeKind::Updated;
            notice.action = action.map(str::to_string);
            notice.fields = vec![field.to_string()];
            notice
        };
        // `run_many`-style: every write is the same action, so the bulk notice still says so.
        let mut buf = NoticeBuf::default();
        for n in 0..=(MAX_NOTICES_PER_RESOURCE as u64) {
            buf.push(acted(n, Some("publish"), "status"));
        }
        let mut inner = NoticeBuf::default();
        inner.push(acted(999, Some("publish"), "published_at"));
        buf.merge(inner);
        let batch = buf.into_batch();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].action.as_deref(), Some("publish"));
        assert_eq!(batch[0].fields, vec!["published_at", "status"]);

        // A mix of actions (or an action and a plain write) has no one name to report.
        let mut buf = NoticeBuf::default();
        for n in 0..=(MAX_NOTICES_PER_RESOURCE as u64) {
            buf.push(acted(n, Some("publish"), "status"));
        }
        buf.push(acted(1000, None, "title"));
        let batch = buf.into_batch();
        assert_eq!(batch[0].action, None);
        assert_eq!(batch[0].fields, vec!["status", "title"]);
    }

    #[test]
    fn a_notice_reaches_its_parent_record_and_bulk_topics() {
        let mut n = ChangeNotice::new("cards", ChangeKind::Updated);
        n.ids = vec![AnyId::Int(5), AnyId::Int(6)];
        n.parent = Some(AnyId::Int(2));
        assert_eq!(
            n.topics(),
            vec![
                "rush:changed:cards",
                "rush:changed:cards:in:2",
                "rush:changed:cards:5",
                "rush:changed:cards:6",
            ]
        );
        let mut bulk = ChangeNotice::new("cards", ChangeKind::Bulk(BulkOp::Update));
        assert_eq!(
            bulk.topics(),
            vec!["rush:changed:cards", "rush:changed:cards:bulk"]
        );
        bulk.parent = Some(AnyId::Int(2));
        assert_eq!(
            bulk.topics(),
            vec!["rush:changed:cards", "rush:changed:cards:bulk"],
            "a parent view hears a coarse bulk once, on the bulk topic"
        );
        assert_eq!(topic_parent("cards", 2), "rush:changed:cards:in:2");
        assert_eq!(
            ChangeNotice::resync_for_topic("rush:changed:cards:in:2")
                .unwrap()
                .resource,
            "cards"
        );
    }

    #[test]
    fn a_batch_round_trips_splits_and_survives_a_bad_neighbour() {
        let one = |n: u64| {
            let mut notice = notice("posts", n);
            notice.parent = Some(AnyId::Int(1));
            notice
        };
        let batch: Vec<_> = (0..3).map(one).collect();
        let payloads = ChangeNotice::encode_batch(&batch);
        assert_eq!(payloads.len(), 1, "one commit, one envelope");
        assert_eq!(ChangeNotice::decode_batch(&payloads[0]), Some(batch));
        assert!(ChangeNotice::encode_batch(&[]).is_empty());

        // Past the size cap a commit splits in write order, never mid-notice.
        let mut fat = ChangeNotice::new("posts", ChangeKind::Updated);
        fat.ids = (0..MAX_BULK_IDS)
            .map(|_| AnyId::Uuid(onrush_core::uuid::Uuid::now_v7()))
            .collect();
        fat.count = fat.ids.len() as u64;
        let many: Vec<_> = (0..40).map(|_| fat.clone()).collect();
        let payloads = ChangeNotice::encode_batch(&many);
        assert!(payloads.len() > 1);
        assert!(payloads.iter().all(|p| p.len() <= MAX_BATCH_BYTES));
        let back: Vec<_> = payloads
            .iter()
            .flat_map(|p| ChangeNotice::decode_batch(p).unwrap())
            .collect();
        assert_eq!(back, many);

        // A newer container version is ignored whole; a notice this build cannot read is
        // skipped without losing its neighbours.
        let text = String::from_utf8(ChangeNotice::encode_batch(&[one(1)]).remove(0)).unwrap();
        assert!(
            ChangeNotice::decode_batch(text.replace("\"v\":1,\"b\"", "\"v\":2,\"b\"").as_bytes())
                .is_none()
        );
        let mixed = format!(
            "{{\"v\":1,\"b\":[{{\"v\":9}},{}]}}",
            String::from_utf8(one(2).encode()).unwrap()
        );
        assert_eq!(
            ChangeNotice::decode_batch(mixed.as_bytes()),
            Some(vec![one(2)])
        );
        assert!(ChangeNotice::decode_batch(b"{\"v\":1}").is_none());
    }

    #[test]
    fn the_previous_releases_notice_bytes_still_decode() {
        // Frozen from the per-topic wire of the first release (field order as it wrote them).
        let legacy =
            br#"{"a":null,"f":["title"],"ids":[7],"k":"updated","n":1,"p":null,"r":"posts","v":1}"#;
        let got = ChangeNotice::decode(legacy).unwrap();
        assert_eq!(got.kind, ChangeKind::Updated);
        assert_eq!(got.ids, vec![AnyId::Int(7)]);
        assert_eq!(got.fields, vec!["title".to_string()]);
    }

    #[test]
    fn the_buffer_collapses_past_the_cap_and_merges() {
        let mut buf = NoticeBuf::default();
        for n in 0..(MAX_NOTICES_PER_RESOURCE as u64 + 1) {
            buf.push(notice("posts", n));
        }
        buf.push(notice("comments", 1));
        let mut inner = NoticeBuf::default();
        inner.push(notice("posts", 9));
        inner.push(notice("tags", 9));
        buf.merge(inner);
        let batch = buf.into_batch();
        let posts: Vec<_> = batch.iter().filter(|n| n.resource == "posts").collect();
        assert_eq!(posts.len(), 1, "collapsed into one notice");
        assert_eq!(posts[0].kind, ChangeKind::Bulk(BulkOp::Mixed));
        assert_eq!(posts[0].count, MAX_NOTICES_PER_RESOURCE as u64 + 2);
        assert!(posts[0].ids.is_empty());
        assert_eq!(batch.iter().filter(|n| n.resource == "comments").count(), 1);
        assert_eq!(batch.iter().filter(|n| n.resource == "tags").count(), 1);
    }
}
