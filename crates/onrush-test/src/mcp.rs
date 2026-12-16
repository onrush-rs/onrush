//! Test helpers for an MCP endpoint behind the built-in OAuth server.
//!
//! [`McpOAuth::token`] (from [`TestClient::mcp_oauth`]) runs the real flow of the built-in
//! OAuth 2.1 server against the in-memory router: `/authorize` with PKCE, the consent step for
//! a client that is not enrolled, and `/token`. It mints nothing itself, so the scopes, the
//! audience, the redirect check and the PKCE check are the ones of production.
//! [`TestClient::mcp_call`] then calls a tool with that token.
//!
//! The default `OAuth::builtin()` allows no dynamic client registration. Name a client that the
//! app enrolls (`OAuth::client(id, [redirect])`) with [`McpOAuth::client`].
//! [`TestClient::mcp_token`] is the short form for an app that allows dynamic registration: it
//! registers a client first, and it panics when the server refuses.
//!
//! ```ignore
//! let token = client
//!     .mcp_oauth(user.id)
//!     .client("pos-agent", "http://localhost:9999/callback")
//!     .scopes(["mcp:read", "mcp:write"])
//!     .token()
//!     .await;
//! let open = client.mcp_call(&token, "order_open", json!({})).await;
//! open.assert_ok();
//! let order = open.mcp_content();
//! ```

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{TestClient, TestResponse};

/// The redirect URI that the helper registers (or sends) when the app enrolls no client.
const DEFAULT_REDIRECT: &str = "http://localhost:9999/callback";

/// A request for an access token of the built-in MCP OAuth server.
///
/// Build it with [`TestClient::mcp_oauth`]. Then call [`token`](Self::token).
#[must_use]
pub struct McpOAuth<'a> {
    client: &'a TestClient,
    user: onrush_core::AnyId,
    scopes: Vec<String>,
    enrolled: Option<(String, String)>,
}

impl<'a> McpOAuth<'a> {
    /// The scopes to request. It takes any list of strings: `["mcp:read"]`, `&["mcp:read"]`, a
    /// `Vec<String>`. An empty list sends no `scope`, and the server grants every scope
    /// it supports.
    pub fn scopes<S: AsRef<str>>(mut self, scopes: impl IntoIterator<Item = S>) -> Self {
        self.scopes = scopes.into_iter().map(|s| s.as_ref().to_string()).collect();
        self
    }

    /// Use a client that the app enrolls (`OAuth::client(id, [redirect_uri])`) instead of
    /// registering one. A statically enrolled client needs no consent step.
    pub fn client(mut self, client_id: &str, redirect_uri: &str) -> Self {
        self.enrolled = Some((client_id.to_string(), redirect_uri.to_string()));
        self
    }

