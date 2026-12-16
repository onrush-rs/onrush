//! The Streamable HTTP transport (2026-07-28): a single endpoint speaking MCP over JSON-RPC.
//!
//! One `POST` carries one JSON-RPC message; a *request* gets a JSON response, a *notification*
//! or client *response* a bare `202`. This is the whole transport — the 2026-07-28 revision
//! removed protocol-level sessions, the standalone `GET` server→client stream, and SSE
//! resumability outright (see [`headers`]'s module doc and the migration notes below), so there
//! is no second connection mode to opt into anymore.
//!
//! ## What 2026-07-28 removed, and why nothing replaces it here
//!
//! - **Sessions (`Mcp-Session-Id`).** MCP is now a genuinely stateless protocol: "state that
//!   needs to span multiple requests ... MUST be referenced by an explicit identifier the client
//!   passes on each request"
//!   (<https://modelcontextprotocol.io/specification/2026-07-28/basic/index#statelessness>).
//!   onrush never grew an application-level feature that leaned on a *protocol* session for
//!   cross-call state — the one thing the old session registry carried (besides the now-removed
//!   stream itself) was the server→client sampling/elicitation correlation map, not app data. A
//!   server that *does* need to remember something between calls (a long-running job, a
//!   multi-step wizard) mints its own opaque handle and returns it in a tool result; the client
//!   passes that handle back as an ordinary argument on the next call — no protocol support
//!   needed, and no protocol support to lose.
//! - **The `GET` server→client stream and `DELETE` session teardown.** Gone with the sessions
//!   they were scoped to. A `GET`/`DELETE` on the MCP endpoint now falls through to axum's
//!   default `405 Method Not Allowed` (only `POST` is routed) — exactly what the spec's backward
//!   compatibility section prescribes for a server that speaks only this revision. Long-lived
//!   server-initiated notifications move to [`subscriptions::listen`] (a `POST` whose *response*
//!   is a long-lived SSE stream) — see that module's doc for what's implemented.
//! - **SSE resumability (`Last-Event-ID`, per-event ids, replay buffers).** Deleted along with
//!   the stream that used to carry them (`SessionStore`'s ring buffer, `attach_and_replay`, and
//!   friends — see the removed `transport::session` module in version control history). "A
//!   broken response stream loses the in-flight request and the client MUST re-issue it with a
//!   new request ID" is now simply true by construction: there is no redelivery machinery left
//!   to almost-but-not-quite honor it.
//! - **Server-initiated sampling/elicitation requests over a stream (`Peer`, `ctx.sample`,
//!   `ctx.elicit`).** These rode entirely on the deleted session/stream machinery. Their
//!   2026-07-28 replacement is Multi Round-Trip Requests (MRTR — see [`crate::mrtr`]): a
//!   `tools/call`/`resources/read`/`prompts/get` handler returns an `InputRequiredResult`
//!   instead of blocking, and the client retries the *same method* as an independent request
//!   (a new JSON-RPC `id`) carrying `inputResponses` and the echoed `requestState` —
//!   [`dispatch`] routes that retry through the ordinary `tools/call`/`resources/read`/
//!   `prompts/get` arms below like any other request; there is no separate "resume" method.
//!
//! ## What this batch adds instead
//!
//! A POST may now carry [`headers`]-validated request metadata: `MCP-Protocol-Version` (must
//! agree with the body's `_meta` protocol version), `Mcp-Method` (must agree with the body's
//! `method`), `Mcp-Name` (must agree with `params.name`/`params.uri` on `tools/call`,
//! `resources/read`, `prompts/get`), and any `Mcp-Param-{Name}` a tool's `inputSchema` designates
//! via `x-mcp-header` (SEP-2243). A header that disagrees with the body is a `400 Bad Request`
//! carrying a `HeaderMismatch` (`-32020`) JSON-RPC error. A header the client simply *didn't send*
//! asserts nothing and is accepted — see [`headers`]'s module doc for why, and
//! [`Mcp::require_request_metadata`](crate::builder::Mcp::require_request_metadata) for the opt-in
//! that makes the whole set mandatory.
//!
//! `subscriptions/listen` ([`subscriptions::listen`]) is the one method whose *response* is
//! itself a long-lived SSE stream rather than a single JSON-RPC reply — [`handle`] special-cases
//! it before [`dispatch`] ever runs, since it doesn't produce an ordinary `Value` result at all.
//!
//! ## Request-scoped notifications ride the request's own response stream
//!
//! [`McpCtx::progress`](crate::ctx::McpCtx::progress)/[`McpCtx::log`](crate::ctx::McpCtx::log)
//! (Logging: **Deprecated**) let a `tools/call`/`resources/read`/`prompts/get` handler queue
//! `notifications/progress`/`notifications/message` on **its own** response — never on the
//! unrelated `subscriptions/listen` stream, which never carries them (see that module's doc). A
//! handler that never calls either keeps producing the plain `Content-Type: application/json`
//! response every existing handler and test already expects (`dispatch`'s `Result<(Value,
//! Vec<Value>), RpcError>` second element is simply empty); one that does gets an SSE stream
//! whose events are, in order, each queued notification followed by the final JSON-RPC response
//! — see [`stream_response`].
//!
//! The onrush session/actor is read from the request headers via
//! [`session_from_state`](onrush_web::middleware::session_from_state); a validated OAuth
//! token (Phase 5) supersedes it as the principal source.
//!
//! ## Origin validation
//!
//! Per the spec's Security & Endpoint section, every request is checked against
//! [`onrush_web::verify_origin`] before anything else runs: a `POST` whose `Origin` header
//! disagrees with this server's own host (the DNS-rebinding attack the check defends against) is
//! rejected with `403 Forbidden`, matching "if the `Origin` header is present and invalid,
//! servers MUST respond with HTTP 403 Forbidden." A non-browser caller (no `Sec-Fetch-Site` or
//! `Origin` header at all — a typical MCP SDK client, `curl`, a server-to-server call) always
//! passes, the same rule onrush-web's own [`origin` module](onrush_web::origin) uses for its
//! pipelines: there is no ambient cookie such a client could be tricked into forging. This reuses
//! the app's own [`OriginConfig`](onrush_web::OriginConfig) (`.manage()`d on
//! [`Onrush`](onrush_web::Onrush), or the all-defaults configuration — no trusted origins, the
//! check on) rather than a second, MCP-specific origin allowlist, and honors
//! `dangerously_disable_origin_verification` the same way the browser/api pipelines do.

