# Clustering (onrush-cluster)

> Experimental: this extension is outside the release's compatibility policy. See [Experimental extensions](experimental.md).

The `onrush-cluster` extension crate gives onrush **transparent, BEAM-style distributed pub/sub**. A `broadcast` on one node reaches subscribers on *every* clustered node. It is onrush's version of the clustered adapter of Phoenix.PubSub. Phoenix uses `libcluster` and Erlang distribution. onrush sends the traffic over [iroh](https://iroh.computer). Two nodes form a cluster when they share a secret. There is no DNS, no epmd, and no exposed Erlang cookie.

**Your application code does not change.** The live-reactions widget from [Live Views & Pub/Sub](live-views-pubsub.md) already calls `socket.broadcast(&topic, bytes)`. When you turn clustering on, that same call updates every viewer of the post on every node. Without clustering, it updates only the node that handled the click. Your handlers and live views use no new API. The cluster connects below the `PubSub` hub.

```text
        Browser A                                       Browser B
   http://localhost:4321                           http://localhost:4322
          │  ❤️ click "react"                              ▲  counter ticks up,
          ▼                                                │  no page reload
   ┌──────────────────┐      gossip + QUIC mesh     ┌──────────────────┐
   │   Node 1 :4321   │ ◀─────────────────────────▶ │   Node 2 :4322   │
   │  app process A   │     shared cluster secret    │  app process B   │
   └──────────────────┘                              └──────────────────┘
          │                                                ▲
          └──── socket.broadcast("post:1:reactions") ──────┘
                       relayed across the cluster
```

> **Want to see it run?** The [Going distributed](tutorial/going-distributed.md) tutorial
> shows how to start two copies of the example blog as a cluster. You then watch a reaction
> on one copy update the other copy live. The demo takes five minutes and covers everything below.

## Add the dependency

Clustering pulls in the iroh dependency tree, so it is opt-in. Enable the `cluster` feature of the umbrella crate:

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["cluster"] }
```

The feature re-exports the crate as `onrush::cluster`. An app that does not enable the feature has no iroh dependency. `onrush-web` also has none: iroh enters only through this feature, in the application crate. If you do not use the umbrella crate, you can depend on `onrush-cluster` directly.

## Wire it into `main`

You wire clustering in the **application**, not in the framework. The recommended way is to register the node as a background service. `serve` starts the service after boot. After the HTTP drain, `serve` shuts it down and tells the peers over gossip that this node leaves:

```rust
# use onrush::prelude::*;
# fn build_router(_state: &AppState) -> PolicyRouter { PolicyRouter::browser(Router::new(), _state.clone()) }
# async fn demo(config: Config, repo: Repo) -> Result<()> {
let app = Onrush::new(config, repo);
let router = build_router(app.state());

let cluster_config = onrush::cluster::ClusterConfig::from_env()?; // reads ONRUSH_CLUSTER_*
let pubsub = app.pubsub().clone(); // the hub the cluster hooks into
app.service(onrush::cluster::ClusterNode::service(cluster_config, pubsub))
    .serve(router)
    .await?;
# Ok(())
# }
```

A disabled config (`enabled: false`) makes the service a no-op, and `serve` skips it. To drive the node yourself, start a `ClusterNode` against the `PubSub` of the app before you serve. For example, do this to print the node id for seeding (see below). Shut the node down after `serve` returns:

```rust
# use onrush::prelude::*;
# fn build_router(_state: &AppState) -> PolicyRouter { PolicyRouter::browser(Router::new(), _state.clone()) }
# async fn demo(config: Config, repo: Repo) -> Result<()> {
let app = Onrush::new(config, repo);
let router = build_router(app.state());

let cluster = onrush::cluster::ClusterNode::start(
    onrush::cluster::ClusterConfig::from_env()?, // reads ONRUSH_CLUSTER_*
    app.pubsub().clone(),                        // the hub the cluster hooks into
)
.await?;

// Print this node's address so another node can seed off it (see Bootstrapping below).
if let Some(id) = cluster.endpoint_id() {
    println!("cluster node id: {id}");
}