    /// Run the flow and return the access token. Panics, with the response that failed, when
    /// a step is refused.
    pub async fn token(self) -> String {
        // A fresh browser: the caller's client keeps its own session and cookies.
        let browser = self.client.new_browser();
        browser.log_in(self.user);

        let (client_id, redirect) = match self.enrolled {
            Some(pair) => pair,
            None => register(&browser).await,
        };

        let verifier = format!("{}{}", onrush_uuid_hex(), onrush_uuid_hex());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut query = vec![
            ("response_type", "code".to_string()),
            ("client_id", client_id.clone()),
            ("redirect_uri", redirect.clone()),
            ("code_challenge", challenge.clone()),
            ("code_challenge_method", "S256".to_string()),
            ("state", "onrush-test".to_string()),
        ];
        let scope = self.scopes.join(" ");
        if !scope.is_empty() {
            query.push(("scope", scope.clone()));
        }
        let authorize = browser
            .get(&format!("/authorize?{}", form_encode(&query)))
            .await;

        // A static client is redirected with the code. A registered one meets the consent page.
        let redirected = if authorize.redirect_target().is_some() {
            authorize
        } else if authorize.status().is_success() && authorize.text().contains("/authorize/consent")
        {
            let mut form = hidden_fields(&authorize.text());
            form.push(("decision".to_string(), "approve".to_string()));
            let pairs: Vec<(&str, String)> =
                form.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
            browser
                .request(
                    "POST",
                    "/authorize/consent",
                    &[("content-type", "application/x-www-form-urlencoded")],
                    form_encode(&pairs),
                )
                .await
        } else {
            fail(
                "GET /authorize did not redirect or ask for consent",
                &authorize,
            )
        };
        let location = redirected
            .redirect_target()
            .unwrap_or_else(|| {
                fail(
                    "the authorization step did not redirect with a code",
                    &redirected,
                )
            })
            .to_string();
        let Some(code) = query_value(&location, "code") else {
            let error = query_value(&location, "error").unwrap_or_default();
            let why = query_value(&location, "error_description").unwrap_or_default();
            fail(
                &format!(
                    "the server refused the authorization: {error} {why} (redirect `{location}`)"
                ),
                &redirected,
            )
        };
        let form = form_encode(&[
            ("grant_type", "authorization_code".to_string()),
            ("code", code),
            ("redirect_uri", redirect),
            ("client_id", client_id),
            ("code_verifier", verifier),
        ]);
        let token = browser
            .request(
                "POST",
                "/token",
                &[("content-type", "application/x-www-form-urlencoded")],
                form,
            )
            .await;
        let body = token.json();
        body["access_token"]
            .as_str()
            .unwrap_or_else(|| fail("POST /token returned no access_token", &token))
            .to_string()
    }
}

/// Register a public client at the dynamic registration endpoint of the server.
async fn register(browser: &TestClient) -> (String, String) {
    let meta = browser.get("/.well-known/oauth-authorization-server").await;
    if !meta.status().is_success() {
        fail(
            "the app serves no OAuth authorization-server metadata (is `OAuth::builtin()` on the MCP endpoint?)",
            &meta,
        );
    }
    let Some(endpoint) = meta.json()["registration_endpoint"].as_str().map(url_path) else {
        panic!(
            "onrush-test: the app does not allow dynamic client registration, so the helper has no \
             client to use. Name the client that the app enrolls: \
             `client.mcp_oauth(user_id).client(\"my-client\", \"https://app.example/callback\").token()`."
        );
    };
    let registration = browser
        .request(
            "POST",
            &endpoint,
            &[("content-type", "application/json")],
            json!({
                "client_name": "onrush-test",
                "redirect_uris": [DEFAULT_REDIRECT],
                "token_endpoint_auth_method": "none",
                "grant_types": ["authorization_code"],
                "response_types": ["code"],
            })
            .to_string(),
        )
        .await;
    let id = registration.json()["client_id"]
        .as_str()
        .unwrap_or_else(|| fail("client registration returned no client_id", &registration))
        .to_string();
    (id, DEFAULT_REDIRECT.to_string())
}

