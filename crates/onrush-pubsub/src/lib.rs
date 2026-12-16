//! # onrush-pubsub
//!
//! A small, fast, in-process publish/subscribe hub built on
//! [`tokio::sync::broadcast`]. It is the spine of rush's real-time features:
//! channels and live views subscribe to topics, and any part of the app can
//! broadcast to them.
//!
//! ```
//! # use onrush_pubsub::PubSub;
//! # #[tokio::main]
//! # async fn main() {
//! let pubsub = PubSub::new();
//! let mut sub = pubsub.subscribe("room:lobby");
//! pubsub.broadcast("room:lobby", b"hello".to_vec());
//! let msg = sub.recv().await.unwrap();
//! assert_eq!(msg, b"hello");
//! # }
//! ```
//!
//! ## Design notes
//!
//! - **Topics are strings.** Convention (not enforcement) is `resource:id`, e.g.
//!   `room:lobby` or `user:42`. This mirrors Phoenix.PubSub topic naming.
//! - **Messages are opaque bytes.** Higher layers serialize JSON into them. Keeping
//!   the core payload-agnostic means the same hub carries channel frames and live
//!   diffs alike.
//! - **Lazy topics.** A topic's broadcast channel is created on first subscribe or
//!   first broadcast and torn down when the last subscriber drops, so idle topics
//!   cost nothing.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use tokio::sync::broadcast;
pub use tokio::sync::broadcast::error::RecvError;

/// The shared topic registry. Aliased so the poison-recovery helper and the
/// struct fields that hold it stay in sync.
type Registry = Mutex<HashMap<String, Weak<Topic>>>;

/// A sink that carries locally-originated broadcasts to other cluster nodes.
///
/// Implemented by `onrush-cluster`; kept here (dependency-free) so the hub can
/// forward without depending on iroh. `forward` MUST be non-blocking — implementations
/// enqueue onto a channel and return immediately.
pub trait ClusterForwarder: Send + Sync + 'static {
    /// Forward a locally-originated broadcast to the rest of the cluster.
    fn forward(&self, topic: &str, payload: &[u8]);
}

/// Lock `registry`, recovering from a poisoned guard instead of panicking.
///
/// A panic while holding this lock poisons it; left as-is, every later
/// `lock().unwrap()` would panic — one failure cascading into a hub-wide
/// outage. `into_inner` recovers the guard, but the mutex stays poisoned, so we
/// also [`Mutex::clear_poison`] to restore `Ok` results for future callers.
/// That matters for [`Topic::drop`], whose `if let Ok(..)` eviction would
/// otherwise be silently skipped forever, leaking topic tombstones. The
/// protected data is a plain map, so continuing after a poison is safe.
fn lock_registry(registry: &Registry) -> MutexGuard<'_, HashMap<String, Weak<Topic>>> {
    registry.lock().unwrap_or_else(|poisoned| {
        registry.clear_poison();
        poisoned.into_inner()
    })
}

/// A cheaply-cloneable handle to the pub/sub hub. Clones share one underlying
/// registry, so you can stash a `PubSub` in your app state and hand copies out
/// freely.
#[derive(Clone)]
pub struct PubSub {
    inner: Arc<Registry>,
    // Only application types can create entries. Byte topics and cluster peers
    // have no way to address these process-local subscriptions.
    events: Arc<Mutex<HashMap<TypeId, Box<dyn Any + Send + Sync>>>>,
    capacity: usize,
    /// The currently-registered cluster forwarder, if any. A `Mutex<Option<_>>`
    /// (not a set-once `OnceLock`) so a `ClusterNode` can register its forwarder
    /// on start *and* withdraw it on shutdown — otherwise a torn-down cluster
    /// would leave a forwarder enqueuing onto a dead channel forever, silently
    /// dropping every later `broadcast`'s cluster hop. See [`PubSub::set_forwarder`]
    /// and [`PubSub::clear_forwarder`].
    forwarder: Arc<Mutex<Option<Arc<dyn ClusterForwarder>>>>,
    /// Bundle relays: a topic whose payload is a bundle of messages for other topics. See
    /// [`PubSub::set_bundle_relay`].
    relays: Arc<Mutex<HashMap<String, BundleRelay>>>,
}