mod headers;
mod shutdown;
mod subscriptions;

/// The `x-mcp-header` (SEP-2243) validator [`McpServer::call_tool`](crate::server::McpServer::call_tool)
/// runs against a tool's declared parameters, plus the [`Strictness`] it takes — the only pieces of
/// [`headers`] a sibling module needs, so these are the names re-exported rather than the whole
/// (otherwise-private) module.
pub(crate) use headers::{Strictness, check_param_headers};
/// [`Mcp::routes`](crate::builder::Mcp::routes)'s Ctrl-C/SIGTERM listener, feeding every open
/// `subscriptions/listen` stream's graceful closure — see [`shutdown`]'s module doc.
pub(crate) use shutdown::wait_for_shutdown_signal;

use std::convert::Infallible;
use std::sync::Arc;

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Json, Router};
use serde_json::Value;
use tracing::Instrument;

use onrush_web::middleware::session_from_state;
use onrush_web::{AppState, OriginConfig, SharedPolicy, actor_from_session_checked, verify_origin};

use crate::auth::OAuthPrincipal;
use crate::ctx::{McpCtx, RequestFacts, TokenInfo};
use crate::protocol::{self, RequestMeta};
use crate::rpc::{self, Id, Inbound, MessageKind, RpcError};
use crate::server::McpServer;

/// Build the router that serves `server` at `path` — always a single `POST` (2026-07-28 has no
/// other verb on the MCP endpoint; `GET`/`DELETE` fall through to axum's default `405`). Routes
/// are registered with `onrush_web::routes` so introspection's `list_routes` can report them.
pub(crate) fn router(path: &str, server: Arc<McpServer>) -> Router<AppState> {
    onrush_web::routes::register(
        "POST",
        path,
        "mcp",
        "MCP endpoint (JSON-RPC over HTTP POST)",
    );
    Router::new()
        .route(path, post(handle))
        .layer(Extension(server))
        // Tool calls may legitimately run long; the app's request timeout (if any)
        // must not cancel them. Tool limits are a separate concern.
        .layer(axum::middleware::from_fn(onrush_web::timeout::disarm))
}

