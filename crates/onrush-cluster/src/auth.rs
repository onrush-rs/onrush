//! Cluster-secret handshake + gossip topic derivation.
//!
//! Every node in a cluster shares one out-of-band secret (the "cluster cookie").
//! That secret does double duty:
//!
//! - **Mutual admission control on the mesh.** iroh's QUIC already authenticates
//!   *who* the peer is (its `EndpointId`), but not *whether* it belongs in our
//!   cluster. On each new connection both sides prove the secret to each other:
//!   the accepter challenges the dialer with a fresh random nonce, the dialer
//!   answers with `response_tag` *and* challenges the accepter back with its own
//!   nonce, which the accepter answers in turn. Each side `verify_tag`s the other
//!   and drops the connection on a mismatch before any envelope is exchanged — so
//!   the *dialer* refuses an accepter that can't prove the secret just as the
//!   accepter refuses a dialer that can't, closing the gap where a node holding
//!   only the (public, on-the-wire) gossip topic id could inject messages into a
//!   peer that dialed it. The whole exchange is bounded by [`HANDSHAKE_TIMEOUT`].
//! - **Swarm partitioning on gossip.** `topic_id_for_secret` hashes the secret
//!   into the `TopicId` every node subscribes to, so two clusters configured with
//!   different secrets never discover one another even on the same relays.
//!
//! ## What a handshake tag commits to
//!
//! A tag is *not* a bare `HMAC(secret, nonce)`. Such a MAC proves the same thing
//! in both directions, which makes an honest node an oracle: an attacker holding
//! only the public topic id, with two endpoints it gets the victim to dial, can
//! let the victim MAC a nonce of the attacker's choosing on one connection and
//! reflect that value back as the proof it owes on the other — completing the
//! handshake and being adopted as a mesh peer without ever knowing the secret.
//!
//! So every tag MACs a full transcript: [`HANDSHAKE_DOMAIN`], a [`Role`] byte, the
//! connection's two QUIC-authenticated ids ([`Peers`]), and *both* nonces. The role
//! byte means a dialer's proof can never stand in for an accepter's (or vice
//! versa); the ids and nonces pin a tag to one specific connection between one
//! specific pair, so nothing elicited elsewhere verifies here.
//!
//! Both uses of the secret are domain-separated from each other too (a prefixed
//! HMAC transcript for the handshake, a tagged SHA-256 for the topic) so the topic
//! id can never be mistaken for a valid handshake tag.

use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// Length of both the challenge nonce and the HMAC response tag, in bytes.
///
/// HMAC-SHA256 produces 32 bytes, and the nonce is sized to match so the two
/// halves of the handshake read/write fixed, equal-length frames with no length
/// prefix needed.
const HANDSHAKE_LEN: usize = 32;

/// Wall-clock budget for completing the handshake on a fresh connection.
///
/// QUIC tells us *who* a peer is but not *whether* it holds the secret; the
/// handshake decides that. A peer that completes the QUIC connection but then
/// stalls — never sending its tag — would otherwise pin the accept (or dial) task
/// and its connection forever (a slowloris). Bounding the exchange means a stalled
/// peer is dropped instead. Generous enough that real RTTs never trip it.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Domain-separation prefix mixed into every handshake tag.
///
/// Keeps a handshake tag distinct from any other MAC or digest this secret keys
/// (today the gossip topic derivation), and versions the construction: bumping the
/// suffix changes every tag at once.
const HANDSHAKE_DOMAIN: &[u8] = b"onrush-cluster-handshake-v1";

/// Which side of the handshake a tag proves the secret for.
///
/// The two roles MAC *different* transcripts, so the proof a dialer owes and the
/// proof an accepter owes are never the same bytes. Without that separation an
/// honest node answering a challenge is an oracle an attacker can reflect: it
/// would hand back exactly the tag it later demands.
#[derive(Clone, Copy, Debug)]
pub enum Role {
    /// The side that accepted the connection and challenges first.
    Accepter,
    /// The side that dialed and answers the accepter's challenge.
    Dialer,
}

impl Role {
    /// This role's byte in the MAC transcript — fixed width, so the transcript
    /// stays unambiguous.
    fn transcript_byte(self) -> u8 {
        match self {
            Role::Accepter => 0x01,
            Role::Dialer => 0x02,
        }
    }
}

