//! Distributed pub/sub clustering for onrush, over iroh.
//!
//! **Experimental:** this crate is outside the compatibility policy of the release.
#![doc = include_str!("../README.md")]

mod auth;
mod bridge;
mod dedup;
mod envelope;
mod identity;
mod membership;
mod mesh;
mod protocol;

pub use envelope::{Envelope, MessageId, MessageKind};

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointId};
use iroh_gossip::Gossip;
use onrush_core::{Context, Error, Result};
use onrush_pubsub::PubSub;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::bridge::MeshForwarder;
use crate::mesh::Mesh;
use crate::protocol::{CLUSTER_ALPN, ClusterProtocol};

/// Depth of the bounded queue between a local `broadcast` and the mesh drain
/// task. Bounds memory if the drain falls behind: once full, [`broadcast`] drops
/// rather than buffering (see [`bridge`]). Sized to absorb a healthy burst while
/// still capping worst-case memory at a few MiB of queued envelopes.
///
/// [`broadcast`]: onrush_pubsub::PubSub::broadcast
const FORWARD_QUEUE_CAP: usize = 1024;

/// How long [`ClusterNode::shutdown`] waits for the drain task to flush already-
/// queued broadcasts onto the mesh before tearing connections down. A ceiling, not
/// a delay — the drain returns as soon as the queue empties.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Minimum sensible length for the cluster secret, in bytes.
///
/// The secret both derives the gossip topic id (an unsalted SHA-256) and keys the
/// HMAC handshake, so a short, low-entropy value is brute-forceable offline from a
/// captured topic id. `from_env` rejects an enabled node with a shorter secret;
/// [`ClusterNode::start`] only warns (so hand-built/embedded configs stay
/// flexible). 16 random bytes is the floor; more is better.
const MIN_SECRET_LEN: usize = 16;

/// Validate a cluster secret: present and long enough to resist offline guessing.
///
/// Used by [`ClusterConfig::from_env`] as a hard startup error. Kept separate so
/// the same rule can be reused; [`ClusterNode::start`] applies the length check as
/// a warning rather than an error for hand-built configs.
fn validate_secret(secret: &[u8]) -> Result<()> {
    if secret.is_empty() {
        return Err(Error::internal(
            "cluster secret is empty — a cluster needs a shared secret (it derives \
             the gossip topic and keys the connection handshake)",
        ));
    }
    if secret.len() < MIN_SECRET_LEN {
        return Err(Error::internal(format!(
            "cluster secret is too short ({} bytes) — use at least {MIN_SECRET_LEN} \
             random bytes and treat it like SECRET_KEY_BASE",
            secret.len()
        )));
    }
    Ok(())
}

/// A membership change to apply to the mesh, in gossip-event order.
///
/// Gossip surfaces neighbour up/down events in a single ordered stream, but the
/// mesh calls they map to are async. Spawning a detached task per event would
/// let the scheduler apply them out of order — a `Down(P)` overtaking the
/// earlier `Up(P)` would resurrect a removed peer. So events are funnelled
/// through this command type onto one channel that a single worker drains in
/// order, awaiting each call before the next.
enum MembershipCmd {
    /// A neighbour appeared: dial/record it.
    Up(EndpointId),
    /// A neighbour dropped: forget and disconnect it.
    Down(EndpointId),
}

/// How a node finds and joins its cluster.
///
/// A node only ever clusters with nodes that share its `secret`: the secret both
/// derives the gossip [`TopicId`](iroh_gossip::TopicId) (so wrong-secret nodes
/// land in a different swarm) and keys the per-connection HMAC handshake on the
/// mesh. `seeds` are the bootstrap peers to dial into the gossip swarm — empty
/// for the very first node, the existing nodes' ids for the rest. `key_path`
/// persists this node's [`SecretKey`](iroh::SecretKey) so its
/// [`EndpointId`] survives restarts (see `identity`).
#[derive(Debug, Clone)]
pub struct ClusterConfig {
    /// Whether clustering is on. When `false`, [`ClusterNode::start`] is a no-op
    /// that registers no forwarder, so `broadcast` stays purely local.
    pub enabled: bool,
    /// The shared cluster cookie. Doubles as the gossip topic seed and the mesh
    /// handshake key; nodes with different secrets never cluster.
    pub secret: Vec<u8>,
    /// Bootstrap peers to dial into the gossip swarm. Empty for the first node.
    pub seeds: Vec<EndpointId>,
    /// Where to persist this node's secret key so its id is stable across boots.
    pub key_path: PathBuf,
    /// An optional in-memory address lookup, shared between nodes that need to
    /// find each other *without* a relay or DNS — i.e. loopback integration
    /// tests. When `Some`, [`ClusterNode::start`] binds with
    /// [`presets::Minimal`] (no relay, no DNS publisher), registers this lookup
    /// on the endpoint, and seeds the node's own direct
    /// [`EndpointAddr`](iroh::EndpointAddr) into it so every node sharing the
    /// same [`MemoryLookup`] instance can resolve and dial the others over
    /// loopback. Production leaves this `None`, falling back to [`presets::N0`]'s
    /// relay + DNS discovery — so the field is purely a test seam and apps never
    /// set it.
    pub address_lookup: Option<MemoryLookup>,
}

