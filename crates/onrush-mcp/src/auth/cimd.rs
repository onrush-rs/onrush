//! **Client ID Metadata Documents** (CIMD) —
//! [draft-ietf-oauth-client-id-metadata-document-00](https://datatracker.ietf.org/doc/html/draft-ietf-oauth-client-id-metadata-document-00),
//! the MCP-preferred client-registration mechanism as of 2026-07-28, replacing anonymous
//! [Dynamic Client Registration](super::builtin_as) (RFC 7591) for servers and clients with no
//! prior relationship.
//!
//! A CIMD client's `client_id` *is* an `https://…` URL. That URL resolves to a small JSON
//! document (`client_id`, `client_name`, `redirect_uris`, …) the authorization server fetches
//! the first time it sees the id — no registration round-trip, no server-side state that grows
//! with every anonymous caller. The spec's own comparison: DCR mints a *new* identity per
//! registration and must be told to forget it; CIMD clients self-host their identity and are
//! simply looked up.
//!
//! Fetching is pluggable behind [`CimdResolver`] so the default onrush-mcp build carries no
//! network dependency — the same shape as [`TokenVerifier`](super::TokenVerifier). Wire one in
//! with [`OAuth::cimd_resolver`](super::OAuth::cimd_resolver); a ready-made HTTPS resolver,
//! `HttpsResolver`, ships behind the `oauth-cimd` feature (reqwest + rustls) — not linked above
//! since it doesn't exist in a default build.
//!
//! `validate_document` does the actual spec-mandated validation (client_id/URL match, required
//! fields, size and count bounds) and is deliberately free of I/O, so it's fully unit-tested
//! against literal wire-format JSON without a network — the same split `external.rs` uses between
//! `parse_jwks` (pure) and `http_get` (the same bounded network I/O in tests and production).

use async_trait::async_trait;
use serde::Deserialize;

use super::OAuthClient;
use super::builtin_as::is_valid_redirect_uri;

/// Cap on a fetched document's body size, so a misconfigured or malicious `client_id` host can't
/// exhaust memory ([Client ID Metadata Document §6.2](https://www.ietf.org/archive/id/draft-ietf-oauth-client-id-metadata-document-00.html#section-6.2)
/// discusses resource-exhaustion risk from unbounded fetches).
pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024;

/// Cap on `redirect_uris` in a fetched document (mirrors the DCR registration bound in
/// [`builtin_as`](super::builtin_as)).
const MAX_REDIRECT_URIS: usize = 10;

/// Why a `client_id` URL could not be resolved into a usable client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CimdError {
    /// `client_id` is not an eligible CIMD identifier: not `https`, or has no path component
    /// (draft §2 — the identifier must be a URL that *locates* a document, not a bare origin).
    NotACimdUrl,
    /// The document could not be fetched — the resolver's own description (network error,
    /// non-2xx status, timeout, …).
    FetchFailed(String),
    /// The response was not valid JSON, or exceeded [`MAX_DOCUMENT_BYTES`].
    InvalidDocument(String),
    /// The document parsed, but fails a required MCP/CIMD constraint: `client_id` doesn't match
    /// the URL it was fetched from, a required field is missing, `redirect_uris` is empty or too
    /// large, or a `redirect_uris` entry fails the Communication Security **MUST** (`localhost` or
    /// HTTPS — see `is_valid_redirect_uri`).
    InvalidMetadata(String),
}

impl CimdError {
    /// A human-readable description, for the `invalid_client`/`invalid_client_metadata` error
    /// onrush surfaces at `/authorize`.
    pub fn description(&self) -> String {
        match self {
            CimdError::NotACimdUrl => {
                "client_id is not an https URL with a path component".to_string()
            }
            CimdError::FetchFailed(msg) => format!("could not fetch client metadata: {msg}"),
            CimdError::InvalidDocument(msg) => format!("invalid client metadata document: {msg}"),
            CimdError::InvalidMetadata(msg) => format!("invalid client metadata: {msg}"),
        }
    }
}

