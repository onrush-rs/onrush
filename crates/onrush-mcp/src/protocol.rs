//! MCP wire types — the payloads that ride inside the [JSON-RPC envelope](crate::rpc).
//!
//! These are the pieces of the protocol the server actually emits: per-request/per-result
//! metadata ([`RequestMeta`], [`ServerInfo`] / [`Implementation`], [`ServerCapabilities`]), a
//! [`Tool`] in `tools/list`, a [`ToolResult`] from `tools/call`, and the resource/prompt
//! descriptors. They're plain serde types with no transport coupling, so the dispatcher and the
//! macros can build them freely.
//!
//! Field names follow the MCP spec's `camelCase`, applied with `#[serde(rename_all)]` so the
//! Rust side stays idiomatic `snake_case`.
//!
//! ## Statelessness (2026-07-28)
//!
//! MCP dropped the `initialize`/`notifications/initialized` handshake: there is no longer a
//! connection-scoped negotiation that happens once. Every request instead declares its own
//! protocol version and capabilities in `params._meta`, and the server validates them
//! independently on every call — see [`RequestMeta::parse`] and
//! <https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning>.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::rpc::RpcError;

/// The `_meta` key naming this request's protocol version (required on every request).
pub const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
/// The `_meta` key naming the calling client (optional, but a SHOULD per the spec).
pub const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
/// The `_meta` key carrying this request's client capabilities (required on every request).
pub const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
/// The `_meta` key this server stamps on every result identifying itself (a SHOULD).
pub const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
/// The `_meta` key requesting per-request log messages (optional; **Deprecated** — see
/// [`LoggingLevel`]). A server **MUST NOT** emit `notifications/message` for a request that
/// omits this key — see [`McpCtx::log`](crate::ctx::McpCtx::log).
pub const META_LOG_LEVEL: &str = "io.modelcontextprotocol/logLevel";
/// The `_meta` key a `subscriptions/listen` stream tags every message with
/// (including the acknowledgment and this server's graceful-closure response), correlating it
/// with the request that opened the stream. See
/// <https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/subscriptions>.
pub const META_SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";
/// The (unprefixed — this is one of the handful of reserved `_meta` keys with no
/// `io.modelcontextprotocol/` namespace) `_meta` key opting a request into
/// `notifications/progress` on its own response stream.
pub const PROGRESS_TOKEN: &str = "progressToken";

// Streamable-HTTP request-metadata headers (2026-07-28) — mirror selected JSON-RPC body
// fields into HTTP headers so intermediaries can route/inspect without parsing the body. See
// <https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http#request-metadata>.
/// The header carrying the same value as `_meta`'s [`META_PROTOCOL_VERSION`] (required on
/// every POST).
pub const HEADER_PROTOCOL_VERSION: &str = "mcp-protocol-version";
/// The header mirroring the JSON-RPC body's `method` (required on every request POST).
pub const HEADER_METHOD: &str = "mcp-method";
/// The header mirroring `params.name` (or `params.uri`) — required on `tools/call`,
/// `resources/read`, and `prompts/get` requests.
pub const HEADER_NAME: &str = "mcp-name";
/// The prefix for a custom header mirroring a tool parameter annotated `x-mcp-header` in its
/// `inputSchema` (SEP-2243): the full header name is `Mcp-Param-{name}`.
pub const HEADER_PARAM_PREFIX: &str = "mcp-param-";
/// The `inputSchema` property extension that designates a tool parameter to be mirrored into
/// an `Mcp-Param-{name}` header (SEP-2243).
pub const X_MCP_HEADER: &str = "x-mcp-header";
/// The sentinel prefix marking a Base64-encoded header value (§ Value Encoding).
const BASE64_SENTINEL_PREFIX: &str = "=?base64?";
/// The sentinel suffix marking a Base64-encoded header value (§ Value Encoding).
const BASE64_SENTINEL_SUFFIX: &str = "?=";

// MCP-defined JSON-RPC error codes. JSON-RPC reserves `-32000..=-32099` for
// implementation-defined server errors; MCP's error-code allocation policy further reserves
// `-32020..=-32099` exclusively for codes the MCP specification itself defines (renumbered this
// revision from an earlier draft's -32001/-32003/-32004 — see
// <https://modelcontextprotocol.io/specification/2026-07-28/basic/index#error-codes>).
/// `-32020`: the HTTP headers on a request don't match the corresponding values in its body (or
/// a required header is missing/malformed). Emitted by [`transport::headers`](crate) — a
/// missing/mismatched `MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name`, or `Mcp-Param-{Name}` —
/// and always served with HTTP `400 Bad Request` (see `transport::mod`'s `http_status_for`).
pub const HEADER_MISMATCH: i64 = -32020;
/// `-32021`: the caller cannot receive the MRTR result this request produced. Two emitters, one
/// complaint. Emitted when a `tools/call`/`resources/read`/`prompts/get` handler's
/// `InputRequiredResult` asks for an `inputRequests` entry (`elicitation/create`,
/// `sampling/createMessage`, `roots/list`) the caller never declared support for in `_meta`'s
/// `clientCapabilities` — `data.requiredCapabilities` names them; see `mrtr::check_capabilities`
/// — and when any `InputRequiredResult` at all is headed to a **legacy** caller, whose result
/// schemas cannot hold one no matter what it declares — `data.requiredProtocolVersion` instead;
/// see `mrtr::refuse_legacy_input_required` (issue #175).
pub const MISSING_REQUIRED_CLIENT_CAPABILITY: i64 = -32021;
/// `-32022`: the request's `_meta` protocol version is unknown to, or unsupported by, this
/// server. See [`unsupported_protocol_version`].
pub const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// `-32010`: the server refused a `resources/read` or `prompts/get` because
/// [`Mcp::max_concurrent_calls`](crate::Mcp::max_concurrent_calls) calls were already running;
/// the handler was not started, so retrying is safe. (A `tools/call` gets an `isError` result
/// saying the same.) In the implementation-defined server range, below the `-32020..=-32099`
/// block reserved for the MCP specification's own codes.
pub const SERVER_BUSY: i64 = -32010;
/// `-32011`: a `resources/read` or `prompts/get` ran past [`Mcp::tool_timeout`](crate::Mcp::tool_timeout)
/// and was abandoned; the work may be partly done. (A `tools/call` gets an `isError` result.)
/// Implementation-defined, like [`SERVER_BUSY`].
pub const CALL_TIMED_OUT: i64 = -32011;

/// The **modern** protocol version(s) this server implements — the ones that convey version,
/// identity, and capabilities as per-request `_meta`, with no `initialize` handshake. Checked
/// against every modern request's `_meta` `protocolVersion`. `PROTOCOL_VERSION[0]` is the current
/// version: the one onrush declares in [`request_meta`], names in diagnostics, and negotiates by
/// preference.
pub const PROTOCOL_VERSION: &[&str] = &["2026-07-28"];

/// The **legacy** protocol version(s) onrush can serve when
/// [`Mcp::modern_only`](crate::builder::Mcp::modern_only) has *not* been called — the ones that
/// establish a session with an `initialize` handshake. `LEGACY_PROTOCOL_VERSIONS[0]` is the newest,
/// and the one onrush negotiates to when a legacy client asks for something else.
///
/// The spec's [versioning page] calls these two families *legacy* (2025-11-25 and earlier) and
/// *modern* (2026-07-28 and later), and a server implementing both *dual-era*. Serving legacy
/// clients is a **MAY**, not a MUST — onrush does it because the alternative is being unreachable
/// from every client that hasn't migrated yet, which today is most of them.
///
/// [versioning page]: https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning
pub const LEGACY_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25"];

/// Every revision this server will serve — [`PROTOCOL_VERSION`], plus
/// [`LEGACY_PROTOCOL_VERSIONS`] when `legacy` is set. This is what `server/discover` advertises as
/// `supportedVersions` and what an [`UnsupportedProtocolVersionError`](unsupported_protocol_version)
/// lists in `data.supported`, so a client told "no" is always told what to retry with.
pub fn supported_versions(legacy: bool) -> Vec<&'static str> {
    let mut versions = PROTOCOL_VERSION.to_vec();
    if legacy {
        versions.extend_from_slice(LEGACY_PROTOCOL_VERSIONS);
    }
    versions
}

/// Identifies an MCP implementation — the spec's `Implementation` type, used both for a
/// request's `clientInfo` (parsed from `_meta`) and a result's `serverInfo` (emitted in
/// `_meta`). Self-reported and unverified: display/logging only, never a security decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Implementation {
    /// A stable, programmatic name (e.g. the app name).
    pub name: String,
    /// The implementation's version string.
    pub version: String,
}

/// `serverInfo` — who the server is. An alias for [`Implementation`]; kept as a distinct name
/// because it reads better at every onrush call site (`ServerInfo { name, version }`).
pub type ServerInfo = Implementation;

/// The capabilities a client declares relevant to one request (`_meta`'s `clientCapabilities`,
/// required on every request — capabilities are per-request now, never negotiated once and
/// remembered). Every field is opaque `Value`: onrush only checks *presence* (`roots`/
/// `sampling`/`elicitation` gate MRTR's `inputRequests` — see
/// `mrtr::check_capabilities`) — never interprets a
/// capability's inner shape. An absent field means "not declared"; an empty `{}` object means
/// "supported, no extra settings."
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCapabilities {
    /// Present if the client supports listing roots. **Deprecated** (SEP-2577, MCP 2026-07-28):
    /// pass directories/files via tool parameters, resource URIs, or server configuration
    /// instead of adopting Roots in a new server.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[deprecated(
        note = "Roots is deprecated as of MCP 2026-07-28 (SEP-2577) — pass directories/files via \
                tool parameters, resource URIs, or server configuration instead; see \
                https://modelcontextprotocol.io/specification/2026-07-28/deprecated"
    )]
    pub roots: Option<Value>,
    /// Present if the client supports sampling from an LLM. **Deprecated** (SEP-2577, MCP
    /// 2026-07-28): integrate directly with an LLM provider's API instead of adopting Sampling
    /// in a new server.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[deprecated(
        note = "Sampling is deprecated as of MCP 2026-07-28 (SEP-2577) — integrate directly with \
                an LLM provider API instead; see \
                https://modelcontextprotocol.io/specification/2026-07-28/deprecated"
    )]
    pub sampling: Option<Value>,
    /// Present if the client supports elicitation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elicitation: Option<Value>,
    /// Experimental, non-standard capabilities the client supports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experimental: Option<Value>,
    /// Optional MCP extensions the client supports: extension identifier → per-extension
    /// settings object (an empty object means "supported, no settings").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extensions: Option<std::collections::BTreeMap<String, Value>>,
}