impl ClusterConfig {
    /// Build a cluster config from environment variables, so an app can wire
    /// clustering once and toggle it entirely by deployment config.
    ///
    /// Recognized variables (all `ONRUSH_CLUSTER_*`):
    /// - `ONRUSH_CLUSTER_ENABLED` — `1`/`true`/`yes`/`on` (any case) turns
    ///   clustering on; **absent or anything else leaves it off**, so a binary
    ///   that calls this unconditionally stays a single node until you opt in.
    /// - `ONRUSH_CLUSTER_SECRET` — the shared cluster cookie (the gossip topic
    ///   seed *and* the mesh handshake key). Required when enabled; an enabled
    ///   node with no secret is an error rather than a node that clusters with
    ///   everyone.
    /// - `ONRUSH_CLUSTER_SEEDS` — comma-separated bootstrap [`EndpointId`]s (the
    ///   hex ids the *other* nodes printed). Empty/absent for the first node.
    /// - `ONRUSH_CLUSTER_KEY_PATH` — where to persist this node's secret key so
    ///   its id is stable across restarts (default `onrush_cluster.key`, relative
    ///   to the working directory). **Co-located nodes must each set a distinct
    ///   path**: two nodes sharing one key file mint the *same* identity and the
    ///   mesh between them never forms.
    ///
    /// [`address_lookup`](ClusterConfig::address_lookup) is always `None` here —
    /// it is a test-only seam, so production discovery uses iroh's relay + DNS.
    pub fn from_env() -> Result<Self> {
        let enabled = std::env::var("ONRUSH_CLUSTER_ENABLED")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);

        let raw_secret = std::env::var("ONRUSH_CLUSTER_SECRET").unwrap_or_default();
        // A stray trailing newline or surrounding space would derive a *different*
        // topic and handshake key than peers configured with the clean value, so
        // this node would silently form its own one-member cluster. Refuse it
        // rather than let the mismatch hide as "clustering just doesn't work".
        if enabled && raw_secret != raw_secret.trim() {
            return Err(Error::internal(
                "ONRUSH_CLUSTER_SECRET has leading or trailing whitespace — refusing, \
                 since it would put this node in a different cluster than peers \
                 configured with the trimmed value",
            ));
        }
        let secret = raw_secret.into_bytes();
        // A cluster needs a real shared secret (it derives the gossip topic and
        // keys the handshake), and a long one (the topic id is brute-forceable from
        // a weak secret). Enforce only once clustering is actually on — a disabled
        // node needs no secret at all.
        if enabled {
            validate_secret(&secret)?;
        }

