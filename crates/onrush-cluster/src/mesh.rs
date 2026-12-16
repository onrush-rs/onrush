//! The direct full-mesh of iroh QUIC connections that carries pub/sub traffic.
//!
//! Gossip ([`membership`](crate::membership)) only tells us *who* is in the
//! cluster; the actual message dissemination is a star of point-to-point
//! connections this module manages. For every known peer the [`Mesh`] keeps at
//! most one outbound [`Connection`](iroh::endpoint::Connection), opens a fresh
//! unidirectional stream per envelope, and [`write_frame`](crate::protocol::write_frame)s
//! it. Failures mark the peer down and schedule a capped-exponential-backoff
//! reconnect; a delivery that races a torn-down connection is simply dropped,
//! matching pub/sub's best-effort, at-most-once semantics.
//!
//! ## One connection per pair
//!
//! Because gossip surfaces a *neighbor-up* event on both sides of a new pair,
//! left to itself each node would dial the other and the mesh would carry two
//! redundant connections per pair. [`should_dial`] breaks that symmetry with a
//! deterministic rule keyed on the 32-byte [`EndpointId`](iroh::EndpointId)
//! bytes: the numerically-lower id is the designated dialer, the higher id only
//! ever accepts. The rule is a pure function so it can be unit-tested in
//! isolation from any live endpoint.
//!
//! ## Authenticating the dialed connection
//!
//! A successful `connect` proves only that QUIC reached *an* endpoint; it does
//! not prove the peer shares our cluster secret. As the dialer, immediately
//! after connecting the mesh accepts the accepter's handshake stream and
//! [`responds`](crate::auth::respond) with an HMAC tag bound to the dialer role
//! and to this connection's ordered endpoint pair and nonces, so the answer is
//! worthless to anyone replaying it elsewhere. The accepter verifies the tag and
//! drops the connection on a mismatch, so a dial that survives the handshake is
//! one to a same-secret peer. A handshake that errors is treated exactly like a
//! failed dial: the connection is discarded and the backoff loop retries.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use iroh::endpoint::{Connection, VarInt};
use iroh::{Endpoint, EndpointId};
use onrush_pubsub::PubSub;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;

use crate::dedup::SeenSet;
use crate::envelope::Envelope;
use crate::protocol::{CLUSTER_ALPN, read_frame, write_frame};

/// First reconnect delay; doubles on each consecutive failure up to [`MAX_BACKOFF`].
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);

/// Ceiling for the exponential reconnect backoff, so a long-dead peer is still
/// retried roughly every [`MAX_BACKOFF`] rather than drifting to minutes.
const MAX_BACKOFF: Duration = Duration::from_secs(10);

/// Application close code used when we deliberately drop a peer. Distinct from a
/// QUIC transport error so a peer (or an operator reading logs) can tell an
/// orderly cluster-side removal from a network fault.
const CLOSE_CODE: u32 = 0;

/// Application close code used when the cluster-secret handshake fails on a
/// dialed connection. Distinct from [`CLOSE_CODE`] so an operator can tell a
/// rejected (wrong-secret / mis-spoken) peer from an orderly removal.
const HANDSHAKE_CLOSE_CODE: u32 = 1;

/// Application close code used when a connection is superseded by a newer one to
/// the same peer (a reconnect or an adopted inbound link), so a torn-down stale
/// connection is distinguishable from an orderly removal or a handshake reject.
const SUPERSEDED_CLOSE_CODE: u32 = 2;

/// How many recently-seen `(sender, id)` keys the relay dedup remembers. Sized so
/// the FIFO window comfortably spans any realistic in-flight broadcast burst —
/// past it, the oldest key ages out (a re-delivery becomes *possible* but stays
/// vanishingly unlikely and harmless under at-most-once delivery). ~0.5 MiB.
const SEEN_CAPACITY: usize = 16_384;

/// Decide whether *we* are the side that dials a given peer.
///
/// Both ends of a freshly-discovered pair observe each other coming up at
/// roughly the same time. If both dialed, the mesh would hold two connections
/// per pair (and the accept side would have to reconcile the race). Instead the
/// lexicographically-lower [`EndpointId`](iroh::EndpointId) — compared over its
/// raw 32 bytes — is the designated dialer; the higher id waits to accept. This
/// resolves every dial/accept race to exactly one connection per pair with no
/// coordination beyond the ids both sides already know.
pub fn should_dial(me: &[u8; 32], peer: &[u8; 32]) -> bool {
    me < peer
}