/// The RFC 5424 syslog severity levels the (**Deprecated**, see below) Logging feature uses for
/// its per-request [`META_LOG_LEVEL`] and `notifications/message`'s `level` field. Declared in
/// severity-ascending order so the derived [`Ord`] *is* the spec's "at or above the requested
/// level" comparison — `msg_level >= requested_level` — with no separate ranking table to keep
/// in sync.
///
/// **Deprecated** as of MCP 2026-07-28 (SEP-2577): Logging remains fully functional during the
/// twelve-month deprecation window, but new servers should not adopt it — log to `stderr` (stdio
/// transports) or emit [OpenTelemetry](https://opentelemetry.io/) instead. See
/// <https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/logging>. This
/// type itself carries no `#[deprecated]` (parsing a caller-declared log level is required
/// baseline plumbing — even a server that never calls
/// [`McpCtx::log`](crate::ctx::McpCtx::log) must still recognize the key to *not* emit for it);
/// the deprecation warning lives on `McpCtx::log` itself, the method that actually adopts the
/// feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LoggingLevel {
    /// Detailed debugging information.
    Debug,
    /// General informational messages.
    Info,
    /// Normal but significant events.
    Notice,
    /// Warning conditions.
    Warning,
    /// Error conditions.
    Error,
    /// Critical conditions.
    Critical,
    /// Action must be taken immediately.
    Alert,
    /// System is unusable.
    Emergency,
}

impl LoggingLevel {
    /// Every level, in the same severity-ascending order as the type's declaration.
    pub const ALL: [LoggingLevel; 8] = [
        LoggingLevel::Debug,
        LoggingLevel::Info,
        LoggingLevel::Notice,
        LoggingLevel::Warning,
        LoggingLevel::Error,
        LoggingLevel::Critical,
        LoggingLevel::Alert,
        LoggingLevel::Emergency,
    ];

    /// The wire spelling (lowercase, per the spec's `LoggingLevel` schema type).
    pub fn as_str(self) -> &'static str {
        match self {
            LoggingLevel::Debug => "debug",
            LoggingLevel::Info => "info",
            LoggingLevel::Notice => "notice",
            LoggingLevel::Warning => "warning",
            LoggingLevel::Error => "error",
            LoggingLevel::Critical => "critical",
            LoggingLevel::Alert => "alert",
            LoggingLevel::Emergency => "emergency",
        }
    }

    /// Parse the wire spelling, `None` for anything else (including wrong case — the spec's
    /// values are lowercase exactly).
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.as_str() == s)
    }

    /// A comma-separated list of every valid wire spelling, for an error message naming them.
    fn valid_values() -> String {
        Self::ALL
            .iter()
            .map(|l| l.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The per-request protocol metadata every MCP request now carries in `params._meta`, now that
/// there is no `initialize` handshake to establish it once per connection. Parse and validate
/// it at the top of dispatch with [`RequestMeta::parse`]; a request that omits a required key,
/// or names a version this server doesn't implement, never reaches a tool/resource/prompt
/// handler.
#[derive(Debug, Clone)]
pub struct RequestMeta {
    /// The protocol version this request declares (already checked against
    /// [`PROTOCOL_VERSION`] by the time you have one of these).
    pub protocol_version: String,
    /// The calling client's identity, when it sent one (a SHOULD, not a MUST).
    pub client_info: Option<Implementation>,
    /// The capabilities this request declared.
    pub client_capabilities: ClientCapabilities,
    /// The minimum log level this request asked the server to emit, when it declared
    /// [`META_LOG_LEVEL`] (a `None` here is what makes [`McpCtx::log`](crate::ctx::McpCtx::log)'s
    /// MUST NOT structural rather than a convention handlers have to remember).
    pub log_level: Option<LoggingLevel>,
    /// This request's [`PROGRESS_TOKEN`], when it opted into `notifications/progress` on its own
    /// response stream. Always a JSON string or integer (validated at parse time) — never
    /// re-typed into a Rust enum since it's opaque, caller-chosen, and only ever echoed back
    /// verbatim into a notification's `progressToken` field.
    pub progress_token: Option<Value>,
}

impl RequestMeta {
    /// Parse and validate a request's `params._meta`. Fails with `-32602 Invalid params` (naming
    /// the exact missing/malformed key — the diagnostic *is* the fix) when `_meta`,
    /// `protocolVersion`, or `clientCapabilities` is absent or malformed, which the spec requires
    /// for every one of those cases including a wholly absent `_meta`; fails with
    /// [`unsupported_protocol_version`] (`-32022`) when `protocolVersion` is well-formed but
    /// names a version this server doesn't speak. `clientInfo` is parsed when present but never
    /// required.
    ///
    /// The wholly-absent-`_meta` case additionally carries `supported` in the error's `data` and
    /// names the pre-2026-07-28 revision the request asked for when it can see one — see
    /// `no_request_meta` for why the *code* can't change but the diagnostic can.
    pub fn parse(params: &Value) -> Result<RequestMeta, RpcError> {
        let meta = params.get("_meta").ok_or_else(|| no_request_meta(params))?;

        let protocol_version = meta
            .get(META_PROTOCOL_VERSION)
            .ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "request `_meta` is missing the required key `{META_PROTOCOL_VERSION}` — \
                     add `\"{META_PROTOCOL_VERSION}\": \"{v}\"`",
                    v = PROTOCOL_VERSION[0]
                ))
            })?
            .as_str()
            .ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "request `_meta.{META_PROTOCOL_VERSION}` must be a string (e.g. \"{v}\")",
                    v = PROTOCOL_VERSION[0]
                ))
            })?
            .to_string();

        let client_capabilities_value = meta.get(META_CLIENT_CAPABILITIES).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "request `_meta` is missing the required key `{META_CLIENT_CAPABILITIES}` — an \
                 empty object (`\"{META_CLIENT_CAPABILITIES}\": {{}}`) declares no optional \
                 capabilities"
            ))
        })?;
        let client_capabilities: ClientCapabilities =
            serde_json::from_value(client_capabilities_value.clone()).map_err(|e| {
                RpcError::invalid_params(format!(
                    "request `_meta.{META_CLIENT_CAPABILITIES}` is malformed: {e}"
                ))
            })?;

        let client_info = match meta.get(META_CLIENT_INFO) {
            Some(v) => Some(serde_json::from_value(v.clone()).map_err(|e| {
                RpcError::invalid_params(format!(
                    "request `_meta.{META_CLIENT_INFO}` is malformed: {e}"
                ))
            })?),
            None => None,
        };

        if !PROTOCOL_VERSION.contains(&protocol_version.as_str()) {
            return Err(unsupported_protocol_version(&protocol_version));
        }

        let log_level = match meta.get(META_LOG_LEVEL) {
            None | Some(Value::Null) => None,
            Some(v) => {
                let s = v.as_str().ok_or_else(|| {
                    RpcError::invalid_params(format!(
                        "request `_meta.{META_LOG_LEVEL}` must be a string — one of: {}",
                        LoggingLevel::valid_values()
                    ))
                })?;
                Some(LoggingLevel::parse(s).ok_or_else(|| {
                    RpcError::invalid_params(format!(
                        "request `_meta.{META_LOG_LEVEL}` names an unrecognized log level \
                         `{s}` — must be one of: {}",
                        LoggingLevel::valid_values()
                    ))
                })?)
            }
        };

        let progress_token = match meta.get(PROGRESS_TOKEN) {
            None | Some(Value::Null) => None,
            Some(v @ Value::String(_)) => Some(v.clone()),
            Some(v @ Value::Number(n)) if n.is_i64() || n.is_u64() => Some(v.clone()),
            Some(_) => {
                return Err(RpcError::invalid_params(format!(
                    "request `_meta.{PROGRESS_TOKEN}` must be a string or integer value"
                )));
            }
        };

        Ok(RequestMeta {
            protocol_version,
            client_info,
            client_capabilities,
            log_level,
            progress_token,
        })
    }
}