        // Bootstrap ids are the hex `EndpointId`s the other nodes print. Parse each
        // strictly so a typo is a startup error, not a node that silently never joins.
        let seeds = match std::env::var("ONRUSH_CLUSTER_SEEDS") {
            Ok(raw) => raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    s.parse::<EndpointId>().map_err(|e| {
                        Error::internal(format!("invalid ONRUSH_CLUSTER_SEEDS entry {s:?}: {e}"))
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            Err(_) => Vec::new(),
        };

        let key_path = std::env::var("ONRUSH_CLUSTER_KEY_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("onrush_cluster.key"));

        Ok(ClusterConfig {
            enabled,
            secret,
            seeds,
            key_path,
            address_lookup: None,
        })
    }
}

/// A live clustering node: the iroh [`Router`] plus the background tasks that
/// keep the mesh and gossip membership running.
///
/// Built by [`ClusterNode::start`], which binds the endpoint, wires the
/// `MeshForwarder` into the supplied [`PubSub`], and spawns the mesh-drain and
/// membership loops. Hold it for the node's lifetime; dropping it would abort the
/// tasks abruptly, so prefer [`shutdown`](ClusterNode::shutdown) for a clean exit
/// that notifies peers via gossip.
pub struct ClusterNode {
    /// The iroh protocol router serving both `iroh_gossip::ALPN` and
    /// [`CLUSTER_ALPN`]. `shutdown` drives its graceful teardown. `None` when
    /// clustering is disabled.
    router: Option<Router>,
    /// Background loops (the membership stream reader + its ordered apply worker)
    /// aborted on shutdown. Empty when clustering is disabled. The drain task is
    /// tracked separately in [`drain`](ClusterNode::drain) so shutdown can let it
    /// flush gracefully rather than abort it mid-send.
    tasks: Vec<JoinHandle<()>>,
    /// The mesh-drain task. On shutdown the forwarder is cleared (closing the
    /// channel), then this is awaited so already-queued broadcasts reach the wire
    /// before connections close. `None` when clustering is disabled.
    drain: Option<JoinHandle<()>>,
    /// This node's stable id, exposed for tests and operator tooling (e.g. to
    /// hand to another node as a seed). `None` when clustering is disabled.
    endpoint_id: Option<EndpointId>,
    /// The mesh connection manager, retained so [`connected_peer_count`] can
    /// report convergence and [`shutdown`] can close every connection. `None` when
    /// clustering is disabled.
    ///
    /// [`connected_peer_count`]: ClusterNode::connected_peer_count
    /// [`shutdown`]: ClusterNode::shutdown
    mesh: Option<Mesh>,
    /// The hub this node registered its forwarder on, so [`shutdown`] can withdraw
    /// it and revert `broadcast` to local-only. `None` when clustering is disabled.
    ///
    /// [`shutdown`]: ClusterNode::shutdown
    pubsub: Option<PubSub>,
}

/// What [`ClusterNode::service`] returns: a closure service that reports itself
/// disabled when the config is, so `serve` does not announce a node that does nothing.
struct ClusterService<S> {
    enabled: bool,
    inner: S,
}

impl<S: onrush_core::service::Service> onrush_core::service::Service for ClusterService<S> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn enabled(&self) -> bool {
        self.enabled
    }

    fn attach_state(&mut self, state: onrush_core::service::StateHandle) {
        self.inner.attach_state(state);
    }

    fn start(
        self: Box<Self>,
    ) -> onrush_core::service::BoxFuture<
        'static,
        Result<Box<dyn onrush_core::service::RunningService>>,
    > {
        Box::new(self.inner).start()
    }
}

impl ClusterNode {
    /// This node as a background [`Service`](onrush_core::service::Service): `serve`
    /// starts it after boot and, after the HTTP drain, runs [`shutdown`](Self::shutdown)
    /// (a closure service, since this crate does not depend on the web layer).
    ///
    /// ```ignore
    /// let config = ClusterConfig::from_env()?;
    /// let pubsub = app.pubsub().clone();
    /// app.service(ClusterNode::service(config, pubsub)).serve(router).await
    /// ```
    pub fn service(config: ClusterConfig, pubsub: PubSub) -> impl onrush_core::service::Service {
        ClusterService {
            enabled: config.enabled,
            inner: onrush_core::service::service_fn("cluster", move || async move {
                let node = ClusterNode::start(config, pubsub).await?;
                Ok(move |_deadline: Duration| node.shutdown())
            }),
        }
    }

