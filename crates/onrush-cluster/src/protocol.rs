//! The custom QUIC sub-protocol that carries cluster pub/sub traffic.
//!
//! Membership is handled by gossip; *messages* travel over a direct mesh of
//! iroh QUIC connections speaking this ALPN. The wire framing is deliberately
//! trivial: one length-prefixed [`Envelope`] per unidirectional stream. A fresh
//! uni stream per message keeps framing self-delimiting and lets QUIC's
//! per-stream flow control double as back-pressure, with no shared parser state
//! to corrupt if a peer misbehaves.
//!
//! The accept side ([`ClusterProtocol`]) reads each envelope and hands it to
//! [`Mesh::on_received`](crate::mesh::Mesh::on_received), which delivers it to
//! local subscribers (via `broadcast_local`, so the pub/sub forwarder does not
//! re-emit it) *and* relays it onward to the node's other neighbours — with
//! `(sender, id)` dedup so the broadcast reaches nodes beyond the immediate
//! neighbour set without looping.
//!
//! ## Admission control
//!
//! iroh's QUIC layer authenticates *who* a peer is, but not *whether* it belongs
//! in this cluster. Before any envelope flows, the accept side challenges the
//! dialer with the cluster-secret handshake ([`auth::challenge`](crate::auth::challenge)):
//! the accepter opens a bidirectional stream and writes a fresh nonce, the dialer
//! answers with an HMAC tag bound to its role and to this connection's endpoint
//! pair, and a mismatch (or a peer with no secret) ends `accept` with an error so
//! the connection is dropped before the envelope loop ever starts. The accepter is
//! the side that *opens* this stream — satisfying iroh's rule that the opener of a
//! bi stream must write first.

use std::sync::Arc;

use crate::envelope::Envelope;
use crate::mesh::Mesh;

/// Maximum encoded envelope size, including room for a full channels message.
pub const MAX_FRAME_BYTES: usize = 512 * 1024;

/// ALPN for the onrush cluster message protocol. Versioned for wire changes.
pub const CLUSTER_ALPN: &[u8] = b"onrush/cluster/1";

/// Write one length-prefixed envelope to a send stream.
///
/// The frame is a big-endian `u32` length followed by the postcard-encoded
/// body. Generic over [`tokio::io::AsyncWrite`] so it works both over an iroh
/// [`SendStream`](iroh::endpoint::SendStream) and over an in-memory pipe in tests.
pub async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(
    w: &mut W,
    env: &Envelope,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let body = env.encode();
    if body.len() > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    w.write_u32(body.len() as u32).await?;
    w.write_all(&body).await?;
    Ok(())
}

/// Read one length-prefixed envelope from a recv stream.
///
/// Mirrors [`write_frame`]. The declared length is capped before allocating so a
/// hostile or corrupt peer cannot induce a giant allocation with a single
/// `u32`; an over-cap frame is rejected as [`std::io::ErrorKind::InvalidData`].
pub async fn read_frame<R: tokio::io::AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Envelope> {
    use tokio::io::AsyncReadExt;
    let len = r.read_u32().await? as usize;
    // Apply the same bound as the writer before allocating.
    if len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Envelope::decode(&buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// The accept side of the cluster ALPN: turns inbound QUIC connections into
/// local deliveries.
///
/// Registered on the router with [`RouterBuilder::accept`](iroh::protocol::RouterBuilder::accept)
/// under [`CLUSTER_ALPN`]. Holds a `PubSub` handle (cheap to clone), the shared
/// cluster secret, and a [`Mesh`] handle, so the same instance can challenge
/// every inbound connection, deliver its envelopes, *and* adopt the connection
/// into the mesh. Each authenticated peer opens one unidirectional stream per
/// message; [`accept`](ClusterProtocol::accept) first runs the cluster-secret
/// handshake, then registers the connection with the mesh (so broadcasts
/// originating here can flow back over it), then loops over those streams,
/// frame-decodes, and delivers locally.
#[derive(Clone)]
pub struct ClusterProtocol {
    /// The shared cluster secret used to challenge every inbound connection.
    /// `Arc`-wrapped so cloning the handler for each connection is cheap and the
    /// secret bytes are never copied.
    pub secret: Arc<Vec<u8>>,
    /// The mesh, so an authenticated inbound connection can be registered for
    /// *outbound* sends — making the accept side a full mesh participant rather
    /// than a receive-only endpoint. Without this, a broadcast originating on a
    /// node that only ever accepts (the higher [`EndpointId`], per
    /// [`should_dial`](crate::mesh::should_dial)) would never reach its peer.
    pub mesh: Mesh,
}

// `PubSub` carries an opaque registry that does not implement `Debug`, but the
// `ProtocolHandler` trait bound requires it. A hand-rolled impl keeps the
// requirement satisfied without forcing `Debug` onto the pubsub hub.
impl std::fmt::Debug for ClusterProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterProtocol").finish_non_exhaustive()
    }
}