/// The error for a request carrying no `params._meta` **at all**.
///
/// The code is `-32602`, not [`UNSUPPORTED_PROTOCOL_VERSION`], and that is not a judgement call:
/// "a request missing any required field is malformed; the server **MUST** reject it with
/// JSON-RPC error code `-32602` (Invalid params)"
/// (<https://modelcontextprotocol.io/specification/2026-07-28/basic/index#_meta>). `-32022` also
/// sits in the `-32020`–`-32099` range the spec reserves for itself, where an implementation
/// "**MUST** use defined codes only with their specified meanings" — and its specified meaning is
/// a *requested* version this server doesn't implement, which is not what a request that requests
/// nothing is doing. So the code stays put.
///
/// What this fixes is the **diagnostic**, which is where the real complaint was: a bare
/// `-32602 Invalid params` tells neither the client nor the operator reading its logs that the
/// disagreement is about protocol revisions at all. The spec permits any `data` payload on an
/// error, so this carries `supported` alongside a message that says outright what a request in
/// this shape almost always means. `requested` is read from the legacy top-level
/// `params.protocolVersion` — a pre-2026-07-28 client puts its version there — so when it's
/// present the error names the exact revision that was refused instead of guessing.
///
/// This is only reached when the legacy path has already declined the request — either
/// [`Mcp::modern_only`](crate::builder::Mcp::modern_only) is set, or the request carried no usable
/// `MCP-Protocol-Version` header for the transport to negotiate from.
fn no_request_meta(params: &Value) -> RpcError {
    let legacy_version = params.get("protocolVersion").and_then(Value::as_str);
    let diagnosis = match legacy_version {
        // The unmistakable legacy shape: a version declared at the top level of `params` rather
        // than in `_meta`. Say what that means rather than making the reader infer it.
        Some(v) => format!(
            " — this request declares `params.protocolVersion` = `{v}`, the pre-2026-07-28 \
             request shape, and this server is not serving it; if that client should be able to \
             connect, check that legacy compatibility is on (it is unless \
             `Mcp::modern_only()` was called)",
        ),
        None => String::new(),
    };
    RpcError::invalid_params(format!(
        "request has no `_meta`, so it declares no protocol version{diagnosis}. MCP has no \
         `initialize` handshake as of {v}, so every request must declare its own \
         `{META_PROTOCOL_VERSION}` and `{META_CLIENT_CAPABILITIES}` in `params._meta`; add \
         `\"_meta\": {{ \"{META_PROTOCOL_VERSION}\": \"{v}\", \
         \"{META_CLIENT_CAPABILITIES}\": {{}} }}`",
        v = PROTOCOL_VERSION[0]
    ))
    .with_data(json!({
        "supported": PROTOCOL_VERSION,
        "requested": legacy_version.unwrap_or("unknown"),
    }))
}

/// Build an `UnsupportedProtocolVersionError` (`-32022`): the `requested` version alongside the
/// full [`PROTOCOL_VERSION`] list, so the client (or a human reading the response) can retry
/// with a version this server actually implements — see
/// <https://modelcontextprotocol.io/specification/2026-07-28/schema#unsupportedprotocolversionerror>.
///
/// Names only the modern versions. A dual-era server should use
/// [`unsupported_protocol_version_among`] with its own [`supported_versions`] instead, so a client
/// that could have connected over a legacy revision is told so rather than being sent away.
pub fn unsupported_protocol_version(requested: &str) -> RpcError {
    unsupported_protocol_version_among(requested, PROTOCOL_VERSION)
}

/// [`unsupported_protocol_version`], naming an explicit `supported` list.
///
/// The spec is emphatic that the list travels with the refusal — "it **MUST** respond with an
/// `UnsupportedProtocolVersionError` **listing the versions it does support**" — because that list
/// is the client's entire recovery mechanism: "The client **SHOULD** select a mutually supported
/// version from the `supported` list and retry the request."
pub fn unsupported_protocol_version_among(requested: &str, supported: &[&str]) -> RpcError {
    RpcError::new(UNSUPPORTED_PROTOCOL_VERSION, "Unsupported protocol version").with_data(json!({
        "supported": supported,
        "requested": requested,
    }))
}

/// Build a `_meta` object declaring [`PROTOCOL_VERSION`]'s current version and empty
/// `clientCapabilities` — the minimum every request needs now that there is no handshake to
/// establish it once. A real client should declare the capabilities it actually supports
/// instead; this is the convenient default for simple callers and tests.
pub fn request_meta() -> Value {
    let mut meta = serde_json::Map::new();
    meta.insert(
        META_PROTOCOL_VERSION.to_string(),
        json!(PROTOCOL_VERSION[0]),
    );
    meta.insert(META_CLIENT_CAPABILITIES.to_string(), json!({}));
    Value::Object(meta)
}

/// Encode a header *value* per the Streamable HTTP transport's Value Encoding rules: used as-is
/// when it is plain visible ASCII (0x21-0x7E), space, or horizontal tab, with no leading/trailing
/// whitespace, and doesn't already look like a Base64 sentinel; otherwise wrapped as
/// `=?base64?{...}?=` around its UTF-8 bytes. Applies to `Mcp-Name` and `Mcp-Param-{Name}`
/// values alike. See
/// <https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http#value-encoding>.
pub fn encode_header_value(value: &str) -> String {
    let is_sentinel_shaped =
        value.starts_with(BASE64_SENTINEL_PREFIX) && value.ends_with(BASE64_SENTINEL_SUFFIX);
    let is_plain_ascii = value
        .bytes()
        .all(|b| b == 0x09 || b == 0x20 || (0x21..=0x7E).contains(&b));
    let has_edge_whitespace =
        value.starts_with([' ', '\t']) || value.ends_with([' ', '\t']) || value.is_empty();
    if is_sentinel_shaped || !is_plain_ascii || has_edge_whitespace {
        use base64::Engine as _;
        format!(
            "{BASE64_SENTINEL_PREFIX}{}{BASE64_SENTINEL_SUFFIX}",
            base64::engine::general_purpose::STANDARD.encode(value.as_bytes())
        )
    } else {
        value.to_string()
    }
}

/// Decode a header value that may carry the Base64 sentinel format (`=?base64?...?=`) — the
/// inverse of [`encode_header_value`]. A value with no sentinel wrapper is returned unchanged.
/// `Err` names the exact problem (bad Base64, or the decoded bytes aren't UTF-8) for a
/// [`HeaderMismatch`](HEADER_MISMATCH) message to surface directly.
pub fn decode_header_value(raw: &str) -> Result<String, String> {
    match raw
        .strip_prefix(BASE64_SENTINEL_PREFIX)
        .and_then(|rest| rest.strip_suffix(BASE64_SENTINEL_SUFFIX))
    {
        Some(inner) => {
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(inner)
                .map_err(|e| format!("invalid Base64 in header value: {e}"))?;
            String::from_utf8(bytes)
                .map_err(|_| "header value's Base64 payload is not valid UTF-8".to_string())
        }
        None => Ok(raw.to_string()),
    }
}

/// Render a tool argument value the way a conforming client renders it into an
/// `Mcp-Param-{Name}` header (§ Value Encoding's "Type conversion"): a string as-is, an integer
/// as its decimal string, a boolean as lowercase `true`/`false`. Any other JSON shape (object,
/// array, float, null) has no header representation — `x-mcp-header` §Schema Extension
/// restricts annotated parameters to these three primitive types.
pub fn stringify_param_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(if *b {
            "true".to_string()
        } else {
            "false".to_string()
        }),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        _ => None,
    }
}

/// Walk `schema`'s `properties` — recursing only through nested `properties` objects, exactly
/// the reachability rule `x-mcp-header` (SEP-2243) requires — collecting every annotated
/// property as `(path, declared header name)`. A chain through `items`, `oneOf`/`anyOf`/`allOf`/
/// `not`, `if`/`then`/`else`, or `$ref` is never descended into, so an annotation placed there is
/// simply invisible here (a non-conforming tool definition, which is the author's bug to fix —
/// this function does not itself validate the authoring-time constraints in the spec's Schema
/// Extension section, only extracts what a `properties`-reachable chain finds).
pub fn header_params(schema: &Value) -> Vec<(Vec<String>, String)> {
    fn walk(node: &Value, path: &mut Vec<String>, out: &mut Vec<(Vec<String>, String)>) {
        let Some(props) = node.get("properties").and_then(Value::as_object) else {
            return;
        };
        for (key, sub) in props {
            path.push(key.clone());
            if let Some(name) = sub.get(X_MCP_HEADER).and_then(Value::as_str) {
                out.push((path.clone(), name.to_string()));
            }
            walk(sub, path, out);
            path.pop();
        }
    }
    let mut out = Vec::new();
    walk(schema, &mut Vec::new(), &mut out);
    out
}

/// Walk a chain of object keys (`path`) from `root`, returning the value at the end when every
/// step exists. Shared by [`param_headers`] (the client side) and
/// [`transport::headers::check_param_headers`](crate) (the server side) so the two can't drift on
/// what "the value at an annotated property's path" means.
pub(crate) fn value_at_path<'a>(root: &'a Value, path: &[String]) -> Option<&'a Value> {
    let mut current = root;
    for segment in path {
        current = current.get(segment)?;
    }
    Some(current)
}

/// The `Mcp-Param-{Name}` headers (already-lowercased header name, encoded value) a conforming
/// client sends for `schema`'s `x-mcp-header`-annotated parameters (SEP-2243), given the call's
/// actual `arguments` — the schema-aware sibling to [`standard_headers`], which cannot compute
/// these without the tool's `inputSchema` in hand. Per § Client Behavior: walks
/// [`header_params`], reads each annotated property's exact path out of `arguments` (crate-private
/// `value_at_path`), and — when a non-null value is present — renders it with
/// [`stringify_param_value`] and encodes it with [`encode_header_value`]. A path that's absent or
/// `null` in `arguments` contributes no header at all (§ Schema Extension: "If no value is
/// present at that path in the call arguments, the header is omitted").
pub fn param_headers(schema: &Value, arguments: &Value) -> Vec<(String, String)> {
    header_params(schema)
        .into_iter()
        .filter_map(|(path, name)| {
            let value = value_at_path(arguments, &path).filter(|v| !v.is_null())?;
            let rendered = stringify_param_value(value)?;
            let header_name = format!("{HEADER_PARAM_PREFIX}{}", name.to_ascii_lowercase());
            Some((header_name, encode_header_value(&rendered)))
        })
        .collect()
}

/// The standard `Mcp-Method` / `Mcp-Name` / `MCP-Protocol-Version` headers a conforming client
/// sends alongside one JSON-RPC request `body` (§ Client Behavior) — a convenience for tests and
/// simple callers, the header-side counterpart to [`request_meta`]. `body` is the whole
/// envelope (`{"method": ..., "params": {..., "_meta": {...}}}`); a real client also mirrors any
/// `x-mcp-header`-annotated tool parameters via [`param_headers`], which this helper cannot do
/// without the tool's `inputSchema` in hand.
pub fn standard_headers(body: &Value) -> Vec<(&'static str, String)> {
    let mut headers = Vec::new();
    let Some(method) = body.get("method").and_then(Value::as_str) else {
        return headers;
    };
    headers.push((HEADER_METHOD, method.to_string()));
    if matches!(method, "tools/call" | "resources/read" | "prompts/get")
        && let Some(name) = body["params"]
            .get("name")
            .or_else(|| body["params"].get("uri"))
            .and_then(Value::as_str)
    {
        headers.push((HEADER_NAME, encode_header_value(name)));
    }
    if let Some(version) = body["params"]["_meta"]
        .get(META_PROTOCOL_VERSION)
        .and_then(Value::as_str)
    {
        headers.push((HEADER_PROTOCOL_VERSION, version.to_string()));
    }
    headers
}

