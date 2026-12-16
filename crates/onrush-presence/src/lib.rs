//! # onrush-presence
//!
//! Distributed presence tracking — "who is online, in which room" — on top of
//! onrush's [`PubSub`].
//!
//! ```
//! # use onrush_presence::Presence;
//! # use onrush_pubsub::PubSub;
//! # use serde_json::json;
//! # #[tokio::main]
//! # async fn main() {
//! let pubsub = PubSub::new();
//! let presence = Presence::new(&pubsub);
//!
//! // Track a participant. The returned guard IS the presence: drop it (the
//! // tab closed, the socket died, the task ended) and the participant leaves.
//! let _guard = presence.track("room:lobby", "alice", json!({"name": "Alice"}));
//!
//! assert_eq!(presence.count("room:lobby"), 1);
//! for (key, metas) in presence.list("room:lobby") {
//!     println!("{key} is here ({} session(s))", metas.len());
//! }
//! # }
//! ```
//!
//! In an onrush app, build presence from the app's own hub — the one live
//! sockets subscribe on — not a fresh `PubSub`:
//!
//! ```ignore
//! let app = Onrush::new(config, repo);
//! let presence = Presence::new(app.pubsub());   // the SAME hub the sockets use
//! let app = app.manage(presence);
//! ```
//!
//! ## Design notes
//!
//! - **It rides `PubSub`, so clustering is transparent.** Presence announces
//!   itself with ordinary [`PubSub::broadcast`] messages on reserved
//!   `onrush:presence:wire:{topic}` topics. On a single node they never leave
//!   the process; with `onrush-cluster` running they span every node — no
//!   presence-specific configuration, and no dependency on the cluster crate.
//! - **Heartbeats + TTL, not an event log.** Cluster delivery is best-effort
//!   and at-most-once (see the clustering chapter), so presence cannot rely on
//!   every join/leave arriving. Instead each node re-announces its own entries
//!   every [`PresenceConfig::heartbeat`] and expires remote entries not heard
//!   from within [`PresenceConfig::ttl`]. A missed message heals on the next
//!   heartbeat; a crashed node's entries age out on their own.
//! - **Ordering is atomic per mutation, then last-writer-wins.** Every state
//!   change and the wire/diff messages describing it are emitted together under
//!   one lock, so no local race can publish them out of order (an inverted
//!   Leave/Sync would otherwise resurrect a departed session). Across nodes, a
//!   per-entry monotonic sequence makes a stale re-announce lose to the newer
//!   one, so concurrent meta updates converge. The one residual case — a stale
//!   announce arriving *after* a leave crossed the network reordered — heals at
//!   TTL, exactly like a lost message.
//! - **Leaves are RAII.** [`Presence::track`] returns a [`TrackGuard`]; dropping
//!   it broadcasts the leave. Tie the guard's lifetime to whatever "being
//!   present" means — a live view's field, a connection task's stack frame —
//!   and cleanup is automatic. There is deliberately no `untrack(key)`: the
//!   guard is the single authority for one tracked session, so presence can't
//!   leak or double-free.
//! - **Diffs are computed, then broadcast locally.** Raw wire traffic
//!   (heartbeats, re-announces) is not what an app wants to render. Each node
//!   interprets the wire — plus its own TTL expiries, which produce *no* wire
//!   message at all — into [`PresenceDiff`]s and publishes them with
//!   [`PubSub::broadcast_local`] on [`Presence::diff_topic`]. Subscribe there
//!   (e.g. `Socket::subscribe`) and re-render on every message.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

// tokio's Instant, not std's: identical in production, but it honors the
// paused/auto-advanced clock under `#[tokio::test(start_paused = true)]`, so
// the TTL-expiry protocol is deterministically testable.
use tokio::time::Instant;

use onrush_pubsub::{PubSub, RecvError, Subscription};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Wire messages (cluster-spanning, internal) live under this prefix.
const WIRE_PREFIX: &str = "onrush:presence:wire:";
/// Interpreted diffs (node-local, the app-facing feed) live under this one.
const DIFF_PREFIX: &str = "onrush:presence:diff:";

fn wire_topic(topic: &str) -> String {
    format!("{WIRE_PREFIX}{topic}")
}

/// Upper bound on the random delay before answering a peer's [`Wire::Hello`],
/// so a node joining a large cluster doesn't receive every answer in the same
/// instant.
const HELLO_JITTER_MS: u64 = 400;

/// Timing knobs for the heartbeat/TTL protocol.
///
/// The defaults (15 s heartbeat, 45 s TTL) mean a crashed node's entries
/// survive at most 45 s, and one lost heartbeat is harmless — an entry only
/// expires after three in a row go missing. Tighten both for fast-twitch UIs,
/// but keep `ttl` a comfortable multiple of `heartbeat`: at `ttl <=
/// heartbeat` every entry would flap out between announcements
/// ([`Presence::with_config`] rejects that outright).
#[derive(Clone, Debug)]
pub struct PresenceConfig {
    /// How often this node re-announces everything it tracks.
    pub heartbeat: Duration,
    /// How long a remote entry survives without being heard from.
    pub ttl: Duration,
}

impl Default for PresenceConfig {
    fn default() -> Self {
        PresenceConfig {
            heartbeat: Duration::from_secs(15),
            ttl: Duration::from_secs(45),
        }
    }
}

/// One participant on a topic: the identity `key` it was tracked under and the
/// `meta` value supplied to [`Presence::track`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresenceEntry {
    /// The participant's identity — e.g. a user id. Several concurrent tracks
    /// (two tabs) may share one key; see [`PresenceDiff`] for how that folds.
    pub key: String,
    /// The metadata given at track time (or the latest [`TrackGuard::update`]).
    pub meta: Value,
}

