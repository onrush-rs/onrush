//! Gossip-driven membership: *who* is in the cluster, fed to the mesh.
//!
//! [`iroh-gossip`](iroh_gossip) maintains a self-healing swarm of nodes that
//! share a topic id; we ride that swarm purely for membership and ignore its
//! message-dissemination entirely (actual pub/sub traffic travels over the
//! direct [`Mesh`](crate::mesh) instead). Subscribing to the topic yields a
//! stream of [`Event`]s; the only two we care about are
//! [`NeighborUp`](Event::NeighborUp) and [`NeighborDown`](Event::NeighborDown),
//! which we translate into mesh `connect_peer`/`drop_peer` calls via the
//! caller-supplied closures.
//!
//! Gossip topics are public discovery hints; only the mesh HMAC handshake
//! authenticates a peer. Neighbor-down events may retire pending dials, never
//! close a live authenticated connection. Lost events trigger resubscription,
//! which replays current neighbors and repairs missed discovery events.
//!
//! We ignore gossip message payloads and retain both subscription halves until
//! shutdown so the topic remains joined.

use iroh_gossip::{Gossip, TopicId, api::Event};
use n0_future::StreamExt;
use onrush_core::Context;

/// Join the cluster's gossip topic and translate membership changes into mesh
/// calls, running until the topic's event stream ends.
///
/// `gossip` must already be attached to the node's [`Router`](iroh::protocol::Router)
/// under [`iroh_gossip::ALPN`]; we only *subscribe* here. `topic_bytes` is the
/// secret-derived topic (see module docs) and `bootstrap` is the seed peer set
/// to dial into the swarm — empty for the first node, the seeds' ids for the
/// rest. `subscribe` returns immediately without waiting for any bootstrap peer,
/// so the loop starts draining events as soon as neighbors appear.
///
/// `on_neighbor_up` fires for every new direct neighbor and `on_neighbor_down`
/// for every dropped one; the assembly layer wires these to
/// [`Mesh::connect_peer`](crate::mesh::Mesh::connect_peer) and
/// [`Mesh::drop_peer`](crate::mesh::Mesh::drop_peer), which preserves authenticated
/// live links. We ignore payloads and refresh discovery after [`Event::Lagged`]. A transient receiver error is logged and the loop
/// continues — only the stream *ending* (router shutdown, both topic halves
/// dropped) returns.
pub async fn run(
    gossip: Gossip,
    topic_bytes: [u8; 32],
    bootstrap: Vec<iroh::EndpointId>,
    mut on_neighbor_up: impl FnMut(iroh::EndpointId),
    mut on_neighbor_down: impl FnMut(iroh::EndpointId),
) -> onrush_core::Result<()> {
    let topic = TopicId::from_bytes(topic_bytes);
    // We hold the sender for the loop's lifetime: the topic is left only once
    // *both* split halves drop, so binding it (rather than `_`) keeps us joined
    // even though we never broadcast on it.
    let (mut sender, mut receiver) = gossip
        .subscribe(topic, bootstrap.clone())
        .await
        .context("gossip subscribe")?
        .split();
    let mut discovered = std::collections::HashSet::new();
    while let Some(event) = receiver.next().await {
        match event {
            Ok(Event::NeighborUp(id)) => {
                discovered.insert(id);
                on_neighbor_up(id);
            }
            Ok(Event::NeighborDown(id)) => {
                discovered.remove(&id);
                on_neighbor_down(id);
            }
            Ok(Event::Lagged) => {
                tracing::warn!("gossip membership lagged; refreshing neighbor discovery");
                // A new subscription replays the current neighbor set. Subscribe
                // before dropping the old halves so the topic remains joined.
                let fresh = gossip
                    .subscribe(topic, bootstrap.clone())
                    .await
                    .context("gossip resubscribe after lag")?
                    .split();
                // Retire stale discovery state before replaying the fresh view.
                // The mesh preserves authenticated live links on Down.
                for id in discovered.drain() {
                    on_neighbor_down(id);
                }
                sender = fresh.0;
                receiver = fresh.1;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "gossip receiver error"),
        }
    }
    drop(sender);
    Ok(())
}