/// The `resultType` every MCP result now carries (spec: `Result.resultType`). Every
/// result-producing call site routes through this enum (rather than a bare `"complete"`
/// string baked into each result builder) so the [`ResultType::InputRequired`] case — Multi
/// Round-Trip Requests (MRTR) — is a single seam, not a literal scattered across every
/// builder. See <https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr>.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultType {
    /// The request completed; the result carries the final content.
    Complete,
    /// The request needs more from the client before it can complete — the result is an
    /// [`InputRequiredResult`]. Only `tools/call`, `resources/read`, and `prompts/get` may
    /// produce this; see the [`mrtr`](crate::mrtr) module docs.
    InputRequired,
}

impl ResultType {
    /// The wire value of this `resultType`.
    pub fn as_str(self) -> &'static str {
        match self {
            ResultType::Complete => "complete",
            ResultType::InputRequired => "input_required",
        }
    }
}

/// `cacheScope` on a [`CacheableResult`](https://modelcontextprotocol.io/specification/2026-07-28/schema#cacheableresult):
/// who may reuse a cached response. `server/discover`, the four `.../list` operations, and
/// `resources/read` are the operations the caching spec requires to carry this (alongside
/// `ttlMs`) whenever their `resultType` is [`ResultType::Complete`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheScope {
    /// The response has no user-specific data; any client/gateway/proxy may cache and serve it
    /// to any caller. Appropriate for onrush's registry listings — the same tools/resources/
    /// prompts for every caller of a given process.
    Public,
    /// The response may contain caller-specific data; a cache MUST NOT be shared across
    /// authorization contexts. Appropriate for `resources/read`, whose handler runs with the
    /// caller's [`McpCtx`](crate::ctx::McpCtx) and may return per-caller content.
    Private,
}

impl CacheScope {
    /// The wire value of this `cacheScope`.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheScope::Public => "public",
            CacheScope::Private => "private",
        }
    }
}

/// The capabilities a server advertises (in `server/discover`'s result). A `Some` field means
/// "this category is supported"; the inner struct carries the per-category flags. Absent
/// (`None`) categories are omitted from the wire payload entirely.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    /// Present when the server exposes tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<ListCapability>,
    /// Present when the server exposes readable resources.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<ListCapability>,
    /// Present when the server exposes prompts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompts: Option<ListCapability>,
    /// Present when the server can emit log notifications. **Deprecated** (SEP-2577, MCP
    /// 2026-07-28): log to `stderr`/OpenTelemetry instead of adopting Logging in a new server.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[deprecated(
        note = "Logging is deprecated as of MCP 2026-07-28 (SEP-2577) — log to stderr (stdio \
                transports) or emit OpenTelemetry instead; see \
                https://modelcontextprotocol.io/specification/2026-07-28/deprecated"
    )]
    pub logging: Option<EmptyCapability>,
    /// Optional MCP extensions the server supports: extension identifier → per-extension
    /// settings object (an empty object means "supported, no settings").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extensions: Option<std::collections::BTreeMap<String, Value>>,
}

/// A capability for a listable category: whether the server will send a `listChanged`
/// notification when the set changes. onrush's lists are static per process, so this is
/// `false`, but the field is part of the wire shape.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListCapability {
    /// Whether the server emits `.../list_changed` notifications.
    pub list_changed: bool,
}

/// A capability that carries no flags (its mere presence is the signal).
#[derive(Debug, Clone, Default, Serialize)]
pub struct EmptyCapability {}

/// Optional behavioural hints on a [`Tool`] (the MCP `annotations` object). They guide a
/// client/agent UX (e.g. confirm before a destructive call) but are not security controls.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    /// A human-friendly title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The tool does not modify state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    /// The tool may perform irreversible changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    /// Calling the tool twice with the same args has the same effect as once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
}

/// A tool descriptor as it appears in `tools/list`.
///
/// `#[non_exhaustive]`: build one with [`Tool::new`] and the builder methods, so a field added
/// later (the spec keeps growing this type) is not a breaking change.
///
/// A struct literal outside this crate does not compile (the 0.18.0 breaking change):
///
/// ```compile_fail,E0639
/// use onrush_mcp::protocol::Tool;
/// let _ = Tool {
///     name: "t".into(),
///     title: None,
///     description: "d".into(),
///     input_schema: serde_json::json!({}),
///     output_schema: None,
///     annotations: None,
/// };
/// ```
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Tool {
    /// The unique tool name the client passes to `tools/call`.
    pub name: String,
    /// A short human-facing display name, omitted when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// A human/LLM-readable description of what the tool does.
    pub description: String,
    /// A JSON Schema (draft 2020-12) for the tool's `arguments` object.
    pub input_schema: Value,
    /// A JSON Schema for the result's `structuredContent`, omitted when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// Behavioural hints, omitted entirely when no hint is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
}

impl Tool {
    /// A descriptor with just the required members; add the rest with the builder methods.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Tool {
            name: name.into(),
            title: None,
            description: description.into(),
            input_schema,
            output_schema: None,
            annotations: None,
        }
    }

    /// Set the display [`title`](Self::title).
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the [`output_schema`](Self::output_schema).
    pub fn with_output_schema(mut self, schema: Value) -> Self {
        self.output_schema = Some(schema);
        self
    }

    /// Set the behavioural [`annotations`](Self::annotations).
    pub fn with_annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = Some(annotations);
        self
    }

    /// The descriptor as a legacy (2025-11-25) client should see it: `outputSchema` dropped.
    ///
    /// That revision requires an `outputSchema` to be an object schema and requires
    /// `structuredContent` to conform to it, while [`ToolResult::for_legacy`] already drops a
    /// non-object `structuredContent` for those clients; advertising a schema the result may
    /// not carry would make every such call a validation failure. `title` is part of the
    /// 2025-11-25 `Tool` and is kept.
    pub(crate) fn for_legacy(mut self) -> Self {
        self.output_schema = None;
        self
    }
}

/// A single content block in a result. Only `text` is modelled for now (image/audio/embedded
/// resource come with the richer surfaces).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Content {
    /// A UTF-8 text block.
    #[serde(rename = "text")]
    Text {
        /// The text.
        text: String,
    },
}

impl Content {
    /// A text content block.
    pub fn text(s: impl Into<String>) -> Self {
        Content::Text { text: s.into() }
    }
}

/// The result of a `tools/call`. A tool *execution* failure is reported here with
/// `is_error = true` (and a `text` explanation) — **not** as a JSON-RPC error — so the model
/// sees the failure as a normal, inspectable result.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    /// The human/LLM-readable content blocks.
    pub content: Vec<Content>,
    /// The machine-readable result, when the tool produced structured data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    /// Whether this represents a tool *execution* error.
    pub is_error: bool,
}

impl ToolResult {
    /// A successful result wrapping a JSON value: the `text` block is the value as-is when it
    /// is already a string (so an error/echo string isn't double-quoted), else its compact
    /// JSON encoding; `structuredContent` carries the raw value. Ported from onrush-ai's
    /// `tool_result`, which several tests pin.
    pub fn json(value: Value) -> Self {
        let text = match &value {
            Value::String(s) => s.clone(),
            other => serde_json::to_string(other).unwrap_or_else(|_| "null".into()),
        };
        ToolResult {
            content: vec![Content::text(text)],
            structured_content: Some(value),
            is_error: false,
        }
    }

    /// An error result: a single text block and `isError: true`, no structured content.
    pub fn error(message: impl Into<String>) -> Self {
        ToolResult {
            content: vec![Content::text(message)],
            structured_content: None,
            is_error: true,
        }
    }

    /// An error result that also carries machine-readable `structuredContent` (e.g. per-field
    /// validation errors) beside the human-readable `message`.
    pub fn error_with(message: impl Into<String>, data: Value) -> Self {
        ToolResult {
            structured_content: Some(data),
            ..ToolResult::error(message)
        }
    }

    /// Reshape `structuredContent` for a **legacy** (2025-11-25) client. The rule changed
    /// underneath [`json`](Self::json) between revisions: [2025-11-25] says structured content
    /// "is returned as a JSON object"; [2026-07-28] says it "can be any JSON value (object,
    /// array, string, number, boolean, or null)". `json` is written for the current rule, so a
    /// tool returning a bare array or scalar produces a `structuredContent` a legacy client's
    /// schema validator rejects outright — the write succeeded, the client reports failure, and
    /// an agent retries or rolls back a change that already landed. Seen in production against
    /// Claude's connector; `tests/legacy.rs` pins both eras end-to-end.
    ///
    /// Dropped, not wrapped: `{"value": <the bare value>}` would also pass a legacy validator,
    /// but with no `outputSchema` to say so (legacy clients are never sent one), the client
    /// can't tell it from a tool whose real output is that object. Dropping loses nothing the
    /// client could read before — its validator rejected the whole result — and `content`
    /// already carries the same value as text. That text is now these clients' only channel,
    /// and it is lossy on type: `"42"` and `42` both render as `42`. An object passes through
    /// untouched; it was always legal. A tool that declares an `outputSchema` stays safe
    /// because [`Tool::for_legacy`] withholds that schema from these same clients, so there is
    /// nothing for the dropped value to violate.
    ///
    /// [2025-11-25]: https://modelcontextprotocol.io/specification/2025-11-25/server/tools#structured-content
    /// [2026-07-28]: https://modelcontextprotocol.io/specification/2026-07-28/server/tools#structured-content
    pub(crate) fn for_legacy(mut self) -> Self {
        if !matches!(self.structured_content, None | Some(Value::Object(_))) {
            self.structured_content = None;
        }
        self
    }
}

