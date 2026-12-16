//! Explicit Host policy for privileged development endpoints. Forwarded headers never
//! add trust. Configure remote development with `app.manage(DevHosts::default().allow("dev.example")?)`.

use crate::AppState;
use axum::extract::FromRequestParts;
use axum::http::{HeaderMap, StatusCode, Uri, request::Parts, uri::Authority};
use axum::response::{IntoResponse, Response};
use std::net::IpAddr;

/// Additional hostnames allowed to reach development tooling. Loopback hosts are
/// always accepted; remote hosts must be named explicitly (without a scheme or port).
#[derive(Clone, Debug, Default)]
pub struct DevHosts {
    allowed: Vec<String>,
}

impl DevHosts {
    /// Add one hostname or IP address. This does not disable origin or CSRF checks.
    pub fn allow(mut self, host: &str) -> onrush_core::Result<Self> {
        let normalized = normalize_authority(host)
            .ok_or_else(|| onrush_core::Error::internal("invalid development host"))?;
        self.allowed.push(normalized);
        Ok(self)
    }

    /// Validate a unique Host header, and any absolute-form URI authority independently.
    pub fn permits(&self, headers: &HeaderMap, uri: &Uri) -> bool {
        let mut hosts = headers.get_all(axum::http::header::HOST).iter();
        let Some(host) = hosts
            .next()
            .and_then(|h| h.to_str().ok())
            .and_then(normalize_authority)
        else {
            return false;
        };
        if hosts.next().is_some() || !self.permits_host(&host) {
            return false;
        }
        if let Some(authority) = uri.authority() {
            // Both forms must identify the same authority, including port.
            let raw = headers
                .get(axum::http::header::HOST)
                .and_then(|h| h.to_str().ok());
            if !raw.is_some_and(|h| h.eq_ignore_ascii_case(authority.as_str())) {
                return false;
            }
        }
        true
    }

    /// Validate an Origin independently against allowed hosts. When present it
    /// must name the same authority as Host; missing Origin is valid for local
    /// non-browser/same-origin GET clients. This does not replace CSRF.
    pub fn permits_origin(&self, headers: &HeaderMap) -> bool {
        let mut origins = headers.get_all(axum::http::header::ORIGIN).iter();
        let Some(origin) = origins.next() else {
            return true;
        };
        if origins.next().is_some() {
            return false;
        }
        let Some(uri) = origin
            .to_str()
            .ok()
            .and_then(|value| value.parse::<Uri>().ok())
        else {
            return false;
        };
        if !matches!(uri.scheme_str(), Some("http" | "https"))
            || uri.path() != "/"
            || uri.query().is_some()
        {
            return false;
        }
        let Some(authority) = uri.authority() else {
            return false;
        };
        let Some(host) = normalize_authority(authority.as_str()) else {
            return false;
        };
        self.permits_host(&host)
            && headers
                .get(axum::http::header::HOST)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|value| value.eq_ignore_ascii_case(authority.as_str()))
    }

    fn permits_host(&self, host: &str) -> bool {
        host == "localhost"
            || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
            || self.allowed.iter().any(|allowed| allowed == host)
    }
}

fn normalize_authority(value: &str) -> Option<String> {
    if value.is_empty()
        || value.contains(['@', '/', ',', '?', '#'])
        || value.chars().any(char::is_whitespace)
    {
        return None;
    }
    let suffix = if value.starts_with('[') {
        let end = value.find(']')?;
        value[1..end].parse::<std::net::Ipv6Addr>().ok()?;
        &value[end + 1..]
    } else {
        if value.matches(':').count() > 1 {
            return None;
        }
        value.find(':').map(|index| &value[index..]).unwrap_or("")
    };
    if !suffix.is_empty() {
        suffix.strip_prefix(':')?.parse::<u16>().ok()?;
    }
    let authority: Authority = value.parse().ok()?;
    if authority.port().is_some() && authority.port_u16().is_none() {
        return None;
    }
    // Reject an empty or unparseable port rather than letting it look like a hostname.
    if value.ends_with(':') {
        return None;
    }
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() { None } else { Some(host) }
}

