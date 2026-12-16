//! Multi-node loopback integration tests for `onrush-cluster`.
//!
//! These spin two or three real [`ClusterNode`]s in one process, wired together
//! over loopback with *no relay and no DNS*: each node binds with
//! [`presets::Minimal`](iroh::endpoint::presets::Minimal) and shares one
//! [`MemoryLookup`] instance, into which every node registers its own direct
//! address on start (see `ClusterConfig::address_lookup`). That lets node B find
//! node A purely from A's [`EndpointId`] seed, so gossip membership converges and
//! the mesh dials A — all on the local machine, with no external network.
//!
//! The tests assert the four properties the cluster promises:
//! 1. a `broadcast` on one node reaches a subscriber on another;
//! 2. `broadcast_local` stays node-local and never crosses the cluster;
//! 3. a single broadcast is delivered exactly once per subscriber, even with
//!    three nodes meshed (no re-forward storm);
//! 4. a node configured with a *different* cluster secret never joins the swarm,
//!    so its (and our) messages never reach it.
//!
//! Coverage note: these loopback clusters are small enough (2–3 nodes) that every
//! node is a direct gossip neighbour of every other, so property 3 already
//! exercises the relay + dedup *logic* (each of B, C relays A's broadcast to the
//! other, and the dedup set drops the relayed duplicate). What they do not isolate
//! is multi-*hop* reachability — delivery to a node reachable *only* by relay,
//! because gossip's bounded active view keeps it out of the origin's neighbour
//! set. Forcing that topology over live gossip is racy (HyParView heals and
//! promotes peers), so the hop-to-hop deliver-once/dedup path is instead pinned by
//! deterministic unit tests (`mesh::tests::on_received_*`, `dedup::tests::*`); the
//! end-to-end reach to distant nodes rests on HyParView keeping the overlay
//! connected.

use std::time::Duration;

use iroh::EndpointId;
use iroh::address_lookup::memory::MemoryLookup;
use onrush_cluster::{ClusterConfig, ClusterNode};
use onrush_pubsub::PubSub;

/// How long any inter-node delivery is given before a test fails. Generous so a
/// loaded CI box's scheduling jitter never flakes a correct implementation.
const DELIVER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to wait for the mesh to converge to an expected connected-peer count
/// before giving up. Membership (gossip neighbor-up) plus the async dial +
/// handshake take a beat, so we poll rather than guess a fixed sleep.
const CONVERGE_TIMEOUT: Duration = Duration::from_secs(15);

/// Build a config for a node sharing `secret` and `lookup`, seeded with `seeds`.
///
/// Each node gets its own throwaway key path under the OS temp dir — the tests run
/// in parallel in one process, so a per-*role* label ("a"/"b") would collide: two
/// concurrent tests would point two live nodes at the same key file, minting one
/// shared identity and breaking the mesh. `ScratchDir` guarantees each node a
/// distinct on-disk key and thus a distinct [`EndpointId`]. The shared `lookup` is
/// what lets the nodes resolve each other over loopback.
fn config(secret: &[u8], seeds: Vec<EndpointId>, lookup: &MemoryLookup) -> ClusterConfig {
    let key_path = onrush_test::ScratchDir::new("cluster-test")
        .remove_at_exit()
        .join("key");
    ClusterConfig {
        enabled: true,
        secret: secret.to_vec(),
        seeds,
        key_path,
        address_lookup: Some(lookup.clone()),
    }
}

