//! Tamper-proof per-instance mount params.
//!
//! [`live_container`](crate::live_container) renders the params JSON into the
//! `data-rush-params` attribute, and the client echoes that string back in its
//! `join` frame. The string itself is plainly readable — the question is whether
//! the *server* rendered it for this session, or the client minted/edited it.
//!
//! The answer rides the same trust path as the CSRF token: at render time we
//! store a digest of `(view, params)` — a **grant** — in the session, and the
//! session lives in a cookie HMAC-signed with the app's `secret_key_base`
//! (`onrush-web`'s machinery). At join time the WebSocket upgrade verifies that
//! cookie, so the grants it carries are exactly what the server wrote; a join
//! whose params digest isn't among them is refused. A client can therefore
//! *present* params the server rendered for it, but cannot forge `post_id: 7`
//! when it was only ever handed `post_id: 42`.
//!
//! # Signed params (preferred)
//!
//! Session grants have a weakness: they live in the cookie the socket's upgrade
//! request carried, so a mount rendered *after* the socket opened (an htmx swap, a
//! second tab racing the cookie) is invisible to that connection, and the 32-grant
//! cap evicts old mounts. When the render pipeline has the app secret
//! ([`Session::sign_domain`]), `live_container` therefore also emits
//! `data-rush-params-sig`: an HMAC over `(view, params, session CSRF token)`. The
//! join frame echoes it and `verify_sig` checks it statelessly, in constant time,
//! against the connection's own CSRF token — no session write, no cap, no race. The
//! session grant remains a fallback for sessions without a signing secret and for
//! pages rendered before this existed.
//!
//! # The locale
//!
//! `conn.live` also renders `data-rush-locale`, the language tag of the request. The
//! signature and the grant cover it with the params (`covered`), so a join that edits or
//! swaps the tag is refused like edited params.
//!
//! Grants are capped (newest-first) so the cookie can't grow without bound; see
//! `MAX_GRANTS`. A view mounted more than `MAX_GRANTS` pages ago may need its
//! page reloaded before its socket can rejoin — the same freshness contract a
//! CSRF token has.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use onrush_web::Session;
use sha2::{Digest, Sha256};

/// Whether `tag` is a plausible language tag: ASCII letters, digits, `-` and `_`, at most 35
/// bytes. It goes in an attribute and in a synthetic query, so nothing else may pass.
pub(crate) fn valid_locale_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 35
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The text that the signature or grant covers: the params JSON, then (when present) the
/// locale tag after a NUL. A NUL cannot occur in JSON text or in a valid tag, so the two
/// cannot shift into one another. Without a locale it is the params JSON as it was.
pub(crate) fn covered(params_json: &str, locale: Option<&str>) -> String {
    match locale {
        Some(tag) => format!("{params_json}\0{tag}"),
        None => params_json.to_string(),
    }
}

/// The session key the grants are stored under (space-separated digests, newest first).
const PARAMS_SESSION_KEY: &str = "_rush_live_params";

/// Maximum number of distinct `(view, params)` grants remembered per session.
/// Each costs ~23 bytes of cookie; 32 keeps the worst case under ~750 bytes while
/// covering far more live mounts than fit on a screenful of pages.
const MAX_GRANTS: usize = 32;

/// Digest of a `(view, params_json)` pair: SHA-256 over `view \0 params`, truncated
/// to 128 bits and base64url-encoded. The digest is *not* a secret (the secret is the
/// session cookie's HMAC); it only needs collision resistance, which 128 bits of
/// SHA-256 provides comfortably.
fn digest(view: &str, params_json: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(view.as_bytes());
    hasher.update([0u8]); // unambiguous separator: view names can't contain NUL
    hasher.update(params_json.as_bytes());
    let out = hasher.finalize();
    URL_SAFE_NO_PAD.encode(&out[..16])
}

/// Record in `session` that this server rendered `params_json` for `view`, so a
/// later join presenting the same pair verifies. Newest grants are kept first;
/// the list is capped at [`MAX_GRANTS`].
pub(crate) fn grant(session: &Session, view: &str, params_json: &str) {
    let d = digest(view, params_json);
    let current = session.get(PARAMS_SESSION_KEY).unwrap_or_default();
    if current.split(' ').next() == Some(d.as_str()) {
        return; // already the freshest grant; don't dirty the session for nothing
    }
    let mut grants: Vec<&str> = vec![d.as_str()];
    grants.extend(current.split(' ').filter(|g| !g.is_empty() && *g != d));
    grants.truncate(MAX_GRANTS);
    session.put(PARAMS_SESSION_KEY, grants.join(" "));
}

/// MAC domain for the stateless params signature.
const SIG_DOMAIN: &str = "onrush-live.params.v1";

fn sig_payload(view: &str, params_json: &str, session_csrf: &str) -> String {
    // NUL can't appear in a registered view name or a CSRF token, so the three
    // fields can't be shifted into one another.
    format!("{view}\0{params_json}\0{session_csrf}")
}