/// The body of a refused development request. It says what to change and holds no secret.
const REFUSAL: &str = "Forbidden: this development tool answers only requests with a loopback \
Host header (localhost, 127.0.0.1 or [::1]) or a host that the app allows. Send `Host: localhost`, \
or allow the host with `app.manage(DevHosts::default().allow(\"name\")?)`. A test that uses \
onrush-test's TestClient sends `Host: localhost` already.\n";

/// A `403` with a short plain-text reason (never an empty body).
#[derive(Debug, Clone, Copy)]
pub struct DevHostRefusal;

impl IntoResponse for DevHostRefusal {
    fn into_response(self) -> Response {
        refusal()
    }
}

fn refusal() -> Response {
    (
        StatusCode::FORBIDDEN,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        REFUSAL,
    )
        .into_response()
}

/// Check the Host policy now, whatever the environment is. Gate a tool that is also open in
/// the test environment (the admin) with this. A refusal is a `403` with an explanatory body.
pub fn enforce_host(parts: &Parts, state: &AppState) -> Result<(), DevHostRefusal> {
    if state
        .get::<DevHosts>()
        .cloned()
        .unwrap_or_default()
        .permits(&parts.headers, &parts.uri)
    {
        Ok(())
    } else {
        Err(DevHostRefusal)
    }
}

/// Route-layer extractor enforcing the shared development-host policy.
pub struct AllowedDevHost;
impl FromRequestParts<AppState> for AllowedDevHost {
    type Rejection = Response;
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if !state.is_dev() {
            return Ok(Self);
        }
        enforce_host(parts, state)
            .map(|()| Self)
            .map_err(IntoResponse::into_response)
    }
}

/// Admission for development pages, including their ordinary HTML forms.
/// Unsafe requests must carry a same-authority Origin; missing provenance fails closed.
pub struct AllowedDevRequest;
impl FromRequestParts<AppState> for AllowedDevRequest {
    type Rejection = Response;
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if !state.is_dev() {
            return Err(StatusCode::NOT_FOUND.into_response());
        }
        let policy = state.get::<DevHosts>().cloned().unwrap_or_default();
        let safe = matches!(
            parts.method,
            axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
        );
        let scheme_ok = parts
            .headers
            .get("origin")
            .and_then(|v| v.to_str().ok())
            .map(|origin| {
                origin.split_once("://").map(|(scheme, _)| scheme)
                    == state.host().split_once("://").map(|(scheme, _)| scheme)
            })
            .unwrap_or(safe);
        if policy.permits(&parts.headers, &parts.uri)
            && policy.permits_origin(&parts.headers)
            && (safe || parts.headers.contains_key("origin"))
            && scheme_ok
        {
            Ok(Self)
        } else {
            Err(refusal())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_independent_authority_and_ambiguity() {
        let policy = DevHosts::default().allow("dev.example").unwrap();
        for host in [
            "localhost",
            "LOCALHOST.:4321",
            "127.0.0.2:80",
            "[::1]:4321",
            "dev.example:123",
        ] {
            let mut h = HeaderMap::new();
            h.insert("host", host.parse().unwrap());
            assert!(policy.permits(&h, &"/".parse().unwrap()), "{host}");
        }
        for host in [
            "attacker.invalid:4321",
            "localhost:bad",
            "localhost:",
            "localhost:65536",
            "localhost@evil",
            "0.0.0.0",
            "localhost,evil",
        ] {
            let mut h = HeaderMap::new();
            h.insert("host", host.parse().unwrap());
            assert!(!policy.permits(&h, &"/".parse().unwrap()), "{host}");
        }
        let mut h = HeaderMap::new();
        assert!(!policy.permits(&h, &"/".parse().unwrap()));
        h.append("host", "localhost".parse().unwrap());
        assert!(!policy.permits(&h, &"http://evil/".parse().unwrap()));
        h.append("host", "localhost".parse().unwrap());
        assert!(!policy.permits(&h, &"/".parse().unwrap()));
    }
}