/// The QUIC-authenticated identities of the two ends of one connection.
///
/// iroh's TLS binds each `EndpointId` to the key that owns it, so both sides agree
/// on this pair and neither can claim to be someone else. Mixing it into the MAC
/// pins a tag to one connection between one specific pair: a tag captured — or
/// elicited from an honest node — on any other connection never verifies here.
#[derive(Clone, Copy, Debug)]
pub struct Peers {
    /// Raw id bytes of the side that accepted the connection.
    pub accepter: [u8; 32],
    /// Raw id bytes of the side that dialed it.
    pub dialer: [u8; 32],
}

/// Draw a fresh random 32-byte challenge nonce.
///
/// A new nonce per connection is what makes a captured response tag worthless on
/// any other connection: the tag commits to *this* connection's nonces, so a
/// replayed tag never matches a different challenge.
pub fn random_nonce() -> [u8; HANDSHAKE_LEN] {
    use rand::Rng;
    let mut nonce = [0u8; HANDSHAKE_LEN];
    rand::rng().fill_bytes(&mut nonce);
    nonce
}

/// Constant-error helper: a tag that does not verify means the peer proved the
/// wrong secret (or none), which we surface as `PermissionDenied`.
fn wrong_secret() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "cluster handshake failed: peer has the wrong secret",
    )
}

/// Run the *accepting* side of the mutual cluster-secret handshake.
///
/// The accepter speaks first (iroh requires the bi-stream opener to write before
/// the peer can read). It:
/// 1. writes a fresh challenge nonce `A`;
/// 2. reads the dialer's response tag **and** the dialer's own challenge nonce `B`;
/// 3. [`verify_tag`]s the dialer's tag in the [`Dialer`](Role::Dialer) role — a
///    mismatch (wrong secret, or a tag from some other connection) returns `Err`;
/// 4. writes its own tag in the [`Accepter`](Role::Accepter) role, proving the
///    secret back to the dialer.
///
/// Both tags commit to `peers` and to *both* nonces, so the exchange authenticates
/// this connection specifically; see the module docs for why the roles must MAC
/// different transcripts. `peers.accepter` is our own id here and `peers.dialer` is
/// the remote's, exactly as the dialer sees them.
///
/// Returns `Ok(())` only once the dialer has proved the secret; the dialer
/// independently verifies step 4. Any I/O failure or tag mismatch is an `Err`, on
/// which the caller drops the connection before a single envelope is exchanged.
///
/// The write and read halves are taken separately so this maps directly onto an
/// iroh bidirectional stream's `(SendStream, RecvStream)` pair; over a
/// [`tokio::io::duplex`] pipe the two ends stand in for those halves, making the
/// exchange unit-testable without a live endpoint.
pub async fn challenge<W, R>(
    w: &mut W,
    r: &mut R,
    secret: &[u8],
    peers: &Peers,
) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // (1) Challenge the dialer.
    let nonce_a = random_nonce();
    w.write_all(&nonce_a).await?;
    w.flush().await?;
    // (2) Read the dialer's response tag and its counter-challenge nonce. Both
    // arrive before anything is verified, so the dialer's tag can be checked
    // against the complete transcript (both nonces included).
    let mut tag_a = [0u8; HANDSHAKE_LEN];
    r.read_exact(&mut tag_a).await?;
    let mut nonce_b = [0u8; HANDSHAKE_LEN];
    r.read_exact(&mut nonce_b).await?;
    // (3) The dialer must hold the secret.
    if !verify_tag(secret, Role::Dialer, peers, &nonce_a, &nonce_b, &tag_a) {
        return Err(wrong_secret());
    }
    // (4) Prove the secret back, in our own role so this tag can never serve as
    // the dialer's proof on any connection.
    let tag_b = response_tag(secret, Role::Accepter, peers, &nonce_a, &nonce_b);
    w.write_all(&tag_b).await?;
    w.flush().await?;
    Ok(())
}