/// A fetched Client ID Metadata Document: its raw body, plus a caching hint drawn from the HTTP
/// response (`Cache-Control: max-age=`), when the resolver's transport exposes one.
#[derive(Debug, Clone)]
pub struct Fetched {
    /// The raw JSON body.
    pub body: String,
    /// How long (seconds) the response says it may be cached (`Cache-Control: max-age=N`), if
    /// the resolver's transport parsed one. `None` when absent, unparseable, or the resolver
    /// doesn't surface HTTP headers at all (e.g. a test double) — the caller then falls back to
    /// its own default TTL. A resolver-supplied value is still clamped by the caller: a
    /// compromised or misconfigured document host shouldn't be able to pin a stale document in
    /// cache indefinitely by asserting a very large `max-age`.
    pub max_age: Option<i64>,
}

impl Fetched {
    /// Wrap a body with no caching hint — for resolvers (e.g. test doubles) whose transport
    /// doesn't surface `Cache-Control`.
    pub fn body(body: impl Into<String>) -> Self {
        Fetched {
            body: body.into(),
            max_age: None,
        }
    }
}

/// Fetches a Client ID Metadata Document. Implementations own timeouts and abuse protection (e.g.
/// [SSRF](https://developer.mozilla.org/docs/Web/Security/Attacks/SSRF) guarding against internal
#[cfg_attr(
    feature = "oauth-cimd",
    doc = " hosts; see [`HttpsResolver`]'s doc for what the ready-made resolver does and does not cover) —"
)]
#[cfg_attr(
    not(feature = "oauth-cimd"),
    doc = " hosts; see `HttpsResolver`'s doc for what the ready-made resolver does and does not cover) —"
)]
/// `validate_document` only trusts that the returned bytes came from `url`.
///
/// `url` is always pre-validated by `is_cimd_url` before a resolver sees it: `https`, with a real
/// path component beyond the bare origin.
#[async_trait]
pub trait CimdResolver: Send + Sync {
    /// Fetch the document at `url`.
    async fn fetch(&self, url: &str) -> Result<Fetched, CimdError>;
}

/// The subset of a Client ID Metadata Document onrush reads. Extra fields (`client_uri`,
/// `logo_uri`, `grant_types`, …) are accepted and ignored — onrush's built-in AS only supports
/// the authorization_code (+ optional refresh_token) grant regardless of what a document claims.
#[derive(Debug, Deserialize)]
struct Document {
    client_id: String,
    #[serde(default)]
    client_name: Option<String>,
    #[serde(default)]
    redirect_uris: Vec<String>,
}

/// Whether `client_id` is an eligible CIMD identifier: an `https` URL with a real path component
/// beyond the bare authority (draft §2 — `https://example.com/client.json` qualifies,
/// `https://example.com`, `https://example.com/`, and `https://example.com/?x` do not, since none
/// locates a document beyond the origin), and no embedded userinfo (`user@host`) — a classic way
/// to disguise the real fetch target from a naive parser, and one CIMD's own resolver has no
/// business ever seeing.
pub(crate) fn is_cimd_url(client_id: &str) -> bool {
    let Some(rest) = client_id.strip_prefix("https://") else {
        return false;
    };
    // The authority ends at the first `/` (a bare origin with no `/` at all has nothing to
    // resolve).
    let Some(authority_end) = rest.find('/') else {
        return false;
    };
    if rest[..authority_end].contains('@') {
        return false;
    }
    // Path runs from the `/` up to any `?query` or `#fragment`.
    let after_authority = &rest[authority_end..];
    let path_end = after_authority
        .find(['?', '#'])
        .unwrap_or(after_authority.len());
    // More than just the bare `/` — a real path segment, not the origin's root with a query
    // string tacked on.
    path_end > 1
}