    /// Start clustering for `pubsub`, returning a handle that owns the node.
    ///
    /// When `config.enabled` is `false` this is a deliberate no-op: no endpoint
    /// is bound, no forwarder is registered, and `broadcast` stays node-local —
    /// so an app can wire clustering unconditionally and toggle it by config.
    ///
    /// Otherwise it:
    /// 1. loads (or, on first boot, generates and persists) the node's secret key
    ///    so its [`EndpointId`] is stable;
    /// 2. binds an [`Endpoint`] advertising both the gossip and cluster ALPNs;
    /// 3. spawns [`Gossip`] and a [`Router`] accepting both protocols, with the
    ///    `ClusterProtocol` accept side delivering inbound envelopes locally;
    /// 4. registers a `MeshForwarder` on `pubsub` so every local `broadcast`
    ///    is enqueued for the mesh;
    /// 5. spawns the mesh-drain task (channel → `Mesh::broadcast_to_all`) and
    ///    the `membership::run` loop wiring gossip neighbor-up/-down events to
    ///    `Mesh::connect_peer`/`Mesh::drop_peer`.
    pub async fn start(config: ClusterConfig, pubsub: PubSub) -> Result<Self> {
        if !config.enabled {
            return Ok(ClusterNode {
                router: None,
                tasks: Vec::new(),
                drain: None,
                endpoint_id: None,
                mesh: None,
                pubsub: None,
            });
        }

        // Hand-built configs bypass `from_env`'s validation. Warn (rather than
        // hard-fail, so embedding and tests stay flexible) on a too-weak secret.
        if config.secret.len() < MIN_SECRET_LEN {
            tracing::warn!(
                secret_len = config.secret.len(),
                "cluster secret is shorter than {MIN_SECRET_LEN} bytes; use a long \
                 random value (treat it like SECRET_KEY_BASE)"
            );
        }

        // (1) Stable identity: load the persisted key or mint and persist one.
        let secret_key = identity::load_or_create_secret(&config.key_path).await?;

        // (2) Bind the endpoint advertising both ALPNs so a single endpoint serves
        // gossip membership and the cluster message protocol. The discovery story
        // depends on `address_lookup`: production takes `presets::N0` (relay + DNS),
        // while a test that supplies a shared `MemoryLookup` takes the relay-free
        // `presets::Minimal` and resolves peers through that injected lookup.
        let alpns = vec![CLUSTER_ALPN.to_vec(), iroh_gossip::ALPN.to_vec()];
        let endpoint = match config.address_lookup.clone() {
            Some(lookup) => Endpoint::builder(presets::Minimal)
                .secret_key(secret_key)
                .alpns(alpns)
                .address_lookup(lookup)
                .bind()
                .await
                .context("bind cluster endpoint")?,
            None => Endpoint::builder(presets::N0)
                .secret_key(secret_key)
                .alpns(alpns)
                .bind()
                .await
                .context("bind cluster endpoint")?,
        };
        let endpoint_id = endpoint.id();
        let me = *endpoint_id.as_bytes();

        // Guard the most common co-location mistake: two nodes on one host sharing
        // a key_path mint the *same* identity, so a node ends up seeded with what is
        // actually its own id. Refuse rather than spin trying to cluster with self.
        if config.seeds.contains(&endpoint_id) {
            return Err(Error::internal(format!(
                "this node's own EndpointId ({endpoint_id}) is in its seed list — \
                 two co-located nodes likely share ONRUSH_CLUSTER_KEY_PATH and minted \
                 the same identity; give each node a distinct key_path"
            )));
        }

        // Seed our own direct address into the shared lookup so peers sharing the
        // same `MemoryLookup` instance (loopback tests) can resolve and dial us
        // without a relay. A no-op in production where `address_lookup` is `None`.
        if let Some(lookup) = &config.address_lookup {
            lookup.add_endpoint_info(endpoint.addr());
        }

        // (3) Gossip for membership + the router that accepts both protocols. The
        // cluster accept side carries the secret so it can challenge each dialer,
        // and a mesh handle so an authenticated inbound connection is adopted for
        // outbound sends (making the accept-only side a full mesh participant).
        let secret = Arc::new(config.secret.clone());
        let gossip = Gossip::builder().spawn(endpoint.clone());

        // The mesh tracks one connection per peer; gossip events drive what it
        // dials, and the accept side registers the connections it receives.
        // Created before the router so the accept handler can hold a handle. It
        // takes the hub so a dialer can deliver envelopes its peer sends back.
        let mesh = Mesh::new(endpoint.clone(), me, Arc::clone(&secret), pubsub.clone());

        let protocol = ClusterProtocol {
            secret: Arc::clone(&secret),
            mesh: mesh.clone(),
        };
        let router = Router::builder(endpoint.clone())
            .accept(iroh_gossip::ALPN, gossip.clone())
            .accept(CLUSTER_ALPN, protocol)
            .spawn();

        // (4) Bridge: local broadcasts enqueue onto this bounded channel; the
        // drain task fans them out over the mesh. Registered on the hub (replacing
        // any prior forwarder), and cleared again on shutdown.
        let (tx, mut rx) = mpsc::channel::<Envelope>(FORWARD_QUEUE_CAP);
        pubsub.set_forwarder(Arc::new(MeshForwarder::new(tx, me)));

        // (5a) Drain task: forward every enqueued envelope to all up peers. Ends
        // when the channel closes (forwarder dropped / shutdown).
        let drain_mesh = mesh.clone();
        let drain = tokio::spawn(async move {
            while let Some(env) = rx.recv().await {
                drain_mesh.broadcast_to_all(&env).await;
            }
        });

        // (5b) Membership: translate gossip neighbor up/down into mesh
        // connect/drop. The events must apply IN ORDER (an Up(P) then Down(P) must
        // net to "P removed"), so instead of spawning a detached task per event —
        // whose run order is not the event order — the closures push ordered
        // commands onto a channel that a single worker drains, awaiting each mesh
        // call before the next. Dropping the closures (when the gossip stream ends)
        // closes the channel, so the worker exits cleanly on its own.
        let topic_bytes = auth::topic_id_for_secret(&config.secret);
        let (member_tx, mut member_rx) = mpsc::unbounded_channel::<MembershipCmd>();
        let apply_mesh = mesh.clone();
        let membership_apply = tokio::spawn(async move {
            while let Some(cmd) = member_rx.recv().await {
                match cmd {
                    MembershipCmd::Up(peer) => apply_mesh.connect_peer(peer).await,
                    MembershipCmd::Down(peer) => apply_mesh.drop_peer(peer).await,
                }
            }
        });
        let up_tx = member_tx.clone();
        let down_tx = member_tx;
        let membership = tokio::spawn(async move {
            let result = membership::run(
                gossip,
                topic_bytes,
                config.seeds,
                move |peer| {
                    let _ = up_tx.send(MembershipCmd::Up(peer));
                },
                move |peer| {
                    let _ = down_tx.send(MembershipCmd::Down(peer));
                },
            )
            .await;
            if let Err(e) = result {
                tracing::warn!(error = %e, "cluster membership loop ended with error");
            }
        });

        Ok(ClusterNode {
            router: Some(router),
            tasks: vec![membership, membership_apply],
            drain: Some(drain),
            endpoint_id: Some(endpoint_id),
            mesh: Some(mesh),
            pubsub: Some(pubsub),
        })
    }