/// Per-peer state held in the mesh's connection table.
///
/// A peer is *up* once a connection is established and stored; until then (or
/// after a fault) it is *down* and a background reconnect task owns the retry
/// loop. The `reconnect` handle lets [`Mesh::drop_peer`] cancel an in-flight
/// retry so a removed peer is not silently resurrected.
struct PeerHandle {
    inbound: bool,
    /// The live outbound connection, or `None` while a reconnect is pending.
    conn: Option<Connection>,
    /// The backoff/reconnect task for this peer, aborted on drop/removal.
    reconnect: Option<JoinHandle<()>>,
}

/// The direct full-mesh connection manager.
///
/// Owns the node's [`Endpoint`] and a table of [`PeerHandle`]s keyed by the
/// peer's raw 32-byte [`EndpointId`]. Cheap to clone — every clone shares the
/// same endpoint and table via `Arc`, so reconnect tasks and the membership
/// layer can each hold a handle. All mutation goes through the table's
/// [`RwLock`], and the manager only ever keeps one outbound connection per peer
/// (see [`should_dial`]).
#[derive(Clone)]
pub struct Mesh {
    inner: Arc<MeshInner>,
}

struct MeshInner {
    /// The local iroh endpoint used to dial peers and open streams.
    endpoint: Endpoint,
    /// Our own id bytes, so [`should_dial`] can break dial/accept races.
    me: [u8; 32],
    /// The shared cluster secret, used to answer the accepter's handshake
    /// challenge on each freshly-dialed connection. `Arc`-wrapped so reconnect
    /// tasks can hold it without copying the bytes.
    secret: Arc<Vec<u8>>,
    /// The local hub received envelopes are delivered into (via `deliver_from_peer`,
    /// so a relayed message is not re-forwarded through the pub/sub hook). A QUIC
    /// connection is bidirectional, so once the dial side proves the secret it
    /// must also drain uni streams the peer opens *toward* it — handled by
    /// [`recv_loop`]; the accept side has the symmetric loop in
    /// [`ClusterProtocol`](crate::protocol::ClusterProtocol).
    pubsub: PubSub,
    /// Peers we are responsible for dialing, keyed by raw id bytes.
    peers: RwLock<HashMap<[u8; 32], PeerHandle>>,
    /// Dedup window for the relay overlay. Because gossip only links each node to
    /// a *bounded* neighbour set, a broadcast reaches distant nodes only by being
    /// relayed hop-to-hop ([`on_received`](Mesh::on_received)); the overlay has
    /// cycles, so this drops the duplicate arrivals that relaying produces. See
    /// [`dedup`](crate::dedup).
    seen: SeenSet,
}

impl Mesh {
    /// Build a mesh around an already-bound [`Endpoint`].
    ///
    /// `me` is this node's id bytes (`endpoint.id().as_bytes()`), captured up
    /// front so [`should_dial`] never has to touch the endpoint. `secret` is the
    /// shared cluster cookie the dialer proves to each accepter via the
    /// cluster-secret handshake. `pubsub` is the local hub the dialer delivers
    /// peer-originated envelopes into (the receive half of a dialed connection).
    pub fn new(endpoint: Endpoint, me: [u8; 32], secret: Arc<Vec<u8>>, pubsub: PubSub) -> Self {
        Mesh {
            inner: Arc::new(MeshInner {
                endpoint,
                me,
                secret,
                pubsub,
                peers: RwLock::new(HashMap::new()),
                seen: SeenSet::with_capacity(SEEN_CAPACITY),
            }),
        }
    }

    /// This node's own id bytes, as handed to [`Mesh::new`].
    ///
    /// The accept side needs it to bind its handshake tags to the connection's
    /// ordered endpoint pair (see [`auth::Peers`](crate::auth::Peers)); the value
    /// already lives here for [`should_dial`], so it is exposed rather than
    /// re-derived from the endpoint on every inbound connection.
    pub(crate) fn local_id(&self) -> [u8; 32] {
        self.inner.me
    }

