//! The [`ClusterForwarder`] bridge between local pub/sub and the mesh.
//!
//! [`PubSub::broadcast`](onrush_pubsub::PubSub::broadcast) is *synchronous* — it
//! is called from request handlers, timers, and anywhere else app code lives, on
//! threads that must not block on the network. So the forwarder cannot send over
//! the mesh inline; instead [`MeshForwarder::forward`] wraps the broadcast in an
//! [`Envelope`] and pushes it onto an unbounded channel. A dedicated mesh task
//! (spawned by [`ClusterNode::start`](crate::ClusterNode::start)) drains that
//! channel and fans each envelope out over the QUIC mesh.
//!
//! The channel is *bounded*: `forward` uses a non-blocking `try_send`, so it
//! still never `.await`s or blocks the broadcasting thread — but unlike an
//! unbounded queue it cannot grow without limit and exhaust memory when the drain
//! task falls behind (a slow or stalled mesh). Once the queue is full, further
//! broadcasts are *dropped* (counted, and logged with power-of-two throttling)
//! rather than buffered — best-effort, at-most-once delivery, exactly matching
//! what a lagged local subscriber already gets from [`tokio::sync::broadcast`]. A
//! closed channel (cluster shut down) drops the same way.

use std::sync::atomic::{AtomicU64, Ordering};

use onrush_pubsub::ClusterForwarder;
use tokio::sync::mpsc;

use crate::envelope::{Envelope, MessageId, MessageKind};

/// The pub/sub-side end of the bridge: turns local broadcasts into mesh-bound
/// [`Envelope`]s and enqueues them without blocking the caller.
///
/// Registered on the local [`PubSub`](onrush_pubsub::PubSub) via
/// [`set_forwarder`](onrush_pubsub::PubSub::set_forwarder); from then on every
/// `broadcast` (but not `broadcast_local`) calls [`forward`](MeshForwarder::forward).
/// Holds the send half of the drain channel, this node's id (stamped into each
/// envelope's `sender` so a receiver can tell who originated it), and a
/// monotonic id counter reserved for future `call`/reply correlation.
pub struct MeshForwarder {
    /// Send half of the bounded channel drained by the mesh task. `forward` uses
    /// `try_send`, so it stays non-blocking and synchronous while a full queue
    /// caps memory instead of growing without bound.
    tx: mpsc::Sender<Envelope>,
    /// This node's raw 32-byte id, stamped into every outgoing envelope so peers
    /// can attribute the message to its origin.
    sender_id: [u8; 32],
    /// Per-node message counter stamped into each envelope's `id`.
    ///
    /// It is the second half of the relay dedup key `(sender, id)` (see
    /// [`crate::dedup`]), so it is **seeded randomly per process boot** rather than
    /// from 0: after a restart this node keeps the same `sender` id, and starting
    /// the counter from 0 again would re-issue ids that peers still remember from
    /// the previous boot — they would drop the fresh messages as duplicates. A
    /// random 64-bit base makes that astronomically unlikely. Incremented with
    /// wrapping; also gives a future call/reply layer stable correlation ids.
    next_id: AtomicU64,
    /// Count of broadcasts dropped because the bounded queue was full (or closed).
    /// Surfaced via a power-of-two-throttled `warn!` so a backed-up mesh is
    /// visible without flooding logs.
    dropped: AtomicU64,
}

impl MeshForwarder {
    /// Build a forwarder over the mesh drain channel `tx`, stamping each envelope
    /// with `sender_id` (this node's id bytes) and a per-boot-random starting id.
    pub fn new(tx: mpsc::Sender<Envelope>, sender_id: [u8; 32]) -> Self {
        Self {
            tx,
            sender_id,
            // Random base so post-restart ids don't collide with what peers still
            // remember for this node's previous boot (see `next_id`).
            next_id: AtomicU64::new(rand::random()),
            dropped: AtomicU64::new(0),
        }
    }

    /// Record a dropped broadcast, logging at power-of-two thresholds so a backed-
    /// up mesh surfaces without flooding the log on sustained overload.
    fn record_drop(&self) {
        let total = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        if total.is_power_of_two() {
            tracing::warn!(
                dropped_total = total,
                "cluster forward queue full; dropping broadcast (slow or stalled mesh)"
            );
        }
    }
}