/// Expands one received bundle payload into local deliveries (via
/// [`PubSub::broadcast_local`]).
pub type BundleRelay = Arc<dyn Fn(&PubSub, &[u8]) + Send + Sync>;

/// The bundle topics that are reserved even before a relay is registered:
/// `rush:changed!batch`, the cluster envelope of the ORM's change notices
/// (`onrush_core::reserved::CHANGE_BATCH_TOPIC`). App code cannot send on them with
/// [`PubSub::broadcast`], [`PubSub::broadcast_local`] or [`PubSub::forward`], so it cannot
/// inject a fake batch into the relays of other nodes.
pub const RESERVED_BUNDLE_TOPICS: &[&str] = &["rush:changed!batch"];

fn is_reserved_bundle(topic: &str) -> bool {
    RESERVED_BUNDLE_TOPICS.contains(&topic)
}

/// The sending side of a bundle topic, from [`PubSub::set_bundle_relay`]. Whoever registered
/// the relay holds it; the generic send calls refuse the topic.
#[derive(Clone)]
pub struct BundleSender {
    pubsub: PubSub,
    topic: String,
}

impl BundleSender {
    /// Send one bundle payload to the rest of the cluster **only** (see
    /// [`PubSub::forward`]). Without a cluster forwarder, this does nothing.
    pub fn forward(&self, payload: &[u8]) {
        self.pubsub.forward_unchecked(&self.topic, payload);
    }
}

/// One topic's broadcast channel. Held alive by its subscribers and senders; the
/// registry only keeps a [`Weak`] reference so empty topics are reclaimed.
struct Topic {
    name: String,
    sender: broadcast::Sender<Arc<Vec<u8>>>,
    registry: Arc<Registry>,
}

impl Drop for Topic {
    fn drop(&mut self) {
        // Last strong ref is gone — evict ourselves so the map doesn't leak
        // tombstones. Guard against a racing re-subscribe that already replaced us.
        let mut map = lock_registry(&self.registry);
        if let Some(weak) = map.get(&self.name)
            && weak.strong_count() == 0
        {
            map.remove(&self.name);
        }
    }
}

/// The receiving end of a topic subscription. Drop it to unsubscribe.
pub struct Subscription {
    // Keeping the Arc<Topic> alive ensures the topic isn't evicted while we listen.
    _topic: Arc<Topic>,
    rx: broadcast::Receiver<Arc<Vec<u8>>>,
}

impl PubSub {
    /// The default per-topic buffer depth used by [`PubSub::new`].
    pub const DEFAULT_CAPACITY: usize = 256;

    /// Create a hub with the default per-topic capacity.
    pub fn new() -> Self {
        Self::with_capacity(Self::DEFAULT_CAPACITY)
    }

    /// Create a hub whose topics each buffer `capacity` messages. A subscriber
    /// that lags beyond this many messages observes [`RecvError::Lagged`].
    pub fn with_capacity(capacity: usize) -> Self {
        assert!(capacity > 0, "pubsub capacity must be non-zero");
        PubSub {
            inner: Arc::new(Mutex::new(HashMap::new())),
            events: Arc::default(),
            capacity,
            forwarder: Arc::new(Mutex::new(None)),
            relays: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Listen for new local events of type `T`. Clones of the hub share
    /// subscribers. A slow listener receives `RecvError::Lagged`.
    pub fn listen<T: Clone + Send + 'static>(&self) -> broadcast::Receiver<T> {
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        events
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Box::new(broadcast::Sender::<T>::new(self.capacity)))
            .downcast_ref::<broadcast::Sender<T>>()
            .unwrap()
            .subscribe()
    }