/// Poll `node`'s connected-peer count until it reaches at least `want`, or fail
/// the test after [`CONVERGE_TIMEOUT`]. Returns once the mesh has settled, giving
/// the broadcasting tests a deterministic "cluster is ready" gate.
async fn wait_for_mesh(node: &ClusterNode, want: usize) {
    let deadline = tokio::time::Instant::now() + CONVERGE_TIMEOUT;
    loop {
        if node.connected_peer_count().await >= want {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "mesh did not reach {want} connected peer(s) within {CONVERGE_TIMEOUT:?} \
                 (last count {})",
                node.connected_peer_count().await
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn broadcast_reaches_other_node() {
    let lookup = MemoryLookup::new();
    let secret = b"loopback-secret";

    // 1. Start node A as the swarm's first member (no seeds).
    let pubsub_a = PubSub::new();
    let node_a = ClusterNode::start(config(secret, vec![], &lookup), pubsub_a.clone())
        .await
        .expect("node A starts");
    let a_id = node_a.endpoint_id().expect("A has an id");

    // 2. Start node B seeded with A's id, so it bootstraps into A's swarm.
    let pubsub_b = PubSub::new();
    let node_b = ClusterNode::start(config(secret, vec![a_id], &lookup), pubsub_b.clone())
        .await
        .expect("node B starts");

    // 3. B subscribes to a topic A will broadcast on.
    let mut sub = pubsub_b.subscribe("post:42");

    // 4. Wait for the mesh to settle: A must hold a live connection to B (A is
    //    the higher/lower id's designated dialer for at least one direction).
    //    Whichever side dials, exactly one connection forms — so both sides reach
    //    a connected count of 1.
    wait_for_mesh(&node_a, 1).await;
    wait_for_mesh(&node_b, 1).await;

    // 5. A broadcasts; the forwarder enqueues it onto A's mesh, which delivers to
    //    B's accept loop, which `broadcast_local`s it to B's subscriber.
    pubsub_a.broadcast("post:42", b"hi".to_vec());

    // 6. B's subscriber must receive it within the timeout.
    let got = tokio::time::timeout(DELIVER_TIMEOUT, sub.recv())
        .await
        .expect("delivery did not time out")
        .expect("subscription still open");
    assert_eq!(got, b"hi", "B receives the payload A broadcast");

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn broadcast_local_does_not_cross_the_cluster() {
    let lookup = MemoryLookup::new();
    let secret = b"loopback-secret";

    let pubsub_a = PubSub::new();
    let node_a = ClusterNode::start(config(secret, vec![], &lookup), pubsub_a.clone())
        .await
        .expect("node A starts");
    let a_id = node_a.endpoint_id().expect("A has an id");

    let pubsub_b = PubSub::new();
    let node_b = ClusterNode::start(config(secret, vec![a_id], &lookup), pubsub_b.clone())
        .await
        .expect("node B starts");

    let mut sub = pubsub_b.subscribe("post:42");
    wait_for_mesh(&node_a, 1).await;
    wait_for_mesh(&node_b, 1).await;

    // `broadcast_local` bypasses the forwarder, so this stays on node A and must
    // never be enqueued onto the mesh.
    pubsub_a.broadcast_local("post:42", b"local-only".to_vec());

    // Give the mesh ample time to (incorrectly) deliver, then assert B saw
    // nothing. A bare `try_recv` could race the network, so we poll for a grace
    // period and fail on the first byte that arrives.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        match sub.try_recv() {
            Ok(None) => {}
            Ok(Some(msg)) => panic!("broadcast_local crossed the cluster: B got {msg:?}"),
            Err(e) => panic!("subscription errored unexpectedly: {e:?}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn no_re_forward_storm_with_three_nodes() {
    let lookup = MemoryLookup::new();
    let secret = b"loopback-secret";

    // A is the bootstrap; B and C both seed off A and end up fully meshed via
    // gossip (each learns the others as neighbors).
    let pubsub_a = PubSub::new();
    let node_a = ClusterNode::start(config(secret, vec![], &lookup), pubsub_a.clone())
        .await
        .expect("node A starts");
    let a_id = node_a.endpoint_id().expect("A has an id");

    let pubsub_b = PubSub::new();
    let node_b = ClusterNode::start(config(secret, vec![a_id], &lookup), pubsub_b.clone())
        .await
        .expect("node B starts");

    let pubsub_c = PubSub::new();
    let node_c = ClusterNode::start(config(secret, vec![a_id], &lookup), pubsub_c.clone())
        .await
        .expect("node C starts");

    let mut sub_b = pubsub_b.subscribe("post:99");
    let mut sub_c = pubsub_c.subscribe("post:99");

    // Each node must mesh with the other two before we broadcast.
    wait_for_mesh(&node_a, 2).await;
    wait_for_mesh(&node_b, 2).await;
    wait_for_mesh(&node_c, 2).await;

    // One broadcast from A. Because every node delivers a *received* envelope via
    // `broadcast_local` (which does not re-forward), B and C each get it exactly
    // once — never twice from a peer relaying A's message back out.
    pubsub_a.broadcast("post:99", b"once".to_vec());

    let got_b = tokio::time::timeout(DELIVER_TIMEOUT, sub_b.recv())
        .await
        .expect("B delivery did not time out")
        .expect("B subscription open");
    assert_eq!(got_b, b"once");

    let got_c = tokio::time::timeout(DELIVER_TIMEOUT, sub_c.recv())
        .await
        .expect("C delivery did not time out")
        .expect("C subscription open");
    assert_eq!(got_c, b"once");

    // No duplicate must arrive at either subscriber within a grace period.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        assert_eq!(
            sub_b.try_recv().expect("B sub healthy"),
            None,
            "B received a duplicate (re-forward storm)"
        );
        assert_eq!(
            sub_c.try_recv().expect("C sub healthy"),
            None,
            "C received a duplicate (re-forward storm)"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    node_a.shutdown().await;
    node_b.shutdown().await;
    node_c.shutdown().await;
}

#[tokio::test]
async fn wrong_secret_node_is_rejected() {
    let lookup = MemoryLookup::new();
    let secret = b"loopback-secret";

    // A legitimate two-node cluster on the shared secret.
    let pubsub_a = PubSub::new();
    let node_a = ClusterNode::start(config(secret, vec![], &lookup), pubsub_a.clone())
        .await
        .expect("node A starts");
    let a_id = node_a.endpoint_id().expect("A has an id");

    let pubsub_b = PubSub::new();
    let node_b = ClusterNode::start(config(secret, vec![a_id], &lookup), pubsub_b.clone())
        .await
        .expect("node B starts");

    // An intruder on the *same* loopback lookup but a *different* secret. The
    // secret both derives a different gossip topic (so it lands in another swarm
    // and is never surfaced as a neighbor) and keys a different HMAC handshake
    // (so even a stray dial would be rejected before any envelope flows). It
    // seeds off A to maximise its chance of (wrongly) joining.
    let pubsub_intruder = PubSub::new();
    let node_intruder = ClusterNode::start(
        config(b"different-secret", vec![a_id], &lookup),
        pubsub_intruder.clone(),
    )
    .await
    .expect("intruder node starts");

    let mut sub_intruder = pubsub_intruder.subscribe("post:42");
    let mut sub_b = pubsub_b.subscribe("secret:topic");

    // Let the legitimate mesh settle; the intruder must never become a peer of A.
    wait_for_mesh(&node_a, 1).await;
    wait_for_mesh(&node_b, 1).await;

    // A broadcasts on the legit cluster, and the intruder broadcasts on its own:
    // neither must cross the secret boundary.
    pubsub_a.broadcast("post:42", b"legit".to_vec());
    pubsub_intruder.broadcast("secret:topic", b"hostile".to_vec());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        // A's message must never reach the wrong-secret node.
        assert_eq!(
            sub_intruder.try_recv().expect("intruder sub healthy"),
            None,
            "intruder received A's broadcast despite a wrong secret"
        );
        // The intruder's message must never reach the legit cluster.
        assert_eq!(
            sub_b.try_recv().expect("B sub healthy"),
            None,
            "legit node B received the intruder's broadcast"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A also never counted the intruder as a connected mesh peer (A meshes with
    // exactly one node — B).
    assert_eq!(
        node_a.connected_peer_count().await,
        1,
        "A must mesh only with the same-secret node B, never the intruder"
    );

    node_a.shutdown().await;
    node_b.shutdown().await;
    node_intruder.shutdown().await;
}