/// A readable-resource descriptor (`resources/list`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceDescriptor {
    /// The resource URI (e.g. `post://42`).
    pub uri: String,
    /// A short name.
    pub name: String,
    /// An optional human description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The MIME type of the resource's contents, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// A URI-template descriptor (`resources/templates/list`), e.g. `post://{id}`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceTemplate {
    /// The RFC 6570 URI template.
    pub uri_template: String,
    /// A short name.
    pub name: String,
    /// An optional human description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The MIME type of contents read through this template, when uniform.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// One declared argument of a [`Prompt`] (`prompts/list`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptArgument {
    /// The argument name.
    pub name: String,
    /// An optional description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether the client must supply it.
    pub required: bool,
}

/// A prompt descriptor (`prompts/list`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Prompt {
    /// The prompt name the client passes to `prompts/get`.
    pub name: String,
    /// A human description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The declared arguments.
    pub arguments: Vec<PromptArgument>,
}

/// Who authored a [`PromptMessage`].
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// The end user.
    User,
    /// The assistant.
    Assistant,
}

/// A message returned by `prompts/get`.
#[derive(Debug, Clone, Serialize)]
pub struct PromptMessage {
    /// The speaker.
    pub role: Role,
    /// The message content (text for now).
    pub content: Content,
}

impl PromptMessage {
    /// A user-authored text message.
    pub fn user(text: impl Into<String>) -> Self {
        PromptMessage {
            role: Role::User,
            content: Content::text(text),
        }
    }

    /// An assistant-authored text message.
    pub fn assistant(text: impl Into<String>) -> Self {
        PromptMessage {
            role: Role::Assistant,
            content: Content::text(text),
        }
    }
}

// --- Multi Round-Trip Requests (MRTR) --------------------------------------------------
//
// See <https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr> and the
// [`mrtr`](crate::mrtr) module (the security-critical `requestState` signing/verification
// machinery lives there, not here — this is just the wire shapes).

/// `elicitation/create`'s params. onrush only builds the spec's `"form"` mode (structured
/// input via a JSON Schema the client renders); the `"url"` mode is not modeled.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ElicitParams {
    mode: &'static str,
    /// Shown to the user, explaining what's being asked for.
    pub message: String,
    /// A JSON Schema (object type) describing the form fields to collect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_schema: Option<Value>,
}

impl ElicitParams {
    /// A `"form"`-mode elicitation request: `message` is shown to the user, `requested_schema`
    /// (a JSON Schema object) shapes the form the client renders for them.
    ///
    /// `requested_schema` is server-authored like `inputSchema`/`outputSchema`, but it is also
    /// the one schema onrush emits that a remote client is actually expected to *validate*
    /// against — the clearest instance of the SEP-2106 denial-of-service bound protects (see
    /// [`crate::schema::check_dos_bounds`]'s docs). A pathological schema logs a
    /// `tracing::warn!` and is still sent — onrush's report-and-keep-serving policy, the same one
    /// `ToolDef::from_handler` applies to `inputSchema`.
    pub fn form(message: impl Into<String>, requested_schema: Value) -> Self {
        if let Err(reason) = crate::schema::check_dos_bounds(&requested_schema, "requestedSchema") {
            tracing::warn!(%reason, "elicitation requestedSchema exceeds SEP-2106 bounds");
        }
        ElicitParams {
            mode: "form",
            message: message.into(),
            requested_schema: Some(requested_schema),
        }
    }
}

/// `sampling/createMessage`'s params. **Deprecated** by the spec itself as of 2026-07-28
/// (SEP-2577) — integrate directly with an LLM provider's API instead of adopting Sampling in a
/// new server. Still a valid `InputRequest` during the deprecation window; onrush models it so a
/// server migrating from the pre-MRTR sampling flow has a direct replacement.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[deprecated(
    note = "Sampling is deprecated as of MCP 2026-07-28 (SEP-2577) — integrate directly with an \
            LLM provider API instead; see \
            https://modelcontextprotocol.io/specification/2026-07-28/deprecated"
)]
pub struct SamplingParams {
    /// The conversation to sample a completion for. Reuses [`PromptMessage`] — the spec's
    /// `SamplingMessage` has the identical `{role, content}` wire shape.
    pub messages: Vec<PromptMessage>,
    /// An optional system prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// The maximum tokens the client's LLM should generate.
    pub max_tokens: u32,
    /// Model selection hints/priorities (the spec's `ModelPreferences` shape), when the server
    /// has one — passed through as raw JSON rather than fully modeled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_preferences: Option<Value>,
}

#[allow(deprecated)] // building the deprecated-but-still-functional SamplingParams itself
impl SamplingParams {
    /// A sampling request with the two required fields; chain [`system_prompt`](Self::system_prompt)
    /// / [`model_preferences`](Self::model_preferences) for the optional ones.
    pub fn new(messages: Vec<PromptMessage>, max_tokens: u32) -> Self {
        SamplingParams {
            messages,
            system_prompt: None,
            max_tokens,
            model_preferences: None,
        }
    }

    /// Set the system prompt.
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    /// Set model selection preferences (the spec's `ModelPreferences` object).
    pub fn model_preferences(mut self, preferences: Value) -> Self {
        self.model_preferences = Some(preferences);
        self
    }
}

/// One entry of an [`InputRequiredResult`]'s `inputRequests` map — the three request shapes
/// MRTR permits (`ElicitRequest`, `CreateMessageRequest`, `ListRootsRequest`; the spec's
/// `InputRequest` union). Each variant names the [`ClientCapabilities`] field a caller must
/// have declared before a server may send it — enforced by
/// `mrtr::check_capabilities`, not by this type.
#[derive(Debug, Clone)]
pub enum InputRequest {
    /// `elicitation/create` — ask the end user to fill in a small form.
    Elicit(ElicitParams),
    /// `sampling/createMessage` — ask the client to run an LLM completion. **Deprecated** by the
    /// spec itself (SEP-2577) — integrate directly with an LLM provider's API instead of
    /// adopting Sampling in a new server. Still valid to send during the deprecation window.
    #[deprecated(
        note = "Sampling is deprecated as of MCP 2026-07-28 (SEP-2577) — integrate directly with \
                an LLM provider API instead; see \
                https://modelcontextprotocol.io/specification/2026-07-28/deprecated"
    )]
    #[allow(deprecated)] // the field type `SamplingParams` is deprecated too; that's the point
    Sample(SamplingParams),
    /// `roots/list` — ask the client for its configured root directories/files. **Deprecated**
    /// by the spec itself (SEP-2577) — pass directories/files via tool parameters, resource
    /// URIs, or server configuration instead of adopting Roots in a new server. Still valid to
    /// send during the deprecation window. Carries no params.
    #[deprecated(
        note = "Roots is deprecated as of MCP 2026-07-28 (SEP-2577) — pass directories/files via \
                tool parameters, resource URIs, or server configuration instead; see \
                https://modelcontextprotocol.io/specification/2026-07-28/deprecated"
    )]
    ListRoots,
}

impl InputRequest {
    /// The JSON-RPC method name this request is addressed to.
    #[allow(deprecated)] // matching every variant, including the two deprecated ones, is the point
    pub fn method(&self) -> &'static str {
        match self {
            InputRequest::Elicit(_) => "elicitation/create",
            InputRequest::Sample(_) => "sampling/createMessage",
            InputRequest::ListRoots => "roots/list",
        }
    }

    /// The [`ClientCapabilities`] field the caller must have declared in `_meta`'s
    /// `clientCapabilities` for a server to be allowed to send this request at all (MRTR
    /// Server Requirement #7).
    #[allow(deprecated)]
    pub fn required_capability(&self) -> &'static str {
        match self {
            InputRequest::Elicit(_) => "elicitation",
            InputRequest::Sample(_) => "sampling",
            InputRequest::ListRoots => "roots",
        }
    }

    /// This request's wire shape: `{"method": ..., "params": ...}` (params omitted for
    /// `roots/list`, which carries none).
    #[allow(deprecated)]
    pub(crate) fn to_value(&self) -> Value {
        let method = self.method();
        match self {
            InputRequest::Elicit(p) => json!({ "method": method, "params": p }),
            InputRequest::Sample(p) => json!({ "method": method, "params": p }),
            InputRequest::ListRoots => json!({ "method": method }),
        }
    }
}

/// An [`InputRequiredResult`]'s `inputRequests` map: server-assigned key → the request the
/// client must fulfill before retrying.
pub type InputRequests = std::collections::BTreeMap<String, InputRequest>;

/// A result whose `resultType` is `"input_required"` — the MRTR interim result a `tools/call`,
/// `resources/read`, or `prompts/get` handler returns when it needs more from the client
/// before it can finish. See
/// <https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr#inputrequiredresult>.
///
/// **`requestState` is server-owned and security-critical — mint it, don't hand-build it.**
/// Build one with [`McpCtx::mint_request_state`](crate::ctx::McpCtx::mint_request_state), which
/// signs and binds it the way the spec's Security Considerations require (integrity, principal,
/// TTL, originating-request binding — see the [`mrtr`](crate::mrtr) module docs);
/// [`request_state`](Self::request_state) here just attaches the already-minted string.
#[derive(Debug, Clone, Default)]
pub struct InputRequiredResult {
    /// The requests the client must fulfill (may be empty only if `request_state` is set).
    pub input_requests: InputRequests,
    /// An opaque, server-signed token the client echoes back unmodified on retry (may be
    /// absent only if `input_requests` is non-empty).
    pub request_state: Option<String>,
}

