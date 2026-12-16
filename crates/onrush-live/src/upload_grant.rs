//! Signed upload tickets — how a live view's declared upload slot reaches the
//! built-in `POST /live/uploads` endpoint, a plain HTTP handler running in a
//! completely different request/task than the WebSocket connection that
//! declared the slot, with no shared in-memory state between the two.
//!
//! Two hops, two ticket kinds, both HMAC-SHA256 over the app's
//! `secret_key_base` — the same trust primitive `onrush-web`'s session cookie
//! and this crate's own mount-params grants ([`crate::params`]) already use —
//! under **distinct MAC contexts**, so a slot ticket can never be replayed as
//! a completion ticket or vice versa. Both are also bound to the minting
//! session's `Session::csrf_token()`, so obtaining the ticket string alone
//! (a leaked referrer header, a log line) is never enough to use it — the
//! *presenting* request/connection's own session must match too:
//!
//! 1. **Slot ticket** ([`mint_slot`]/[`verify_slot`]) — minted server-side
//!    right after a view's `mount` calls `Socket::allow_upload`, embedding
//!    `(ref, name, config)`. It reaches the browser via a dedicated
//!    [`crate::protocol::Outgoing::UploadSlots`] frame the connection loop
//!    sends right after `mount` returns — **not** rendered into the DOM;
//!    `render()` has no `Socket` to read a per-connection value from in the
//!    first place. The browser presents the ticket back with the file. The
//!    upload route recovers the *exact* config the server granted — a client
//!    can't loosen its own `max_size`/`accept` by tampering with the
//!    request — and enforces it against the file it actually received.
//! 2. **Completion ticket** ([`mint_completion`]/[`verify_completion`]) —
//!    minted by that same route after a successful store, embedding
//!    `(ref, name, entry)`. The client relays it back over the live socket as
//!    [`crate::protocol::Incoming::UploadComplete`]; the connection loop
//!    verifies it before trusting the claimed storage key at all. Without
//!    this second signature, a client could claim any key — including one it
//!    never actually uploaded, or another session's — belonged to its own
//!    upload slot.
//!
//! Both tickets carry a short absolute expiry so a captured/logged ticket
//! doesn't stay usable indefinitely.

use serde::{Deserialize, Serialize};

/// Seconds since the unix epoch. Re-exported at `pub(crate)` so
/// [`crate::upload_budget`] keeps reading the same clock the tickets' `exp` is
/// stamped from; the implementation lives in [`onrush_core::crypto`].
pub(crate) use onrush_core::crypto::now_secs;
use onrush_core::crypto::{b64_decode, b64_encode, constant_time_eq, sign_hmac_sha256};

use crate::socket::{UploadConfig, UploadEntry};

/// How long a slot ticket stays presentable: long enough to pick a file and
/// start the upload after the page/view mounted, short enough that a leaked
/// ticket doesn't stay useful for long.
pub(crate) const SLOT_TTL_SECS: u64 = 600;
/// How long a completion ticket stays presentable: the client relays it back
/// over the socket within one round trip of the upload finishing.
const COMPLETION_TTL_SECS: u64 = 120;

const SLOT_CONTEXT: &[u8] = b"onrush-live.upload-slot.v1";
const COMPLETION_CONTEXT: &[u8] = b"onrush-live.upload-done.v1";

#[derive(Serialize, Deserialize)]
struct SlotPayload {
    r#ref: String,
    name: String,
    max_entries: usize,
    max_size: u64,
    accept: Vec<String>,
    /// The minting session's CSRF token — bound in so this ticket only ever
    /// verifies for the *same* session it was minted for, not merely anyone
    /// who obtains the ticket string. Reused rather than inventing a second
    /// session-bound secret: it's already a stable, per-session value every
    /// session already has (`Session::csrf_token`), the same value the join
    /// frame itself is authenticated with.
    session: String,
    exp: u64,
    /// Random per mint, so no two minted tickets are ever byte-identical —
    /// two mints for the same slot, session and second would otherwise
    /// produce the same token, and the upload route's per-ticket entry budget
    /// ([`crate::upload_budget`]) tracks tickets by exactly that. A re-mint
    /// has to be a *new* grant, not a copy of the old one carrying its spent
    /// budget. Defaulted on decode so tickets minted before this field
    /// existed still verify.
    #[serde(default)]
    nonce: String,
}

#[derive(Serialize, Deserialize)]
struct CompletionPayload {
    r#ref: String,
    name: String,
    entry_ref: String,
    filename: String,
    content_type: String,
    size: u64,
    key: String,
    /// Same session binding as `SlotPayload::session` — without it, a
    /// completion ticket (a bearer credential once minted) could be replayed
    /// by relaying it to a *different* session's connection that happens to
    /// share the same client-generated `ref` and slot name.
    session: String,
    exp: u64,
}