/// What changed on a topic, at *key* granularity.
///
/// A key joins when its **first** session appears (across all nodes) and
/// leaves when its **last** one disappears — a user opening a second tab
/// produces no diff, closing one of two tabs produces no diff. `updates`
/// reports meta changes for a key that stays present ([`TrackGuard::update`]);
/// when a key has several sessions it carries the changed session's meta —
/// call [`Presence::list`] if you need every session's meta.
///
/// Delivered JSON-serialized on [`Presence::diff_topic`]; decode with
/// [`Presence::decode_diff`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresenceDiff {
    /// The (application) topic this diff belongs to.
    pub topic: String,
    /// Keys that appeared.
    pub joins: Vec<PresenceEntry>,
    /// Keys whose meta changed while present.
    pub updates: Vec<PresenceEntry>,
    /// Keys that disappeared (explicit leave or TTL expiry), with their last
    /// known meta.
    pub leaves: Vec<PresenceEntry>,
}

impl PresenceDiff {
    fn new(topic: &str) -> Self {
        PresenceDiff {
            topic: topic.to_string(),
            joins: Vec::new(),
            updates: Vec::new(),
            leaves: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.joins.is_empty() && self.updates.is_empty() && self.leaves.is_empty()
    }
}

/// The cluster-facing protocol, JSON on `onrush:presence:wire:{topic}`.
#[derive(Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Wire {
    /// Announce (or refresh — this doubles as the heartbeat) tracked sessions.
    Sync {
        node: String,
        entries: Vec<WireEntry>,
    },
    /// One session ended deliberately (its [`TrackGuard`] dropped).
    Leave {
        node: String,
        key: String,
        r#ref: u64,
    },
    /// A node started watching: peers with entries answer with a prompt
    /// (jittered) `Sync` so the newcomer converges before the next heartbeat.
    Hello { node: String },
    /// A tag from a newer protocol version. Unknown tags deserialize here
    /// instead of erroring, so a mixed-version cluster degrades to silently
    /// ignoring messages it doesn't understand rather than warn-spamming every
    /// heartbeat. (Unknown *fields* in known variants are already tolerated.)
    #[serde(other)]
    Unknown,
}

#[derive(Serialize, Deserialize)]
struct WireEntry {
    key: String,
    r#ref: u64,
    /// A per-origin-node monotonic stamp. A receiver applies an entry only if
    /// its `seq` exceeds what it already recorded, so a stale re-announce can
    /// never revert a newer meta even if the network reorders it. Defaulted so
    /// a message from a peer that predates the field still decodes.
    #[serde(default)]
    seq: u64,
    meta: Value,
}

/// One tracked session, globally unique: `node` is the tracking [`Presence`]
/// instance, `ref` its per-instance counter. Two tabs for the same user are
/// two ids sharing a `key`.
#[derive(Hash, PartialEq, Eq, Clone)]
struct EntryId {
    node: String,
    key: String,
    r#ref: u64,
}

struct Entry {
    meta: Value,
    /// `None` for sessions tracked by this instance — they never expire, only
    /// their [`TrackGuard`] removes them. `Some(last heard)` for remote ones.
    last_seen: Option<Instant>,
    /// The highest wire `seq` applied for this entry (see [`WireEntry::seq`]).
    /// Meaningful only for remote entries; unused for local ones.
    seq: u64,
}

struct TopicState {
    entries: HashMap<EntryId, Entry>,
    /// Live [`TrackGuard`]s + [`WatchGuard`]s on this topic. At zero the
    /// listener stops and the state drops — an untracked, unwatched topic
    /// costs nothing, mirroring the hub's lazy topics.
    handles: usize,
    listener: tokio::task::JoinHandle<()>,
}

impl TopicState {
    fn key_present(&self, key: &str) -> bool {
        self.entries.keys().any(|id| id.key == key)
    }

    /// This node's own entries as a wire snapshot, each stamped with a fresh
    /// monotonic `seq` from `clock` so every re-announce strictly advances.
    fn local_wire_entries(&self, clock: &AtomicU64) -> Vec<WireEntry> {
        self.entries
            .iter()
            .filter(|(_, e)| e.last_seen.is_none())
            .map(|(id, e)| WireEntry {
                key: id.key.clone(),
                r#ref: id.r#ref,
                seq: clock.fetch_add(1, Ordering::Relaxed),
                meta: e.meta.clone(),
            })
            .collect()
    }
}

/// Lock, recovering from poison like the hub does (see `onrush-pubsub`): the
/// protected data is a plain map, so continuing after a panic elsewhere is
/// safe, and one poisoned guard must not cascade into a presence-wide outage.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| {
        m.clear_poison();
        poisoned.into_inner()
    })
}

/// Messages accumulated while the topics lock is held and flushed by
/// [`Inner::locked_emit`] *before* the lock is released, so a mutation and the
/// wire/diff messages that describe it are one atomic, totally-ordered unit.
#[derive(Default)]
struct Outbound {
    wire: Vec<(String, Vec<u8>)>,
    diffs: Vec<(String, Vec<u8>)>,
}

impl Outbound {
    fn wire(&mut self, topic: &str, msg: &Wire) {
        let payload = serde_json::to_vec(msg).expect("presence wire message serializes");
        self.wire.push((wire_topic(topic), payload));
    }

    fn diff(&mut self, diff: &PresenceDiff) {
        if diff.is_empty() {
            return;
        }
        let payload = serde_json::to_vec(diff).expect("presence diff serializes");
        self.diffs
            .push((Presence::diff_topic(&diff.topic), payload));
    }

    fn send(self, pubsub: &PubSub) {
        for (topic, payload) in self.wire {
            // Cluster-spanning: local Presence instances AND every other node.
            pubsub.broadcast(&topic, payload);
        }
        for (topic, payload) in self.diffs {
            // Node-local: every node computes its own diffs from the wire.
            pubsub.broadcast_local(&topic, payload);
        }
    }
}

