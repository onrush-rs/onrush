//! The primitives every signed-token layer in the framework needs: a constant-time
//! byte comparison, a unix-epoch clock, and the HMAC-SHA256 + URL-safe-base64 pair
//! the session cookie, `onrush-auth`'s tokens, `onrush-live`'s upload tickets and
//! `onrush-mcp`'s access tokens are all built from.
//!
//! These live here — below every crate that signs something — so there is exactly
//! **one** implementation of each to audit rather than a copy per crate that can
//! drift. What deliberately does *not* live here is the **framing**: how a token
//! binds its domain-separation context into the MAC input, what separator (if any)
//! sits between context and payload, and what the token string looks like on the
//! wire. Those differ between the callers today, and every one of those differences
//! changes the bytes the MAC covers — unifying them would silently invalidate every
//! token already in flight. Each crate keeps its own `sign`/`verify` framing and
//! reaches here only for the primitives underneath.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// Length-aware constant-time byte comparison, so comparing a MAC, a token digest or
/// a CSRF token leaks neither the length of the match nor the position of the first
/// differing byte through timing.
///
/// Unequal lengths short-circuit to `false` — the length of a secret is not itself a
/// secret here (every caller compares fixed-width MACs or digests), and folding the
/// length in would mean comparing against a fixed-size buffer for no gain.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Seconds since the unix epoch, saturating to 0 if the clock is somehow before it.
///
/// The single clock reading behind both this and [`now_secs_i64`], so an issue side
/// that stamps `iat` and a verify side that checks `exp` can never disagree about
/// what "now" means because they read the epoch two different ways.
fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Seconds since the unix epoch (saturating to 0 if the clock is before it).
pub fn now_secs() -> u64 {
    epoch_secs()
}

/// [`now_secs`] as an `i64` — the width the token/claims layers store timestamps in
/// (JSON numbers, database columns) and do signed arithmetic on.
pub fn now_secs_i64() -> i64 {
    epoch_secs() as i64
}

/// Raw HMAC-SHA256 of `msg` under `key`.
///
/// The key is accepted at any length: HMAC itself defines the padding/hashing for
/// keys shorter or longer than the block size, so `new_from_slice` cannot fail here.
///
/// This signs exactly the bytes it is given and nothing else — any domain-separation
/// context, separator or length prefix is the caller's framing to build into `msg`
/// (see the [module docs](self) for why that stays per-crate).
pub fn sign_hmac_sha256(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(msg);
    mac.finalize().into_bytes().to_vec()
}

/// Check a hex HMAC-SHA256 tag, as a webhook sender puts it in a header.
///
/// Computes the HMAC of `msg` under `key` and compares it, in constant time, with
/// `signature_hex`. Hex digits can be upper or lower case, and surrounding whitespace is
/// ignored. It returns `false` for a wrong tag, a tag that is not 32 bytes, text that is
/// not hex, and an **empty key**: an unset secret must not verify a tag that anyone can
/// compute. Strip a prefix such as `sha256=` before the call. Pass the **raw** bytes of
/// the body, not a parsed copy.
///
/// The decoding of the hex text can stop early, so its timing can tell the position of a
/// non-hex digit. That text is the caller's own input, not a secret. The comparison of the
/// tag bytes is constant-time (`Mac::verify_slice`).
pub fn verify_hmac_sha256(key: &[u8], msg: &[u8], signature_hex: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    let Some(expected) = hex_decode(signature_hex.trim()) else {
        return false;
    };
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(msg);
    // `verify_slice` refuses a tag of another length and compares in constant time.
    mac.verify_slice(&expected).is_ok()
}

/// Decode hex text (either case). `None` on an odd length or a non-hex digit.
fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    bytes
        .chunks(2)
        .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}

/// URL-safe base64 without padding (RFC 4648 §5) — the alphabet (`A-Za-z0-9-_`) that
/// needs no escaping in a URL path segment, a cookie value, an HTML attribute or an
/// HTTP header value.
pub fn b64_encode(bytes: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Decode what [`b64_encode`] produced. `None` on any malformed input — callers are
/// decoding attacker-supplied token halves, where "invalid" and "forged" are the same
/// outcome.
pub fn b64_decode(s: impl AsRef<[u8]>) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_matches_lengths_and_content() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"", b"a"));
    }

    #[test]
    fn now_secs_and_now_secs_i64_agree() {
        // Both read the same clock the same way, so they can only differ if a second
        // ticks between the two calls.
        let a = now_secs();
        let b = now_secs_i64();
        assert!((b - a as i64).abs() <= 1);
        // Sanity: well past 2020, so a caller's `exp` arithmetic isn't operating on 0.
        assert!(a > 1_600_000_000);
    }

    #[test]
    fn hmac_is_deterministic_and_key_separated() {
        let a = sign_hmac_sha256(b"key", b"message");
        assert_eq!(a.len(), 32);
        assert_eq!(a, sign_hmac_sha256(b"key", b"message"));
        assert_ne!(a, sign_hmac_sha256(b"other-key", b"message"));
        assert_ne!(a, sign_hmac_sha256(b"key", b"other-message"));
        // Any key length is accepted (HMAC pads/hashes as needed).
        assert_eq!(sign_hmac_sha256(b"", b"m").len(), 32);
        assert_eq!(sign_hmac_sha256(&[0u8; 200], b"m").len(), 32);
    }

    #[test]
    fn verify_hmac_accepts_only_the_right_hex_tag() {
        // RFC 4231 §4.3 test case 2.
        let (key, msg) = (
            b"Jefe".as_slice(),
            b"what do ya want for nothing?".as_slice(),
        );
        let tag = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";
        assert!(verify_hmac_sha256(key, msg, tag));
        assert!(verify_hmac_sha256(key, msg, &tag.to_uppercase()));
        assert!(verify_hmac_sha256(key, msg, &format!(" {tag}\n")));
        assert!(!verify_hmac_sha256(key, b"other", tag));
        assert!(!verify_hmac_sha256(b"key", msg, tag));
        assert!(!verify_hmac_sha256(key, msg, &tag[..62]));
        assert!(!verify_hmac_sha256(key, msg, &tag[..63]));
        assert!(!verify_hmac_sha256(key, msg, &format!("{tag}00")));
        assert!(!verify_hmac_sha256(key, msg, "zz"));
        assert!(!verify_hmac_sha256(key, msg, ""));
        assert!(!verify_hmac_sha256(key, msg, &format!("sha256={tag}")));
        // An empty key never verifies, not even its own tag.
        let empty: String = sign_hmac_sha256(b"", msg)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(!verify_hmac_sha256(b"", msg, &empty));
        // Non-ASCII text is not hex, and it does not panic.
        assert!(!verify_hmac_sha256(key, msg, &"é".repeat(32)));
    }

    #[test]
    fn hmac_matches_rfc_4231_test_case_2() {
        // RFC 4231 §4.3: key = "Jefe", data = "what do ya want for nothing?".
        let tag = sign_hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn b64_round_trips_and_is_url_safe() {
        let bytes: Vec<u8> = (0u8..=255).collect();
        let encoded = b64_encode(&bytes);
        assert!(
            encoded
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        );
        assert_eq!(b64_decode(&encoded), Some(bytes));
        assert_eq!(b64_decode("!!!not base64!!!"), None);
    }
}
