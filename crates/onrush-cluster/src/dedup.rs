//! Bounded message-deduplication for the re-forwarding mesh.
//!
//! Gossip only ever connects a node to a *bounded* set of direct neighbours (its
//! HyParView active view, default ~5), not to every cluster member. So for a
//! broadcast to reach a node that is several hops away, each node must *relay*
//! the envelopes it receives onward to its own neighbours — turning the
//! neighbour overlay into an epidemic broadcast (Plumtree-style). The catch is
//! that the overlay has cycles, so the same envelope arrives at a node by more
//! than one path; without a guard each arrival would be re-delivered to local
//! subscribers and re-flooded, a broadcast storm.
//!
//! [`SeenSet`] is that guard. Every envelope is identified by
//! `(sender, id)` — the originating node's stable [`EndpointId`](iroh::EndpointId)
//! bytes plus its monotonic per-node [`MessageId`](crate::envelope::MessageId),
//! both already carried on the wire. A node records each key the first time it
//! sees it and drops any later arrival of the same key, so each subscriber is
//! delivered a given broadcast exactly once and each node relays it at most once.
//!
//! The set is **bounded**: it remembers the most recent `capacity` keys in FIFO
//! order and evicts the oldest beyond that. This caps memory at steady state.
//! The trade-off is a finite dedup window — an envelope that is delayed by more
//! than `capacity` *other* messages from being relayed back could, in the worst
//! case, be re-delivered once. With a window of tens of thousands of messages
//! that is vanishingly unlikely, and re-delivery is harmless under the
//! at-most-once/best-effort contract anyway (a duplicate notification, never a
//! storm, since the relayed copy is itself re-deduped one hop on).

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

/// Identity of a single broadcast: the originating node's id bytes paired with
/// its per-node monotonic message id. Unique per originated message across the
/// cluster, so it is the natural dedup key for the relay overlay.
pub type MessageKey = ([u8; 32], u64);

/// A bounded, FIFO-evicting set of recently-seen [`MessageKey`]s.
///
/// Cheap to share (internally a single [`Mutex`]); [`insert`](SeenSet::insert) is
/// the only operation the mesh needs — it both records the key and reports
/// whether it was newly seen, so the caller delivers/relays only on `true`.
pub struct SeenSet {
    inner: Mutex<SeenInner>,
}

struct SeenInner {
    /// Membership test for O(1) "have I seen this key".
    seen: HashSet<MessageKey>,
    /// Insertion order, so the oldest key can be evicted once `capacity` is hit.
    order: VecDeque<MessageKey>,
    /// Maximum number of keys retained before the oldest is evicted.
    capacity: usize,
}

impl SeenSet {
    /// Create a set that retains the most recent `capacity` keys.
    pub fn with_capacity(capacity: usize) -> Self {
        assert!(capacity > 0, "dedup capacity must be non-zero");
        SeenSet {
            inner: Mutex::new(SeenInner {
                seen: HashSet::with_capacity(capacity),
                order: VecDeque::with_capacity(capacity),
                capacity,
            }),
        }
    }

    /// Record `key`, returning `true` iff it was *newly* seen.
    ///
    /// A `true` result means "this is the first time — deliver locally and relay
    /// onward"; `false` means "already seen — drop it". When recording pushes the
    /// set past its capacity, the oldest key is evicted in FIFO order.
    pub fn insert(&self, key: MessageKey) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !inner.seen.insert(key) {
            return false;
        }
        inner.order.push_back(key);
        let capacity = inner.capacity;
        if inner.order.len() > capacity
            && let Some(evicted) = inner.order.pop_front()
        {
            inner.seen.remove(&evicted);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_sight_is_new_repeat_is_duplicate() {
        let seen = SeenSet::with_capacity(8);
        let key = ([1u8; 32], 7);
        assert!(seen.insert(key), "first insert is newly-seen");
        assert!(!seen.insert(key), "second insert is a duplicate");
        assert!(!seen.insert(key), "still a duplicate");
    }

    #[test]
    fn distinct_keys_are_independent() {
        let seen = SeenSet::with_capacity(8);
        // Same sender, different id.
        assert!(seen.insert(([1u8; 32], 1)));
        assert!(seen.insert(([1u8; 32], 2)));
        // Different sender, same id.
        assert!(seen.insert(([2u8; 32], 1)));
        // All three are now duplicates.
        assert!(!seen.insert(([1u8; 32], 1)));
        assert!(!seen.insert(([1u8; 32], 2)));
        assert!(!seen.insert(([2u8; 32], 1)));
    }

    #[test]
    fn oldest_key_is_evicted_past_capacity() {
        let seen = SeenSet::with_capacity(2);
        let a = ([0u8; 32], 1);
        let b = ([0u8; 32], 2);
        let c = ([0u8; 32], 3);

        assert!(seen.insert(a));
        assert!(seen.insert(b));
        // Inserting c evicts a (the oldest); b remains.
        assert!(seen.insert(c));
        assert!(!seen.insert(b), "b is still within the window");
        // a was evicted, so it reads as newly-seen again (bounded window).
        assert!(seen.insert(a), "evicted key is acceptable again");
    }
}