impl InputRequiredResult {
    /// An empty builder — call [`request`](Self::request) and/or
    /// [`request_state`](Self::request_state) before returning it; the spec requires at least
    /// one to be set (checked when this result is finished into its wire shape, not here, since
    /// a builder under construction is allowed to be momentarily empty).
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one entry to `inputRequests`. `key` is a server-assigned identifier the client
    /// echoes back in its `inputResponses` — must be unique within this result (a repeated key
    /// silently overwrites the earlier entry, the same as inserting twice into any map).
    pub fn request(mut self, key: impl Into<String>, request: InputRequest) -> Self {
        self.input_requests.insert(key.into(), request);
        self
    }

    /// Attach an already-minted `requestState` (from
    /// [`McpCtx::mint_request_state`](crate::ctx::McpCtx::mint_request_state)).
    pub fn request_state(mut self, state: impl Into<String>) -> Self {
        self.request_state = Some(state.into());
        self
    }

    /// This result's wire shape (`inputRequests`/`requestState`, whichever are set). `Err` when
    /// **neither** is set — the spec's Server Requirement #6 MUST, caught here as a framework
    /// diagnostic rather than silently emitting a wire object with nothing useful in it.
    pub(crate) fn to_value(&self) -> Result<Value, RpcError> {
        if self.input_requests.is_empty() && self.request_state.is_none() {
            return Err(RpcError::internal(
                "InputRequiredResult carries neither `inputRequests` nor `requestState` — MRTR \
                 requires at least one (spec: Server Requirements #6). Call `.request(key, \
                 ...)` and/or `.request_state(...)` before returning it, or return a normal \
                 completed result instead if nothing more is actually needed from the client",
            ));
        }
        let mut obj = serde_json::Map::new();
        if !self.input_requests.is_empty() {
            let mut requests = serde_json::Map::new();
            for (key, request) in &self.input_requests {
                requests.insert(key.clone(), request.to_value());
            }
            obj.insert("inputRequests".to_string(), Value::Object(requests));
        }
        if let Some(state) = &self.request_state {
            obj.insert("requestState".to_string(), json!(state));
        }
        Ok(Value::Object(obj))
    }
}