app.serve(router).await?;
cluster.shutdown().await; // notifies peers (over gossip) that we're leaving
# Ok(())
# }
```

`ClusterNode::start` registers a forwarder on the `PubSub` that you supply. From then on, every local `broadcast` is also sent to the cluster. This is the whole integration. Your controllers and live views do not need to know that clustering exists.

When `ClusterConfig::enabled` is `false`, `start` is a **deliberate no-op**. It binds no endpoint and registers no forwarder, so `broadcast` stays local to the node. You can therefore wire the two lines above without a condition and switch clustering on or off with configuration. A single-node dev box and a clustered production deploy run the same binary.

> The `examples/blog` app ships this exact wiring behind its own `cluster` feature (`cargo run -p blog --features cluster`). This is the only code that clustering adds. It shows that the wiring lives in the app and the framework stays free of iroh.

## Configuration

`ClusterConfig::from_env()` reads these variables. All variable names start with `ONRUSH_CLUSTER_`:

| Field | Env var | Meaning |
|---|---|---|
| `enabled` | `ONRUSH_CLUSTER_ENABLED` | `1`/`true`/`yes`/`on` turns clustering on. **Absent or anything else leaves it off**, so a binary that calls `from_env` stays a single node until you opt in. |
| `secret` | `ONRUSH_CLUSTER_SECRET` | The shared cluster cookie. **Required when enabled.** An enabled node with no secret is a startup error. It never becomes a node that clusters with everyone. |
| `seeds` | `ONRUSH_CLUSTER_SEEDS` | Comma-separated bootstrap `EndpointId`s. These are the hex ids that the *other* nodes printed. Leave it empty or absent for the first node. |
| `key_path` | `ONRUSH_CLUSTER_KEY_PATH` | The path where the node persists its secret key (default `onrush_cluster.key`). |

If your configuration does not come from the environment, you can build a `ClusterConfig` by hand. It is a plain struct.

### The secret does two jobs

`ONRUSH_CLUSTER_SECRET` is the one setting that defines "who is in my cluster". It secures membership at two layers:

1. It seeds the gossip **topic id**. Nodes with different secrets land in *different* swarms and never discover each other.
2. It keys a per-connection **HMAC handshake** on the mesh. A node that learns the address of a peer but not the secret is rejected before any pub/sub traffic flows.

Treat the secret like `SECRET_KEY_BASE`. Generate a long random value and keep it out of source control. Give every node in one cluster the same value. A plain hash of the secret gives the topic id, so an attacker can brute-force a short or guessable secret. Therefore `ClusterConfig::from_env` **rejects** an enabled node whose secret is shorter than 16 bytes. A hand-built config with such a secret logs a warning. Use a secret much longer than the minimum.

### Stable identity (`key_path`)

The address of a node is its iroh `EndpointId`. The id comes from a secret key. `onrush-cluster` generates this key on first boot and persists it at `key_path`. Because the key persists, a node keeps the **same id across restarts**. The seed ids that you gave to other nodes stay valid through a redeploy. Back up the key file, or mount it on a persistent volume, as you do for any identity material.

Give each node a **distinct** `key_path` when you run more than one node on one host, or in containers that share a volume. Two nodes that use the same key file create the *same* identity and never form a mesh. As a guard, a node refuses to start if its own id is in its seed list.

### Bootstrapping a cluster

The first node starts with no seeds and prints its `EndpointId`. Get it from `cluster.endpoint_id()`. Each next node lists one or more existing ids in `ONRUSH_CLUSTER_SEEDS`. Gossip then spreads the rest of the membership automatically. You seed only *one* reachable peer, not the full set.

## `broadcast` vs `broadcast_local`

`PubSub` has two methods. They differ in one way: does the message cross the cluster?

```rust
# use onrush::prelude::*;
# fn build_router(_state: &AppState) -> PolicyRouter { PolicyRouter::browser(Router::new(), _state.clone()) }
# fn demo(pubsub: PubSub, count: u32, payload: Vec<u8>) {
// Spans the cluster: local subscribers AND every other node. The default;
// what socket.broadcast(...) calls under the hood.
pubsub.broadcast("post:42:reactions", count.to_string().into_bytes());

