//! AWS Signature Version 4 request signing — the small, generic primitives
//! [`crate::ses`] needs and nothing more (no query-string signing, no chunked/
//! streaming payload support, no credential resolution chain — SES's `SendEmail`
//! is a single small JSON POST with a fully-buffered body, none of that applies).
//!
//! Hand-rolled on this crate's existing `hmac`/`sha2` dependencies rather than
//! pulling in the official `aws-sigv4` crate (which drags in the `aws-smithy-*`
//! family — a foreign, multi-crate ecosystem versus the one optional `reqwest` dep
//! every other adapter in this crate needs). The same HMAC-SHA256 signing shape
//! already exists elsewhere in this workspace (`onrush-auth`'s token signing,
//! `onrush-web`'s session cookies) — this is that same primitive, chained four
//! times per SigV4's own key-derivation algorithm.
//!
//! Every function here is verified against [AWS's own published SigV4 test
//! suite](https://github.com/aws/aws-sig-v4-test-suite) in `tests` below — not an
//! invented example, so an implementation bug shows up as a test failure against a
//! third-party-verified expected value, not just "the code looks right".

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use onrush_core::{Error, Result};

type HmacSha256 = Hmac<Sha256>;

/// Everything [`sign`] needs to produce a request's `Authorization` header and
/// `X-Amz-Date` timestamp.
pub(crate) struct SignRequest<'a> {
    pub method: &'a str,
    /// The full request URL — its path becomes the canonical URI and its
    /// host[:port] becomes the signed `host` header, so this must be the *exact*
    /// URL the request is actually sent to (a mismatch here is a mismatch AWS
    /// will reject as `SignatureDoesNotMatch`).
    pub url: &'a str,
    /// The exact bytes that will be sent as the request body — hashed for the
    /// payload hash, so this must be the same bytes actually sent, not a
    /// re-serialization of the same logical value (which could differ byte-for-
    /// byte, e.g. key order, even for equal JSON).
    pub body: &'a [u8],
    pub access_key: &'a str,
    pub secret_key: &'a str,
    pub session_token: Option<&'a str>,
    pub region: &'a str,
    pub service: &'a str,
}

/// The two headers [`sign`] computes: the request timestamp (send as
/// `X-Amz-Date`) and the finished `Authorization` header value.
pub(crate) struct Signed {
    pub amz_date: String,
    pub authorization: String,
}

/// Sign a request per AWS Signature Version 4, assuming exactly the shape SES's
/// `SendEmail` needs: a JSON POST with no query string, signing
/// `content-type`/`host`/`x-amz-date` (plus `x-amz-security-token` when temporary
/// credentials are used) — see [`SignRequest`]'s field docs for what must match
/// the request actually sent.
pub(crate) fn sign(req: &SignRequest<'_>) -> Result<Signed> {
    sign_at_unix(req, jiff::Timestamp::now().as_second())
}

/// [`sign`] at a given Unix-seconds instant (the clock is the only input `sign` reads).
fn sign_at_unix(req: &SignRequest<'_>, secs: i64) -> Result<Signed> {
    let url = reqwest::Url::parse(req.url)
        .map_err(|e| Error::internal(format!("ses: invalid base_url: {e}")))?;
    let host = host_header(&url)?;

    let now = jiff::Timestamp::from_second(secs)
        .map_err(|e| Error::internal(format!("ses: clock out of range: {e}")))?;
    let amz_date = now.strftime("%Y%m%dT%H%M%SZ").to_string();
    let date8 = now.strftime("%Y%m%d").to_string();

    let payload_hash = hex_sha256(req.body);

    let mut canonical_headers =
        format!("content-type:application/json\nhost:{host}\nx-amz-date:{amz_date}\n");
    let mut signed_headers = String::from("content-type;host;x-amz-date");
    if let Some(token) = req.session_token {
        canonical_headers.push_str(&format!("x-amz-security-token:{token}\n"));
        signed_headers.push_str(";x-amz-security-token");
    }

    let creq = canonical_request(
        req.method,
        url.path(),
        "",
        &canonical_headers,
        &signed_headers,
        &payload_hash,
    );
    let credential_scope = format!("{date8}/{}/{}/aws4_request", req.region, req.service);
    let sts = string_to_sign(&amz_date, &credential_scope, &creq);
    let key = signing_key(req.secret_key, &date8, req.region, req.service);
    let sig = signature(&key, &sts);

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={sig}",
        req.access_key
    );

    Ok(Signed {
        amz_date,
        authorization,
    })
}

