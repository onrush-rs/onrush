# onrush-cluster

> Experimental: this crate is outside the compatibility policy of the release.

Transparent, BEAM-style distributed pub/sub for onrush, carried over
[iroh](https://iroh.computer). This opt-in crate keeps every iroh
dependency inside itself. Register a `ClusterNode` against the `PubSub` of your
app. An ordinary `broadcast` on one node then reaches subscribers on *every*
clustered node. Your channels and live views do not change.

- `iroh-gossip` handles dynamic membership.
- Authenticated QUIC connections (a custom ALPN) to the direct gossip neighbours carry the
  pub/sub traffic. Each node relays a broadcast onward, so it reaches every node.
- Nodes that share a cluster secret discover each other and form one swarm.
- `broadcast_local` is an escape hatch that stays on the node. Use it for high-volume topics.

Delivery is loud best-effort and at-most-once. It matches the lagged-subscriber
behavior of the local hub. Use it for fan-out notifications, not for durable messaging.