    /// This node's stable [`EndpointId`], or `None` when clustering is disabled.
    ///
    /// Hand it to another node as a [`seed`](ClusterConfig::seeds) so that node
    /// can bootstrap into the same gossip swarm.
    pub fn endpoint_id(&self) -> Option<EndpointId> {
        self.endpoint_id
    }

    /// Number of peers this node currently holds a live mesh connection to.
    ///
    /// `0` when clustering is disabled. Mesh convergence lags gossip membership
    /// (a neighbor-up event spawns an async dial + handshake), so tests poll this
    /// until it reaches the expected fan-out before broadcasting — a deterministic
    /// stand-in for "the cluster has settled" that needs no fixed sleep.
    pub async fn connected_peer_count(&self) -> usize {
        match &self.mesh {
            Some(mesh) => mesh.connected_count().await,
            None => 0,
        }
    }

    /// Shut the node down cleanly, in an order that neither drops queued
    /// broadcasts on the floor nor leaves detached tasks touching a dead endpoint.
    ///
    /// A no-op when clustering was disabled. Otherwise:
    /// 1. **Withdraw the forwarder** so `broadcast` reverts to local-only at once
    ///    and no new envelopes enter the queue; this also drops the channel
    ///    sender, so the drain task finishes once the queue empties.
    /// 2. **Drain** — await the drain task (bounded by `DRAIN_GRACE`) so
    ///    already-queued broadcasts are handed to the mesh before it is torn down.
    /// 3. **Stop the membership loops** (the gossip stream reader + apply worker).
    /// 4. **Close the mesh** — abort every per-peer dial loop and close every
    ///    connection, which also ends the detached `recv_loop`s.
    /// 5. **Tear down the router** last, closing the gossip and cluster protocols
    ///    and notifying peers (over gossip) that this node is leaving.
    pub async fn shutdown(self) {
        // (1) No more forwards: revert broadcast to local-only and close the queue.
        if let Some(pubsub) = &self.pubsub {
            pubsub.clear_forwarder();
        }
        // (2) Let the drain flush what is already queued, then return on its own
        // now that the channel is closed. Await by `&mut` so the handle survives a
        // timeout: if a send is wedged on a half-open connection past DRAIN_GRACE,
        // abort the task outright rather than dropping the handle, which would only
        // *detach* it and leave it touching the endpoint after teardown begins.
        if let Some(mut drain) = self.drain
            && tokio::time::timeout(DRAIN_GRACE, &mut drain).await.is_err()
        {
            drain.abort();
        }
        // (3) Stop the membership reader and its ordered apply worker.
        for task in self.tasks {
            task.abort();
        }
        // (4) Abort dial loops and close every mesh connection (ends recv_loops).
        if let Some(mesh) = &self.mesh {
            mesh.shutdown().await;
        }
        // (5) Tear down the router last.
        if let Some(router) = self.router
            && let Err(e) = router.shutdown().await
        {
            tracing::warn!(error = %e, "cluster router shutdown error");
        }
    }
}