// Several tests below exercise the deprecated-but-still-functional Sampling/Roots
// `InputRequest` variants (and `ClientCapabilities.sampling`/`.roots`) on purpose — they must
// keep working during the deprecation window.
#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn server_capabilities_serialize_camelcase_and_omit_unset_categories() {
        let caps = ServerCapabilities {
            tools: Some(ListCapability {
                list_changed: false,
            }),
            extensions: Some(
                [("io.modelcontextprotocol/tasks".to_string(), json!({}))]
                    .into_iter()
                    .collect(),
            ),
            ..Default::default()
        };
        let v = serde_json::to_value(&caps).unwrap();
        assert_eq!(v["tools"]["listChanged"], false);
        assert_eq!(v["extensions"]["io.modelcontextprotocol/tasks"], json!({}));
        // Unset capability categories are omitted, not null.
        assert!(v.get("resources").is_none());
        assert!(v.get("prompts").is_none());
    }

    #[test]
    fn request_meta_parses_a_well_formed_request() {
        let params = json!({
            "_meta": {
                META_PROTOCOL_VERSION: PROTOCOL_VERSION[0],
                META_CLIENT_INFO: { "name": "acme-client", "version": "1.0.0" },
                META_CLIENT_CAPABILITIES: { "extensions": { "com.example/foo": {} } },
            }
        });
        let meta = RequestMeta::parse(&params).unwrap();
        assert_eq!(meta.protocol_version, PROTOCOL_VERSION[0]);
        assert_eq!(meta.client_info.unwrap().name, "acme-client");
        assert_eq!(
            meta.client_capabilities.extensions.unwrap()["com.example/foo"],
            json!({})
        );
    }

    #[test]
    fn request_meta_defaults_client_info_to_none_when_absent() {
        // clientInfo is a SHOULD, not a MUST — its absence alone is not malformed.
        let params = json!({
            "_meta": {
                META_PROTOCOL_VERSION: PROTOCOL_VERSION[0],
                META_CLIENT_CAPABILITIES: {},
            }
        });
        let meta = RequestMeta::parse(&params).unwrap();
        assert!(meta.client_info.is_none());
    }

    #[test]
    fn request_meta_rejects_a_request_with_no_meta_naming_the_fix() {
        // `-32602`, and it must stay `-32602`: "a request missing any required field is
        // malformed; the server MUST reject it with JSON-RPC error code -32602 (Invalid params)".
        // Reaching for `-32022` to be more informative would emit a spec-reserved code with a
        // meaning the spec didn't give it — the *data* is where the extra information goes.
        let err = RequestMeta::parse(&json!({})).unwrap_err();
        assert_eq!(err.code, RpcError::invalid_params("").code);
        assert!(err.message.contains(META_PROTOCOL_VERSION));
        assert!(err.message.contains(META_CLIENT_CAPABILITIES));
        let data = err.data.as_ref().expect("`supported` is the whole point");
        assert_eq!(data["supported"], json!(PROTOCOL_VERSION));
        assert_eq!(data["requested"], "unknown");
    }

    #[test]
    fn a_legacy_shaped_request_names_the_revision_it_actually_asked_for() {
        // A pre-2026-07-28 client sends its version at `params.protocolVersion`, not in `_meta`.
        // Reaching this at all now means the legacy path already declined — `Mcp::modern_only()`,
        // or a revision this server doesn't serve — so the message names the revision *and* points
        // at the setting that governs it, which is what an operator can actually act on.
        let err = RequestMeta::parse(&json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "legacy-client", "version": "1.0" },
        }))
        .unwrap_err();
        assert_eq!(err.code, RpcError::invalid_params("").code);
        assert!(err.message.contains("2025-06-18"), "{}", err.message);
        assert!(err.message.contains("modern_only"), "{}", err.message);
        let data = err.data.as_ref().unwrap();
        assert_eq!(data["requested"], "2025-06-18");
        assert_eq!(data["supported"], json!(PROTOCOL_VERSION));
    }

    #[test]
    fn request_meta_rejects_a_missing_protocol_version_naming_the_key() {
        let params = json!({ "_meta": { META_CLIENT_CAPABILITIES: {} } });
        let err = RequestMeta::parse(&params).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains(META_PROTOCOL_VERSION));
    }

    #[test]
    fn request_meta_rejects_a_missing_client_capabilities_naming_the_key() {
        let params = json!({ "_meta": { META_PROTOCOL_VERSION: PROTOCOL_VERSION[0] } });
        let err = RequestMeta::parse(&params).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains(META_CLIENT_CAPABILITIES));
    }

    #[test]
    fn request_meta_rejects_an_unsupported_version_as_32022_with_supported_list() {
        let params = json!({
            "_meta": {
                META_PROTOCOL_VERSION: "1900-01-01",
                META_CLIENT_CAPABILITIES: {},
            }
        });
        let err = RequestMeta::parse(&params).unwrap_err();
        assert_eq!(err.code, UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(err.code, -32022);
        let data = err.data.unwrap();
        assert_eq!(data["requested"], "1900-01-01");
        assert_eq!(data["supported"], json!(PROTOCOL_VERSION));
    }

    #[test]
    fn unsupported_protocol_version_error_has_the_spec_wire_shape() {
        let err = unsupported_protocol_version("1900-01-01");
        let v = err.to_value();
        assert_eq!(v["code"], -32022);
        assert_eq!(v["data"]["requested"], "1900-01-01");
        assert_eq!(v["data"]["supported"][0], PROTOCOL_VERSION[0]);
    }

    #[test]
    fn request_meta_helper_builds_a_request_meta_parse_can_parse() {
        let mut params = json!({});
        params["_meta"] = request_meta();
        RequestMeta::parse(&params).expect("request_meta() output is itself valid _meta");
    }

    #[test]
    fn tool_result_does_not_double_encode_a_string() {
        // The behaviour onrush-ai pins: a string value becomes bare text, not "\"boom\"".
        let r = ToolResult::json(Value::String("boom".into()));
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["content"][0]["type"], "text");
        assert_eq!(v["content"][0]["text"], "boom");
        assert_eq!(v["isError"], false);
        assert_eq!(v["structuredContent"], "boom");
    }

    #[test]
    fn tool_result_encodes_non_string_values_as_json_text() {
        let r = ToolResult::json(json!({ "id": 1, "title": "T" }));
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["content"][0]["text"], "{\"id\":1,\"title\":\"T\"}");
        assert_eq!(v["structuredContent"], json!({ "id": 1, "title": "T" }));
    }

    #[test]
    fn tool_error_has_no_structured_content() {
        let r = ToolResult::error("nope");
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["isError"], true);
        assert_eq!(v["content"][0]["text"], "nope");
        assert!(v.get("structuredContent").is_none());
    }

    #[test]
    fn for_legacy_drops_every_non_object_structured_content_shape() {
        // 2025-11-25 requires `structuredContent` to be a JSON object; a bare string, array,
        // number, bool, or null — all legal under 2026-07-28's relaxed rule — must not survive
        // `for_legacy`. `content` (unaffected) still carries the value as text either way.
        for value in [
            json!("boom"),
            json!([1, 2, 3]),
            json!(42),
            json!(true),
            Value::Null,
        ] {
            let r = ToolResult::json(value.clone()).for_legacy();
            let v = serde_json::to_value(&r).unwrap();
            assert!(
                v.get("structuredContent").is_none(),
                "value {value:?} should have dropped structuredContent, got {v}"
            );
            assert!(
                v["content"][0]["text"].is_string(),
                "content text must still carry the value: {v}"
            );
        }
    }

    #[test]
    fn for_legacy_leaves_an_object_untouched() {
        // The one shape that was always legal — reshaping it would be work with no bug behind it.
        let value = json!({ "id": 1, "title": "T" });
        let r = ToolResult::json(value.clone()).for_legacy();
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["structuredContent"], value);
    }

    #[test]
    fn for_legacy_leaves_an_absent_structured_content_alone() {
        // A tool error carries no `structuredContent` at all; `for_legacy` must not invent one.
        let r = ToolResult::error("nope").for_legacy();
        let v = serde_json::to_value(&r).unwrap();
        assert!(v.get("structuredContent").is_none());
    }

    #[test]
    fn tool_annotations_omit_unset_hints() {
        let tool = Tool::new("post_create", "Create a post", json!({ "type": "object" }))
            .with_annotations(ToolAnnotations {
                read_only_hint: Some(false),
                ..Default::default()
            });
        let v = serde_json::to_value(&tool).unwrap();
        assert_eq!(v["inputSchema"]["type"], "object");
        assert_eq!(v["annotations"]["readOnlyHint"], false);
        assert!(v["annotations"].get("destructiveHint").is_none());
        assert!(v["annotations"].get("title").is_none());
        assert!(v.get("title").is_none());
        assert!(v.get("outputSchema").is_none());
    }

    #[test]
    fn tool_serializes_title_and_output_schema_and_legacy_drops_only_the_latter() {
        let tool = Tool::new("t", "d", json!({ "type": "object" }))
            .with_title("Nice")
            .with_output_schema(json!({ "type": "object" }));
        let v = serde_json::to_value(&tool).unwrap();
        assert_eq!(v["title"], "Nice");
        assert_eq!(v["outputSchema"]["type"], "object");
        let v = serde_json::to_value(tool.for_legacy()).unwrap();
        assert_eq!(v["title"], "Nice");
        assert!(v.get("outputSchema").is_none());
    }

    /// Byte-for-byte golden of the serialized descriptor in each era: a renamed key or a
    /// `"title": null` shows up here. (`tools/list` itself goes through `serde_json::Value`,
    /// whose keys are sorted, so member order on the wire is alphabetical either way.)
    #[test]
    fn tool_descriptor_golden_modern_and_legacy() {
        let tool = Tool::new("t", "d", json!({ "type": "object" }))
            .with_title("Nice")
            .with_output_schema(json!({ "type": "object" }))
            .with_annotations(ToolAnnotations {
                read_only_hint: Some(true),
                ..Default::default()
            });
        assert_eq!(
            serde_json::to_string(&tool).unwrap(),
            r#"{"name":"t","title":"Nice","description":"d","inputSchema":{"type":"object"},"outputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}"#
        );
        assert_eq!(
            serde_json::to_string(&tool.for_legacy()).unwrap(),
            r#"{"name":"t","title":"Nice","description":"d","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}"#
        );
        let bare = Tool::new("t", "d", json!({ "type": "object" }));
        assert_eq!(
            serde_json::to_string(&bare).unwrap(),
            r#"{"name":"t","description":"d","inputSchema":{"type":"object"}}"#
        );
    }

    #[test]
    fn prompt_message_roles_serialize_lowercase() {
        let v = serde_json::to_value(PromptMessage::user("hi")).unwrap();
        assert_eq!(v["role"], "user");
        assert_eq!(v["content"]["type"], "text");
        assert_eq!(v["content"]["text"], "hi");
        assert_eq!(
            serde_json::to_value(PromptMessage::assistant("yo")).unwrap()["role"],
            "assistant"
        );
    }

    #[test]
    fn result_type_wire_value_is_complete() {
        assert_eq!(ResultType::Complete.as_str(), "complete");
        assert_eq!(ResultType::InputRequired.as_str(), "input_required");
    }

    #[test]
    fn elicit_input_request_wire_shape_matches_the_spec_example() {
        // Pinned against the MRTR spec page's own worked example (§ InputRequests).
        let req = InputRequest::Elicit(ElicitParams::form(
            "Please provide your GitHub username",
            json!({ "type": "object", "properties": { "name": { "type": "string" } }, "required": ["name"] }),
        ));
        assert_eq!(req.method(), "elicitation/create");
        assert_eq!(req.required_capability(), "elicitation");
        assert_eq!(
            req.to_value(),
            json!({
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "Please provide your GitHub username",
                    "requestedSchema": {
                        "type": "object",
                        "properties": { "name": { "type": "string" } },
                        "required": ["name"]
                    }
                }
            })
        );
    }

    /// A `tracing_subscriber::fmt::MakeWriter` that captures everything written to it — the same
    /// pattern `tool.rs`'s `from_handler_warns_on_a_pathological_schema_but_still_builds_the_tool`
    /// test uses, so this asserts on the actual captured log line rather than trusting the code
    /// path ran.
    #[derive(Clone, Default)]
    struct CaptureWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
        type Writer = CaptureWriter;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// `ElicitParams::form` never rejects a pathological `requestedSchema` — it logs a
    /// `tracing::warn!` naming SEP-2106 and still builds a working elicitation request, the same
    /// report-and-keep-serving policy `ToolDef::from_handler` applies to `inputSchema`. Asserts
    /// on the actual captured log line, so deleting the `check_dos_bounds` call in `form` fails
    /// this rather than just "didn't panic."
    #[test]
    fn elicit_form_warns_on_a_pathological_requested_schema_but_still_builds_the_request() {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CaptureWriter(buf.clone()))
            .without_time()
            .finish();

        // 100 levels of `{"type": "object", "properties": {"p": <inner>}}` — well past
        // `schema::MAX_SCHEMA_DEPTH`.
        let mut pathological = json!({ "type": "string" });
        for _ in 0..100 {
            pathological = json!({ "type": "object", "properties": { "p": pathological } });
        }

        let elicit = tracing::subscriber::with_default(subscriber, || {
            ElicitParams::form("please provide input", pathological)
        });

        // Still a perfectly usable request — never rejected, never panicked.
        assert_eq!(elicit.message, "please provide input");
        assert!(elicit.requested_schema.is_some());

        let logged = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("SEP-2106"),
            "expected a SEP-2106 warning in the captured log, got: {logged:?}"
        );
        assert!(
            logged.contains("requestedSchema"),
            "expected the requestedSchema path in the captured log, got: {logged:?}"
        );
    }

    /// An ordinary `requestedSchema` logs nothing.
    #[test]
    fn elicit_form_is_silent_for_an_ordinary_requested_schema() {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CaptureWriter(buf.clone()))
            .without_time()
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            ElicitParams::form(
                "please provide input",
                json!({ "type": "object", "properties": { "name": { "type": "string" } } }),
            )
        });

        let logged = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(logged.is_empty(), "expected no log output, got: {logged:?}");
    }

    #[test]
    fn sample_input_request_wire_shape_matches_the_spec_example() {
        let req = InputRequest::Sample(
            SamplingParams::new(
                vec![PromptMessage::user("What is the capital of France?")],
                100,
            )
            .system_prompt("You are a helpful assistant."),
        );
        assert_eq!(req.method(), "sampling/createMessage");
        assert_eq!(req.required_capability(), "sampling");
        assert_eq!(
            req.to_value(),
            json!({
                "method": "sampling/createMessage",
                "params": {
                    "messages": [
                        { "role": "user", "content": { "type": "text", "text": "What is the capital of France?" } }
                    ],
                    "systemPrompt": "You are a helpful assistant.",
                    "maxTokens": 100
                }
            })
        );
        // `modelPreferences` is omitted entirely, not `null`, when unset.
        assert!(req.to_value()["params"].get("modelPreferences").is_none());
    }

    #[test]
    fn list_roots_input_request_carries_no_params_key() {
        let req = InputRequest::ListRoots;
        assert_eq!(req.method(), "roots/list");
        assert_eq!(req.required_capability(), "roots");
        assert_eq!(req.to_value(), json!({ "method": "roots/list" }));
        assert!(req.to_value().get("params").is_none());
    }

    #[test]
    fn input_required_result_to_value_includes_both_fields_when_both_are_set() {
        let result = InputRequiredResult::new()
            .request("q", InputRequest::ListRoots)
            .request_state("opaque-token");
        let v = result.to_value().unwrap();
        assert_eq!(v["inputRequests"]["q"]["method"], "roots/list");
        assert_eq!(v["requestState"], "opaque-token");
    }

    #[test]
    fn input_required_result_to_value_allows_request_state_alone() {
        // The spec's Server Requirement #6 MUST is "at least one" — requestState with no
        // inputRequests at all is a valid InputRequiredResult (a server that just needs the
        // client to retry with no new input yet).
        let result = InputRequiredResult::new().request_state("opaque-token");
        let v = result.to_value().unwrap();
        assert!(v.get("inputRequests").is_none());
        assert_eq!(v["requestState"], "opaque-token");
    }

    #[test]
    fn input_required_result_to_value_allows_input_requests_alone() {
        let result = InputRequiredResult::new().request("q", InputRequest::ListRoots);
        let v = result.to_value().unwrap();
        assert!(v.get("requestState").is_none());
        assert_eq!(v["inputRequests"]["q"]["method"], "roots/list");
    }

    #[test]
    fn input_required_result_to_value_rejects_an_empty_result() {
        // Spec: Server Requirement #6 MUST include at least one of `inputRequests`/`requestState`.
        let err = InputRequiredResult::new().to_value().unwrap_err();
        assert_eq!(err.code, crate::rpc::INTERNAL_ERROR);
        assert!(err.message.contains("inputRequests"));
        assert!(err.message.contains("requestState"));
    }

    #[test]
    fn protocol_version_is_pinned_to_2026_07_28() {
        // This is the batch's headline change (§1) — pin the literal, not just the constant's
        // self-reference, so a regression to an older/wrong revision string fails the suite.
        assert_eq!(PROTOCOL_VERSION, &["2026-07-28"]);
    }

    #[test]
    fn cache_scope_wire_values() {
        assert_eq!(CacheScope::Public.as_str(), "public");
        assert_eq!(CacheScope::Private.as_str(), "private");
    }

    #[test]
    fn client_info_key_is_the_literal_spec_string() {
        // Exercises the exact wire spelling `io.modelcontextprotocol/clientInfo` — a literal,
        // not the `META_CLIENT_INFO` constant — so a typo in the constant's value (invisible to
        // every other test, which all go through the constant on both sides) fails here.
        let params = json!({
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION[0],
                "io.modelcontextprotocol/clientInfo": { "name": "acme-client", "version": "1.0.0" },
                "io.modelcontextprotocol/clientCapabilities": {},
            }
        });
        let meta = RequestMeta::parse(&params).unwrap();
        assert_eq!(meta.client_info.unwrap().name, "acme-client");
    }

    #[test]
    fn header_params_only_descends_through_a_pure_properties_chain() {
        // § Schema Extension's reachability MUST: `x-mcp-header` is honored through nested
        // `properties` (arbitrarily deep), but never through `items`, a composition keyword
        // (`oneOf`/`anyOf`/`allOf`/`not`), `if`/`then`/`else`, or `$ref`. One schema exercising
        // all three shapes at once, so deleting the recursion *or* accidentally descending into
        // `items`/`oneOf` both fail this single assertion.
        let schema = json!({
            "type": "object",
            "properties": {
                "outer": {
                    "type": "object",
                    "properties": {
                        "inner": { "type": "string", "x-mcp-header": "Inner" }
                    }
                },
                "listed": {
                    "type": "array",
                    "items": { "type": "string", "x-mcp-header": "Listed" }
                },
                "choice": {
                    "oneOf": [
                        { "type": "string", "x-mcp-header": "Choice" }
                    ]
                }
            }
        });
        assert_eq!(
            header_params(&schema),
            vec![(
                vec!["outer".to_string(), "inner".to_string()],
                "Inner".to_string()
            )]
        );
    }

    #[test]
    fn encode_header_value_matches_the_spec_encoding_examples() {
        // § Value Encoding's own worked table, verbatim — plain ASCII stays as-is; non-ASCII,
        // edge whitespace, embedded control characters, and a value that itself looks like the
        // Base64 sentinel all get wrapped. Each case also round-trips through
        // `decode_header_value`.
        let cases: &[(&str, &str)] = &[
            ("us-west1", "us-west1"),
            ("Hello, \u{4e16}\u{754c}", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
        ];
        for (original, expected_encoded) in cases {
            let encoded = encode_header_value(original);
            assert_eq!(&encoded, expected_encoded, "encoding {original:?}");
            assert_eq!(
                decode_header_value(&encoded).unwrap(),
                *original,
                "round-trip of {original:?}"
            );
        }
    }

    #[test]
    fn encode_header_value_handles_empty_string_as_edge_whitespace() {
        // An empty string has no leading/trailing whitespace to point at, but it also can't be
        // sent as a bare header value a decoder could tell apart from "header absent" — treated
        // as the edge-whitespace case and Base64-wrapped.
        let encoded = encode_header_value("");
        assert!(encoded.starts_with("=?base64?") && encoded.ends_with("?="));
        assert_eq!(decode_header_value(&encoded).unwrap(), "");
    }

    #[test]
    fn stringify_param_value_converts_each_primitive_type() {
        // § Value Encoding's Type Conversion rules: string as-is, integer as decimal, boolean as
        // lowercase — and no representation at all for a shape `x-mcp-header` can't annotate.
        assert_eq!(
            stringify_param_value(&json!("us-west1")),
            Some("us-west1".to_string())
        );
        assert_eq!(stringify_param_value(&json!(42)), Some("42".to_string()));
        assert_eq!(stringify_param_value(&json!(-7)), Some("-7".to_string()));
        assert_eq!(
            stringify_param_value(&json!(true)),
            Some("true".to_string())
        );
        assert_eq!(
            stringify_param_value(&json!(false)),
            Some("false".to_string())
        );
        assert_eq!(stringify_param_value(&json!(1.5)), None);
        assert_eq!(stringify_param_value(&json!(null)), None);
        assert_eq!(stringify_param_value(&json!({})), None);
    }

    #[test]
    fn param_headers_renders_a_nested_path_and_omits_absent_or_null_arguments() {
        // The end-to-end client-side computation `param_headers` performs: a nested
        // `properties` path, an integer parameter, a null argument (omitted), and an absent
        // argument (omitted) — mirroring the schema `header_params_only_descends_...` above but
        // exercised through the whole pipeline (`header_params` + `value_at_path` +
        // `stringify_param_value` + `encode_header_value`).
        let schema = json!({
            "type": "object",
            "properties": {
                "outer": {
                    "type": "object",
                    "properties": {
                        "inner": { "type": "string", "x-mcp-header": "Inner" }
                    }
                },
                "count": { "type": "integer", "x-mcp-header": "Count" },
                "absent": { "type": "string", "x-mcp-header": "Absent" },
                "nulled": { "type": "string", "x-mcp-header": "Nulled" }
            }
        });
        let arguments = json!({
            "outer": { "inner": "caf\u{e9}" },
            "count": 42,
            "nulled": null,
        });
        let mut headers = param_headers(&schema, &arguments);
        headers.sort();
        assert_eq!(
            headers,
            vec![
                ("mcp-param-count".to_string(), "42".to_string()),
                (
                    "mcp-param-inner".to_string(),
                    encode_header_value("caf\u{e9}")
                ),
            ]
        );
    }

    #[test]
    fn implementation_round_trips_as_client_info_and_server_info() {
        let imp = Implementation {
            name: "acme".into(),
            version: "0.1.0".into(),
        };
        let v = serde_json::to_value(&imp).unwrap();
        assert_eq!(v, json!({ "name": "acme", "version": "0.1.0" }));
        let back: Implementation = serde_json::from_value(v).unwrap();
        assert_eq!(back, imp);
    }

    #[test]
    fn logging_level_wire_spellings_round_trip() {
        // Pinned against the spec's own RFC 5424 table (server/utilities/logging), literal
        // strings — not just a self-referential `as_str()`/`parse()` round trip.
        let cases: &[(LoggingLevel, &str)] = &[
            (LoggingLevel::Debug, "debug"),
            (LoggingLevel::Info, "info"),
            (LoggingLevel::Notice, "notice"),
            (LoggingLevel::Warning, "warning"),
            (LoggingLevel::Error, "error"),
            (LoggingLevel::Critical, "critical"),
            (LoggingLevel::Alert, "alert"),
            (LoggingLevel::Emergency, "emergency"),
        ];
        for (level, wire) in cases {
            assert_eq!(level.as_str(), *wire);
            assert_eq!(LoggingLevel::parse(wire), Some(*level));
        }
        assert_eq!(LoggingLevel::parse("Debug"), None); // wrong case
        assert_eq!(LoggingLevel::parse("panic"), None); // not one of the eight
    }

    #[test]
    fn logging_level_ordering_is_severity_ascending() {
        // The property `McpCtx::log`'s "at or above the requested level" check depends on:
        // declaration order alone must already be the severity order, with no separate table.
        assert!(LoggingLevel::Debug < LoggingLevel::Info);
        assert!(LoggingLevel::Error < LoggingLevel::Critical);
        assert!(LoggingLevel::Alert < LoggingLevel::Emergency);
        assert!(LoggingLevel::Emergency > LoggingLevel::Debug);
        assert_eq!(LoggingLevel::Error, LoggingLevel::Error);
    }

    #[test]
    fn request_meta_parses_a_valid_log_level() {
        let params = json!({
            "_meta": {
                META_PROTOCOL_VERSION: PROTOCOL_VERSION[0],
                META_CLIENT_CAPABILITIES: {},
                META_LOG_LEVEL: "warning",
            }
        });
        let meta = RequestMeta::parse(&params).unwrap();
        assert_eq!(meta.log_level, Some(LoggingLevel::Warning));
    }

    #[test]
    fn request_meta_defaults_log_level_to_none_when_absent() {
        let params = json!({
            "_meta": {
                META_PROTOCOL_VERSION: PROTOCOL_VERSION[0],
                META_CLIENT_CAPABILITIES: {},
            }
        });
        let meta = RequestMeta::parse(&params).unwrap();
        assert_eq!(meta.log_level, None);
    }

    #[test]
    fn request_meta_rejects_an_unrecognized_log_level_naming_valid_ones() {
        let params = json!({
            "_meta": {
                META_PROTOCOL_VERSION: PROTOCOL_VERSION[0],
                META_CLIENT_CAPABILITIES: {},
                META_LOG_LEVEL: "verbose",
            }
        });
        let err = RequestMeta::parse(&params).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("verbose"));
        assert!(err.message.contains("debug"));
        assert!(err.message.contains("emergency"));
    }

    #[test]
    fn request_meta_parses_a_string_or_integer_progress_token() {
        let string_token = json!({
            "_meta": {
                META_PROTOCOL_VERSION: PROTOCOL_VERSION[0],
                META_CLIENT_CAPABILITIES: {},
                "progressToken": "abc123",
            }
        });
        assert_eq!(
            RequestMeta::parse(&string_token).unwrap().progress_token,
            Some(json!("abc123"))
        );

        let int_token = json!({
            "_meta": {
                META_PROTOCOL_VERSION: PROTOCOL_VERSION[0],
                META_CLIENT_CAPABILITIES: {},
                "progressToken": 7,
            }
        });
        assert_eq!(
            RequestMeta::parse(&int_token).unwrap().progress_token,
            Some(json!(7))
        );
    }

    #[test]
    fn request_meta_rejects_a_float_progress_token() {
        // The spec: "Progress tokens MUST be a string or integer value" — a non-integer number
        // doesn't qualify.
        let params = json!({
            "_meta": {
                META_PROTOCOL_VERSION: PROTOCOL_VERSION[0],
                META_CLIENT_CAPABILITIES: {},
                "progressToken": 1.5,
            }
        });
        let err = RequestMeta::parse(&params).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("progressToken"));
    }

    #[test]
    fn request_meta_defaults_progress_token_to_none_when_absent() {
        let params = json!({
            "_meta": {
                META_PROTOCOL_VERSION: PROTOCOL_VERSION[0],
                META_CLIENT_CAPABILITIES: {},
            }
        });
        assert_eq!(RequestMeta::parse(&params).unwrap().progress_token, None);
    }
}