    /// Register a peer and, if we are its designated dialer, start connecting.
    ///
    /// Idempotent: a peer already in the table is left untouched, so a repeated
    /// neighbor-up event never spawns a second reconnect loop or tears down a
    /// healthy connection. When [`should_dial`] says the *other* side dials, we
    /// still record the peer (with no connection and no task) so the table
    /// reflects full membership; that side's accept loop establishes the link.
    pub async fn connect_peer(&self, peer: EndpointId) {
        let id = *peer.as_bytes();
        // Claim the slot atomically under a single write lock: check-and-insert in
        // one critical section so a concurrent `connect_peer` or `register_inbound`
        // for the same peer cannot both pass the check and spawn two dial loops
        // (the second handle would detach into an orphan task + a second
        // connection). A peer already present is left untouched (idempotent).
        {
            let mut peers = self.inner.peers.write().await;
            if let Some(handle) = peers.get(&id) {
                // A dialed link that died while the entry survived (gossip keeps
                // entries with a still-open conn) must not pin a dead conn: hand
                // it to the same path a failed send takes, which redials if we
                // are the designated dialer.
                let dead = handle
                    .conn
                    .as_ref()
                    .filter(|conn| conn.close_reason().is_some())
                    .cloned();
                drop(peers);
                if let Some(conn) = dead {
                    self.mark_down_and_reconnect(peer, &conn).await;
                }
                return;
            }
            peers.insert(
                id,
                PeerHandle {
                    inbound: false,
                    conn: None,
                    reconnect: None,
                },
            );
        }
        // The higher id only accepts; the slot above is all it records.
        if !should_dial(&self.inner.me, &id) {
            return;
        }
        // We are the designated dialer: spawn the loop, then store its handle into
        // the slot we claimed — aborting it if the peer was dropped meanwhile, so a
        // removed peer is never silently resurrected with a live dial loop.
        let task = self.spawn_dial_loop(peer);
        let mut peers = self.inner.peers.write().await;
        match peers.get_mut(&id) {
            Some(handle) => handle.reconnect = Some(task),
            None => task.abort(),
        }
    }

    /// Adopt an authenticated *inbound* connection so the accept side can send too.
    ///
    /// [`should_dial`] makes exactly one side of a pair dial; the other only ever
    /// accepts. A QUIC connection is bidirectional, though — so for a broadcast
    /// originating on the accept side to reach the dialer, the accept side must
    /// also hold the connection and be able to [`open_uni`](Connection::open_uni)
    /// on it. The [`ClusterProtocol`](crate::protocol::ClusterProtocol) accept
    /// loop calls this once the cluster-secret handshake passes, storing the
    /// inbound `Connection` in the same `conn` slot the dialer uses for its
    /// outbound one. The table thus ends up symmetric: each side of a pair holds
    /// the single shared connection, and [`broadcast_to_all`](Mesh::broadcast_to_all)
    /// fans out over it regardless of who dialed.
    ///
    /// Idempotent-ish: a fresh accepted connection replaces any prior one for the
    /// peer (a reconnect supersedes the stale link); we never get here as the
    /// designated *dialer* for a peer, so this never clobbers a live outbound
    /// connection.
    pub async fn register_inbound(&self, peer: EndpointId, conn: Connection) {
        let id = *peer.as_bytes();
        let mut peers = self.inner.peers.write().await;
        match peers.get_mut(&id) {
            Some(handle) => {
                // Close any prior connection before adopting the new one, so a
                // superseded link is torn down immediately instead of lingering
                // to QUIC's idle timeout (and its accept loop ends promptly).
                handle.inbound = true;
                if let Some(task) = handle.reconnect.take() {
                    task.abort();
                }
                if let Some(old) = handle.conn.replace(conn) {
                    old.close(VarInt::from_u32(SUPERSEDED_CLOSE_CODE), b"superseded");
                }
            }
            None => {
                // The inbound connection authenticated before gossip surfaced the
                // neighbor; record the peer now so the link is usable immediately.
                peers.insert(
                    id,
                    PeerHandle {
                        inbound: true,
                        conn: Some(conn),
                        reconnect: None,
                    },
                );
            }
        }
    }