/// The stateless signature for `(view, params_json)` bound to `session`'s CSRF
/// token, or `None` when the session has no signing secret (outside a pipeline).
pub(crate) fn sign(session: &Session, view: &str, params_json: &str) -> Option<String> {
    let csrf = session.csrf_token();
    session.sign_domain(SIG_DOMAIN, &sig_payload(view, params_json, &csrf))
}

/// Verify a [`sign`]ature against any of `secrets` (current first, so a rotated
/// secret keeps working) and the connection's `session_csrf`, in constant time.
pub(crate) fn verify_sig(
    secrets: &[String],
    view: &str,
    params_json: &str,
    session_csrf: &str,
    sig: &str,
) -> bool {
    let payload = sig_payload(view, params_json, session_csrf);
    secrets.iter().fold(false, |ok, s| {
        onrush_web::session::verify_domain(s, SIG_DOMAIN, &payload, sig) | ok
    })
}

/// Whether `session` holds a grant for exactly this `(view, params_json)` pair.
pub(crate) fn verify(session: &Session, view: &str, params_json: &str) -> bool {
    let d = digest(view, params_json);
    session
        .get(PARAMS_SESSION_KEY)
        .is_some_and(|grants| grants.split(' ').any(|g| g == d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn granted_params_verify() {
        let session = Session::empty();
        grant(&session, "reactions", r#"{"post_id":42}"#);
        assert!(verify(&session, "reactions", r#"{"post_id":42}"#));
    }

    #[test]
    fn tampered_params_are_refused() {
        let session = Session::empty();
        grant(&session, "reactions", r#"{"post_id":42}"#);
        // A different value, a different view, or any byte-level edit all fail.
        assert!(!verify(&session, "reactions", r#"{"post_id":7}"#));
        assert!(!verify(&session, "chat", r#"{"post_id":42}"#));
        assert!(!verify(&session, "reactions", r#"{"post_id":42} "#));
    }

    #[test]
    fn ungranted_session_refuses_everything() {
        let session = Session::empty();
        assert!(!verify(&session, "reactions", r#"{"post_id":42}"#));
    }

    #[test]
    fn grants_survive_the_signed_cookie_round_trip() {
        // The grant must reach the WebSocket upgrade the same way the CSRF token
        // does: through the HMAC-signed session cookie.
        const SECRET: &str = "test-secret-key-base-0000000000000000000000";
        let session = Session::empty();
        grant(&session, "reactions", r#"{"post_id":42}"#);
        let restored = Session::verify(&session.sign(SECRET), SECRET);
        assert!(verify(&restored, "reactions", r#"{"post_id":42}"#));
        assert!(!verify(&restored, "reactions", r#"{"post_id":43}"#));
    }

    #[test]
    fn grants_are_capped_newest_first() {
        let session = Session::empty();
        for i in 0..(MAX_GRANTS + 5) {
            grant(&session, "v", &format!(r#"{{"i":{i}}}"#));
        }
        // The newest grants still verify…
        assert!(verify(
            &session,
            "v",
            &format!(r#"{{"i":{}}}"#, MAX_GRANTS + 4)
        ));
        // …the oldest were evicted.
        assert!(!verify(&session, "v", r#"{"i":0}"#));
        let stored = session.get(PARAMS_SESSION_KEY).unwrap();
        assert_eq!(stored.split(' ').count(), MAX_GRANTS);
    }

    const SECRETS: [&str; 1] = ["test-secret-key-base-0000000000000000000000"];

    fn secrets() -> Vec<String> {
        SECRETS.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn signature_binds_view_params_and_csrf() {
        let session = Session::empty();
        session.set_signing_secret(SECRETS[0]);
        let csrf = session.csrf_token();
        let sig = sign(&session, "reactions", r#"{"post_id":42}"#).expect("signed");
        let ok = |v: &str, p: &str, c: &str, s: &str| verify_sig(&secrets(), v, p, c, s);
        assert!(ok("reactions", r#"{"post_id":42}"#, &csrf, &sig));
        assert!(!ok("reactions", r#"{"post_id":7}"#, &csrf, &sig));
        assert!(!ok("chat", r#"{"post_id":42}"#, &csrf, &sig));
        assert!(!ok("reactions", r#"{"post_id":42}"#, "other-session", &sig));
        assert!(!ok("reactions", r#"{"post_id":42}"#, &csrf, "forged"));
        assert!(!verify_sig(
            &["another-secret-key-base-111111111111111111".to_string()],
            "reactions",
            r#"{"post_id":42}"#,
            &csrf,
            &sig
        ));
    }

    #[test]
    fn unsecreted_session_cannot_sign() {
        assert!(sign(&Session::empty(), "v", "{}").is_none());
    }

    #[test]
    fn regranting_is_idempotent() {
        let session = Session::empty();
        grant(&session, "v", r#"{"a":1}"#);
        grant(&session, "v", r#"{"b":2}"#);
        grant(&session, "v", r#"{"a":1}"#); // re-render of an older page: moves to front
        let stored = session.get(PARAMS_SESSION_KEY).unwrap();
        assert_eq!(stored.split(' ').count(), 2);
        assert!(verify(&session, "v", r#"{"a":1}"#));
        assert!(verify(&session, "v", r#"{"b":2}"#));
    }
}