/// Handle one inbound JSON-RPC message.
#[allow(clippy::too_many_arguments)]
async fn handle(
    State(state): State<AppState>,
    Extension(server): Extension<Arc<McpServer>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    request_id: Option<Extension<onrush_web::observe::RequestId>>,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<Value>,
) -> Response {
    // Origin validation (Security & Endpoint §1) runs before anything else — a header check, no
    // body/auth work spent on a request the DNS-rebinding defense would reject anyway. See this
    // module's top-level doc for what "invalid" means here and why a non-browser caller always
    // passes.
    if let Some(rejection) = enforce_origin(&method, &uri, &headers, &state) {
        return rejection;
    }

    // The edge authorization policy, if the app installed one (the Resource-CRUD bridge needs
    // it; absent for introspection / pure custom-tool servers).
    let policy = policy.map(|Extension(p)| p);

    // OAuth gate: when the endpoint is token-protected, the whole endpoint requires a valid,
    // audience-bound Bearer token. A failure short-circuits with the 401/403 challenge.
    let principal = match server.oauth.as_ref() {
        Some(oauth) => match oauth.authenticate(&headers, &state).await {
            Ok(principal) => Some(principal),
            Err(challenge) => return challenge,
        },
        None => None,
    };

    // `Json<Value>` already rejected non-JSON bodies; this only fails for a JSON value whose
    // shape can't be an envelope at all (e.g. a non-number/string `id`).
    let inbound: Inbound = match serde_json::from_value(body) {
        Ok(inbound) => inbound,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(rpc::failure_no_id(&RpcError::parse_error())),
            )
                .into_response();
        }
    };

    match inbound.kind() {
        // A fire-and-forget notification carries no reply body.
        MessageKind::Notification => StatusCode::ACCEPTED.into_response(),
        // A client→server response would answer a server-initiated request — dead traffic as of
        // 2026-07-28 (sampling/elicitation no longer rides a stream; see this module's top-level
        // doc), so there is nothing left to route it to. Ack it like any other notification
        // rather than erroring: a client that hasn't caught up yet shouldn't see a rejection for
        // a message shape the *previous* revision asked it to send.
        MessageKind::Response => StatusCode::ACCEPTED.into_response(),
        // Malformed: answer an id'd one with an error, ack an id-less one.
        MessageKind::Invalid => match &inbound.id {
            Some(id) => {
                let err = RpcError::invalid_request("not a valid JSON-RPC request");
                (StatusCode::BAD_REQUEST, Json(rpc::failure(id, &err))).into_response()
            }
            None => StatusCode::ACCEPTED.into_response(),
        },
        MessageKind::Request => {
            let id = inbound.id.clone().expect("a request has an id");
            let method = inbound.method.clone().unwrap_or_default();
            let params = inbound.params_or_empty();

            // Built here, right after method/params are known, so *every* request — including
            // `subscriptions/listen` (the longest-lived request in the protocol) and a legacy
            // client's `initialize` (whose -32022 diagnostic is otherwise invisible to any
            // inbound trace) — runs inside this span, not just the ordinary-dispatch path. See
            // `otel::request_span`'s doc.
            let span = crate::otel::request_span(&method, &params);

            // `subscriptions/listen`'s *response* is itself a long-lived SSE stream, not an
            // ordinary JSON-RPC result — handled entirely outside `dispatch`, which only ever
            // produces a `Value` (see this module's top-level doc). `listen` is synchronous, so
            // it's run inside the span via `in_scope` rather than `.instrument(...)` (which only
            // applies to a `Future`).
            if method == "subscriptions/listen" {
                return span.in_scope(|| {
                    match subscriptions::listen(
                        &headers,
                        &id,
                        &params,
                        // Ends on the process signal (`Mcp::routes`' own listener) **or**
                        // the app's shutdown token, whichever comes first.
                        subscriptions::either_shutdown(
                            server.subscribe_shutdown(),
                            state.shutdown(),
                        ),
                        &server,
                    ) {
                        Ok(response) => response,
                        Err(err) => reject(&id, &method, &headers, err),
                    }
                });
            }

            let facts = RequestFacts::new(
                &headers,
                connect.map(|Extension(ConnectInfo(addr))| addr.ip()),
                request_id.map(|Extension(r)| r.0),
            );
            let rpc_id = match &id {
                Id::Number(n) => n.to_string(),
                Id::String(s) => s.clone(),
            };
            match dispatch(
                &state, &server, &headers, policy, principal, &method, &params, rpc_id, facts,
            )
            .instrument(span)
            .await
            {
                Ok((result, notifications)) if notifications.is_empty() => {
                    Json(rpc::success(&id, result)).into_response()
                }
                Ok((result, notifications)) => stream_response(&id, result, notifications),
                Err(err) => reject(&id, &method, &headers, err),
            }
        }
    }
}