    /// Retire exactly the connection whose receive loop ended. A replacement
    /// connection must survive an older loop completing concurrently.
    pub async fn unregister_inbound(&self, peer: EndpointId, conn: &Connection) {
        let mut peers = self.inner.peers.write().await;
        let id = *peer.as_bytes();
        if peers
            .get(&id)
            .and_then(|h| h.conn.as_ref())
            .is_some_and(|current| current.stable_id() == conn.stable_id())
            && let Some(handle) = peers.remove(&id)
            && let Some(task) = handle.reconnect
        {
            task.abort();
        }
    }

    /// Forget a discovery hint, preserving any live authenticated connection.
    ///
    /// Called on a gossip neighbor-down. Aborting the reconnect task is what
    /// stops a removed peer from being resurrected mid-backoff, and closing the
    /// already closed connection with [`CLOSE_CODE`] finishes its removal.
    pub async fn drop_peer(&self, peer: EndpointId) {
        let id = *peer.as_bytes();
        let mut peers = self.inner.peers.write().await;
        // Gossip is discovery only: a public topic holder must never evict a
        // live, authenticated mesh connection.
        if peers
            .get(&id)
            .and_then(|h| h.conn.as_ref())
            .is_some_and(|conn| conn.close_reason().is_none())
        {
            return;
        }
        if let Some(handle) = peers.remove(&id) {
            if let Some(task) = handle.reconnect {
                task.abort();
            }
            if let Some(conn) = handle.conn {
                conn.close(VarInt::from_u32(CLOSE_CODE), b"peer removed");
            }
        }
    }

    /// Originate a locally-produced broadcast onto the mesh.
    ///
    /// Records the envelope's `(sender, id)` as already-seen — so should a relayed
    /// copy loop back to us via a cycle in the neighbour overlay, [`on_received`]
    /// drops it — then fans it out to every up peer. Local subscribers were
    /// already served by `PubSub::broadcast` before this point, so the origin path
    /// only puts the message on the wire.
    ///
    /// [`on_received`]: Mesh::on_received
    pub async fn broadcast_to_all(&self, env: &Envelope) {
        self.inner.seen.insert((env.sender, env.id.0));
        self.fan_out(env, None).await;
    }

    /// Handle an envelope received from peer `from`: deliver it locally and relay
    /// it onward, unless it is a duplicate.
    ///
    /// This is what makes the bounded-neighbour mesh reach *every* node. Gossip
    /// links each node to only a handful of neighbours, so a node several hops
    /// from the origin never receives the broadcast directly — it must be relayed.
    /// On the first sighting of an envelope's `(sender, id)` we deliver it to
    /// local subscribers (via `deliver_from_peer`, so the pub/sub hook does not
    /// re-forward it) and fan it out to every neighbour *except* the one it came
    /// from; a later duplicate (the overlay has cycles) is dropped by the dedup
    /// set, so each subscriber sees it once and each node relays it once.
    pub async fn on_received(&self, env: Envelope, from: [u8; 32]) {
        if !self.inner.seen.insert((env.sender, env.id.0)) {
            return;
        }
        // Serve local subscribers first (cheap, no network), then relay onward.
        self.inner
            .pubsub
            .deliver_from_peer(&env.topic, env.payload.clone());
        self.fan_out(&env, Some(from)).await;
    }

    /// Send `env` over a fresh uni stream to every up peer, skipping `exclude`.
    ///
    /// Snapshots the connection table so the per-peer stream opens and frame
    /// writes never run under the lock. Best-effort: a peer whose send fails is
    /// marked down and a reconnect scheduled, but the fan-out neither fails nor
    /// blocks on it — mirroring local pub/sub's at-most-once semantics. `exclude`
    /// is the peer a relayed envelope arrived from, so it is never bounced
    /// straight back (dedup covers the rest of the cycles).
    async fn fan_out(&self, env: &Envelope, exclude: Option<[u8; 32]>) {
        if env.encode().len() > crate::protocol::MAX_FRAME_BYTES {
            tracing::warn!("cluster frame exceeds maximum size; dropped");
            return;
        }
        let targets: Vec<(EndpointId, Connection)> = {
            let peers = self.inner.peers.read().await;
            peers
                .iter()
                .filter(|(id, _)| exclude != Some(**id))
                .filter_map(|(id, h)| {
                    let conn = h.conn.clone()?;
                    EndpointId::from_bytes(id).ok().map(|eid| (eid, conn))
                })
                .collect()
        };
        for (peer, conn) in targets {
            if let Err(e) = send_one(&conn, env).await {
                tracing::debug!(peer = %peer.fmt_short(), error = %e, "mesh send failed; reconnecting");
                self.mark_down_and_reconnect(peer, &conn).await;
            }
        }
    }