/// Parse and validate a fetched document against the URL it was fetched from, per
/// [draft-ietf-oauth-client-id-metadata-document-00 §2](https://datatracker.ietf.org/doc/html/draft-ietf-oauth-client-id-metadata-document-00#section-2)
/// and the MCP authorization-server requirements: the document's `client_id` **MUST** equal the
/// URL exactly, it **MUST** include `client_id`, `client_name`, `redirect_uris`, and — per the
/// spec's Communication Security section — every entry of `redirect_uris` **MUST** be either
/// `localhost` or use HTTPS, exactly the bar the built-in AS's DCR registration handler holds a
/// registration to via `is_valid_redirect_uri`. A self-hosted document is exactly as untrusted
/// as a DCR registration body, so it doesn't get a laxer check: without this, a document could
/// declare a plaintext-`http` non-loopback redirect and have the authorization code it wins
/// delivered to a remote host in cleartext.
pub(crate) fn validate_document(url: &str, body: &str) -> Result<OAuthClient, CimdError> {
    if body.len() > MAX_DOCUMENT_BYTES {
        return Err(CimdError::InvalidDocument(
            "document exceeds the size limit".to_string(),
        ));
    }
    let doc: Document = serde_json::from_str(body)
        .map_err(|e| CimdError::InvalidDocument(format!("invalid JSON: {e}")))?;
    // MUST match the fetch URL exactly (draft §2, §6.1 — otherwise host A could vouch for
    // client identities on host B).
    if doc.client_id != url {
        return Err(CimdError::InvalidMetadata(
            "the document's client_id does not match the URL it was fetched from".to_string(),
        ));
    }
    let display_name = match doc.client_name {
        Some(name) if !name.is_empty() => name,
        _ => {
            return Err(CimdError::InvalidMetadata(
                "client_name is required".to_string(),
            ));
        }
    };
    if doc.redirect_uris.is_empty() {
        return Err(CimdError::InvalidMetadata(
            "redirect_uris must not be empty".to_string(),
        ));
    }
    if doc.redirect_uris.len() > MAX_REDIRECT_URIS {
        return Err(CimdError::InvalidMetadata(
            "too many redirect_uris".to_string(),
        ));
    }
    // Communication Security MUST: every redirect URI is either `localhost` or HTTPS. A
    // self-asserted document doesn't get a laxer bar than a DCR registration body.
    if let Some(bad) = doc
        .redirect_uris
        .iter()
        .find(|uri| !is_valid_redirect_uri(uri))
    {
        return Err(CimdError::InvalidMetadata(format!(
            "redirect_uris entry `{bad}` must be an absolute https, loopback-http, or \
             private-use-scheme URI"
        )));
    }
    Ok(OAuthClient {
        id: doc.client_id,
        redirect_uris: doc.redirect_uris,
        display_name: Some(display_name),
    })
}

/// Total time budget for a single document fetch (connect + TLS + response), so a slow or
/// stalling `client_id` host can't hang the `/authorize` handler indefinitely.
#[cfg(feature = "oauth-cimd")]
const FETCH_TIMEOUT_SECS: u64 = 10;

/// A ready-made [`CimdResolver`] that fetches over HTTPS (rustls, via `reqwest`) — the same
/// transport `external.rs`'s JWKS discovery uses. Behind the `oauth-cimd` feature so the default
/// build pulls in no network dependency.
///
/// Hardening this resolver applies, following the spec's [CIMD Authorization Server Abuse
/// Protection](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/security-considerations#client-id-metadata-document-security)
/// guidance to consider [SSRF](https://developer.mozilla.org/docs/Web/Security/Attacks/SSRF)
/// risk — a `client_id` is attacker-controlled input reachable from an unauthenticated
/// `/authorize` request:
///
/// - a `FETCH_TIMEOUT_SECS` total request timeout, so a stalling host can't hang the caller;
/// - redirects are **not** followed (`redirect::Policy::none`) — `validate_document` requires
///   the document's `client_id` to equal the *fetched* URL exactly, so a redirect to a different
///   URL could never validate anyway, and following one first is a pure SSRF surface for no
///   payoff;
/// - DNS resolution is filtered to public IP addresses (`is_public_ip`) — a `client_id` host
///   that resolves to a loopback, private, link-local, carrier-grade-NAT (RFC 6598), or
///   multicast address is refused before a connection is ever attempted.
///
/// DNS answers are filtered in the connector's resolver: the connection uses those
/// checked addresses without a second lookup. Literal addresses are checked before
/// dispatch, redirects are disabled, and environment proxies are disabled so a
/// proxy cannot resolve destinations outside this policy. TLS verification remains
/// enabled. Deployment egress filtering provides an additional independent boundary.
#[cfg(feature = "oauth-cimd")]
pub struct HttpsResolver {
    client: reqwest::Client,
}

#[cfg(feature = "oauth-cimd")]
impl HttpsResolver {
    /// Build a resolver with the hardening described on [`HttpsResolver`]'s doc. The client is
    /// built from static, known-good configuration (no user input), so construction cannot fail.
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(FETCH_TIMEOUT_SECS))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .dns_resolver(std::sync::Arc::new(PublicOnlyResolver))
            .build()
            .expect("a reqwest client built from static config never fails to build");
        HttpsResolver { client }
    }
}

