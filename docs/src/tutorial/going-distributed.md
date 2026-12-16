# 7. Going distributed

> Experimental: clustering is outside the release's compatibility policy. See [Experimental extensions](../experimental.md).

The reactions counter in [Live Views & Pub/Sub](../live-views-pubsub.md) updates
every viewer of a post in real time. This works only when all viewers reach the **same process**.
A real deployment runs several copies of your app behind a load balancer. A visitor
who reacts on one copy needs the viewers on the *other* copies to see it too. If they cannot, two
people on the same post, routed to different servers, see the heart count drift apart.

**Clustering** closes this gap. You change *no application code*.
The `socket.broadcast(...)` call that already drives reactions spans every
node as soon as you turn clustering on. Prove it on your own machine with two copies of the
blog.

## The shape of it

```text
        Browser A                                       Browser B
   http://localhost:4321                           http://localhost:4322
          │  ❤️ click "react"                              ▲  counter ticks up,
          ▼                                                │  no page reload
   ┌──────────────────┐      gossip + QUIC mesh     ┌──────────────────┐
   │   Node 1 :4321   │ ◀─────────────────────────▶ │   Node 2 :4322   │
   │  blog process A  │     shared cluster secret    │  blog process B  │
   └──────────────────┘                              └──────────────────┘
          │                                                ▲
          └──── socket.broadcast("post:1:reactions") ──────┘
                       relayed across the cluster
```