    /// Mark a peer's connection failed and restart its dial loop with backoff.
    async fn mark_down_and_reconnect(&self, peer: EndpointId, failed: &Connection) {
        let id = *peer.as_bytes();
        let mut peers = self.inner.peers.write().await;
        // If the peer was removed (neighbor-down) between the failed send and
        // here, leave it gone rather than re-adding it.
        let Some(handle) = peers.get_mut(&id) else {
            return;
        };
        if handle
            .conn
            .as_ref()
            .is_none_or(|conn| conn.stable_id() != failed.stable_id())
        {
            return;
        }
        if handle.inbound {
            // The accept loop owns this entry and unregisters this exact link.
            failed.close(VarInt::from_u32(CLOSE_CODE), b"send failed");
            return;
        }
        handle.conn = None;
        if let Some(old) = handle.reconnect.take() {
            old.abort();
        }
        // Only the designated dialer re-establishes the link. If we are the
        // accept-only side (the higher id), leave `conn` cleared and wait for the
        // dialer to reconnect — re-dialing here would open a second connection per
        // pair and break the one-connection-per-pair invariant `should_dial` keeps.
        if should_dial(&self.inner.me, &id) {
            handle.reconnect = Some(self.spawn_dial_loop(peer));
        }
    }

    /// Spawn the per-peer connect-with-backoff loop, returning its handle.
    ///
    /// The loop dials the peer over [`CLUSTER_ALPN`]; on success it stores the
    /// connection and returns. On failure it sleeps a capped-exponential backoff
    /// and retries. If the peer is dropped (its table entry vanishes) the loop
    /// exits — and [`drop_peer`](Mesh::drop_peer) also aborts it directly.
    fn spawn_dial_loop(&self, peer: EndpointId) -> JoinHandle<()> {
        let mesh = self.clone();
        tokio::spawn(async move {
            let id = *peer.as_bytes();
            let mut backoff = INITIAL_BACKOFF;
            loop {
                // Stop if the peer was removed from the table while we waited.
                if !mesh.inner.peers.read().await.contains_key(&id) {
                    return;
                }
                match mesh.inner.endpoint.connect(peer, CLUSTER_ALPN).await {
                    Ok(conn) => {
                        // QUIC reached the peer, but it has not yet proven it
                        // shares our secret. Answer the accepter's handshake
                        // before treating the connection as usable; a failed or
                        // rejected handshake is handled like a failed dial. The
                        // handshake tags are bound to this ordered id pair (we
                        // dialed, so the peer is the accepter), which is what stops
                        // our answer from being replayed on another connection.
                        let peers = crate::auth::Peers {
                            accepter: id,
                            dialer: mesh.inner.me,
                        };
                        if let Err(e) = prove_secret(&conn, &mesh.inner.secret, &peers).await {
                            conn.close(VarInt::from_u32(HANDSHAKE_CLOSE_CODE), b"handshake failed");
                            tracing::debug!(
                                peer = %peer.fmt_short(),
                                error = %e,
                                backoff_ms = backoff.as_millis(),
                                "mesh handshake failed; retrying"
                            );
                            tokio::time::sleep(backoff).await;
                            backoff = (backoff * 2).min(MAX_BACKOFF);
                            continue;
                        }
                        let mut peers = mesh.inner.peers.write().await;
                        // The peer may have been dropped during the dial; only
                        // store the connection if it is still wanted.
                        match peers.get_mut(&id) {
                            Some(handle) => {
                                // Close any stale connection we are replacing so
                                // it tears down at once rather than at idle-timeout.
                                if let Some(old) = handle.conn.replace(conn.clone()) {
                                    old.close(
                                        VarInt::from_u32(SUPERSEDED_CLOSE_CODE),
                                        b"superseded",
                                    );
                                }
                                handle.inbound = false;
                                handle.reconnect = None;
                                tracing::debug!(peer = %peer.fmt_short(), "mesh peer connected");
                                // Drain envelopes the peer sends back over this
                                // connection: the dial side is also a receiver, so
                                // a broadcast originating on (or relayed by) the
                                // peer reaches us and is relayed onward. Detached —
                                // it ends when the connection closes.
                                tokio::spawn(recv_loop(conn, mesh.clone(), id));
                            }
                            None => conn.close(VarInt::from_u32(CLOSE_CODE), b"peer removed"),
                        }
                        return;
                    }
                    Err(e) => {
                        tracing::debug!(
                            peer = %peer.fmt_short(),
                            error = %e,
                            backoff_ms = backoff.as_millis(),
                            "mesh dial failed; retrying"
                        );
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                    }
                }
            }
        })
    }