/// Sign `payload_json` under `secret`, scoped to `context` — two different
/// contexts never produce an interchangeable signature even over identical
/// bytes, which is what keeps a slot ticket from verifying as a completion
/// ticket.
fn sign(secret: &str, context: &[u8], payload_json: &[u8]) -> String {
    let payload_b64 = b64_encode(payload_json);
    let mac_b64 = mac(secret, context, &payload_b64);
    format!("{payload_b64}.{mac_b64}")
}

/// The MAC half of a ticket: base64url HMAC-SHA256 over `context`, a NUL separator,
/// and the already-base64url payload.
///
/// The framing — specifically that NUL byte between context and payload — is this
/// module's own and stays here rather than moving into [`onrush_core::crypto`]: the
/// other signed-token layers in the framework each frame their MAC input differently
/// (a `:`-terminated context string, a length prefix), and every one of those
/// differences changes the bytes signed. Only the primitives underneath are shared.
fn mac(secret: &str, context: &[u8], payload_b64: &str) -> String {
    let mut input = Vec::with_capacity(context.len() + 1 + payload_b64.len());
    input.extend_from_slice(context);
    input.push(b'\0');
    input.extend_from_slice(payload_b64.as_bytes());
    b64_encode(sign_hmac_sha256(secret.as_bytes(), &input))
}

/// Verify `token` under `secret`/`context` (constant-time) and decode its
/// payload — `None` on any failure: malformed shape, bad base64/JSON, or a
/// signature that doesn't match (wrong secret, wrong context, or tampered
/// payload — all indistinguishable to the caller, as they must be).
fn verify<T: for<'de> Deserialize<'de>>(secret: &str, context: &[u8], token: &str) -> Option<T> {
    let (payload_b64, mac_b64) = token.split_once('.')?;
    let expected = mac(secret, context, payload_b64);
    if !constant_time_eq(expected.as_bytes(), mac_b64.as_bytes()) {
        return None;
    }
    let json = b64_decode(payload_b64)?;
    serde_json::from_slice(&json).ok()
}

/// Mint a slot ticket binding `config` to this exact `(ref, name)` **and**
/// `session_csrf` (the minting session's `Session::csrf_token()`) — see the
/// [module docs](self) for the round trip this feeds.
pub(crate) fn mint_slot(
    secret: &str,
    r#ref: &str,
    name: &str,
    config: &UploadConfig,
    session_csrf: &str,
) -> String {
    let payload = SlotPayload {
        r#ref: r#ref.to_string(),
        name: name.to_string(),
        max_entries: config.max_entries,
        max_size: config.max_size,
        accept: config.accept.clone(),
        session: session_csrf.to_string(),
        exp: now_secs().saturating_add(SLOT_TTL_SECS),
        nonce: nonce(),
    };
    let json = serde_json::to_vec(&payload).expect("upload slot payload is serializable");
    sign(secret, SLOT_CONTEXT, &json)
}

/// 16 random bytes, base64url-encoded — see [`SlotPayload::nonce`].
fn nonce() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    b64_encode(bytes)
}

/// Verify a slot ticket against `session_csrf` (the *verifying* request's own
/// `Session::csrf_token()`) — `None` if the signature doesn't check out, the
/// ticket has expired, or it wasn't minted for this exact session, so
/// obtaining the ticket string alone (without also holding the matching
/// session cookie) is never enough to use it. Returns the `(ref, name,
/// config)` the server originally granted on success.
pub(crate) fn verify_slot(
    secret: &str,
    token: &str,
    session_csrf: &str,
) -> Option<(String, String, UploadConfig)> {
    let payload: SlotPayload = verify(secret, SLOT_CONTEXT, token)?;
    if now_secs() >= payload.exp {
        return None;
    }
    if !constant_time_eq(payload.session.as_bytes(), session_csrf.as_bytes()) {
        return None;
    }
    Some((
        payload.r#ref,
        payload.name,
        UploadConfig {
            max_entries: payload.max_entries,
            max_size: payload.max_size,
            accept: payload.accept,
        },
    ))
}