/// Log then answer a rejected request — the one place any routed request's [`RpcError`]
/// (`initialize`'s own refusal, an ordinary method's, or `subscriptions/listen`'s) becomes its
/// `Response`, so all three log identically instead of three near-copies drifting apart.
///
/// Issue #164: the server always computed a precise cause for a rejection — `-32020`
/// (`HeaderMismatch`) naming the header, `-32021` the missing capability, `-32022` the refused
/// revision, `-32602` the missing `_meta` key — and sent it to the client without ever writing
/// it down. An operator's access log saw only `status=400`, so telling the four apart (as #157
/// needed) meant capturing the client's own traffic. This logs the `code`, the `method`, and the
/// `MCP-Protocol-Version` header (`"(none)"` when absent) — enough to tell them apart from here.
///
/// **Never logged:** `params` (a `tools/call`'s `arguments` are application data, not a
/// diagnostic) and every header but this one — the endpoint is commonly OAuth-protected, and a
/// header is exactly where a bearer token rides. The response body is unchanged; this only adds
/// the log line the response already implied.
fn reject(id: &Id, method: &str, headers: &HeaderMap, err: RpcError) -> Response {
    let protocol_version = headers
        .get(protocol::HEADER_PROTOCOL_VERSION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("(none)");
    tracing::warn!(
        code = err.code,
        method,
        protocol_version,
        "MCP: rejected a request"
    );
    (http_status_for(&err), Json(rpc::failure(id, &err))).into_response()
}

/// Build the SSE response for a request whose handler queued at least one
/// `notifications/progress`/`notifications/message` (see [`McpCtx::progress`](crate::ctx::McpCtx::progress)/
/// [`McpCtx::log`](crate::ctx::McpCtx::log)): each queued notification, in order, followed by the
/// final JSON-RPC response — which, per the Streamable HTTP spec, "SHOULD terminate the stream",
/// so this stream ends right there rather than staying open like `subscriptions/listen`'s.
fn stream_response(id: &Id, result: Value, notifications: Vec<Value>) -> Response {
    let mut events: Vec<Result<Event, Infallible>> =
        notifications.iter().map(|n| Ok(sse_event(n))).collect();
    events.push(Ok(sse_event(&rpc::success(id, result))));
    let mut response = Sse::new(tokio_stream::iter(events)).into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

/// Serialize `value` to one SSE `data:` event — never fails in practice (a `serde_json::Value`
/// built entirely from this crate's own types always serializes), so a JSON encoding failure
/// falls back to a literal `null` payload rather than panicking. Mirrors
/// `McpServer::to_value`'s identical fallback policy.
fn sse_event(value: &Value) -> Event {
    let json = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    Event::default().data(json)
}

/// Reject a request whose `Origin` header the app's cross-origin policy calls invalid —
/// `Some(403 Forbidden)` to short-circuit [`handle`], `None` to proceed. Delegates entirely to
/// [`onrush_web::verify_origin`] (this module's top-level doc explains the policy it applies);
/// does nothing when the app's [`OriginConfig`] disabled the check.
fn enforce_origin(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    state: &AppState,
) -> Option<Response> {
    let config = state
        .get::<OriginConfig>()
        .cloned()
        .unwrap_or_default()
        .with_server_origin(state.host());
    if config.is_disabled() {
        return None;
    }
    // Browser self-consistency is insufficient for DNS rebinding: pin the
    // destination to the deployment authority, independently of Host.
    if headers.contains_key("host")
        || uri.authority().is_some()
        || headers.contains_key("origin")
        || headers.contains_key("sec-fetch-site")
    {
        let host = headers
            .get("host")
            .and_then(|h| h.to_str().ok())
            .or_else(|| uri.authority().map(|a| a.as_str()));
        if !host.is_some_and(|host| {
            onrush_web::origin::host_matches_configured_host(host, state.host())
        }) {
            tracing::warn!(
                configured_rush_host = ?state.host(),
                request_host = ?host,
                "MCP request rejected: the request Host header differs from the authority of \
                 RUSH_HOST (set RUSH_HOST to the public origin clients connect to, e.g. \
                 https://example.com)"
            );
            return Some((StatusCode::FORBIDDEN, "untrusted MCP destination").into_response());
        }
    }
    match verify_origin(method, headers, uri, &config) {
        Ok(()) => None,
        Err(err) => Some(err.into_response()),
    }
}

/// The HTTP status a JSON-RPC error maps to, per the spec's per-code requirements:
/// `-32601 Method not found` is `404` (distinguishing "this server doesn't have that method"
/// from a legacy HTTP+SSE server's unrelated `404`); `-32020/-32021/-32022` (header/capability/
/// version validation) and the standard `-32600`/-`32602`/`-32700` malformed-request codes are
/// `400`. Every other code (an application's own `-32603`/tool-level errors) keeps the `200` a
/// JSON-RPC-over-HTTP response conventionally uses — only the codes the spec explicitly pins to
/// a non-`200` status get one.
fn http_status_for(err: &RpcError) -> StatusCode {
    match err.code {
        rpc::METHOD_NOT_FOUND => StatusCode::NOT_FOUND,
        rpc::PARSE_ERROR
        | rpc::INVALID_REQUEST
        | rpc::INVALID_PARAMS
        | protocol::HEADER_MISMATCH
        | protocol::MISSING_REQUIRED_CLIENT_CAPABILITY
        | protocol::UNSUPPORTED_PROTOCOL_VERSION => StatusCode::BAD_REQUEST,
        _ => StatusCode::OK,
    }
}

/// Route an MCP method to its handler.
///
/// **Statelessness (2026-07-28):** there is no `initialize` handshake that establishes a
/// connection's protocol version/capabilities once. `initialize` itself is kept only as a
/// legacy-friendly stub — see [`initialize_error`] — and always fails, exempt from every other
/// check below (a legacy client sends none of this). Every other request must independently
/// declare its own `_meta` (parsed and validated by [`RequestMeta::parse`]) *and* carry the
/// matching transport headers ([`headers::check_method_and_name`],
/// [`headers::check_protocol_version`]) before it reaches a handler, per
/// <https://modelcontextprotocol.io/specification/2026-07-28/basic/index#meta> and
/// <https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http#request-metadata>.
///
/// Returns the JSON-RPC `result` alongside any request-scoped notifications a `tools/call`/
/// `resources/read`/`prompts/get` handler queued via `McpCtx::progress`/`McpCtx::log` — empty
/// for every other method, and for a handler that never calls either (see this module's
/// "Request-scoped notifications" doc section above).
///
/// **otel:** [`handle`] wraps this whole call (via `.instrument(...)`) in
/// [`otel::request_span`](crate::otel::request_span) — built once, right after the request's
/// method/params are known, so the span covers the `initialize` legacy-diagnostic path below too,
/// not just an ordinary routed call. With the `otel` feature on, that span is parented to any W3C
/// trace context the caller sent in `params._meta.traceparent`/`tracestate`, the same
/// [`opentelemetry::global`] propagator onrush-web's HTTP middleware already uses (see that
/// module's doc for why this reuses it rather than a second propagator instance).
#[allow(clippy::too_many_arguments)]
async fn dispatch(
    state: &AppState,
    server: &McpServer,
    headers: &HeaderMap,
    policy: Option<SharedPolicy>,
    principal: Option<OAuthPrincipal>,
    method: &str,
    params: &Value,
    rpc_id: String,
    facts: RequestFacts,
) -> Result<(Value, Vec<Value>), RpcError> {
    if method == "initialize" {
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        return match server.negotiate_legacy(requested) {
            Some(negotiated) => Ok((server.initialize_result(negotiated), Vec::new())),
            None => Err(initialize_error(server, params)),
        };
    }

    // Decided exactly once, here, and carried to everything downstream that needs to know this
    // request's era: the header-strictness choice two lines down (which itself travels, via
    // [`route`], all the way to [`McpServer::call_tool`]'s `Mcp-Param-{Name}` check),
    // [`legacy_request_meta`], and — passed to [`route`] undisturbed, alongside `strictness` — every
    // one of `call_tool`/`read_resource`/`get_prompt`'s two uses of it: reshaping `structuredContent`
    // for a client whose revision requires it to be an object, and refusing an `InputRequired`
    // outcome outright, since MRTR has nothing a legacy client's result schema can hold (issue
    // #175). Passing the answer down rather than having each site re-derive it from
    // `(server, headers, params)` is what keeps [`is_legacy_request`] the *only* place the era rule
    // itself lives — see its doc.
    let is_legacy = is_legacy_request(server, headers, params);

    // `Mcp::require_request_metadata` applies to modern requests only — see that method's doc.
    // A legacy client's era predates every one of these headers, so holding it to a MUST that
    // postdates its own revision wouldn't be strictness, it would be unreachability: `initialize`
    // exempt and passing, then every ordinary request refused for a header the client is
    // structurally incapable of sending. A legacy request is therefore always checked at
    // `WhenPresent`, regardless of the flag; only a modern request is held to it.
    let strictness = if is_legacy {
        Strictness::WhenPresent
    } else {
        server.header_strictness()
    };
    self::headers::check_method_and_name(headers, method, params, strictness)?;
    let meta = match legacy_request_meta(server, headers, params, is_legacy) {
        Some(meta) => meta?,
        None => RequestMeta::parse(params)?,
    };
    self::headers::check_protocol_version(headers, &meta.protocol_version, strictness)?;

    route(
        state, server, headers, policy, principal, method, params, meta, strictness, is_legacy,
        rpc_id, facts,
    )
    .await
}

/// The method-routing table proper, once every header/`_meta` check in [`dispatch`] has passed.
/// Split out only for readability — both run inside the same otel-parented span [`handle`]
/// builds around the whole [`dispatch`] call. `strictness` and `is_legacy` are [`dispatch`]'s
/// already-made era-aware choices, threaded through to every arm that needs one or both:
/// `strictness` reaches only [`McpServer::call_tool`], for its `Mcp-Param-{Name}` header check;
/// `is_legacy` reaches all three MRTR-capable methods — `call_tool`, `read_resource`,
/// `get_prompt` — for two different reasons depending on the outcome a handler returns. A
/// `Complete` tool result gets `is_legacy`'s original job, reshaping `structuredContent` for a
/// client whose revision requires it to be an object (see
/// [`ToolResult::for_legacy`](crate::protocol::ToolResult::for_legacy)). An `InputRequired`
/// result from any of the three gets `is_legacy`'s newer job: refusing outright, because no
/// legacy client's result schema has a place for `resultType: "input_required"` to land (see
/// `McpServer::input_required`, issue #175).
#[allow(clippy::too_many_arguments)]
async fn route(
    state: &AppState,
    server: &McpServer,
    headers: &HeaderMap,
    policy: Option<SharedPolicy>,
    principal: Option<OAuthPrincipal>,
    method: &str,
    params: &Value,
    meta: RequestMeta,
    strictness: Strictness,
    is_legacy: bool,
    rpc_id: String,
    facts: RequestFacts,
) -> Result<(Value, Vec<Value>), RpcError> {
    match method {
        "server/discover" => Ok((server.discover_result(), Vec::new())),
        "tools/list" => Ok((
            server.list_tools(is_legacy, principal.as_ref().map(|p| p.scopes.as_slice())),
            Vec::new(),
        )),
        "tools/call" => {
            let ctx = make_ctx(
                state,
                headers,
                policy,
                principal,
                meta,
                server.logging_enabled,
                rpc_id,
                facts,
            )
            .await;
            server
                .call_tool(ctx, headers, params, strictness, is_legacy)
                .await
        }
        "resources/list" => Ok((server.list_resources(), Vec::new())),
        "resources/templates/list" => Ok((server.list_resource_templates(), Vec::new())),
        "resources/read" => {
            let ctx = make_ctx(
                state,
                headers,
                policy,
                principal,
                meta,
                server.logging_enabled,
                rpc_id,
                facts,
            )
            .await;
            server.read_resource(ctx, params, is_legacy).await
        }
        "prompts/list" => Ok((server.list_prompts(), Vec::new())),
        "prompts/get" => {
            let ctx = make_ctx(
                state,
                headers,
                policy,
                principal,
                meta,
                server.logging_enabled,
                rpc_id,
                facts,
            )
            .await;
            server.get_prompt(ctx, params, is_legacy).await
        }
        other => Err(RpcError::method_not_found(other)),
    }
}

/// A **modern-only** server's answer to an `initialize` request — only reached when
/// [`Mcp::modern_only`](crate::builder::Mcp::modern_only) was called, since otherwise
/// [`McpServer::negotiate_legacy`] answers the handshake instead.
///
/// Per the versioning spec's backward-compatibility guidance, a modern-only server still **names
/// the protocol versions it supports** here, because a legacy client has no fall-forward mechanism
/// and "this message may be the only diagnostic they can surface to users". `requested` is read
/// from the legacy request shape's top-level `params.protocolVersion` (not `_meta`, which a legacy
/// client never sends).
///
/// It also logs, because the client-side error is the *user's* diagnostic and the operator gets
/// nothing otherwise: a merchant reporting "the connector says it failed" is unactionable unless
/// the server said which revision it turned away and that a setting governs it.
fn initialize_error(server: &McpServer, params: &Value) -> RpcError {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let client = params
        .get("clientInfo")
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    tracing::warn!(
        requested_version = %requested,
        client = %client,
        "MCP: refused an `initialize` handshake from a legacy client — this server is \
         modern-only because `Mcp::modern_only()` was called; drop that call to serve it"
    );
    protocol::unsupported_protocol_version_among(requested, &server.supported_versions())
}

/// Whether `params`/`headers` together describe a **modern**-shaped request — the boundary
/// [`is_legacy_request`] and [`legacy_request_meta`] build on. Two independent signals feed it,
/// either one enough on its own:
///
/// - **`_meta`'s own shape.** A `_meta` naming either of [`RequestMeta::parse`]'s two required
///   keys ([`protocol::META_PROTOCOL_VERSION`], [`protocol::META_CLIENT_CAPABILITIES`]) — see
///   [`legacy_request_meta`]'s doc for why *this*, not `_meta.is_some()`, is the usual
///   modern/legacy boundary. A `_meta` present but not even a JSON object (`null`, `42`, a bare
///   string) is malformed rather than legacy — no legacy client ever sends that, since a legacy
///   `_meta` is always an object, even an empty one — so it counts as modern too, which routes it
///   to [`RequestMeta::parse`]'s real diagnostic instead of silently serving it as legacy.
/// - **The `MCP-Protocol-Version` header, when `_meta` itself can't decide it.** An absent or
///   merely empty `_meta` is genuinely ambiguous on its own: it's what both a legacy client and a
///   modern one that forgot `_meta` entirely look like. No legacy client can send this header
///   naming a *modern* revision — the header didn't exist in its era — so when it does, that's
///   proof enough on its own: this is a broken modern request, not a legacy one, and belongs
///   under [`RequestMeta::parse`]'s keyed error rather than the legacy path's `-32022`.
fn is_modern_request(headers: &HeaderMap, params: &Value) -> bool {
    let meta_is_modern = match params.get("_meta") {
        None => false,
        Some(Value::Object(meta)) => {
            meta.contains_key(protocol::META_PROTOCOL_VERSION)
                || meta.contains_key(protocol::META_CLIENT_CAPABILITIES)
        }
        Some(_) => true,
    };
    meta_is_modern
        || headers
            .get(protocol::HEADER_PROTOCOL_VERSION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| protocol::PROTOCOL_VERSION.contains(&v))
}

/// Whether this request is **legacy** under `server`'s configuration — `false` when the server is
/// modern-only ([`Mcp::modern_only`](crate::builder::Mcp::modern_only)) or the request is
/// [modern-shaped](is_modern_request). The single place that decision is made: [`dispatch`] calls
/// this once per request and carries the answer to everything downstream that needs it (its own
/// header-strictness choice — which then travels, through [`route`], to
/// [`McpServer::call_tool`]'s `Mcp-Param-{Name}` check — and [`legacy_request_meta`]) rather than
/// each re-deriving it, which is exactly how two sites could end up disagreeing about the same
/// request.
fn is_legacy_request(server: &McpServer, headers: &HeaderMap, params: &Value) -> bool {
    server.legacy_enabled() && !is_modern_request(headers, params)
}

/// The [`RequestMeta`] for a **legacy** request — one whose era establishes the protocol version
/// once at `initialize` rather than on every request, so it either carries no `params._meta` at
/// all or carries one that predates the modern `_meta` shape entirely. `is_legacy` is
/// [`dispatch`]'s already-made [`is_legacy_request`] answer for this same request, passed in
/// rather than recomputed here.
///
/// `None` means this isn't a legacy request to serve (the server is modern-only, or `_meta` is
/// modern-shaped and the ordinary modern path applies); `Some(Err)` means it *is* legacy-shaped
/// but names a revision this server doesn't implement.
///
/// **Detecting legacy is not "no `_meta`".** `_meta` predates 2026-07-28 — a legacy client has
/// used it since 2024-11-05, just for one reserved key: [`protocol::PROGRESS_TOKEN`]. So
/// [`is_modern_request`] checks for the modern shape's own required keys,
/// [`protocol::META_PROTOCOL_VERSION`] and [`protocol::META_CLIENT_CAPABILITIES`]
/// ([`RequestMeta::parse`]'s two MUSTs), rather than for `_meta` itself: a `_meta` naming *either*
/// one, even alone and even otherwise malformed, is a client already speaking the modern shape and
/// belongs to the modern parser, not this function.
///
/// That "even alone" matters. A `_meta` with `clientCapabilities` but no `protocolVersion` is a
/// **broken modern** request, not a legacy one — it must fail with `RequestMeta::parse`'s own keyed
/// `-32602` naming the missing `protocolVersion`, not be silently reinterpreted as legacy and
/// served under capabilities the client never actually declared.
///
/// The version comes from `MCP-Protocol-Version`, which a legacy client "**MUST** include ... on
/// all subsequent requests". When it's absent the spec says to "assume protocol version
/// `2025-03-26`" — but that guidance is conditioned on the server having "no other way to identify
/// the version", and here there is one: onrush serves exactly one legacy revision, so a legacy
/// request can only be that revision. Assuming `2025-03-26` would mean refusing every headerless
/// request to resolve an ambiguity that doesn't exist, so this assumes the negotiated revision and
/// logs the client's omission instead.
///
/// Client capabilities are empty, and cannot be otherwise: they were declared once at `initialize`
/// and this server keeps no session to remember them in. The only feature that reads them is MRTR,
/// which is modern-only — so a legacy client is refused any `InputRequiredResult` outright, not
/// just the ones asking for a capability it never had the chance to declare (issue #175).
fn legacy_request_meta(
    server: &McpServer,
    headers: &HeaderMap,
    params: &Value,
    is_legacy: bool,
) -> Option<Result<RequestMeta, RpcError>> {
    if !is_legacy {
        return None;
    }
    let header_version = headers
        .get(protocol::HEADER_PROTOCOL_VERSION)
        .and_then(|v| v.to_str().ok());
    let negotiated = server.negotiate_legacy(None)?;
    let version = match header_version {
        Some(v) if protocol::LEGACY_PROTOCOL_VERSIONS.contains(&v) => v.to_string(),
        // "If the server receives a request with an invalid or unsupported
        // `MCP-Protocol-Version`, it MUST respond with `400 Bad Request`" — which is what
        // `http_status_for` maps `-32022` to.
        Some(v) => {
            return Some(Err(protocol::unsupported_protocol_version_among(
                v,
                &server.supported_versions(),
            )));
        }
        None => {
            tracing::debug!(
                assumed_version = %negotiated,
                "MCP: a legacy request omitted the required `MCP-Protocol-Version` header; \
                 assuming the one legacy revision this server serves"
            );
            negotiated.to_string()
        }
    };
    Some(Ok(RequestMeta {
        protocol_version: version,
        client_info: None,
        client_capabilities: protocol::ClientCapabilities::default(),
        log_level: None,
        progress_token: params
            .get("_meta")
            .and_then(|m| m.get(protocol::PROGRESS_TOKEN))
            .cloned(),
    }))
}

/// Build the per-call [`McpCtx`]: resolve the onrush session + actor from the request headers and
/// carry the edge policy plus the request's already-validated `_meta`. A validated OAuth token's
/// subject + scopes are the principal when present; otherwise the session cookie's actor is used
/// (and scopes are empty, and [`McpCtx::token`] is `None` — there is no token to have claims at
/// all). The session-cookie fallback resolves through [`actor_from_session_checked`], so an
/// installed `SharedSessionAuthVerifier` (e.g. `onrush_auth`'s `auth_version` check) rejects a
/// revoked session here too — a session-authenticated tool call is the same "stolen cookie" gap
/// issue #187 describes for the AS, just reached without going through `/authorize` at all.
/// `logging_enabled` is `server.logging_enabled`
/// ([`Mcp::logging`](crate::builder::Mcp::logging)'s flag) — see
/// [`McpCtx::log`](crate::ctx::McpCtx::log)'s docs for why it travels this far.
#[allow(clippy::too_many_arguments)]
async fn make_ctx(
    state: &AppState,
    headers: &HeaderMap,
    policy: Option<SharedPolicy>,
    principal: Option<OAuthPrincipal>,
    meta: RequestMeta,
    logging_enabled: bool,
    rpc_id: String,
    facts: RequestFacts,
) -> McpCtx {
    use sha2::{Digest, Sha256};
    let credential_binding = principal
        .as_ref()
        .and_then(|_| headers.get("authorization"))
        .map(|header| {
            Sha256::digest(header.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        });
    let session = session_from_state(headers, state);
    let (actor, scopes, token) = match principal {
        Some(p) => (
            p.actor,
            p.scopes,
            Some(TokenInfo::new(p.issued_at, p.auth_time)),
        ),
        None => (
            actor_from_session_checked(&session, state).await,
            Vec::new(),
            None,
        ),
    };
    // A token user is resolved here, so the roles are the ones of this call: a token carries an
    // identity, never a role.
    let actor = state.repo().resolve_actor_or_closed(actor).await;
    McpCtx::new(
        state.clone(),
        session,
        actor,
        scopes,
        token,
        policy,
        Some(rpc_id),
        meta,
        logging_enabled,
    )
    .with_request_facts(facts)
    .with_credential_binding(credential_binding)
}