    /// Number of peers currently holding an open connection. Used by tests and by
    /// future liveness reporting to gauge mesh convergence.
    pub async fn connected_count(&self) -> usize {
        self.inner
            .peers
            .read()
            .await
            .values()
            .filter(|h| {
                h.conn
                    .as_ref()
                    .is_some_and(|conn| conn.close_reason().is_none())
            })
            .count()
    }

    /// Tear the mesh down: abort every per-peer dial loop and close every live
    /// connection, then empty the table.
    ///
    /// Called by [`ClusterNode::shutdown`](crate::ClusterNode::shutdown). The
    /// reconnect tasks and `recv_loop`s are spawned detached, so without this they
    /// would outlive the node — dial loops spinning their backoff against a
    /// torn-down endpoint, `recv_loop`s blocked on dead connections. Aborting the
    /// reconnect handles stops the former; closing the connections makes the
    /// latter's `accept_uni` error out and return. Clearing the table also lets
    /// any dial loop that is mid-backoff exit via its absent-peer check.
    pub async fn shutdown(&self) {
        let mut peers = self.inner.peers.write().await;
        for (_, handle) in peers.drain() {
            if let Some(task) = handle.reconnect {
                task.abort();
            }
            if let Some(conn) = handle.conn {
                conn.close(VarInt::from_u32(CLOSE_CODE), b"node shutting down");
            }
        }
    }
}

/// Answer the accepter's cluster-secret challenge on a freshly-dialed connection.
///
/// The accepter opens the handshake stream and writes its nonce first, so the
/// dialer *accepts* the bidirectional stream rather than opening one. We then run
/// [`auth::respond`](crate::auth::respond), which reads the nonce and writes the
/// HMAC tag the accepter verifies. Any failure — the stream never arrives, an
/// I/O error, or (on the accepter's side) a bad tag that makes it close the
/// connection — surfaces as an `Err` so the dial loop retries with backoff.
async fn prove_secret(
    conn: &Connection,
    secret: &[u8],
    peers: &crate::auth::Peers,
) -> std::io::Result<()> {
    tokio::time::timeout(crate::auth::HANDSHAKE_TIMEOUT, async {
        let (mut send, mut recv) = conn
            .accept_bi()
            .await
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::BrokenPipe, e))?;
        crate::auth::respond(&mut send, &mut recv, secret, peers).await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "cluster handshake timed out"))?
}

/// Send one envelope over a fresh uni stream and finish it.
///
/// Factored out so [`Mesh::broadcast_to_all`] reads cleanly. Opening the stream,
/// the frame write, and the `finish` all share one error path — any failure is
/// surfaced so the caller can mark the peer down.
async fn send_one(conn: &Connection, env: &Envelope) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut send = conn
        .open_uni()
        .await
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::BrokenPipe, e))?;
    write_frame(&mut send, env).await?;
    // Flush and signal end-of-stream so the accept side's per-stream read
    // completes and delivers the envelope promptly.
    send.flush().await?;
    send.finish()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::BrokenPipe, e))?;
    Ok(())
}