/// Mint a completion ticket for a just-stored file, bound to `session_csrf`
/// the same way [`mint_slot`] is — see the [module docs](self) for the round
/// trip this feeds.
#[allow(clippy::too_many_arguments)]
pub(crate) fn mint_completion(
    secret: &str,
    r#ref: &str,
    name: &str,
    entry_ref: &str,
    filename: &str,
    content_type: &str,
    size: u64,
    key: &str,
    session_csrf: &str,
) -> String {
    let payload = CompletionPayload {
        r#ref: r#ref.to_string(),
        name: name.to_string(),
        entry_ref: entry_ref.to_string(),
        filename: filename.to_string(),
        content_type: content_type.to_string(),
        size,
        key: key.to_string(),
        session: session_csrf.to_string(),
        exp: now_secs().saturating_add(COMPLETION_TTL_SECS),
    };
    let json = serde_json::to_vec(&payload).expect("upload completion payload is serializable");
    sign(secret, COMPLETION_CONTEXT, &json)
}

/// Verify a completion ticket against `session_csrf` — `None` if the
/// signature doesn't check out, the ticket has expired, or `session_csrf`
/// doesn't match the session it was minted for. Without this check, a
/// completion ticket obtained by one session could be relayed on a
/// *different* session's connection that happens to share the same
/// client-generated `ref` and slot name (both are attacker-influenced) and
/// get recorded as if it belonged there. Returns `(ref, name, entry)` on
/// success.
pub(crate) fn verify_completion(
    secret: &str,
    token: &str,
    session_csrf: &str,
) -> Option<(String, String, UploadEntry)> {
    let payload: CompletionPayload = verify(secret, COMPLETION_CONTEXT, token)?;
    if now_secs() >= payload.exp {
        return None;
    }
    if !constant_time_eq(payload.session.as_bytes(), session_csrf.as_bytes()) {
        return None;
    }
    Some((
        payload.r#ref,
        payload.name,
        UploadEntry {
            entry_ref: payload.entry_ref,
            filename: payload.filename,
            content_type: payload.content_type,
            size: payload.size,
            key: payload.key,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "test-secret-key-base-0000000000000000000000";
    const SESSION: &str = "session-csrf-token-abc123";

    fn config() -> UploadConfig {
        UploadConfig {
            max_entries: 3,
            max_size: 1024,
            accept: vec!["image/*".to_string()],
        }
    }

    /// Pins the exact bytes the MAC covers — `context`, the NUL separator, then the
    /// base64url payload — computed independently (Python's `hmac`, base64url-unpadded).
    /// The round-trip tests below can't catch a framing change: sign and verify would
    /// move together while every ticket already in a browser silently stopped verifying.
    #[test]
    fn mac_framing_is_pinned_to_a_known_vector() {
        assert_eq!(
            mac(SECRET, SLOT_CONTEXT, "PAYLOAD"),
            "xYT4X0Ml4_22WMxFvmmyGaDCxSNzEiKgnh2ZXFDzHOM"
        );
    }

    #[test]
    fn slot_ticket_round_trips() {
        let token = mint_slot(SECRET, "r1", "avatar", &config(), SESSION);
        let (r#ref, name, cfg) = verify_slot(SECRET, &token, SESSION).expect("valid ticket");
        assert_eq!(r#ref, "r1");
        assert_eq!(name, "avatar");
        assert_eq!(cfg.max_entries, 3);
        assert_eq!(cfg.max_size, 1024);
        assert_eq!(cfg.accept, vec!["image/*".to_string()]);
    }

    #[test]
    fn two_mints_for_the_same_slot_are_distinct_tickets() {
        // Re-minting a slot's ticket (after `Socket::clear_uploads` consumed
        // its entries) has to hand out a *new* grant. Same ref, name, config,
        // session and second — only the nonce differs, and it must.
        let first = mint_slot(SECRET, "r1", "avatar", &config(), SESSION);
        let second = mint_slot(SECRET, "r1", "avatar", &config(), SESSION);
        assert_ne!(first, second);
        assert!(verify_slot(SECRET, &first, SESSION).is_some());
        assert!(verify_slot(SECRET, &second, SESSION).is_some());
    }

    #[test]
    fn slot_ticket_rejects_wrong_secret() {
        let token = mint_slot(SECRET, "r1", "avatar", &config(), SESSION);
        assert!(
            verify_slot(
                "a-different-secret-of-the-right-length!!!!",
                &token,
                SESSION
            )
            .is_none()
        );
    }

    #[test]
    fn slot_ticket_rejects_a_different_session() {
        // The whole point of the session binding: possessing the ticket string
        // alone must not be enough without also presenting the session it was
        // minted for.
        let token = mint_slot(SECRET, "r1", "avatar", &config(), SESSION);
        assert!(verify_slot(SECRET, &token, "someone-elses-session").is_none());
        // The right session still verifies.
        assert!(verify_slot(SECRET, &token, SESSION).is_some());
    }

    #[test]
    fn slot_ticket_rejects_tampered_payload() {
        let token = mint_slot(SECRET, "r1", "avatar", &config(), SESSION);
        let (payload_b64, mac_b64) = token.split_once('.').unwrap();
        // Flip the ref by re-encoding a different payload but keeping the
        // original signature — a byte-level edit, not a legitimate re-mint.
        let forged_payload = SlotPayload {
            r#ref: "r2".to_string(), // attacker wants a DIFFERENT view's ref
            name: "avatar".to_string(),
            max_entries: 3,
            max_size: 1024,
            accept: vec!["image/*".to_string()],
            session: SESSION.to_string(),
            exp: now_secs() + SLOT_TTL_SECS,
            nonce: String::new(),
        };
        let forged_b64 = b64_encode(serde_json::to_vec(&forged_payload).unwrap());
        assert_ne!(forged_b64, payload_b64);
        let forged_token = format!("{forged_b64}.{mac_b64}");
        assert!(verify_slot(SECRET, &forged_token, SESSION).is_none());
    }

    #[test]
    fn slot_ticket_rejects_expired() {
        let payload = SlotPayload {
            r#ref: "r1".to_string(),
            name: "avatar".to_string(),
            max_entries: 1,
            max_size: 1024,
            accept: vec![],
            session: SESSION.to_string(),
            exp: now_secs().saturating_sub(1), // already expired
            nonce: String::new(),
        };
        let json = serde_json::to_vec(&payload).unwrap();
        let token = sign(SECRET, SLOT_CONTEXT, &json);
        assert!(verify_slot(SECRET, &token, SESSION).is_none());
    }

    #[test]
    fn slot_and_completion_tickets_are_not_interchangeable() {
        let slot = mint_slot(SECRET, "r1", "avatar", &config(), SESSION);
        // A slot ticket must never verify as a completion ticket, even though
        // both are just `payload.mac` strings under the same secret.
        assert!(verify_completion(SECRET, &slot, SESSION).is_none());

        let completion = mint_completion(
            SECRET,
            "r1",
            "avatar",
            "e1",
            "cat.png",
            "image/png",
            42,
            "k1",
            SESSION,
        );
        assert!(verify_slot(SECRET, &completion, SESSION).is_none());
    }

    #[test]
    fn completion_ticket_round_trips() {
        let token = mint_completion(
            SECRET,
            "r1",
            "avatar",
            "e1",
            "cat.png",
            "image/png",
            12345,
            "live-uploads/r1/avatar/e1-cat.png",
            SESSION,
        );
        let (r#ref, name, entry) =
            verify_completion(SECRET, &token, SESSION).expect("valid ticket");
        assert_eq!(r#ref, "r1");
        assert_eq!(name, "avatar");
        assert_eq!(entry.entry_ref, "e1");
        assert_eq!(entry.filename, "cat.png");
        assert_eq!(entry.content_type, "image/png");
        assert_eq!(entry.size, 12345);
        assert_eq!(entry.key, "live-uploads/r1/avatar/e1-cat.png");
    }

    #[test]
    fn completion_ticket_rejects_a_different_session() {
        // The scenario the binding specifically closes: a completion ticket
        // legitimately earned by one session relayed on a DIFFERENT session's
        // connection that happens to share the same ref/name (both
        // client-influenced) must not verify there.
        let token = mint_completion(
            SECRET,
            "r1",
            "avatar",
            "e1",
            "cat.png",
            "image/png",
            42,
            "k1",
            SESSION,
        );
        assert!(verify_completion(SECRET, &token, "a-different-victims-session").is_none());
        assert!(verify_completion(SECRET, &token, SESSION).is_some());
    }

    #[test]
    fn completion_ticket_rejects_expired() {
        let payload = CompletionPayload {
            r#ref: "r1".to_string(),
            name: "avatar".to_string(),
            entry_ref: "e1".to_string(),
            filename: "cat.png".to_string(),
            content_type: "image/png".to_string(),
            size: 1,
            key: "k1".to_string(),
            session: SESSION.to_string(),
            exp: now_secs().saturating_sub(1),
        };
        let json = serde_json::to_vec(&payload).unwrap();
        let token = sign(SECRET, COMPLETION_CONTEXT, &json);
        assert!(verify_completion(SECRET, &token, SESSION).is_none());
    }

    #[test]
    fn malformed_tokens_are_rejected_not_panicking() {
        assert!(verify_slot(SECRET, "", SESSION).is_none());
        assert!(verify_slot(SECRET, "not-a-token", SESSION).is_none());
        assert!(verify_slot(SECRET, "abc.def", SESSION).is_none());
        assert!(verify_completion(SECRET, "", SESSION).is_none());
    }
}