#[cfg(feature = "oauth-cimd")]
impl Default for HttpsResolver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "oauth-cimd")]
#[async_trait]
impl CimdResolver for HttpsResolver {
    async fn fetch(&self, url: &str) -> Result<Fetched, CimdError> {
        let parsed = reqwest::Url::parse(url).map_err(|_| CimdError::NotACimdUrl)?;
        if !is_cimd_url(url)
            || parsed.scheme() != "https"
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
        {
            return Err(CimdError::NotACimdUrl);
        }
        // IP literals bypass reqwest's DNS resolver, so check them explicitly.
        let host = parsed.host_str().ok_or(CimdError::NotACimdUrl)?;
        if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
            && !is_public_ip(ip)
        {
            return Err(CimdError::FetchFailed(
                "non-public destination (SSRF guard)".into(),
            ));
        }
        let mut resp = self
            .client
            .get(parsed)
            .send()
            .await
            .map_err(|e| CimdError::FetchFailed(e.to_string()))?
            .error_for_status()
            .map_err(|e| CimdError::FetchFailed(e.to_string()))?;
        let max_age = max_age_from_headers(resp.headers());
        // Stream with a running byte cap, so a host that serves (or stalls while streaming) a
        // multi-gigabyte body is cut off at `MAX_DOCUMENT_BYTES`, not after it's fully buffered —
        // buffering the whole thing first (`.text()`) would let an attacker-controlled host
        // exhaust memory before the size check ever runs.
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| CimdError::FetchFailed(e.to_string()))?
        {
            if body.len() + chunk.len() > MAX_DOCUMENT_BYTES {
                return Err(CimdError::InvalidDocument(
                    "document exceeds the size limit".to_string(),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        let body = String::from_utf8(body)
            .map_err(|e| CimdError::InvalidDocument(format!("invalid UTF-8: {e}")))?;
        Ok(Fetched { body, max_age })
    }
}

/// Parse a `Cache-Control: max-age=N` directive from a response's headers, if present and
/// parseable. Ignores every other directive (`no-store`, `must-revalidate`, …) — `resolve_cimd`
/// only ever widens or narrows a TTL, so a directive this doesn't recognize just falls back to
/// the caller's own default rather than being silently misapplied.
///
/// **Deliberately does not fall back to the legacy `Expires` header** when `Cache-Control` is
/// absent or has no `max-age` — a documented decision, not an oversight. The MCP spec's "SHOULD
/// cache metadata respecting HTTP cache headers" is satisfied by honoring the one, modern,
/// unambiguous directive: every realistic CIMD host is a small JSON endpoint on infrastructure
/// the client controls, and setting `Cache-Control: max-age=N` costs it nothing. `Expires` needs
/// an HTTP-date parser (RFC 7231's IMF-fixdate plus two obsolete formats) this crate has no other
/// reason to depend on, and per [RFC 7234 §5.3](https://www.rfc-editor.org/rfc/rfc7234#section-5.3)
/// a response carrying both has `Cache-Control` win anyway — so honoring `Expires` would only
/// ever change behavior for a host sending `Expires` *alone*, in exchange for a second date
/// format to parse correctly (including its own failure modes: clock skew, non-UTC offsets). If a
/// real CIMD host is found to rely on `Expires` alone, add the fallback then rather than
/// speculatively now.
#[cfg(feature = "oauth-cimd")]
fn max_age_from_headers(headers: &reqwest::header::HeaderMap) -> Option<i64> {
    let value = headers.get(reqwest::header::CACHE_CONTROL)?.to_str().ok()?;
    value.split(',').find_map(|directive| {
        directive
            .trim()
            .strip_prefix("max-age=")
            .and_then(|n| n.parse::<i64>().ok())
    })
}

/// A [`reqwest::dns::Resolve`] that filters resolved addresses to public ones only — the
/// [`HttpsResolver`] SSRF guard described on its doc. Resolves via the standard blocking
/// resolver (`std::net::ToSocketAddrs`, off the async runtime via `spawn_blocking`) rather than
/// pulling in tokio's `net` feature just for this.
#[cfg(feature = "oauth-cimd")]
struct PublicOnlyResolver;

#[cfg(feature = "oauth-cimd")]
impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = tokio::task::spawn_blocking(move || {
                use std::net::ToSocketAddrs;
                (host.as_str(), 0u16).to_socket_addrs()
            })
            .await
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let public: Vec<std::net::SocketAddr> =
                addrs.filter(|a| is_public_ip(a.ip())).collect();
            if public.is_empty() {
                return Err(Box::<dyn std::error::Error + Send + Sync>::from(
                    "no public IP address resolved for this host (SSRF guard)",
                ));
            }
            Ok(Box::new(public.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Whether `ip` is a publicly-routable address — not loopback, private (RFC 1918), link-local,
/// carrier-grade NAT (RFC 6598), unspecified, broadcast, or multicast. The [`HttpsResolver`] SSRF
/// guard: a `client_id` host resolving only to addresses like these is refused before a
/// connection is attempted.
#[cfg(feature = "oauth-cimd")]
fn is_public_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_public_ipv4(v4),
            None => {
                if v6.is_loopback()
                    || v6.is_multicast()
                    || v6.is_unspecified()
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local()
                    // 2001:db8::/32 — reserved for documentation (RFC 3849); never a real route,
                    // but not covered by any of the `Ipv6Addr` classifier methods above.
                    || is_in_v6_prefix(v6, [0x2001, 0x0db8, 0, 0, 0, 0, 0, 0], 32)
                {
                    return false;
                }
                // IPv6 transition mechanisms that embed an IPv4 address in the low bits. Checking
                // only the outer IPv6 form (as the branches above do) misses these: an attacker
                // whose `client_id` host resolves to one of these prefixes can smuggle an internal
                // IPv4 address (e.g. `127.0.0.1`) straight past the `to_ipv4_mapped` fast path
                // above, which only recognizes the `::ffff:0:0/96` mapped form.
                if let Some(embedded) = embedded_ipv4(v6) {
                    return is_public_ipv4(embedded);
                }
                true
            }
        },
    }
}

/// Extract an IPv4 address embedded in an IPv6 transition-mechanism prefix, if `v6` is one:
/// NAT64 (`64:ff9b::/96`, [RFC 6052]) or 6to4 (`2002::/16`, [RFC 3056]) — both route straight
/// through to the embedded IPv4 address, so it must be classified, not the IPv6 wrapper around it.
///
/// [RFC 6052]: https://www.rfc-editor.org/rfc/rfc6052
/// [RFC 3056]: https://www.rfc-editor.org/rfc/rfc3056
#[cfg(feature = "oauth-cimd")]
fn embedded_ipv4(v6: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    let segments = v6.segments();
    // NAT64 well-known prefix `64:ff9b::/96`: the low 32 bits are the embedded IPv4 address.
    if segments[0..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        let o = v6.octets();
        return Some(std::net::Ipv4Addr::new(o[12], o[13], o[14], o[15]));
    }
    // 6to4 `2002::/16`: the embedded IPv4 address is the next 32 bits (`2002:AABB:CCDD::/48`
    // encodes `AA.BB.CC.DD`).
    if segments[0] == 0x2002 {
        return Some(std::net::Ipv4Addr::new(
            (segments[1] >> 8) as u8,
            segments[1] as u8,
            (segments[2] >> 8) as u8,
            segments[2] as u8,
        ));
    }
    None
}

/// Whether `v6` falls within the `prefix_len`-bit prefix named by `prefix` (given as eight
/// 16-bit segments, i.e. the same shape [`Ipv6Addr::segments`](std::net::Ipv6Addr::segments)
/// returns).
#[cfg(feature = "oauth-cimd")]
fn is_in_v6_prefix(v6: std::net::Ipv6Addr, prefix: [u16; 8], prefix_len: u32) -> bool {
    let addr = u128::from(v6);
    let prefix_addr = prefix
        .iter()
        .fold(0u128, |acc, seg| (acc << 16) | u128::from(*seg));
    let mask = !0u128 << (128 - prefix_len);
    (addr & mask) == (prefix_addr & mask)
}

#[cfg(feature = "oauth-cimd")]
fn is_public_ipv4(v4: std::net::Ipv4Addr) -> bool {
    !(v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        || is_shared_address_space(v4))
}

/// RFC 6598 Shared Address Space (`100.64.0.0/10`, used for carrier-grade NAT) — not covered by
/// [`Ipv4Addr::is_private`](std::net::Ipv4Addr::is_private), but no less internal-network-shaped
/// for SSRF purposes than the RFC 1918 ranges that method does cover.
#[cfg(feature = "oauth-cimd")]
fn is_shared_address_space(v4: std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://app.example.com/oauth/client-metadata.json";

    fn doc_json(client_id: &str, name: &str, redirects: &[&str]) -> String {
        let redirects: Vec<String> = redirects.iter().map(|r| format!("\"{r}\"")).collect();
        format!(
            r#"{{ "client_id": "{client_id}", "client_name": "{name}", "redirect_uris": [{}] }}"#,
            redirects.join(", ")
        )
    }

    #[test]
    fn cimd_url_requires_https_and_a_path() {
        assert!(is_cimd_url(URL));
        assert!(is_cimd_url("https://a.example/x"));
        assert!(!is_cimd_url("https://a.example"));
        assert!(!is_cimd_url("https://a.example/"));
        assert!(!is_cimd_url("http://a.example/x"));
        assert!(!is_cimd_url("not-a-url"));
        assert!(!is_cimd_url("dcr_abc123"));
        // A query string on the bare root is still nothing to resolve beyond the origin — only a
        // real path segment counts.
        assert!(!is_cimd_url("https://a.example/?q"));
        // Embedded userinfo could disguise the real fetch target from a naive caller; refused
        // outright rather than handed to a resolver.
        assert!(!is_cimd_url("https://user@a.example/x"));
        assert!(!is_cimd_url("https://user:pass@a.example/x"));
        // A fragment-only suffix past the bare root is the same non-case as a query string.
        assert!(!is_cimd_url("https://a.example/#frag"));
    }

    #[test]
    fn a_well_formed_document_resolves_to_a_client() {
        let body = doc_json(
            URL,
            "Example MCP Client",
            &["http://localhost:3000/callback"],
        );
        let client = validate_document(URL, &body).unwrap();
        assert_eq!(client.id, URL);
        assert_eq!(client.display_name.as_deref(), Some("Example MCP Client"));
        assert_eq!(client.redirect_uris, vec!["http://localhost:3000/callback"]);
    }

    #[test]
    fn a_client_id_mismatched_with_the_fetch_url_is_rejected() {
        // The document vouches for a *different* client_id than the URL it was fetched from —
        // exactly the confused-identity case the exact-match check exists to prevent.
        let body = doc_json(
            "https://attacker.example/client.json",
            "Example",
            &["https://app.example/cb"],
        );
        assert_eq!(
            validate_document(URL, &body).unwrap_err(),
            CimdError::InvalidMetadata(
                "the document's client_id does not match the URL it was fetched from".to_string()
            )
        );
    }

    #[test]
    fn missing_required_fields_are_rejected() {
        assert!(matches!(
            validate_document(
                URL,
                r#"{ "client_id": "https://app.example.com/oauth/client-metadata.json", "redirect_uris": ["https://app.example/cb"] }"#
            ),
            Err(CimdError::InvalidMetadata(_))
        ));
        assert!(matches!(
            validate_document(URL, &doc_json(URL, "Example", &[])),
            Err(CimdError::InvalidMetadata(_))
        ));
    }

    #[test]
    fn malformed_json_is_rejected() {
        assert!(matches!(
            validate_document(URL, "not json"),
            Err(CimdError::InvalidDocument(_))
        ));
    }

    #[test]
    fn an_oversized_document_is_rejected() {
        let huge = "x".repeat(MAX_DOCUMENT_BYTES + 1);
        assert!(matches!(
            validate_document(URL, &huge),
            Err(CimdError::InvalidDocument(_))
        ));
    }

    #[test]
    fn a_plaintext_non_loopback_redirect_uri_is_rejected() {
        // Communication Security MUST: every redirect URI is either `localhost` or HTTPS. A
        // document is exactly as untrusted as a DCR registration body — it must not get a laxer
        // check just because it's self-hosted rather than posted to `/register`.
        let body = doc_json(URL, "Example", &["http://evil.example/cb"]);
        assert!(matches!(
            validate_document(URL, &body),
            Err(CimdError::InvalidMetadata(_))
        ));
        // A dangerous scheme is refused too, not just plaintext http.
        let body = doc_json(URL, "Example", &["javascript:alert(1)"]);
        assert!(matches!(
            validate_document(URL, &body),
            Err(CimdError::InvalidMetadata(_))
        ));
        // Loopback http and any https origin are both still accepted.
        let body = doc_json(
            URL,
            "Example",
            &["http://localhost:3000/cb", "https://app.example/cb"],
        );
        assert!(validate_document(URL, &body).is_ok());
    }

    #[test]
    fn too_many_redirect_uris_is_rejected() {
        let many: Vec<String> = (0..=MAX_REDIRECT_URIS)
            .map(|i| format!("https://app.example/cb{i}"))
            .collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        let body = doc_json(URL, "Example", &refs);
        assert!(matches!(
            validate_document(URL, &body),
            Err(CimdError::InvalidMetadata(_))
        ));
    }
}

/// Tests for the ready-made HTTPS resolver's hardening (the SSRF guard's IP classification and
/// the `Cache-Control` parser) — pure functions, no network, gated behind `oauth-cimd` since
/// they're only compiled there.
#[cfg(all(test, feature = "oauth-cimd"))]
mod https_resolver_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn public_ipv4_addresses_are_public() {
        assert!(is_public_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)))); // example.com
        assert!(is_public_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
    }

    #[test]
    fn internal_ipv4_ranges_are_not_public() {
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)))); // loopback
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))); // RFC 1918
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)))); // RFC 1918
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)))); // RFC 1918
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1)))); // link-local
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)))); // RFC 6598 CGNAT
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)))); // unspecified
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)))); // broadcast
    }

    #[test]
    fn internal_ipv6_addresses_and_ipv4_mapped_internal_addresses_are_not_public() {
        assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::UNSPECIFIED)));
        assert!(!is_public_ip(IpAddr::V6(
            "fc00::1".parse().unwrap() // unique local
        )));
        assert!(!is_public_ip(IpAddr::V6(
            "fe80::1".parse().unwrap() // link-local
        )));
        // ::ffff:127.0.0.1 — an IPv4-mapped loopback address, the classic way to smuggle a
        // blocked IPv4 address past a check that only inspects the outer IPv6 form.
        assert!(!is_public_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse().unwrap()
        )));
        // 64:ff9b::7f00:1 — NAT64 (RFC 6052) embedding 127.0.0.1 in its low 32 bits. A dual-stack
        // deployment behind a NAT64 gateway would otherwise let this reach an internal address the
        // IPv4 classifier already refuses.
        assert!(!is_public_ip(IpAddr::V6(
            "64:ff9b::7f00:1".parse().unwrap()
        )));
        // 2002:0a00:0001:: — 6to4 (RFC 3056) embedding 10.0.0.1 (RFC 1918) in the next 32 bits.
        assert!(!is_public_ip(IpAddr::V6("2002:a00:1::".parse().unwrap())));
        // 2001:db8::1 — the documentation range (RFC 3849); reserved, never a real route.
        assert!(!is_public_ip(IpAddr::V6("2001:db8::1".parse().unwrap())));
    }

    #[test]
    fn public_ipv6_addresses_are_public() {
        assert!(is_public_ip(IpAddr::V6(
            "2001:4860:4860::8888".parse().unwrap()
        )));
        // 64:ff9b::5db8:d818 — NAT64 embedding a public IPv4 address (93.184.216.24); the
        // transition-prefix check must classify the *embedded* address, not blanket-refuse the
        // whole prefix.
        assert!(is_public_ip(IpAddr::V6(
            "64:ff9b::5db8:d818".parse().unwrap()
        )));
        // 2002:5db8:d818:: — 6to4 embedding the same public IPv4 address.
        assert!(is_public_ip(IpAddr::V6(
            "2002:5db8:d818::".parse().unwrap()
        )));
    }

    #[test]
    fn max_age_is_parsed_from_cache_control() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CACHE_CONTROL,
            "max-age=120, must-revalidate".parse().unwrap(),
        );
        assert_eq!(max_age_from_headers(&headers), Some(120));
    }

    #[test]
    fn max_age_is_none_when_absent_or_unparseable() {
        assert_eq!(
            max_age_from_headers(&reqwest::header::HeaderMap::new()),
            None
        );
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::CACHE_CONTROL, "no-store".parse().unwrap());
        assert_eq!(max_age_from_headers(&headers), None);
    }
    #[cfg(feature = "oauth-cimd")]
    #[tokio::test]
    async fn forbidden_literals_and_dns_receive_no_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let resolver = HttpsResolver::new();
        for host in [
            "127.0.0.1",
            "2130706433",
            "localhost",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "169.254.169.254",
        ] {
            assert!(
                resolver
                    .fetch(&format!("https://{host}:{port}/client.json"))
                    .await
                    .is_err()
            );
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }
}