/// Drain envelopes the peer sends over a *dialed* connection and process them.
///
/// The accept side ([`ClusterProtocol`](crate::protocol::ClusterProtocol)) runs
/// the equivalent loop on its inbound connections; this is its mirror for the
/// dial side, so a connection is bidirectional in practice and a broadcast
/// originating on *either* end reaches the other. Each message is one
/// length-prefixed [`Envelope`] on its own uni stream
/// ([`accept_uni`](Connection::accept_uni) → [`read_frame`] →
/// [`on_received`](Mesh::on_received)); a failed `accept_uni` means the peer
/// closed (or the connection errored), ending the loop, and a single malformed
/// frame is dropped without tearing the connection down. `peer` is the source id
/// so [`on_received`](Mesh::on_received) can dedup and relay onward without
/// bouncing the envelope back the way it came.
async fn recv_loop(conn: Connection, mesh: Mesh, peer: [u8; 32]) {
    loop {
        let mut recv = match conn.accept_uni().await {
            Ok(s) => s,
            Err(_) => break, // peer closed or connection errored
        };
        match read_frame(&mut recv).await {
            Ok(env) => mesh.on_received(env, peer).await,
            Err(error) => tracing::warn!(%error, "cluster frame rejected"),
        }
    }
    // The link is gone: clear it and, if we dial this peer, redial. A no-op when
    // the entry was dropped, superseded or the mesh shut down, so only the exact
    // dead connection is retired.
    if let Ok(id) = EndpointId::from_bytes(&peer) {
        mesh.mark_down_and_reconnect(id, &conn).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::{MessageId, MessageKind};
    use iroh::Endpoint;
    use iroh::endpoint::presets;

    async fn connection_pair(
        zero_stream_credit: bool,
    ) -> (Endpoint, Endpoint, Connection, Connection) {
        let server = Endpoint::builder(presets::Minimal)
            .alpns(vec![CLUSTER_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let mut client_builder = Endpoint::builder(presets::Minimal);
        if zero_stream_credit {
            client_builder = client_builder.transport_config(
                iroh::endpoint::QuicTransportConfig::builder()
                    .max_concurrent_bidi_streams(VarInt::from_u32(0))
                    .build(),
            );
        }
        let client = client_builder.bind().await.unwrap();
        let (outbound, inbound) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(client.connect(server.addr(), CLUSTER_ALPN), async {
                server.accept().await.unwrap().await
            })
        })
        .await
        .expect("loopback QUIC connection establishes");
        (server, client, inbound.unwrap(), outbound.unwrap())
    }

    #[tokio::test]
    async fn gossip_down_preserves_authenticated_link_and_hangup_removes_it() {
        use iroh::protocol::ProtocolHandler;
        let (server, client, inbound, outbound) = connection_pair(false).await;
        let secret = Arc::new(b"test-secret".to_vec());
        let mesh = Mesh::new(
            server.clone(),
            *server.id().as_bytes(),
            secret.clone(),
            PubSub::new(),
        );
        let protocol = crate::protocol::ClusterProtocol {
            secret: secret.clone(),
            mesh: mesh.clone(),
        };
        let peer = client.id();
        let task = tokio::spawn(async move { protocol.accept(inbound).await });
        prove_secret(
            &outbound,
            &secret,
            &crate::auth::Peers {
                accepter: *server.id().as_bytes(),
                dialer: *client.id().as_bytes(),
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while mesh.connected_count().await != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        mesh.drop_peer(peer).await;
        assert_eq!(mesh.connected_count().await, 1);
        assert!(outbound.close_reason().is_none());
        outbound.close(VarInt::from_u32(0), b"done");
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(mesh.inner.peers.read().await.is_empty());
        client.close().await;
        server.close().await;
    }

    #[tokio::test]
    async fn dead_dialed_connection_is_cleared_and_redialed() {
        let (server, client, inbound, outbound) = connection_pair(false).await;
        // The lower id is the designated dialer, so make `me` the lower one.
        let (me_ep, peer_id) = if server.id().as_bytes() < client.id().as_bytes() {
            (server.clone(), *client.id().as_bytes())
        } else {
            (client.clone(), *server.id().as_bytes())
        };
        let (mine, theirs) = if me_ep.id() == server.id() {
            (inbound, outbound)
        } else {
            (outbound, inbound)
        };
        let mesh = Mesh::new(
            me_ep.clone(),
            *me_ep.id().as_bytes(),
            Arc::new(b"test-secret".to_vec()),
            PubSub::new(),
        );
        assert!(should_dial(&mesh.inner.me, &peer_id));
        mesh.inner.peers.write().await.insert(
            peer_id,
            PeerHandle {
                inbound: false,
                conn: Some(mine.clone()),
                reconnect: None,
            },
        );
        assert_eq!(mesh.connected_count().await, 1);
        tokio::spawn(recv_loop(mine, mesh.clone(), peer_id));
        theirs.close(VarInt::from_u32(0), b"partition");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let peers = mesh.inner.peers.read().await;
                let h = peers.get(&peer_id).unwrap();
                if h.conn.is_none() && h.reconnect.is_some() {
                    break;
                }
                drop(peers);
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("recv_loop exit clears the dead conn and starts a redial");
        assert_eq!(mesh.connected_count().await, 0);
        mesh.shutdown().await;
        client.close().await;
        server.close().await;
    }

    #[tokio::test]
    async fn dial_handshake_times_out_when_peer_never_opens_stream() {
        let (server, client, _inbound, outbound) = connection_pair(false).await;
        let result = tokio::time::timeout(
            crate::auth::HANDSHAKE_TIMEOUT + Duration::from_secs(2),
            prove_secret(
                &outbound,
                b"test-secret",
                &crate::auth::Peers {
                    accepter: *server.id().as_bytes(),
                    dialer: *client.id().as_bytes(),
                },
            ),
        )
        .await
        .expect("the handshake owns stream establishment's deadline");
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        client.close().await;
        server.close().await;
    }

    #[tokio::test]
    async fn accept_handshake_times_out_when_peer_grants_no_stream_credit() {
        use iroh::protocol::ProtocolHandler;
        let (server, client, inbound, _outbound) = connection_pair(true).await;
        let secret = Arc::new(b"test-secret".to_vec());
        let mesh = Mesh::new(
            server.clone(),
            *server.id().as_bytes(),
            secret.clone(),
            PubSub::new(),
        );
        let protocol = crate::protocol::ClusterProtocol {
            secret,
            mesh: mesh.clone(),
        };
        let result = tokio::time::timeout(
            crate::auth::HANDSHAKE_TIMEOUT + Duration::from_secs(2),
            protocol.accept(inbound),
        )
        .await
        .expect("stream credit cannot bypass handshake deadline");
        assert!(result.is_err());
        assert!(mesh.inner.peers.read().await.is_empty());
        client.close().await;
        server.close().await;
    }

    #[test]
    fn exactly_one_side_dials() {
        let lo = [1u8; 32];
        let hi = [2u8; 32];
        assert!(should_dial(&lo, &hi));
        assert!(!should_dial(&hi, &lo));
    }

    fn cast(topic: &str, sender: [u8; 32], id: u64, payload: &[u8]) -> Envelope {
        Envelope {
            kind: MessageKind::Cast,
            id: MessageId(id),
            reply_to: None,
            sender,
            topic: topic.to_string(),
            payload: payload.to_vec(),
        }
    }

    /// Drive `on_received` directly (no live peers, so the relay fan-out is a
    /// no-op) to lock the two guarantees the dedup gives every receiving node: a
    /// first-seen envelope is delivered to local subscribers exactly once, and a
    /// repeat of the same `(sender, id)` — which the relay overlay's cycles
    /// produce — is dropped rather than re-delivered. A regression that removed
    /// the dedup would make the second `on_received` deliver again and fail here.
    #[tokio::test]
    async fn on_received_delivers_first_sighting_once_and_dedups_repeats() {
        let endpoint = Endpoint::builder(presets::Minimal)
            .bind()
            .await
            .expect("bind test endpoint");
        let pubsub = PubSub::new();
        let mut sub = pubsub.subscribe("post:7");
        let mesh = Mesh::new(
            endpoint,
            [0u8; 32],
            Arc::new(b"test-secret".to_vec()),
            pubsub,
        );

        let env = cast("post:7", [9u8; 32], 42, b"hi");

        // First sighting: delivered locally (relay to peers is a no-op — the table
        // is empty).
        mesh.on_received(env.clone(), [9u8; 32]).await;
        assert_eq!(sub.recv().await.unwrap(), b"hi");

        // The same (sender, id) arriving again (as it would via an overlay cycle)
        // is dropped by the dedup set, not delivered a second time.
        mesh.on_received(env, [9u8; 32]).await;
        assert_eq!(
            sub.try_recv().unwrap(),
            None,
            "a duplicate (sender, id) must be deduped, not re-delivered"
        );

        // A genuinely new message (same sender, next id) is delivered normally —
        // dedup keys on the full (sender, id), not just the sender.
        mesh.on_received(cast("post:7", [9u8; 32], 43, b"again"), [9u8; 32])
            .await;
        assert_eq!(sub.recv().await.unwrap(), b"again");
    }
}