`socket.broadcast` hands the message to the local pub/sub hub. When a cluster node
runs, it also hands the message to a forwarder. The forwarder relays it to the other nodes over an authenticated
[iroh](https://iroh.computer) connection. Each node delivers it to its own subscribers. Two
operating-system processes act as one logical pub/sub.

## See the problem first

Watch the counters diverge *without* clustering. Then the fix has more effect. The reaction count of the blog
is deliberately in memory **for each process** (`Arc<Mutex<HashMap<Uuid, u64>>>` in
`examples/blog/src/lib.rs`). This is node-local state. A single broadcast
cannot reach it across a load balancer.

Open two terminals at the repo root. Both share the dev database (`rush.db` in the
working directory), so they show the same posts.

```sh
# Terminal 1 — node on port 4321 (the default)
cargo run -p blog

# Terminal 2 — a second node on port 4322
PORT=4322 cargo run -p blog
```

Create a post at <http://localhost:4321/posts>. Then open that same post in **two browser
tabs**. Open one at `localhost:4321/posts/<id>` and one at `localhost:4322/posts/<id>` (the same id). Click **❤️
React** on the `:4321` tab. Only that tab moves. The `:4322` tab never hears about it. The
broadcast stayed inside process A. Stop both nodes (`Ctrl-C`).

## Turn clustering on

The blog already includes the wiring. It is the *only* code that clustering adds. It is behind a
feature flag, so the iroh dependency enters the build only when you ask for it:

```rust
# use onrush::prelude::*;
# async fn run(app: Onrush, router: PolicyRouter) -> onrush::Result<()> {
#[cfg(feature = "cluster")]
{
    let cluster = onrush::cluster::ClusterNode::start(
        onrush::cluster::ClusterConfig::from_env()?, // reads ONRUSH_CLUSTER_*
        app.pubsub().clone(),                        // the hub reactions broadcast on
    )
    .await?;
    if let Some(id) = cluster.endpoint_id() {
        println!("cluster node id: {id}");           // copy this to seed the next node
    }
    app.serve(router).await?;
    cluster.shutdown().await;
    Ok(())
}
# #[cfg(not(feature = "cluster"))]
# unreachable!()
# }
```

This tutorial drives the node itself, because it prints the node id for seeding. If an app
does not need the id, it registers the node as a background service. `serve` then starts
and stops the node for you (after the HTTP drain):

```rust
# use onrush::prelude::*;
# async fn run(app: Onrush, router: PolicyRouter) -> onrush::Result<()> {
let config = onrush::cluster::ClusterConfig::from_env()?;
let pubsub = app.pubsub().clone(); // `service` takes `app` by value
app.service(onrush::cluster::ClusterNode::service(config, pubsub))
    .serve(router)
    .await?;
# Ok(())
# }
```

Two nodes find each other when they share one secret (`ONRUSH_CLUSTER_SECRET`). You point the
*second* node at the address of the *first* node. The first node prints that address on startup.

### Start the first node

```sh
# Terminal 1
ONRUSH_CLUSTER_ENABLED=1 \
ONRUSH_CLUSTER_SECRET="a-long-shared-cluster-secret" \
ONRUSH_CLUSTER_KEY_PATH=node1.key \
cargo run -p blog --features cluster
```

It boots and prints text like this:

```text
cluster node id: 9f2c…  (a long hex EndpointId)
onrush is listening — visit http://localhost:4321
```

Copy that `cluster node id`. The second node uses it to join.

### Start the second node

In a second terminal, do these three things:

- Use the **same secret**.
- Point `ONRUSH_CLUSTER_SEEDS` at the id of node 1.
- Give node 2 a **different** key path and a **different** port. Both nodes run on one host.

```sh
# Terminal 2  (paste node 1's id into ONRUSH_CLUSTER_SEEDS)
ONRUSH_CLUSTER_ENABLED=1 \
ONRUSH_CLUSTER_SECRET="a-long-shared-cluster-secret" \
ONRUSH_CLUSTER_SEEDS=9f2c… \
ONRUSH_CLUSTER_KEY_PATH=node2.key \
PORT=4322 \
cargo run -p blog --features cluster
```

> The framework guards against two problems. First, the secret must **match**. It derives the
> gossip topic and it keys the connection handshake. A different secret silently puts you in a
> different cluster. Second, nodes on the same host need **distinct** `ONRUSH_CLUSTER_KEY_PATH`s. A
> shared key file gives one identity to both nodes. A node refuses to start if it finds
> its own id in its seed list.

### React, and watch it cross

Open the same post in two tabs again: `localhost:4321/posts/<id>` and
`localhost:4322/posts/<id>`. Click **❤️ React** on either one. This time **both** counters
tick up, live. Two separate processes serve the tabs. Node A broadcast the reaction. The cluster relayed it. Node B delivered it to its
live view. You changed no line of the reactions code.

## What just happened

`ClusterNode::start` registered a *forwarder* on the `PubSub` of the app. From then on, each
`broadcast` goes to local subscribers **and** to the forwarder. (The reactions live view calls `socket.broadcast`, which is `PubSub::broadcast`
underneath.) The forwarder relays
the envelope to the other node over the iroh mesh. Node B receives it and delivers it to its
own subscribers, the open tab. The count updates with no page reload. Turn the feature
(or `ONRUSH_CLUSTER_ENABLED`) off, and that same call is node-local again.

## Worth knowing before you ship it

- **It is fire-and-forget.** Cluster delivery is best-effort and at-most-once, as with the
  in-process broadcast. A node that is down misses the messages sent while it was away. It does
  not replay them. Use clustering for live UI fan-out and "something changed" hints. Do not use it as a
  durable queue.
- **The counter here is per-node on purpose.** The count lives in memory. The demo
  shows *events that cross the cluster*. It does not show a perfectly synchronized total. If you react quickly on
  both nodes, the displayed numbers can differ. For a true shared counter, store it in the
  database and broadcast a hint that it changed. Each node then reads it again and renders again.
- **Production discovery** uses the relay and DNS of iroh instead of a seed that you copy by hand. Use a
  long random value for the secret, and keep it out of source control.

The full reference is in
[Clustering](../clustering.md). It covers configuration, the security model, delivery semantics, and how the
relay overlay reaches *every* node and not only direct neighbours.

---

This is the end of the tour. You went from a single resource to a clustered, real-time app. The same six
building blocks from [chapter 1](project-structure.md) carried you the whole way.