impl TestClient {
    /// Start a request for an access token of the built-in MCP OAuth server, for `user_id`.
    ///
    /// The helper signs a separate browser in as the user, so this client keeps its own
    /// session. See the [module](crate::mcp) for the flow.
    pub fn mcp_oauth(&self, user_id: impl Into<onrush_core::AnyId>) -> McpOAuth<'_> {
        McpOAuth {
            client: self,
            user: user_id.into(),
            scopes: Vec::new(),
            enrolled: None,
        }
    }

    /// Get an access token for `user_id` with `scopes` through the real OAuth flow of the app.
    ///
    /// It registers a client with the dynamic registration endpoint, so it works only when the
    /// app allows that. The default `OAuth::builtin()` does not: there the helper panics. An app
    /// that enrolls its clients (`OAuth::client(..)`) needs
    /// [`mcp_oauth`](Self::mcp_oauth)`(..).client(id, redirect).scopes(..).token()`.
    pub async fn mcp_token(
        &self,
        user_id: impl Into<onrush_core::AnyId>,
        scopes: &[&str],
    ) -> String {
        self.mcp_oauth(user_id).scopes(scopes).token().await
    }

    /// Call the MCP tool `tool` with `arguments`, as the bearer `token`, on `/mcp`.
    pub async fn mcp_call(&self, token: &str, tool: &str, arguments: Value) -> TestResponse {
        self.mcp_rpc(
            "/mcp",
            Some(token),
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
        )
        .await
    }

    /// Send one JSON-RPC request to the MCP endpoint at `path`. `token` is the bearer token, or
    /// `None` for an anonymous call. The helper adds the `_meta` and the standard headers.
    pub async fn mcp_rpc(
        &self,
        path: &str,
        token: Option<&str>,
        method: &str,
        mut params: Value,
    ) -> TestResponse {
        params["_meta"] = onrush_mcp::request_meta();
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let mut headers: Vec<(String, String)> = vec![
            ("content-type".into(), "application/json".into()),
            (
                "accept".into(),
                "application/json, text/event-stream".into(),
            ),
        ];
        for (name, value) in onrush_mcp::standard_headers(&body) {
            headers.push((name.to_string(), value));
        }
        if let Some(token) = token {
            headers.push(("authorization".into(), format!("Bearer {token}")));
        }
        let refs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        self.request("POST", path, &refs, body.to_string()).await
    }
}

impl TestResponse {
    /// The content of a successful MCP tool result: its `structuredContent`, else the JSON in
    /// the first text block. Panics with the response when neither is there.
    #[track_caller]
    pub fn mcp_content(&self) -> Value {
        let body = self.json();
        let result = &body["result"];
        if let Some(structured) = result.get("structuredContent")
            && !structured.is_null()
        {
            return structured.clone();
        }
        result["content"][0]["text"]
            .as_str()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_else(|| fail("the MCP result has no structuredContent or JSON text", self))
    }
}

fn onrush_uuid_hex() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[track_caller]
fn fail(what: &str, response: &TestResponse) -> ! {
    panic!(
        "onrush-test: {what}: {}; body: {}",
        response.describe(),
        response.excerpt()
    )
}

fn form_encode(pairs: &[(&str, String)]) -> String {
    serde_urlencoded::to_string(pairs).expect("form pairs encode")
}

/// The path of an absolute URL (the server advertises absolute endpoints).
fn url_path(url: &str) -> String {
    match url.split_once("://") {
        Some((_, rest)) => rest
            .find('/')
            .map_or("/".to_string(), |i| rest[i..].to_string()),
        None => url.to_string(),
    }
}

fn query_value(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(query.split('#').next()?).ok()?;
    pairs.into_iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// Every `<input type="hidden" name=".." value="..">` of a page, HTML-unescaped.
fn hidden_fields(html: &str) -> Vec<(String, String)> {
    html.split("<input")
        .skip(1)
        .filter_map(|chunk| {
            let tag = chunk.split('>').next()?;
            if !tag.contains("type=\"hidden\"") {
                return None;
            }
            Some((attr(tag, "name")?, unescape(&attr(tag, "value")?)))
        })
        .collect()
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let from = tag.find(&needle)? + needle.len();
    let len = tag[from..].find('"')?;
    Some(tag[from..from + len].to_string())
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_fields_are_read_and_unescaped() {
        let page = r#"<form><input type="hidden" name="redirect_uri" value="https://a.test/cb?x=1&amp;y=&quot;2&quot;">
<input type="text" name="visible" value="no"><input name="csrf" type="hidden" value="t&#x27;k"></form>"#;
        assert_eq!(
            hidden_fields(page),
            vec![
                (
                    "redirect_uri".to_string(),
                    "https://a.test/cb?x=1&y=\"2\"".to_string()
                ),
                ("csrf".to_string(), "t'k".to_string()),
            ]
        );
    }

    #[test]
    fn the_unescape_reverses_the_escape_of_the_consent_page() {
        let raw = "a&b<c>\"d'e&amp;";
        assert_eq!(unescape(&onrush_mcp::auth::html_escape(raw)), raw);
    }
}