struct Inner {
    pubsub: PubSub,
    node: String,
    config: PresenceConfig,
    /// Allocates per-session `ref`s (identity) …
    next_ref: AtomicU64,
    /// … and per-message `seq`s (ordering). Kept separate: a `ref` names a
    /// session for its whole life, a `seq` advances on every announce.
    next_seq: AtomicU64,
    topics: Mutex<HashMap<String, TopicState>>,
    pending_announces: Mutex<HashSet<String>>,
    /// Set once right after construction (the sweeper needs a `Weak` to the
    /// finished `Arc`), aborted on drop.
    sweeper: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Tasks hold only a `Weak` back to us (so this drop can run at all) and
        // exit on their next wake-up; aborting just makes that immediate.
        if let Some(handle) = lock_mut(&mut self.sweeper).take() {
            handle.abort();
        }
        for state in lock_mut(&mut self.topics).values() {
            state.listener.abort();
        }
    }
}

/// `lock()` for the `&mut self` case (`Mutex::get_mut`), same poison recovery.
fn lock_mut<T>(m: &mut Mutex<T>) -> &mut T {
    m.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A cheaply-cloneable handle to presence state. Create **one** per app and
/// hand copies out — build it from the app's hub (`Presence::new(app.pubsub())`)
/// and `app.manage(presence)`, exactly like the hub itself. Two instances on
/// one hub behave as two independent nodes: correct, but each carries its own
/// heartbeats for nothing.
///
/// Requires a tokio runtime (it spawns its heartbeat task at construction).
#[derive(Clone)]
pub struct Presence {
    inner: Arc<Inner>,
}

impl Presence {
    /// Create a presence node on `pubsub` with the default
    /// [`PresenceConfig`].
    pub fn new(pubsub: &PubSub) -> Self {
        Self::with_config(pubsub, PresenceConfig::default())
    }

    /// Create a presence node with explicit timing.
    ///
    /// # Panics
    ///
    /// If `heartbeat` is zero or `ttl <= heartbeat` — such a node would expire
    /// every remote entry between announcements, flapping join/leave forever.
    pub fn with_config(pubsub: &PubSub, config: PresenceConfig) -> Self {
        assert!(
            config.heartbeat > Duration::ZERO,
            "presence heartbeat must be non-zero"
        );
        assert!(
            config.ttl > config.heartbeat,
            "presence ttl ({:?}) must exceed the heartbeat interval ({:?})",
            config.ttl,
            config.heartbeat
        );
        let heartbeat = config.heartbeat;
        let inner = Arc::new(Inner {
            pubsub: pubsub.clone(),
            node: uuid::Uuid::new_v4().to_string(),
            config,
            next_ref: AtomicU64::new(1),
            next_seq: AtomicU64::new(1),
            topics: Mutex::new(HashMap::new()),
            pending_announces: Mutex::new(HashSet::new()),
            sweeper: Mutex::new(None),
        });
        let weak = Arc::downgrade(&inner);
        let handle = tokio::spawn(async move {
            let mut tick = tokio::time::interval(heartbeat);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await; // the first tick is immediate; track() already announced
            loop {
                tick.tick().await;
                let Some(inner) = weak.upgrade() else { return };
                inner.sweep();
            }
        });
        *lock(&inner.sweeper) = Some(handle);
        Presence { inner }
    }

    /// Track a session for `key` on `topic`. The session lives exactly as long
    /// as the returned guard: dropping it leaves. `meta` is any JSON value
    /// shown to other participants (name, avatar, device, …).
    ///
    /// Tracking implies watching — [`list`](Self::list) works on `topic` while
    /// the guard (or any [`watch`](Self::watch)) is alive.
    pub fn track(&self, topic: &str, key: &str, meta: Value) -> TrackGuard {
        self.inner.ensure_topic(topic);
        let r#ref = self.inner.next_ref.fetch_add(1, Ordering::Relaxed);
        let seq = self.inner.next_seq.fetch_add(1, Ordering::Relaxed);
        self.inner.locked_emit(|topics, out| {
            let Some(state) = topics.get_mut(topic) else {
                return;
            };
            let joined = !state.key_present(key);
            state.entries.insert(
                EntryId {
                    node: self.inner.node.clone(),
                    key: key.to_string(),
                    r#ref,
                },
                Entry {
                    meta: meta.clone(),
                    last_seen: None,
                    seq,
                },
            );
            if joined {
                let mut diff = PresenceDiff::new(topic);
                diff.joins.push(PresenceEntry {
                    key: key.to_string(),
                    meta: meta.clone(),
                });
                out.diff(&diff);
            }
            out.wire(
                topic,
                &Wire::Sync {
                    node: self.inner.node.clone(),
                    entries: vec![WireEntry {
                        key: key.to_string(),
                        r#ref,
                        seq,
                        meta: meta.clone(),
                    }],
                },
            );
        });
        TrackGuard {
            inner: Arc::clone(&self.inner),
            topic: topic.to_string(),
            key: key.to_string(),
            r#ref,
        }
    }

    /// Observe `topic` without participating — an admin dashboard, a lurker
    /// count. Keeps the topic's state populated so [`list`](Self::list) and
    /// [`count`](Self::count) work; drop the guard to stop.
    pub fn watch(&self, topic: &str) -> WatchGuard {
        self.inner.ensure_topic(topic);
        WatchGuard {
            inner: Arc::clone(&self.inner),
            topic: topic.to_string(),
        }
    }

    /// Everyone on `topic` right now: key → the metas of each live session
    /// (two tabs = two metas), sorted by key.
    ///
    /// Only topics currently tracked or watched have state — on any other
    /// topic this returns an empty map. Hold a [`watch`](Self::watch) (or
    /// track) first.
    pub fn list(&self, topic: &str) -> BTreeMap<String, Vec<Value>> {
        let topics = lock(&self.inner.topics);
        let Some(state) = topics.get(topic) else {
            return BTreeMap::new();
        };
        let mut map: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for (id, entry) in &state.entries {
            map.entry(id.key.clone())
                .or_default()
                .push(entry.meta.clone());
        }
        map
    }

    /// Distinct keys present on `topic` (a user with two tabs counts once).
    /// Same caveat as [`list`](Self::list): unwatched topics read as empty.
    pub fn count(&self, topic: &str) -> usize {
        let topics = lock(&self.inner.topics);
        let Some(state) = topics.get(topic) else {
            return 0;
        };
        let keys: HashSet<&str> = state.entries.keys().map(|id| id.key.as_str()).collect();
        keys.len()
    }

    /// This instance's node id (a per-construction UUID) — appears as `node`
    /// in wire traffic; useful in logs.
    pub fn node(&self) -> &str {
        &self.inner.node
    }

    /// The node-local topic [`PresenceDiff`]s for `topic` are delivered on.
    /// Subscribe here — `socket.subscribe(&Presence::diff_topic("room:1"))` in
    /// a live view's `mount` — and decode each message with
    /// [`decode_diff`](Self::decode_diff).
    pub fn diff_topic(topic: &str) -> String {
        format!("{DIFF_PREFIX}{topic}")
    }

    /// Decode a message received on a [`diff_topic`](Self::diff_topic).
    /// `None` if the bytes aren't a presence diff (e.g. a stray publisher on
    /// the reserved topic).
    pub fn decode_diff(message: &[u8]) -> Option<PresenceDiff> {
        serde_json::from_slice(message).ok()
    }
}

impl Inner {
    /// Run `f` under the topics lock, then flush its [`Outbound`] **while the
    /// lock is still held**. This is the crate's ordering guarantee: a state
    /// mutation and the messages describing it reach the hub as one unit, in an
    /// order consistent with every other mutation. Without it, a leave sent by
    /// a dropping guard could overtake a heartbeat re-announce built just
    /// before it and resurrect the departed session until TTL.
    ///
    /// Deadlock-free despite holding a lock across hub calls: `pubsub` never
    /// reaches back into presence — a broadcast only wakes the per-topic
    /// listener task *asynchronously* — so the topics mutex and the hub's
    /// internal mutexes are always acquired in the same order, never in a cycle.
    fn locked_emit<R>(
        &self,
        f: impl FnOnce(&mut HashMap<String, TopicState>, &mut Outbound) -> R,
    ) -> R {
        let mut topics = lock(&self.topics);
        let mut out = Outbound::default();
        let r = f(&mut topics, &mut out);
        out.send(&self.pubsub);
        r
    }

    /// Get-or-create `topic`'s state, counting a new handle. Creation
    /// subscribes to the topic's wire traffic *before* broadcasting a `Hello`,
    /// so the prompt re-announces it solicits cannot be missed.
    fn ensure_topic(self: &Arc<Self>, topic: &str) {
        let mut topics = lock(&self.topics);
        if let Some(state) = topics.get_mut(topic) {
            state.handles += 1;
            return;
        }
        let sub = self.pubsub.subscribe(wire_topic(topic));
        let listener = tokio::spawn(listen(Arc::downgrade(self), topic.to_string(), sub));
        topics.insert(
            topic.to_string(),
            TopicState {
                entries: HashMap::new(),
                handles: 1,
                listener,
            },
        );
        // Solicit re-announces under the same lock the subscription was made in,
        // so nothing between subscribe and Hello can slip through unheard.
        let mut out = Outbound::default();
        out.wire(
            topic,
            &Wire::Hello {
                node: self.node.clone(),
            },
        );
        out.send(&self.pubsub);
    }

    fn release_topic(&self, topic: &str) {
        let mut topics = lock(&self.topics);
        let Some(state) = topics.get_mut(topic) else {
            return;
        };
        state.handles -= 1;
        if state.handles == 0 {
            let state = topics.remove(topic).expect("present above");
            state.listener.abort();
        }
    }

    fn handle_wire(self: &Arc<Self>, topic: &str, bytes: &[u8]) {
        let Ok(msg) = serde_json::from_slice::<Wire>(bytes) else {
            tracing::warn!(topic, "undecodable presence wire message ignored");
            return;
        };
        // Our own broadcasts come back to us through the hub; local state is
        // already authoritative for them. `Unknown` is a newer node's variant.
        match msg {
            Wire::Hello { node } if node != self.node => self.schedule_announce(topic),
            Wire::Sync { node, entries } if node != self.node => {
                self.apply_sync(topic, node, entries);
            }
            Wire::Leave { node, key, r#ref } if node != self.node => {
                self.apply_leave(topic, node, key, r#ref);
            }
            Wire::Hello { .. } | Wire::Sync { .. } | Wire::Leave { .. } | Wire::Unknown => {}
        }
    }

    fn apply_sync(&self, topic: &str, node: String, entries: Vec<WireEntry>) {
        let now = Instant::now();
        self.locked_emit(|topics, out| {
            let Some(state) = topics.get_mut(topic) else {
                return;
            };
            let mut diff = PresenceDiff::new(topic);
            for we in entries {
                let id = EntryId {
                    node: node.clone(),
                    key: we.key.clone(),
                    r#ref: we.r#ref,
                };
                match state.entries.get_mut(&id) {
                    Some(entry) => {
                        // Any message is evidence the origin is alive, so
                        // liveness always refreshes; meta only moves forward.
                        entry.last_seen = Some(now);
                        if we.seq > entry.seq {
                            entry.seq = we.seq;
                            if entry.meta != we.meta {
                                entry.meta = we.meta.clone();
                                diff.updates.push(PresenceEntry {
                                    key: we.key,
                                    meta: we.meta,
                                });
                            }
                        }
                    }
                    None => {
                        let joined = !state.key_present(&we.key);
                        state.entries.insert(
                            id,
                            Entry {
                                meta: we.meta.clone(),
                                last_seen: Some(now),
                                seq: we.seq,
                            },
                        );
                        if joined {
                            diff.joins.push(PresenceEntry {
                                key: we.key,
                                meta: we.meta,
                            });
                        }
                    }
                }
            }
            out.diff(&diff);
        });
    }

    fn apply_leave(&self, topic: &str, node: String, key: String, r#ref: u64) {
        self.locked_emit(|topics, out| {
            let Some(state) = topics.get_mut(topic) else {
                return;
            };
            let id = EntryId {
                node,
                key: key.clone(),
                r#ref,
            };
            let Some(entry) = state.entries.remove(&id) else {
                return;
            };
            if !state.key_present(&key) {
                let mut diff = PresenceDiff::new(topic);
                diff.leaves.push(PresenceEntry {
                    key,
                    meta: entry.meta,
                });
                out.diff(&diff);
            }
        });
    }

    /// Answer a peer's `Hello` with this node's entries for `topic`, after a
    /// random delay so a whole cluster doesn't answer at once.
    fn schedule_announce(self: &Arc<Self>, topic: &str) {
        if !lock(&self.pending_announces).insert(topic.to_string()) {
            return;
        }
        let weak = Arc::downgrade(self);
        let topic = topic.to_string();
        let jitter = Duration::from_millis(rand::random_range(0..HELLO_JITTER_MS));
        tokio::spawn(async move {
            tokio::time::sleep(jitter).await;
            let Some(inner) = weak.upgrade() else { return };
            inner.announce(&topic);
            lock(&inner.pending_announces).remove(&topic);
        });
    }

    fn announce(&self, topic: &str) {
        self.locked_emit(|topics, out| {
            let Some(state) = topics.get(topic) else {
                return;
            };
            let entries = state.local_wire_entries(&self.next_seq);
            if entries.is_empty() {
                return;
            }
            out.wire(
                topic,
                &Wire::Sync {
                    node: self.node.clone(),
                    entries,
                },
            );
        });
    }

    /// One heartbeat: expire remote entries past the TTL (emitting leave
    /// diffs — a crashed node sends no wire message, this is where its users
    /// go offline) and re-announce everything local.
    fn sweep(&self) {
        let now = Instant::now();
        let ttl = self.config.ttl;
        self.locked_emit(|topics, out| {
            for (topic, state) in topics.iter_mut() {
                let expired: Vec<EntryId> = state
                    .entries
                    .iter()
                    .filter(|(_, e)| {
                        e.last_seen
                            .is_some_and(|seen| now.duration_since(seen) > ttl)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                let mut diff = PresenceDiff::new(topic);
                for id in expired {
                    let entry = state.entries.remove(&id).expect("collected above");
                    tracing::debug!(topic, key = %id.key, node = %id.node, "presence entry expired");
                    if !state.key_present(&id.key) {
                        diff.leaves.push(PresenceEntry {
                            key: id.key,
                            meta: entry.meta,
                        });
                    }
                }
                out.diff(&diff);
                let entries = state.local_wire_entries(&self.next_seq);
                if !entries.is_empty() {
                    out.wire(
                        topic,
                        &Wire::Sync {
                            node: self.node.clone(),
                            entries,
                        },
                    );
                }
            }
        });
    }
}

/// Per-topic wire listener: applies peer traffic to local state until the
/// topic's last handle drops (abort) or the `Presence` itself is gone.
async fn listen(weak: Weak<Inner>, topic: String, mut sub: Subscription) {
    loop {
        match sub.recv().await {
            Ok(bytes) => {
                let Some(inner) = weak.upgrade() else { return };
                inner.handle_wire(&topic, &bytes);
            }
            Err(RecvError::Lagged(missed)) => {
                // Recoverable by design: anything missed is re-announced on
                // the senders' next heartbeats. Keep looping — never `return`,
                // or the node would stop applying all remote presence.
                tracing::warn!(
                    topic,
                    missed,
                    "presence listener lagged; healing on heartbeats"
                );
            }
            Err(RecvError::Closed) => return,
        }
    }
}

/// A live tracked session (see [`Presence::track`]). Dropping it broadcasts
/// the leave — bind it to the lifetime that *is* the presence: a live view
/// field, a connection task local.
#[must_use = "dropping the guard immediately untracks the session"]
pub struct TrackGuard {
    inner: Arc<Inner>,
    topic: String,
    key: String,
    r#ref: u64,
}

impl TrackGuard {
    /// Replace this session's meta (e.g. `{"typing": true}`), announcing the
    /// change to all nodes. Peers see it as [`PresenceDiff::updates`]. Setting
    /// the current value again is a no-op.
    pub fn update(&self, meta: Value) {
        let seq = self.inner.next_seq.fetch_add(1, Ordering::Relaxed);
        self.inner.locked_emit(|topics, out| {
            let Some(state) = topics.get_mut(&self.topic) else {
                return;
            };
            let id = EntryId {
                node: self.inner.node.clone(),
                key: self.key.clone(),
                r#ref: self.r#ref,
            };
            let Some(entry) = state.entries.get_mut(&id) else {
                return;
            };
            if entry.meta == meta {
                return;
            }
            entry.meta = meta.clone();
            entry.seq = seq;
            let mut diff = PresenceDiff::new(&self.topic);
            diff.updates.push(PresenceEntry {
                key: self.key.clone(),
                meta: meta.clone(),
            });
            out.diff(&diff);
            out.wire(
                &self.topic,
                &Wire::Sync {
                    node: self.inner.node.clone(),
                    entries: vec![WireEntry {
                        key: self.key.clone(),
                        r#ref: self.r#ref,
                        seq,
                        meta,
                    }],
                },
            );
        });
    }

    /// The topic this session is tracked on.
    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// The key this session is tracked under.
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for TrackGuard {
    fn drop(&mut self) {
        self.inner.locked_emit(|topics, out| {
            if let Some(state) = topics.get_mut(&self.topic) {
                let id = EntryId {
                    node: self.inner.node.clone(),
                    key: self.key.clone(),
                    r#ref: self.r#ref,
                };
                if let Some(entry) = state.entries.remove(&id)
                    && !state.key_present(&self.key)
                {
                    let mut diff = PresenceDiff::new(&self.topic);
                    diff.leaves.push(PresenceEntry {
                        key: self.key.clone(),
                        meta: entry.meta,
                    });
                    out.diff(&diff);
                }
            }
            // Announce the leave even if local state is already gone — remote
            // nodes still hold the entry. Emitted under the same lock as the
            // removal so no concurrent heartbeat can re-announce it afterward.
            out.wire(
                &self.topic,
                &Wire::Leave {
                    node: self.inner.node.clone(),
                    key: self.key.clone(),
                    r#ref: self.r#ref,
                },
            );
        });
        self.inner.release_topic(&self.topic);
    }
}

/// A live read-only interest in a topic (see [`Presence::watch`]). Dropping
/// it releases the topic; when the last watcher/tracker is gone the topic's
/// state is discarded.
#[must_use = "dropping the guard immediately stops watching"]
pub struct WatchGuard {
    inner: Arc<Inner>,
    topic: String,
}

impl WatchGuard {
    /// The topic being watched.
    pub fn topic(&self) -> &str {
        &self.topic
    }
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.inner.release_topic(&self.topic);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A config with test-scale timing: expiry visible within a second of
    /// (paused) time, heartbeat comfortably inside the ttl.
    fn fast() -> PresenceConfig {
        PresenceConfig {
            heartbeat: Duration::from_millis(100),
            ttl: Duration::from_millis(320),
        }
    }

    /// Poll `check` until it holds, failing loudly if it never does. For
    /// cross-node assertions: delivery crosses listener tasks, so state
    /// changes are eventually-visible, not immediate.
    async fn converge(check: impl Fn() -> bool) {
        for _ in 0..200 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("state never converged");
    }

    /// Receive diffs from `sub` until one matches `want`, with a bounded
    /// number of attempts so a broken test fails instead of hanging. Multiple
    /// nodes on one hub each publish their own copy of every event on the same
    /// diff topic, so tests must select the diff they mean, not take the next.
    async fn diff_where(
        sub: &mut Subscription,
        want: impl Fn(&PresenceDiff) -> bool,
    ) -> PresenceDiff {
        for _ in 0..64 {
            let bytes = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .expect("timed out waiting for a presence diff")
                .expect("diff subscription closed");
            if let Some(diff) = Presence::decode_diff(&bytes)
                && want(&diff)
            {
                return diff;
            }
        }
        panic!("no matching diff after 64 messages");
    }

    async fn next_diff(sub: &mut Subscription) -> PresenceDiff {
        diff_where(sub, |_| true).await
    }

    /// Hand-craft a wire Sync as a ghost node would send it — also pins the
    /// wire format.
    fn ghost_sync(node: &str, key: &str, r#ref: u64, seq: u64, meta: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "t": "sync",
            "node": node,
            "entries": [{"key": key, "ref": r#ref, "seq": seq, "meta": meta}],
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn track_appears_and_drop_leaves() {
        let hub = PubSub::new();
        let presence = Presence::new(&hub);

        let guard = presence.track("room:1", "alice", json!({"name": "Alice"}));
        assert_eq!(presence.count("room:1"), 1);
        assert_eq!(
            presence.list("room:1").get("alice").map(Vec::len),
            Some(1),
            "alice should be listed once"
        );

        drop(guard);
        assert_eq!(presence.count("room:1"), 0);
        assert!(presence.list("room:1").is_empty());
    }

    #[tokio::test]
    async fn diffs_fire_on_join_and_leave() {
        let hub = PubSub::new();
        let presence = Presence::new(&hub);
        let mut diffs = hub.subscribe(Presence::diff_topic("room:1"));

        let guard = presence.track("room:1", "alice", json!(1));
        let diff = next_diff(&mut diffs).await;
        assert_eq!(diff.topic, "room:1");
        assert_eq!(
            diff.joins,
            vec![PresenceEntry {
                key: "alice".into(),
                meta: json!(1)
            }]
        );
        assert!(diff.leaves.is_empty());

        drop(guard);
        let diff = next_diff(&mut diffs).await;
        assert_eq!(
            diff.leaves,
            vec![PresenceEntry {
                key: "alice".into(),
                meta: json!(1)
            }]
        );
        assert!(diff.joins.is_empty());
    }

    #[tokio::test]
    async fn second_session_for_a_key_folds_into_one_presence() {
        let hub = PubSub::new();
        let presence = Presence::new(&hub);
        let mut diffs = hub.subscribe(Presence::diff_topic("room:1"));

        let tab1 = presence.track("room:1", "alice", json!({"tab": 1}));
        let join = next_diff(&mut diffs).await;
        assert_eq!(join.joins.len(), 1);

        // A second tab: listed as a second meta, but no join diff.
        let tab2 = presence.track("room:1", "alice", json!({"tab": 2}));
        assert_eq!(presence.count("room:1"), 1);
        assert_eq!(presence.list("room:1")["alice"].len(), 2);

        // Closing one of two tabs: still present, no leave diff.
        drop(tab1);
        assert_eq!(presence.count("room:1"), 1);
        assert_eq!(presence.list("room:1")["alice"].len(), 1);

        // Closing the last: the leave fires.
        drop(tab2);
        let leave = next_diff(&mut diffs).await;
        assert_eq!(
            leave.leaves.len(),
            1,
            "only the final drop leaves: {leave:?}"
        );
        assert_eq!(presence.count("room:1"), 0);
    }

    #[tokio::test]
    async fn two_nodes_on_one_hub_converge() {
        let hub = PubSub::new();
        let a = Presence::new(&hub);
        let b = Presence::new(&hub);
        assert_ne!(a.node(), b.node());

        let _watch = b.watch("room:1");
        let mut b_diffs = hub.subscribe(Presence::diff_topic("room:1"));

        // Note: both nodes publish diffs on the same hub-local diff topic, so
        // this subscription sees each event twice (once per node); next_diff
        // returning either copy is fine — the content is identical.
        let guard = a.track("room:1", "alice", json!({"name": "Alice"}));
        let diff = diff_where(&mut b_diffs, |d| !d.joins.is_empty()).await;
        assert_eq!(diff.joins[0].key, "alice");
        // The diff we caught may be a's own copy, delivered before b's
        // listener has applied the sync — poll b for convergence.
        converge(|| b.count("room:1") == 1).await;
        assert_eq!(b.list("room:1")["alice"], vec![json!({"name": "Alice"})]);

        drop(guard);
        let diff = diff_where(&mut b_diffs, |d| !d.leaves.is_empty()).await;
        assert_eq!(diff.leaves[0].key, "alice");
        converge(|| b.count("room:1") == 0).await;
    }

    #[tokio::test]
    async fn cross_node_key_fold_keeps_a_surviving_session() {
        // Same key tracked from two nodes; dropping one must NOT leave the key
        // — exercises the `!key_present` fold in apply_leave across nodes.
        let hub = PubSub::new();
        let a = Presence::new(&hub);
        let b = Presence::new(&hub);

        let a_guard = a.track("room:1", "alice", json!({"node": "a"}));
        let _b_guard = b.track("room:1", "alice", json!({"node": "b"}));

        // b now sees two sessions for alice (its own + a's), one key.
        converge(|| b.list("room:1").get("alice").map(Vec::len) == Some(2)).await;
        assert_eq!(b.count("room:1"), 1);

        let mut b_diffs = hub.subscribe(Presence::diff_topic("room:1"));
        drop(a_guard);

        // b's own alice survives: still one key, one session — and no leave
        // diff should describe alice as gone.
        converge(|| b.list("room:1").get("alice").map(Vec::len) == Some(1)).await;
        assert_eq!(b.count("room:1"), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), async {
                loop {
                    let d = next_diff(&mut b_diffs).await;
                    if d.leaves.iter().any(|e| e.key == "alice") {
                        return; // a spurious leave for a still-present key
                    }
                }
            })
            .await
            .is_err(),
            "no leave diff should fire while a session for alice survives"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn hello_burst_schedules_only_one_announcement() {
        let hub = PubSub::new();
        let presence = Presence::new(&hub);
        let _guard = presence.track("room:1", "alice", json!(1));
        let before = presence.inner.next_seq.load(Ordering::Relaxed);
        for _ in 0..20 {
            presence.inner.schedule_announce("room:1");
        }
        tokio::time::sleep(Duration::from_millis(HELLO_JITTER_MS + 50)).await;
        assert_eq!(presence.inner.next_seq.load(Ordering::Relaxed), before + 1);
        assert!(lock(&presence.inner.pending_announces).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn hello_converges_a_late_watcher_before_the_heartbeat() {
        let hub = PubSub::new();
        // Heartbeat far away: only the Hello → prompt re-announce can explain
        // fast convergence.
        let slow = PresenceConfig {
            heartbeat: Duration::from_secs(600),
            ttl: Duration::from_secs(1800),
        };
        let a = Presence::with_config(&hub, slow.clone());
        let _guard = a.track("room:1", "alice", json!(1));

        let b = Presence::with_config(&hub, slow);
        let _watch = b.watch("room:1");

        // Paused time: sleeping just past the max jitter auto-advances the
        // clock; well under the 600 s heartbeat.
        tokio::time::sleep(Duration::from_millis(HELLO_JITTER_MS + 50)).await;
        assert_eq!(b.count("room:1"), 1, "hello should have solicited alice");
    }

    #[tokio::test(start_paused = true)]
    async fn silent_node_expires_after_ttl_with_a_leave_diff() {
        let hub = PubSub::new();
        let b = Presence::with_config(&hub, fast());
        let _watch = b.watch("room:1");
        let mut diffs = hub.subscribe(Presence::diff_topic("room:1"));

        // A "node" that announces once and then dies.
        hub.broadcast(
            &wire_topic("room:1"),
            ghost_sync("ghost", "casper", 7, 1, json!({"boo": true})),
        );

        let join = diff_where(&mut diffs, |d| !d.joins.is_empty()).await;
        assert_eq!(join.joins[0].key, "casper");
        assert_eq!(b.count("room:1"), 1);

        // No further heartbeats from the ghost: after ttl (plus one sweep
        // tick) it must be expired with a leave diff.
        tokio::time::sleep(fast().ttl + 2 * fast().heartbeat).await;
        let leave = diff_where(&mut diffs, |d| !d.leaves.is_empty()).await;
        assert_eq!(leave.leaves[0].key, "casper");
        assert_eq!(leave.leaves[0].meta, json!({"boo": true}));
        assert_eq!(b.count("room:1"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeats_keep_live_entries_from_expiring() {
        let hub = PubSub::new();
        let a = Presence::with_config(&hub, fast());
        let b = Presence::with_config(&hub, fast());
        let _watch = b.watch("room:1");
        let _guard = a.track("room:1", "alice", json!(1));

        // Give the join a moment to land, then outlast many TTLs: a's
        // heartbeats must keep alice alive on b.
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(b.count("room:1"), 1);
        tokio::time::sleep(10 * fast().ttl).await;
        assert_eq!(b.count("room:1"), 1, "heartbeats should refresh the entry");
    }

    #[tokio::test]
    async fn update_changes_meta_everywhere_and_emits_update_diffs() {
        let hub = PubSub::new();
        let a = Presence::new(&hub);
        let b = Presence::new(&hub);
        let _watch = b.watch("room:1");
        let mut diffs = hub.subscribe(Presence::diff_topic("room:1"));

        let guard = a.track("room:1", "alice", json!({"typing": false}));
        let join = diff_where(&mut diffs, |d| !d.joins.is_empty()).await;
        assert!(!join.joins.is_empty());

        guard.update(json!({"typing": true}));
        // Both nodes emit an update diff; check content, then convergence.
        let diff = diff_where(&mut diffs, |d| !d.updates.is_empty()).await;
        assert_eq!(
            diff.updates,
            vec![PresenceEntry {
                key: "alice".into(),
                meta: json!({"typing": true})
            }]
        );
        // b's copy converges (poll briefly — delivery crosses a task).
        converge(|| b.list("room:1").get("alice") == Some(&vec![json!({"typing": true})])).await;
    }

    #[tokio::test]
    async fn update_with_unchanged_meta_emits_nothing() {
        let hub = PubSub::new();
        let presence = Presence::new(&hub);
        let mut diffs = hub.subscribe(Presence::diff_topic("room:1"));

        let guard = presence.track("room:1", "alice", json!({"typing": false}));
        let _join = diff_where(&mut diffs, |d| !d.joins.is_empty()).await;

        // Setting the same meta must not emit a diff. Prove it by racing a
        // real update behind it: the FIRST diff we then see must be the real
        // one, never a redundant echo of the no-op.
        guard.update(json!({"typing": false})); // no-op
        guard.update(json!({"typing": true})); // real
        let diff = diff_where(&mut diffs, |d| !d.updates.is_empty()).await;
        assert_eq!(diff.updates[0].meta, json!({"typing": true}));
    }

    #[tokio::test]
    async fn stale_sync_never_reverts_newer_meta() {
        // A newer meta (seq 5) then an older one (seq 2) for the same session:
        // last-writer-wins keeps the newer, defending against network reorder.
        let hub = PubSub::new();
        let b = Presence::with_config(&hub, fast());
        let _watch = b.watch("room:1");

        hub.broadcast(
            &wire_topic("room:1"),
            ghost_sync("ghost", "alice", 1, 5, json!({"v": "new"})),
        );
        converge(|| b.list("room:1").get("alice") == Some(&vec![json!({"v": "new"})])).await;

        hub.broadcast(
            &wire_topic("room:1"),
            ghost_sync("ghost", "alice", 1, 2, json!({"v": "OLD"})),
        );
        // Give the stale message time to (not) take effect.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            b.list("room:1").get("alice"),
            Some(&vec![json!({"v": "new"})]),
            "a lower-seq sync must not overwrite a newer meta"
        );
    }

    #[tokio::test]
    async fn lagged_listener_survives_and_reconverges() {
        // Tiny hub buffer so a small burst forces the listener to lag; it must
        // log-and-continue (not return), then apply a later message.
        let hub = PubSub::with_capacity(2);
        let b = Presence::with_config(&hub, fast());
        let _watch = b.watch("room:1");

        // Flood past the 2-slot buffer while the listener is parked, forcing a
        // Lagged error on its next recv.
        for i in 0..64u64 {
            hub.broadcast(
                &wire_topic("room:1"),
                ghost_sync("ghost", &format!("u{i}"), i + 1, i + 1, json!(i)),
            );
        }

        // The listener must still be alive: a fresh, distinct sync applied
        // after the flood proves it kept running through the lag.
        converge(|| {
            hub.broadcast(
                &wire_topic("room:1"),
                ghost_sync("ghost", "late", 9999, 9999, json!("here")),
            );
            b.list("room:1").get("late") == Some(&vec![json!("here")])
        })
        .await;
    }

    #[tokio::test]
    async fn unwatched_topics_read_empty_and_state_is_reclaimed() {
        let hub = PubSub::new();
        let presence = Presence::new(&hub);
        assert!(presence.list("nowhere").is_empty());
        assert_eq!(presence.count("nowhere"), 0);

        // Watch, then drop: per-topic state (and its wire subscription on the
        // hub) must be reclaimed.
        {
            let _watch = presence.watch("room:1");
            assert_eq!(hub.subscriber_count(&wire_topic("room:1")), 1);
        }
        assert!(lock(&presence.inner.topics).is_empty());
        // The listener task is aborted on release; the runtime drops it (and
        // its hub subscription) asynchronously — poll briefly.
        for _ in 0..100 {
            if hub.subscriber_count(&wire_topic("room:1")) == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("wire subscription was not reclaimed after the last watcher dropped");
    }

    #[tokio::test]
    async fn undecodable_wire_traffic_is_ignored() {
        let hub = PubSub::new();
        let presence = Presence::new(&hub);
        let _watch = presence.watch("room:1");

        hub.broadcast(&wire_topic("room:1"), b"not json".to_vec());
        // Give the listener a chance to (not) choke.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(presence.count("room:1"), 0);
    }

    #[tokio::test]
    async fn unknown_future_variant_is_ignored_not_rejected() {
        // A newer protocol tag must deserialize to Wire::Unknown (a no-op),
        // not fail decoding — so mixed-version clusters don't warn-spam.
        let hub = PubSub::new();
        let presence = Presence::new(&hub);
        let _watch = presence.watch("room:1");

        let future = serde_json::to_vec(&json!({
            "t": "supernova", "node": "newer", "payload": {"whatever": true}
        }))
        .unwrap();
        assert!(
            serde_json::from_slice::<Wire>(&future).is_ok(),
            "an unknown tag should decode to Wire::Unknown, not error"
        );
        hub.broadcast(&wire_topic("room:1"), future);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(presence.count("room:1"), 0);
    }

    #[tokio::test]
    #[should_panic(expected = "heartbeat must be non-zero")]
    async fn with_config_rejects_zero_heartbeat() {
        let hub = PubSub::new();
        let _ = Presence::with_config(
            &hub,
            PresenceConfig {
                heartbeat: Duration::ZERO,
                ttl: Duration::from_secs(1),
            },
        );
    }

    #[tokio::test]
    #[should_panic(expected = "must exceed the heartbeat")]
    async fn with_config_rejects_ttl_not_exceeding_heartbeat() {
        let hub = PubSub::new();
        let _ = Presence::with_config(
            &hub,
            PresenceConfig {
                heartbeat: Duration::from_secs(10),
                ttl: Duration::from_secs(10),
            },
        );
    }
}