    /// Publish after commit. Returns the number of local receivers. There is
    /// no replay or persistence. Use a job when losing an event is unacceptable.
    pub fn emit<T: Clone + Send + 'static>(&self, event: T) -> usize {
        let sender = self
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&TypeId::of::<T>())
            .and_then(|s| s.downcast_ref::<broadcast::Sender<T>>())
            .cloned();
        sender.and_then(|s| s.send(event).ok()).unwrap_or_default()
    }

    /// Subscribe to `topic`, creating it if necessary. The returned
    /// [`Subscription`] receives every message broadcast after this call.
    pub fn subscribe(&self, topic: impl Into<String>) -> Subscription {
        let topic = self.topic(topic.into());
        let rx = topic.sender.subscribe();
        Subscription { _topic: topic, rx }
    }

    /// Deliver `payload` to local subscribers of `topic`. Returns the count reached.
    ///
    /// Delivering to a topic with no subscribers is a no-op that returns `0` and
    /// does not allocate a lingering topic.
    fn deliver(&self, topic: &str, payload: Vec<u8>) -> usize {
        let existing = {
            let map = lock_registry(&self.inner);
            map.get(topic).and_then(Weak::upgrade)
        };
        match existing {
            Some(t) => t.sender.send(Arc::new(payload)).unwrap_or(0),
            None => 0,
        }
    }

    /// Broadcast `payload` to every current subscriber of `topic`, and — if a
    /// cluster forwarder is registered — to every other node in the cluster.
    ///
    /// Returns the number of *local* subscribers that received it. Broadcasting
    /// to a topic with no local subscribers is a no-op for delivery (returns `0`)
    /// but still forwards to the cluster when a forwarder is set.
    pub fn broadcast(&self, topic: &str, payload: Vec<u8>) -> usize {
        if self.refuse_bundle(topic, "broadcast") {
            return 0;
        }
        // Snapshot the forwarder out of the lock so the (non-blocking) `forward`
        // call never runs while the lock is held — clearing on shutdown must not
        // be able to deadlock against a concurrent broadcast.
        let forwarder = self
            .forwarder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(fw) = forwarder {
            fw.forward(topic, &payload);
        }
        self.deliver(topic, payload)
    }

    /// Broadcast to local subscribers only, never crossing the cluster. Use for
    /// high-volume node-local topics (e.g. presence heartbeats).
    ///
    /// A **bundle** topic (see [`set_bundle_relay`](Self::set_bundle_relay) and
    /// [`RESERVED_BUNDLE_TOPICS`]) is refused here and in [`broadcast`](Self::broadcast): it
    /// returns `0`, logs, and delivers nothing. Only a peer's envelope reaches a bundle relay,
    /// through [`deliver_from_peer`](Self::deliver_from_peer).
    pub fn broadcast_local(&self, topic: &str, payload: Vec<u8>) -> usize {
        if self.refuse_bundle(topic, "broadcast_local") {
            return 0;
        }
        self.deliver(topic, payload)
    }

    /// Deliver a message that a cluster peer sent: the receive path of the cluster layer,
    /// never app code. It delivers to local subscribers only, so remote messages are not
    /// re-forwarded. A message on a bundle topic goes to the topic's relay, which expands it
    /// into its own messages; it is never delivered as itself. Returns the local subscribers
    /// reached (`0` for a bundle).
    pub fn deliver_from_peer(&self, topic: &str, payload: Vec<u8>) -> usize {
        if let Some(relay) = self.relay(topic) {
            relay(self, &payload);
            return 0;
        }
        if is_reserved_bundle(topic) {
            // A bundle topic without a relay (no change sink on this hub): deliver nothing.
            return 0;
        }
        self.deliver(topic, payload)
    }

    /// Send `payload` on `topic` to the rest of the cluster **only**. Nothing is delivered
    /// locally. Without a cluster forwarder, this function does nothing.
    /// A bundle topic is refused (logged): send a bundle with the [`BundleSender`] that
    /// [`set_bundle_relay`](Self::set_bundle_relay) returns.
    pub fn forward(&self, topic: &str, payload: &[u8]) {
        if self.refuse_bundle(topic, "forward") {
            return;
        }
        self.forward_unchecked(topic, payload);
    }

    fn forward_unchecked(&self, topic: &str, payload: &[u8]) {
        let forwarder = self
            .forwarder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(fw) = forwarder {
            fw.forward(topic, payload);
        }
    }

    fn relay(&self, topic: &str) -> Option<BundleRelay> {
        self.relays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(topic)
            .cloned()
    }

    /// Whether `topic` is a bundle topic, which only its [`BundleSender`] may send on. Logs
    /// the refusal.
    fn refuse_bundle(&self, topic: &str, call: &'static str) -> bool {
        let bundle = is_reserved_bundle(topic) || self.relay(topic).is_some();
        if bundle {
            tracing::error!(
                topic,
                call,
                "pub/sub refused: a bundle topic carries the framework's own envelopes and is \
                 never sent by app code"
            );
        }
        bundle
    }

    /// Register the relay of a **bundle** topic on the receiving side, and get the
    /// [`BundleSender`], the only way to send on that topic.
    /// The cluster delivers a message from a peer through
    /// [`deliver_from_peer`](Self::deliver_from_peer).
    /// A message for `topic` goes to `relay`, not to the subscribers of `topic`.
    /// The `relay` sends the message to the real topics with `broadcast_local`.
    /// From now on, [`broadcast`](Self::broadcast), [`broadcast_local`](Self::broadcast_local)
    /// and [`forward`](Self::forward) refuse `topic`.
    /// A new relay replaces an earlier relay for the same topic.
    pub fn set_bundle_relay(&self, topic: &str, relay: BundleRelay) -> BundleSender {
        self.relays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(topic.to_string(), relay);
        BundleSender {
            pubsub: self.clone(),
            topic: topic.to_string(),
        }
    }

    /// Register (or replace) the cluster forwarder.
    ///
    /// Replacing rather than set-once means starting a fresh `ClusterNode`
    /// against an already-used hub installs the new forwarder instead of being
    /// silently ignored. Paired with [`clear_forwarder`](PubSub::clear_forwarder),
    /// which a node calls on shutdown so `broadcast` reverts to purely local
    /// delivery rather than enqueuing onto a dead channel.
    pub fn set_forwarder(&self, forwarder: Arc<dyn ClusterForwarder>) {
        *self.forwarder.lock().unwrap_or_else(|p| p.into_inner()) = Some(forwarder);
    }

    /// Withdraw the cluster forwarder, reverting `broadcast` to local-only.
    ///
    /// Called by `ClusterNode::shutdown` so that once a node leaves the cluster,
    /// `broadcast` behaves exactly as it did before clustering was started —
    /// delivering to local subscribers and forwarding nowhere — instead of
    /// handing messages to a forwarder whose drain task is gone.
    pub fn clear_forwarder(&self) {
        *self.forwarder.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Whether a cluster forwarder is registered, i.e. whether a [`broadcast`](Self::broadcast)
    /// reaches other nodes even when no local subscriber listens. A publisher that would only
    /// build a payload for local subscribers checks
    /// `subscriber_count(topic) > 0 || has_forwarder()` first.
    pub fn has_forwarder(&self) -> bool {
        self.forwarder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// An identity for this hub, equal for every clone of it and distinct between hubs
    /// alive at the same time: what lets a publisher installed per hub (the web edge's change
    /// sink) be installed once. Not stable across processes.
    #[doc(hidden)]
    pub fn hub_key(&self) -> usize {
        Arc::as_ptr(&self.inner) as *const () as usize
    }

    /// Number of live subscribers on `topic` right now.
    pub fn subscriber_count(&self, topic: &str) -> usize {
        let map = lock_registry(&self.inner);
        map.get(topic)
            .and_then(Weak::upgrade)
            .map(|t| t.sender.receiver_count())
            .unwrap_or(0)
    }

    /// Number of topics currently alive (have at least one subscriber).
    pub fn topic_count(&self) -> usize {
        let map = lock_registry(&self.inner);
        map.values().filter(|w| w.strong_count() > 0).count()
    }

    /// Get-or-create the `Arc<Topic>` for `name`.
    fn topic(&self, name: String) -> Arc<Topic> {
        let mut map = lock_registry(&self.inner);
        if let Some(existing) = map.get(&name).and_then(Weak::upgrade) {
            return existing;
        }
        let (sender, _) = broadcast::channel(self.capacity);
        let topic = Arc::new(Topic {
            name: name.clone(),
            sender,
            registry: Arc::clone(&self.inner),
        });
        map.insert(name, Arc::downgrade(&topic));
        topic
    }
}

impl Default for PubSub {
    fn default() -> Self {
        Self::new()
    }
}

impl Subscription {
    /// Await the next message. Returns `Ok(bytes)` on delivery, or [`RecvError`].
    pub async fn recv(&mut self) -> Result<Vec<u8>, RecvError> {
        self.rx.recv().await.map(|message| (*message).clone())
    }

    /// Non-blocking poll for a ready message, if you'd rather drive the loop
    /// yourself. Returns `Ok(None)` when nothing is buffered.
    pub fn try_recv(&mut self) -> Result<Option<Vec<u8>>, RecvError> {
        use broadcast::error::TryRecvError;
        match self.rx.try_recv() {
            Ok(msg) => Ok(Some((*msg).clone())),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Closed) => Err(RecvError::Closed),
            Err(TryRecvError::Lagged(n)) => Err(RecvError::Lagged(n)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn events_are_local_typed_and_bounded() {
        let hub = PubSub::with_capacity(1);
        assert_eq!(hub.emit(1_u32), 0);
        let mut first = hub.listen::<u32>();
        let mut second = hub.listen::<u32>();
        assert_eq!(hub.emit(1_i32), 0);
        assert_eq!(PubSub::new().emit(1_u32), 0);
        assert_eq!(hub.broadcast("u32", vec![1]), 0);
        assert_eq!(hub.clone().emit(2_u32), 2);
        assert_eq!(first.recv().await, Ok(2));
        drop(first);
        assert_eq!(hub.emit(3_u32), 1);
        assert_eq!(second.recv().await, Err(RecvError::Lagged(1)));
        assert_eq!(second.recv().await, Ok(3));
        drop(hub);
        assert_eq!(second.recv().await, Err(RecvError::Closed));
    }

    #[tokio::test]
    async fn deliver_to_single_subscriber() {
        let ps = PubSub::new();
        let mut sub = ps.subscribe("room:lobby");
        assert_eq!(ps.broadcast("room:lobby", b"hi".to_vec()), 1);
        assert_eq!(sub.recv().await.unwrap(), b"hi");
    }

    #[tokio::test]
    async fn fan_out_to_many() {
        let ps = PubSub::new();
        let mut a = ps.subscribe("t");
        let mut b = ps.subscribe("t");
        assert_eq!(ps.subscriber_count("t"), 2);
        assert_eq!(ps.broadcast("t", b"x".to_vec()), 2);
        assert_eq!(a.recv().await.unwrap(), b"x");
        assert_eq!(b.recv().await.unwrap(), b"x");
    }

    #[tokio::test]
    async fn topics_isolated() {
        let ps = PubSub::new();
        let mut a = ps.subscribe("a");
        let _b = ps.subscribe("b");
        ps.broadcast("b", b"for-b".to_vec());
        // `a` should see nothing yet.
        assert_eq!(a.try_recv().unwrap(), None);
    }

    #[tokio::test]
    async fn forward_reaches_only_the_cluster_and_a_bundle_is_relayed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Count(Arc<AtomicUsize>);
        impl ClusterForwarder for Count {
            fn forward(&self, _topic: &str, _payload: &[u8]) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let ps = PubSub::new();
        let mut sub = ps.subscribe("t");
        let sent = Arc::new(AtomicUsize::new(0));
        ps.forward("t", b"nobody forwards yet"); // no forwarder: a no-op
        ps.set_forwarder(Arc::new(Count(sent.clone())));
        ps.forward("t", b"x");
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        assert_eq!(ps.subscriber_count("t"), 1);

        let sender = ps.set_bundle_relay(
            "bundle",
            Arc::new(|ps: &PubSub, bytes: &[u8]| {
                for part in bytes.split(|b| *b == b',') {
                    ps.broadcast_local("t", part.to_vec());
                }
            }),
        );
        ps.deliver_from_peer("bundle", b"a,b".to_vec());
        assert_eq!(sub.recv().await.unwrap(), b"a");
        assert_eq!(sub.recv().await.unwrap(), b"b");
        assert_eq!(sent.load(Ordering::SeqCst), 1, "a relay never re-forwards");
        sender.forward(b"c");
        assert_eq!(
            sent.load(Ordering::SeqCst),
            2,
            "the relay's owner sends bundles"
        );
    }

    #[tokio::test]
    async fn app_code_cannot_send_on_a_bundle_topic() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Count(Arc<AtomicUsize>);
        impl ClusterForwarder for Count {
            fn forward(&self, _topic: &str, _payload: &[u8]) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let ps = PubSub::new();
        let sent = Arc::new(AtomicUsize::new(0));
        ps.set_forwarder(Arc::new(Count(sent.clone())));
        let relayed = Arc::new(AtomicUsize::new(0));
        let seen = relayed.clone();
        let _sender = ps.set_bundle_relay(
            "bundle",
            Arc::new(move |_: &PubSub, _: &[u8]| {
                seen.fetch_add(1, Ordering::SeqCst);
            }),
        );
        // A registered bundle topic, and the change batch before any relay exists.
        for topic in ["bundle", RESERVED_BUNDLE_TOPICS[0]] {
            let mut sub = ps.subscribe(topic);
            assert_eq!(ps.broadcast(topic, b"fake".to_vec()), 0);
            assert_eq!(ps.broadcast_local(topic, b"fake".to_vec()), 0);
            ps.forward(topic, b"fake");
            assert!(sub.try_recv().unwrap().is_none(), "{topic}");
        }
        assert_eq!(
            sent.load(Ordering::SeqCst),
            0,
            "nothing reached the cluster"
        );
        assert_eq!(
            relayed.load(Ordering::SeqCst),
            0,
            "nothing reached the relay"
        );
        // A reserved bundle topic without a relay delivers nothing from a peer either.
        let mut sub = ps.subscribe(RESERVED_BUNDLE_TOPICS[0]);
        assert_eq!(
            ps.deliver_from_peer(RESERVED_BUNDLE_TOPICS[0], b"x".to_vec()),
            0
        );
        assert!(sub.try_recv().unwrap().is_none());
        // Other topics are untouched.
        assert_eq!(ps.subscriber_count("rush:changed!batch2"), 0);
        ps.broadcast("rush:changed!batch2", b"ok".to_vec());
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn broadcast_to_empty_topic_is_noop() {
        let ps = PubSub::new();
        assert_eq!(ps.broadcast("nobody-here", b"x".to_vec()), 0);
        assert_eq!(ps.topic_count(), 0);
    }

    #[tokio::test]
    async fn dropping_last_subscriber_reclaims_topic() {
        let ps = PubSub::new();
        {
            let _sub = ps.subscribe("ephemeral");
            assert_eq!(ps.topic_count(), 1);
        }
        assert_eq!(ps.topic_count(), 0);
        assert_eq!(ps.subscriber_count("ephemeral"), 0);
    }

    #[tokio::test]
    async fn resubscribe_after_drop_works() {
        let ps = PubSub::new();
        drop(ps.subscribe("t"));
        let mut sub = ps.subscribe("t");
        assert_eq!(ps.broadcast("t", b"again".to_vec()), 1);
        assert_eq!(sub.recv().await.unwrap(), b"again");
    }

    #[tokio::test]
    async fn recovers_from_poisoned_registry_and_keeps_cleaning_up() {
        let ps = PubSub::new();

        // Poison the registry mutex by panicking while holding the guard.
        let inner = Arc::clone(&ps.inner);
        std::thread::spawn(move || {
            let _guard = inner.lock().unwrap();
            panic!("boom");
        })
        .join()
        .unwrap_err();
        assert!(ps.inner.is_poisoned());

        // Reads recover rather than panicking...
        assert_eq!(ps.topic_count(), 0);

        // ...and `Topic::drop` eviction still fires after recovery, so dropped
        // topics don't leak as tombstones (the bug clearing poison fixes).
        {
            let _sub = ps.subscribe("ephemeral");
            assert_eq!(ps.topic_count(), 1);
        }
        assert_eq!(ps.topic_count(), 0);
        assert!(!ps.inner.is_poisoned());
    }

    #[tokio::test]
    async fn broadcast_invokes_forwarder_even_with_no_local_subscribers() {
        use std::sync::Mutex as StdMutex;

        type Captured = Arc<StdMutex<Vec<(String, Vec<u8>)>>>;
        struct Recording(Captured);
        impl ClusterForwarder for Recording {
            fn forward(&self, topic: &str, payload: &[u8]) {
                self.0
                    .lock()
                    .unwrap()
                    .push((topic.to_string(), payload.to_vec()));
            }
        }

        let log: Captured = Arc::new(StdMutex::new(Vec::new()));
        let ps = PubSub::new();
        ps.set_forwarder(Arc::new(Recording(Arc::clone(&log))));

        // No subscribers locally, but the forwarder must still see it.
        assert_eq!(ps.broadcast("post:42", b"changed".to_vec()), 0);
        assert_eq!(
            log.lock().unwrap().as_slice(),
            &[("post:42".to_string(), b"changed".to_vec())]
        );
    }

    #[tokio::test]
    async fn broadcast_local_skips_forwarder_but_delivers() {
        use std::sync::Mutex as StdMutex;
        struct Recording(Arc<StdMutex<usize>>);
        impl ClusterForwarder for Recording {
            fn forward(&self, _topic: &str, _payload: &[u8]) {
                *self.0.lock().unwrap() += 1;
            }
        }
        let count = Arc::new(StdMutex::new(0usize));
        let ps = PubSub::new();
        ps.set_forwarder(Arc::new(Recording(Arc::clone(&count))));

        let mut sub = ps.subscribe("local:only");
        assert_eq!(ps.broadcast_local("local:only", b"hi".to_vec()), 1);
        assert_eq!(sub.recv().await.unwrap(), b"hi");
        assert_eq!(
            *count.lock().unwrap(),
            0,
            "broadcast_local must not forward"
        );
    }

    #[tokio::test]
    async fn set_forwarder_replaces_a_previous_one() {
        use std::sync::Mutex as StdMutex;

        struct Tagged(&'static str, Arc<StdMutex<Vec<&'static str>>>);
        impl ClusterForwarder for Tagged {
            fn forward(&self, _topic: &str, _payload: &[u8]) {
                self.1.lock().unwrap().push(self.0);
            }
        }

        let seen = Arc::new(StdMutex::new(Vec::new()));
        let ps = PubSub::new();
        ps.set_forwarder(Arc::new(Tagged("first", Arc::clone(&seen))));
        // A second registration (e.g. a fresh ClusterNode) must take over.
        ps.set_forwarder(Arc::new(Tagged("second", Arc::clone(&seen))));

        ps.broadcast("post:1", b"x".to_vec());
        assert_eq!(seen.lock().unwrap().as_slice(), &["second"]);
    }

    #[tokio::test]
    async fn clear_forwarder_reverts_to_local_only() {
        use std::sync::Mutex as StdMutex;

        struct Recording(Arc<StdMutex<usize>>);
        impl ClusterForwarder for Recording {
            fn forward(&self, _topic: &str, _payload: &[u8]) {
                *self.0.lock().unwrap() += 1;
            }
        }

        let count = Arc::new(StdMutex::new(0usize));
        let ps = PubSub::new();
        ps.set_forwarder(Arc::new(Recording(Arc::clone(&count))));

        let mut sub = ps.subscribe("t");
        ps.broadcast("t", b"before".to_vec());
        assert_eq!(*count.lock().unwrap(), 1);

        // After clearing, broadcast still delivers locally but forwards nowhere.
        ps.clear_forwarder();
        assert_eq!(ps.broadcast("t", b"after".to_vec()), 1);
        assert_eq!(*count.lock().unwrap(), 1, "cleared forwarder must not fire");
        assert_eq!(sub.recv().await.unwrap(), b"before");
        assert_eq!(sub.recv().await.unwrap(), b"after");
    }

    #[test]
    fn has_forwarder_tracks_set_and_clear() {
        struct Nop;
        impl ClusterForwarder for Nop {
            fn forward(&self, _topic: &str, _payload: &[u8]) {}
        }
        let ps = PubSub::new();
        assert!(!ps.has_forwarder());
        ps.set_forwarder(Arc::new(Nop));
        assert!(ps.has_forwarder());
        ps.clear_forwarder();
        assert!(!ps.has_forwarder());
    }

    #[tokio::test]
    async fn lagging_subscriber_reports_and_recovers() {
        let ps = PubSub::with_capacity(2);
        let mut sub = ps.subscribe("t");
        for i in 0..5u8 {
            ps.broadcast("t", vec![i]);
        }
        // First recv should report a lag, then we can keep reading newer messages.
        match sub.recv().await {
            Err(RecvError::Lagged(n)) => assert!(n >= 1),
            other => panic!("expected lag, got {other:?}"),
        }
        assert!(sub.recv().await.is_ok());
    }
}