/// Run the *dialing* side of the mutual cluster-secret handshake.
///
/// The mirror of [`challenge`]. The dialer:
/// 1. reads the accepter's challenge nonce `A`;
/// 2. draws its own fresh challenge nonce `B`, then writes its response tag (in
///    the [`Dialer`](Role::Dialer) role, over both nonces) **and** `B`;
/// 3. reads the accepter's tag and [`verify_tag`]s it in the
///    [`Accepter`](Role::Accepter) role — a mismatch (the accepter does not hold
///    the secret, or echoed a tag from elsewhere) returns `Err`.
///
/// Answering in step 2 happens *before* the peer has proved anything, which is
/// precisely why the tag must commit to the role and to `peers`: otherwise the
/// answer would be a reusable proof an attacker could reflect onto another
/// connection. Here `peers.dialer` is our own id and `peers.accepter` is the id we
/// dialed — QUIC guarantees the remote really holds it.
///
/// Returns `Ok(())` only once the accepter has proved the secret too, so a dialer
/// never adopts a connection to a peer that merely knew the (public) gossip topic
/// id. Halves are split for the same reason as [`challenge`].
pub async fn respond<W, R>(
    w: &mut W,
    r: &mut R,
    secret: &[u8],
    peers: &Peers,
) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // (1) Read the accepter's challenge.
    let mut nonce_a = [0u8; HANDSHAKE_LEN];
    r.read_exact(&mut nonce_a).await?;
    // (2) Answer it and counter-challenge with our own nonce.
    let nonce_b = random_nonce();
    let tag_a = response_tag(secret, Role::Dialer, peers, &nonce_a, &nonce_b);
    w.write_all(&tag_a).await?;
    w.write_all(&nonce_b).await?;
    w.flush().await?;
    // (3) The accepter must hold the secret too.
    let mut tag_b = [0u8; HANDSHAKE_LEN];
    r.read_exact(&mut tag_b).await?;
    if !verify_tag(secret, Role::Accepter, peers, &nonce_a, &nonce_b, &tag_b) {
        return Err(wrong_secret());
    }
    Ok(())
}

/// The keyed MAC state over one handshake transcript.
///
/// Shared by [`response_tag`] and [`verify_tag`] so the two can never drift apart:
/// whatever a tag commits to, verification demands. Every field after the domain
/// prefix is fixed-width (1 + 32 + 32 + 32 + 32 bytes), so no two different
/// transcripts can serialize to the same byte string.
fn transcript_mac(
    secret: &[u8],
    role: Role,
    peers: &Peers,
    nonce_a: &[u8; 32],
    nonce_b: &[u8; 32],
) -> HmacSha256 {
    let mut mac = HmacSha256::new_from_slice(secret).expect("hmac accepts any key length");
    mac.update(HANDSHAKE_DOMAIN);
    mac.update(&[role.transcript_byte()]);
    mac.update(&peers.accepter);
    mac.update(&peers.dialer);
    mac.update(nonce_a);
    mac.update(nonce_b);
    mac
}

/// Compute the HMAC-SHA256 tag proving knowledge of `secret` for one side of one
/// connection.
///
/// The tag commits to the whole handshake transcript — domain prefix, `role`, both
/// endpoint ids, and both nonces — so only a holder of the secret can produce it
/// *and* it is worthless anywhere else: not in the other role, not between another
/// pair of endpoints, not against another pair of nonces.
pub fn response_tag(
    secret: &[u8],
    role: Role,
    peers: &Peers,
    nonce_a: &[u8; 32],
    nonce_b: &[u8; 32],
) -> [u8; 32] {
    transcript_mac(secret, role, peers, nonce_a, nonce_b)
        .finalize()
        .into_bytes()
        .into()
}

/// Constant-time verification of a handshake tag.
///
/// `verify_slice` compares in constant time, so a wrong secret leaks nothing
/// about the expected tag via timing. Returns `true` only when `tag` is exactly
/// what `response_tag` would produce for this role, endpoint pair, and nonces.
pub fn verify_tag(
    secret: &[u8],
    role: Role,
    peers: &Peers,
    nonce_a: &[u8; 32],
    nonce_b: &[u8; 32],
    tag: &[u8; 32],
) -> bool {
    transcript_mac(secret, role, peers, nonce_a, nonce_b)
        .verify_slice(tag)
        .is_ok()
}