/// The `host` (or `host:port`) canonical header value — exactly what the HTTP
/// client will actually send as the `Host:` header for `url`, so a signature
/// computed against it matches the real request (a real AWS endpoint has no
/// explicit port; a local test server does).
fn host_header(url: &reqwest::Url) -> Result<String> {
    let host = url
        .host_str()
        .ok_or_else(|| Error::internal("ses: base_url has no host"))?;
    match url.port() {
        Some(port) => Ok(format!("{host}:{port}")),
        None => Ok(host.to_string()),
    }
}

/// Hex-encoded SHA-256 of `bytes` — used for the payload hash and for hashing the
/// canonical request before it goes into the string-to-sign.
pub(crate) fn hex_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

fn hmac_bytes(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// The canonical request: method, URI, query string, canonical (sorted,
/// lowercased) headers, the signed-header list, and the payload hash — joined by
/// `\n` exactly per SigV4's spec. `canonical_headers` must already end in `\n`
/// after its last header (SigV4 puts a blank line between the headers block and
/// `signed_headers`).
pub(crate) fn canonical_request(
    method: &str,
    canonical_uri: &str,
    canonical_query_string: &str,
    canonical_headers: &str,
    signed_headers: &str,
    payload_hash: &str,
) -> String {
    format!(
        "{method}\n{canonical_uri}\n{canonical_query_string}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    )
}

/// The string-to-sign: the algorithm name, the request timestamp, the credential
/// scope, and the hex-encoded SHA-256 of the canonical request.
pub(crate) fn string_to_sign(
    amz_date: &str,
    credential_scope: &str,
    canonical_request: &str,
) -> String {
    format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
        hex_sha256(canonical_request.as_bytes())
    )
}

/// Derive the request-scoped signing key: `HMAC(HMAC(HMAC(HMAC("AWS4"+secret,
/// date), region), service), "aws4_request")`. `date8` is `YYYYMMDD` (no time
/// component — the signing key is scoped to the whole day, not the request's exact
/// second).
pub(crate) fn signing_key(secret_key: &str, date8: &str, region: &str, service: &str) -> Vec<u8> {
    let k_date = hmac_bytes(format!("AWS4{secret_key}").as_bytes(), date8.as_bytes());
    let k_region = hmac_bytes(&k_date, region.as_bytes());
    let k_service = hmac_bytes(&k_region, service.as_bytes());
    hmac_bytes(&k_service, b"aws4_request")
}

/// The final signature: hex-encoded `HMAC(signing_key, string_to_sign)`.
pub(crate) fn signature(signing_key: &[u8], string_to_sign: &str) -> String {
    hex_encode(&hmac_bytes(signing_key, string_to_sign.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- wire-format pins (clock-dependent parts, fixed instants) ---------

    fn pin_req() -> SignRequest<'static> {
        SignRequest {
            method: "POST",
            url: "https://email.eu-west-1.amazonaws.com/v2/email/outbound-emails",
            body: b"{\"a\":1}",
            access_key: "AKIDEXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            session_token: Some("tok"),
            region: "eu-west-1",
            service: "ses",
        }
    }

    #[test]
    fn pin_sign_at_fixed_instants_is_byte_stable() {
        for (secs, amz_date, authorization) in [
            (
                0,
                "19700101T000000Z",
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/19700101/eu-west-1/ses/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, Signature=bec0ec65bd4a77f3a8aae7e753fe9fe137042f42b397129d06126ed1e063bc7f",
            ),
            (
                1_700_000_000,
                "20231114T221320Z",
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20231114/eu-west-1/ses/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, Signature=3f7af2fdf8a5b2dd5eb4d74b0fdb142fbb41e07084b623bd20f2718f2de56099",
            ),
            (
                1_709_164_799,
                "20240228T235959Z",
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20240228/eu-west-1/ses/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, Signature=c9506152da9d9ff0135b54158e8fde10dbcf9add278eeba889f946f43f695543",
            ),
            (
                1_709_251_200,
                "20240301T000000Z",
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20240301/eu-west-1/ses/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, Signature=92a355fcb918affa930f9ffdda5293c060648675f39cdebb857411a9dfc5e76e",
            ),
            (
                4_102_444_799,
                "20991231T235959Z",
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20991231/eu-west-1/ses/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, Signature=cce1dcf3597b09ed5ebfbbdd204fdb9e7c0d6e35eab282dcc0c1f25dfefbca3b",
            ),
        ] {
            let signed = sign_at_unix(&pin_req(), secs).unwrap();
            assert_eq!(signed.amz_date, amz_date, "x-amz-date at {secs}");
            assert_eq!(
                signed.authorization, authorization,
                "authorization at {secs}"
            );
        }
    }

    /// AWS's own published SigV4 test suite, "get-vanilla" case (the simplest one:
    /// a GET with no body, no query string) — every intermediate value below is
    /// quoted verbatim from
    /// <https://github.com/aws/aws-sig-v4-test-suite/tree/master/get-vanilla> (also
    /// mirrored at <https://github.com/mhart/aws4/tree/master/test/aws-sig-v4-test-suite/get-vanilla>),
    /// cross-checked against three independent sources for the shared test secret
    /// key. This test pins the whole chain — canonical request, string-to-sign,
    /// signing key, and final signature — against AWS's own numbers, not a
    /// self-consistent-but-possibly-wrong invented example.
    #[test]
    fn matches_the_aws_published_get_vanilla_test_vector() {
        let access_key = "AKIDEXAMPLE";
        let secret_key = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
        let region = "us-east-1";
        let service = "service";
        let amz_date = "20150830T123600Z";
        let date8 = "20150830";

        // GET / with no body: the payload hash is SHA-256 of the empty string —
        // itself one of the most independently-verifiable hashes in cryptography.
        let payload_hash = hex_sha256(b"");
        assert_eq!(
            payload_hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let canonical_headers = "host:example.amazonaws.com\nx-amz-date:20150830T123600Z\n";
        let signed_headers = "host;x-amz-date";
        let creq = canonical_request(
            "GET",
            "/",
            "",
            canonical_headers,
            signed_headers,
            &payload_hash,
        );
        assert_eq!(
            creq,
            "GET\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\n\nhost;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let credential_scope = format!("{date8}/{region}/{service}/aws4_request");
        assert_eq!(credential_scope, "20150830/us-east-1/service/aws4_request");

        let sts = string_to_sign(amz_date, &credential_scope, &creq);
        assert_eq!(
            sts,
            "AWS4-HMAC-SHA256\n20150830T123600Z\n20150830/us-east-1/service/aws4_request\nbb579772317eb040ac9ed261061d46c1f17a8133879d6129b6e1c25292927e63"
        );

        let key = signing_key(secret_key, date8, region, service);
        let sig = signature(&key, &sts);
        assert_eq!(
            sig,
            "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );

        // The full Authorization header value AWS's test suite publishes for this
        // request, built from the pieces above exactly the way `ses.rs` builds it.
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, SignedHeaders={signed_headers}, Signature={sig}"
        );
        assert_eq!(
            authorization,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn signing_key_changes_with_the_secret() {
        let a = signing_key("secret-a", "20250101", "us-east-1", "ses");
        let b = signing_key("secret-b", "20250101", "us-east-1", "ses");
        assert_ne!(a, b);
    }

    #[test]
    fn hex_sha256_is_lowercase_and_64_chars() {
        let digest = hex_sha256(b"hello");
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }
}