// Node-local only: never leaves this process, never touches the network.
pubsub.broadcast_local("metrics:this-node", payload);
# }
```

`broadcast` is the transparent path. With a cluster forwarder registered, it delivers locally *and* forwards to peers. With no forwarder (clustering off), it is the same in-process broadcast that you already know.

`broadcast_local` is the **escape hatch** for high-volume topics that belong to one node. Examples are per-node metrics and locally computed digests of cluster traffic. Use it when a network crossing is wasteful or wrong. The [presence](presence.md) extension also uses it to deliver its interpreted diffs. The raw announcements span the cluster with `broadcast`. The join/leave feed that each node computes stays local.

The cluster layer delivers a message from a peer with `PubSub::deliver_from_peer`, not with `broadcast_local`. It reaches local subscribers only, so the pub/sub *forwarder* does not send it again. The cluster layer still relays the message to the other neighbours of the node. This is how a broadcast reaches nodes several hops away. The relay uses `(sender, id)` **deduplication**, so each subscriber sees the message exactly once and no storm forms.

## Delivery semantics (read this)

Cluster delivery is **best-effort and at-most-once**. It is *identical to the existing in-process broadcast of onrush*. In that broadcast, a lagged subscriber already drops messages when its bounded buffer is full. There are **no acknowledgements, no retries, and no persistence**:

- A node that is **down or partitioned** misses the messages that are sent while it is away. A lagged local subscriber misses messages in the same way today. When the node rejoins, it receives new messages only. It does **not** replay the messages that it missed.
- A message that the node cannot enqueue (a full or closed channel) is **dropped**. It never blocks the caller, so `broadcast` stays synchronous and non-blocking.
- This matches BEAM `cast` and Phoenix.PubSub: fire-and-forget fan-out.

Use cluster broadcast for **notifications and live UI fan-out**. Examples are cache invalidation, reaction counters, and "someone published a post". The next event corrects a missed message. For "who is online", do not build your own on raw broadcasts. The [presence](presence.md) extension already implements the heartbeat/TTL protocol that these semantics need. Do **not** use cluster broadcast as a message queue. Do not use it for anything that must arrive exactly once or must be durable. For those cases, write to the database (or a real queue) and broadcast a hint that something changed.

## What's carried, and what isn't (v1)

- **One-way only.** v1 sends one kind of message: a one-way `cast`/broadcast. The wire envelope already reserves fields for request/reply and liveness, so you can add them later without a breaking change. There is no `call`/reply, no monitors, and no PID-style addressing yet.
- **Membership is dynamic.** Nodes join and leave the gossip swarm at runtime. The mesh follows membership. It reconnects dropped peers with backoff and heals after a partition. You do not manage the peer list. You seed one peer and gossip does the rest.
- **Messages travel over a relay overlay.** Gossip provides *membership*. It is a self-healing swarm in which each node keeps a bounded set of direct neighbours. Each node opens authenticated QUIC connections (a custom ALPN) to those neighbours. A broadcast is relayed hop-to-hop across that overlay with `(sender, id)` deduplication. It reaches **every** node, not only the immediate neighbours of the sender (a single hop reaches only those). Each subscriber still sees it once. The bytes use these direct connections and not the message channel of gossip. This leaves room for future request/reply over the same links.
- **Change notices travel as one batch.** A committed write emits [change notices](live-views-pubsub.md). The node forwards the notices of one commit as **one** envelope on the reserved topic `rush:changed!batch`. The payload is `{"v":1,"b":[notice, ...]}`. A commit over 192 KiB splits into more envelopes. The receiving node expands the batch into the `rush:changed:` topics for its own subscribers. The origin node delivers locally and does not receive its own envelope. The node does not know remote subscriptions, so it forwards every committed write. A node of 0.22 or older ignores this topic. App code cannot broadcast on it.
- **Cross-cluster messages must be small.** The cluster does not carry a single broadcast payload larger than 512 KiB (the frame limit, with the envelope). The local subscribers of the origin still receive it, but peers drop the oversized frame. This is by design. Cluster broadcasts are change *hints*, not bulk transport. Put large data behind a fetch and broadcast a pointer to it.