/// Derive the gossip topic bytes from the cluster secret, so only same-secret
/// nodes share a swarm. Returned as raw bytes; the caller wraps in `TopicId`.
///
/// The `onrush-cluster-topic-v1` domain-separation prefix both versions the
/// derivation (so a future scheme can coexist) and ensures the digest can never
/// collide with an HMAC handshake tag computed over a 32-byte nonce.
pub fn topic_id_for_secret(secret: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"onrush-cluster-topic-v1");
    h.update(secret);
    h.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The endpoint pair a tag is bound to, for the tag-level tests.
    fn peers() -> Peers {
        Peers {
            accepter: [7u8; 32],
            dialer: [9u8; 32],
        }
    }

    #[test]
    fn correct_secret_verifies_and_wrong_one_does_not() {
        let (nonce_a, nonce_b) = ([42u8; 32], [43u8; 32]);
        let p = peers();
        let tag = response_tag(b"cluster-cookie", Role::Dialer, &p, &nonce_a, &nonce_b);
        assert!(verify_tag(
            b"cluster-cookie",
            Role::Dialer,
            &p,
            &nonce_a,
            &nonce_b,
            &tag
        ));
        assert!(!verify_tag(
            b"wrong-cookie",
            Role::Dialer,
            &p,
            &nonce_a,
            &nonce_b,
            &tag
        ));
    }

    /// Role separation: the proof a dialer owes and the proof an accepter owes are
    /// different bytes, so neither can ever stand in for the other. A regression
    /// that dropped the role from the transcript would make these tags equal — and
    /// turn every honest node into an oracle for its peer's proof.
    #[test]
    fn a_dialers_tag_is_never_a_valid_accepter_tag() {
        let secret = b"cluster-cookie";
        let (nonce_a, nonce_b) = ([1u8; 32], [2u8; 32]);
        let p = peers();
        let dialer = response_tag(secret, Role::Dialer, &p, &nonce_a, &nonce_b);
        let accepter = response_tag(secret, Role::Accepter, &p, &nonce_a, &nonce_b);
        assert_ne!(dialer, accepter);
        assert!(!verify_tag(
            secret,
            Role::Accepter,
            &p,
            &nonce_a,
            &nonce_b,
            &dialer
        ));
        assert!(!verify_tag(
            secret,
            Role::Dialer,
            &p,
            &nonce_a,
            &nonce_b,
            &accepter
        ));
    }

    /// A tag is valid for exactly one connection: change either endpoint id or
    /// either nonce and it no longer verifies.
    #[test]
    fn a_tag_is_bound_to_one_connection() {
        let secret = b"cluster-cookie";
        let (nonce_a, nonce_b) = ([1u8; 32], [2u8; 32]);
        let p = peers();
        let tag = response_tag(secret, Role::Dialer, &p, &nonce_a, &nonce_b);

        let other_accepter = Peers {
            accepter: [8u8; 32],
            ..p
        };
        assert!(!verify_tag(
            secret,
            Role::Dialer,
            &other_accepter,
            &nonce_a,
            &nonce_b,
            &tag
        ));
        let other_dialer = Peers {
            dialer: [8u8; 32],
            ..p
        };
        assert!(!verify_tag(
            secret,
            Role::Dialer,
            &other_dialer,
            &nonce_a,
            &nonce_b,
            &tag
        ));
        // Swapping the two ids must not verify either — the pair is ordered.
        let swapped = Peers {
            accepter: p.dialer,
            dialer: p.accepter,
        };
        assert!(!verify_tag(
            secret,
            Role::Dialer,
            &swapped,
            &nonce_a,
            &nonce_b,
            &tag
        ));
        assert!(!verify_tag(
            secret,
            Role::Dialer,
            &p,
            &[3u8; 32],
            &nonce_b,
            &tag
        ));
        assert!(!verify_tag(
            secret,
            Role::Dialer,
            &p,
            &nonce_a,
            &[3u8; 32],
            &tag
        ));
    }

    #[test]
    fn topic_id_is_deterministic_per_secret() {
        let a = topic_id_for_secret(b"cluster-cookie");
        let b = topic_id_for_secret(b"cluster-cookie");
        let c = topic_id_for_secret(b"other");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn nonces_are_not_constant() {
        // A handshake that reused one nonce would let a captured tag replay
        // forever, so two draws must (overwhelmingly) differ.
        assert_ne!(random_nonce(), random_nonce());
    }

    #[tokio::test]
    async fn matching_secret_handshake_succeeds_over_a_pipe() {
        let (accept_io, dial_io) = tokio::io::duplex(256);
        let challenger = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(accept_io);
            challenge(&mut w, &mut r, b"cluster-cookie", &peers()).await
        });
        let responder = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(dial_io);
            respond(&mut w, &mut r, b"cluster-cookie", &peers()).await
        });
        challenger
            .await
            .unwrap()
            .expect("challenger accepts a valid tag");
        responder.await.unwrap().expect("responder writes its tag");
    }

    #[tokio::test]
    async fn wrong_secret_handshake_is_rejected() {
        let (accept_io, dial_io) = tokio::io::duplex(256);
        let challenger = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(accept_io);
            challenge(&mut w, &mut r, b"cluster-cookie", &peers()).await
        });
        let responder = tokio::spawn(async move {
            // The responder still completes its side; it just proves the wrong
            // secret, so the challenger must refuse it.
            let (mut r, mut w) = tokio::io::split(dial_io);
            respond(&mut w, &mut r, b"wrong-cookie", &peers()).await
        });
        let verdict = challenger.await.unwrap();
        let _ = responder.await.unwrap();
        assert!(verdict.is_err(), "challenger must reject a bad tag");
    }

    #[tokio::test]
    async fn dialer_rejects_an_accepter_with_the_wrong_secret() {
        // The mutual half: even if the dialer holds the right secret, it must
        // refuse an accepter that cannot prove the secret back — otherwise a node
        // holding only the public gossip topic id could be dialed and trusted.
        let (accept_io, dial_io) = tokio::io::duplex(256);
        let challenger = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(accept_io);
            challenge(&mut w, &mut r, b"wrong-cookie", &peers()).await
        });
        let responder = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(dial_io);
            respond(&mut w, &mut r, b"cluster-cookie", &peers()).await
        });
        // The accepter also rejects (the dialer's tag is over a different secret),
        // but the property under test is that the *dialer* refuses too.
        let _ = challenger.await.unwrap();
        let verdict = responder.await.unwrap();
        assert!(
            verdict.is_err(),
            "dialer must reject an accepter that can't prove the secret"
        );
    }

    /// Two ends of one connection must agree on `peers`: if the accepter names a
    /// different pair than the dialer does (as an attacker relaying between two
    /// honest nodes would), neither side's tag verifies for the other.
    #[tokio::test]
    async fn the_two_sides_must_agree_on_the_endpoint_pair() {
        let (accept_io, dial_io) = tokio::io::duplex(256);
        let challenger = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(accept_io);
            challenge(&mut w, &mut r, b"cluster-cookie", &peers()).await
        });
        let responder = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(dial_io);
            let elsewhere = Peers {
                accepter: [7u8; 32],
                dialer: [11u8; 32],
            };
            respond(&mut w, &mut r, b"cluster-cookie", &elsewhere).await
        });
        assert!(
            challenger.await.unwrap().is_err(),
            "a tag bound to a different endpoint pair must not be accepted"
        );
        let _ = responder.await.unwrap();
    }

    /// The reflection attack the role + identity binding exists to stop.
    ///
    /// The attacker holds no secret at all — only two endpoints (`m1`, `m2`) the
    /// victim dials. Playing accepter on the `m1` connection it collects the
    /// victim's counter-challenge `nonce_b`, then challenges the victim on the `m2`
    /// connection with that very nonce. The victim answers before verifying
    /// anything, so with a role-agnostic `HMAC(secret, nonce)` it would hand back
    /// exactly the tag it is about to demand on the first connection, and the
    /// echoed value would complete the handshake. With the tag committing to a role
    /// and to this connection's endpoint pair, the reflected value is meaningless.
    #[tokio::test]
    async fn a_tag_elicited_on_another_connection_cannot_be_reflected() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let secret = b"cluster-cookie";
        let victim = [1u8; 32];
        let (m1, m2) = ([2u8; 32], [3u8; 32]);

        // The victim dials both attacker endpoints, so it runs the dialer role.
        let (mut attacker1, victim1) = tokio::io::duplex(256);
        let (mut attacker2, victim2) = tokio::io::duplex(256);
        let dial1 = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(victim1);
            let peers = Peers {
                accepter: m1,
                dialer: victim,
            };
            respond(&mut w, &mut r, secret, &peers).await
        });
        let dial2 = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(victim2);
            let peers = Peers {
                accepter: m2,
                dialer: victim,
            };
            respond(&mut w, &mut r, secret, &peers).await
        });

        // Connection 1: challenge the victim, take its tag and counter-challenge.
        attacker1.write_all(&[5u8; 32]).await.unwrap();
        let mut tag_a1 = [0u8; 32];
        attacker1.read_exact(&mut tag_a1).await.unwrap();
        let mut nonce_b1 = [0u8; 32];
        attacker1.read_exact(&mut nonce_b1).await.unwrap();

        // Connection 2, the oracle: challenge with the victim's own nonce_b1 and
        // read back whatever it MACs over it.
        attacker2.write_all(&nonce_b1).await.unwrap();
        let mut oracle_tag = [0u8; 32];
        attacker2.read_exact(&mut oracle_tag).await.unwrap();

        // Reflect that value as the proof owed on connection 1.
        attacker1.write_all(&oracle_tag).await.unwrap();
        assert!(
            dial1.await.unwrap().is_err(),
            "a tag the victim produced on another connection must not authenticate this one"
        );

        // Let the second victim task finish rather than leaving it parked.
        drop(attacker2);
        let _ = dial2.await.unwrap();
    }
}