impl ClusterForwarder for MeshForwarder {
    /// Enqueue a locally-originated broadcast for the mesh, never blocking.
    ///
    /// Wraps `topic`/`payload` in a [`MessageKind::Cast`] envelope stamped with
    /// this node's id and the next [`MessageId`], then `try_send`s it onto the
    /// bounded channel. A full queue (the drain task is behind) or a closed one
    /// (cluster shut down) drops the envelope — counted, never blocking or
    /// panicking the broadcasting thread — the same best-effort contract a lagged
    /// local subscriber sees.
    fn forward(&self, topic: &str, payload: &[u8]) {
        let env = Envelope {
            kind: MessageKind::Cast,
            id: MessageId(self.next_id.fetch_add(1, Ordering::Relaxed)),
            reply_to: None,
            sender: self.sender_id,
            topic: topic.to_string(),
            payload: payload.to_vec(),
        };
        if env.encode().len() > crate::protocol::MAX_FRAME_BYTES {
            self.record_drop();
            tracing::warn!("cluster frame exceeds maximum size; dropped");
            return;
        }
        // Change notices (`rush:changed:*`, and the per-commit `rush:changed!batch`) are emitted for every committed write, so a
        // write burst could fill the queue and crowd out what must get through:
        // `rush:credential_revoked`, app broadcasts. They may only use the lower half
        // of the queue; past that they are dropped (counted), and live views resync
        // on their next notice. Everything else keeps the whole queue.
        if onrush_core::reserved::is_change_topic(&env.topic)
            && self.tx.capacity() <= self.tx.max_capacity() / 2
        {
            self.record_drop();
            return;
        }
        // try_send never blocks: on a full or closed queue we drop (and count)
        // rather than stall the synchronous caller.
        if self.tx.try_send(env).is_err() {
            self.record_drop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn forward_enqueues_a_cast_envelope() {
        let (tx, mut rx) = mpsc::channel(8);
        let fw = MeshForwarder::new(tx, [7u8; 32]);

        fw.forward("post:42", b"changed");
        fw.forward("post:43", b"again");

        let first = rx.recv().await.expect("first envelope queued");
        assert_eq!(first.kind, MessageKind::Cast);
        assert_eq!(first.sender, [7u8; 32]);
        assert_eq!(first.topic, "post:42");
        assert_eq!(first.payload, b"changed");

        let second = rx.recv().await.expect("second envelope queued");
        // Ids are monotonic per node (wrapping increment from a per-boot-random
        // base), so the exact value is unspecified — only the step matters.
        assert_eq!(
            second.id,
            MessageId(first.id.0.wrapping_add(1)),
            "ids increment by one per message"
        );
        assert_eq!(second.topic, "post:43");
    }

    #[tokio::test]
    async fn forward_on_a_closed_channel_is_a_noop() {
        let (tx, rx) = mpsc::channel(8);
        drop(rx);
        let fw = MeshForwarder::new(tx, [0u8; 32]);
        // Must not panic or block even though the drain side is gone.
        fw.forward("topic", b"payload");
    }

    #[tokio::test]
    async fn forward_drops_when_the_queue_is_full() {
        // A backed-up drain (never receiving) must not let the queue grow without
        // bound: once the capacity is reached, further forwards are dropped.
        let (tx, mut rx) = mpsc::channel(2);
        let fw = MeshForwarder::new(tx, [0u8; 32]);

        for i in 0..5u8 {
            fw.forward("t", &[i]);
        }

        // Only `capacity` envelopes were buffered; the rest were dropped.
        let mut received = 0;
        while rx.try_recv().is_ok() {
            received += 1;
        }
        assert_eq!(received, 2, "queue caps at capacity; overflow is dropped");
    }

    #[tokio::test]
    async fn change_notices_leave_half_the_queue_for_everything_else() {
        // A burst of committed writes must not crowd a revocation out of the mesh.
        let (tx, mut rx) = mpsc::channel(8);
        let fw = MeshForwarder::new(tx, [0u8; 32]);

        for i in 0..20u8 {
            fw.forward("rush:changed:posts", &[i]);
        }
        for _ in 0..4 {
            fw.forward("rush:credential_revoked", b"user");
        }

        let mut changes = 0;
        let mut revoked = 0;
        while let Ok(env) = rx.try_recv() {
            if env.topic.starts_with("rush:changed:") {
                changes += 1;
            } else {
                revoked += 1;
            }
        }
        assert_eq!(changes, 4, "change notices stop at half the queue");
        assert_eq!(revoked, 4, "the other half stays free for revocations");
    }

    #[tokio::test]
    async fn the_per_commit_change_batch_counts_as_a_change_notice() {
        // The batch topic is outside `rush:changed:` but shares the half-queue cap.
        let (tx, mut rx) = mpsc::channel(8);
        let fw = MeshForwarder::new(tx, [0u8; 32]);
        for i in 0..20u8 {
            fw.forward(onrush_core::reserved::CHANGE_BATCH_TOPIC, &[i]);
        }
        let mut batches = 0;
        while rx.try_recv().is_ok() {
            batches += 1;
        }
        assert_eq!(batches, 4, "batches stop at half the queue");
    }
}