impl iroh::protocol::ProtocolHandler for ClusterProtocol {
    /// Challenge the dialer, adopt the connection, then drain framed envelopes
    /// until the peer goes away.
    ///
    /// First runs the cluster-secret handshake: we open a bidirectional stream
    /// and [`auth::challenge`](crate::auth::challenge) the dialer over it. A
    /// failed handshake (wrong secret, or I/O error) returns `Err`, which drops
    /// the connection before any envelope is read — so an intruder never reaches
    /// the delivery loop.
    ///
    /// Once authenticated, the connection is [`registered`](Mesh::register_inbound)
    /// with the mesh keyed by the dialer's [`remote_id`](iroh::endpoint::Connection::remote_id),
    /// so a broadcast that *originates* on this node can be sent back to the
    /// dialer over the same connection. Then each message arrives on its own uni
    /// stream, so the loop is `accept_uni` → [`read_frame`] →
    /// [`Mesh::on_received`](crate::mesh::Mesh::on_received) (deliver locally +
    /// relay onward, deduped). A failed `accept_uni` means the peer closed the
    /// connection (or it errored) and ends the loop; a single malformed frame is
    /// dropped without tearing the connection down, matching pub/sub's lenient
    /// best-effort delivery.
    async fn accept(
        &self,
        conn: iroh::endpoint::Connection,
    ) -> Result<(), iroh::protocol::AcceptError> {
        // Open the handshake stream and challenge the dialer. The accepter opens
        // (and writes first) so iroh's "opener writes before the peer can accept"
        // rule is satisfied; `challenge` writes the nonce immediately. The whole
        // exchange is time-bounded so a peer that completes QUIC but then stalls,
        // never answering, cannot pin this task and its connection (a slowloris).
        //
        // Both sides' tags are bound to this connection's ordered id pair (we
        // accepted, the remote dialed), which QUIC has already authenticated, so
        // neither tag can be replayed onto any other connection.
        let peer = conn.remote_id();
        let peers = crate::auth::Peers {
            accepter: self.mesh.local_id(),
            dialer: *peer.as_bytes(),
        };
        tokio::time::timeout(crate::auth::HANDSHAKE_TIMEOUT, async {
            let (mut send, mut recv) = conn
                .open_bi()
                .await
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::BrokenPipe, e))?;
            crate::auth::challenge(&mut send, &mut recv, &self.secret, &peers).await
        })
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "cluster handshake timed out")
        })??;

        // The peer proved the secret; adopt its connection so this (accept-only)
        // side can also broadcast back over it. The remote id keys the mesh table
        // the same way the dialer keys its outbound entry.
        self.mesh.register_inbound(peer, conn.clone()).await;

        let peer_bytes = *peer.as_bytes();
        loop {
            let mut recv = match conn.accept_uni().await {
                Ok(s) => s,
                Err(_) => break, // peer closed or connection errored
            };
            // One envelope per stream keeps framing trivial and back-pressure clean.
            match read_frame(&mut recv).await {
                Ok(env) => self.mesh.on_received(env, peer_bytes).await,
                Err(error) => tracing::warn!(%error, "cluster frame rejected"),
            }
        }
        self.mesh.unregister_inbound(peer, &conn).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::{MessageId, MessageKind};

    #[tokio::test]
    async fn oversized_frame_is_rejected_before_any_write() {
        let env = Envelope {
            kind: MessageKind::Cast,
            id: MessageId(1),
            reply_to: None,
            sender: [0; 32],
            topic: "t".into(),
            payload: vec![0; MAX_FRAME_BYTES],
        };
        let mut output = Vec::new();
        assert_eq!(
            write_frame(&mut output, &env).await.unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn frame_round_trips_over_a_pipe() {
        let env = Envelope {
            kind: MessageKind::Cast,
            id: MessageId(1),
            reply_to: None,
            sender: [0u8; 32],
            topic: "t".into(),
            payload: b"p".to_vec(),
        };
        let (mut client, mut server) = tokio::io::duplex(1024);
        write_frame(&mut client, &env).await.unwrap();
        let got = read_frame(&mut server).await.unwrap();
        assert_eq!(got, env);
    }
}
