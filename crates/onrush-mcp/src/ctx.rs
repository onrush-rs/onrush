//! [`McpCtx`] — the per-call context every tool, resource, and prompt handler receives.
//!
//! It bundles the things a handler needs from the request without making each handler dig
//! through axum extractors: the shared [`AppState`] (and thus the [`Repo`]), *who* is calling
//! ([`Actor`], resolved from the OAuth token or the session), the granted OAuth `scopes`, and
//! the onrush [`Session`].
//!
//! **No server→client peer (2026-07-28).** Earlier revisions gave a handler a `peer` handle for
//! *asking* the client something (sampling/elicitation) over a live SSE stream; that stream (and
//! the sessions it was scoped to) no longer exists in this protocol revision — see
//! `transport::mod`'s module doc for the removal and its migration path. A tool that needs the
//! client's LLM or user input instead returns an
//! [`InputRequiredResult`](crate::protocol::InputRequiredResult) (Multi Round-Trip Requests —
//! see the [`mrtr`](crate::mrtr) module): mint its `requestState` with
//! [`mint_request_state`](McpCtx::mint_request_state) below, and read what the client's retry
//! sent back with [`input_response`](McpCtx::input_response)/[`request_state`](McpCtx::request_state).
//!
//! **Request-scoped *telling* the client something is back, in a new shape.**
//! [`progress`](McpCtx::progress) and [`log`](McpCtx::log) (**Deprecated**, see its own docs)
//! queue a `notifications/progress`/`notifications/message` that the transport replays on *this
//! call's own* response stream, immediately before the final result — never on the unrelated,
//! long-lived `subscriptions/listen` stream. This is a one-shot buffer
//! (`Vec<Value>` behind a `Mutex`, drained once by the transport after the handler returns), not
//! a live push: nothing is written to the client until the handler completes, so notifications
//! queued before a handler subsequently returns `Err(RpcError)` are never delivered — same
//! caveat that comes with running the whole handler to completion before assembling any
//! response, and worth knowing if you're timing something off it.

use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use onrush_core::{Actor, AnyId, Error, Result};
use onrush_orm::Repo;
use onrush_web::authz::{Action, AuthzContext, ResourceRef, SharedPolicy, enforce};
use onrush_web::{AppState, Session};

use crate::protocol::{ClientCapabilities, Implementation, LoggingLevel, RequestMeta};
use crate::rpc::RpcError;

/// Context passed to every MCP handler. Cheap to clone (an `Arc` bump plus a small `Vec`).
#[derive(Clone)]
pub struct McpCtx {
    state: AppState,
    actor: Actor,
    scopes: Vec<String>,
    session: Session,
    policy: Option<SharedPolicy>,
    request_id: Option<String>,
    /// The verified access token's claims beyond subject/scopes (`None` for a session/no-auth
    /// call — see [`token`](Self::token)'s docs).
    token: Option<TokenInfo>,
    /// This call's validated per-request `_meta` (2026-07-28 statelessness — every request
    /// declares its own protocol version/capabilities, so this is populated for every handler
    /// invocation, never left over from a prior call). Exposed via [`client_info`](Self::client_info)
    /// and [`client_capabilities`](Self::client_capabilities): the seam
    /// [`mrtr::check_capabilities`](crate::mrtr::check_capabilities) reads from
    /// (`-32021 MissingRequiredClientCapability`) instead of re-touching every dispatch arm.
    meta: RequestMeta,
    /// This call's MRTR method binding (`"tools/call"` / `"resources/read"` / `"prompts/get"`;
    /// empty for a ctx that never goes through [`with_mrtr`](Self::with_mrtr) — none of the
    /// other dispatch methods build one) — see [`mint_request_state`](Self::mint_request_state).
    mrtr_method: &'static str,
    /// This call's salient parameters, as [`with_mrtr`](Self::with_mrtr) set them — what a
    /// minted `requestState` binds to, and what a retry's `requestState` is checked against.
    mrtr_salient: Value,
    /// This call's already-verified `requestState` `data`, when the client's retry carried one.
    mrtr_state: Option<Value>,
    pub(crate) credential_binding: Option<String>,
    /// This call's `inputResponses`, when the client's retry carried one.
    mrtr_input_responses: Option<Value>,
    /// Notifications queued by [`progress`](Self::progress)/[`log`](Self::log), drained by the
    /// transport once this call's handler returns (see the module doc's "Request-scoped
    /// *telling* the client something is back" section). Shared (not owned) so a clone taken
    /// before handing `self` to a handler still observes what the handler queued through its own
    /// clone — see [`take_notifications`](Self::take_notifications).
    notifications: Arc<Mutex<Vec<Value>>>,
    /// Whether this server called [`Mcp::logging`](crate::builder::Mcp::logging) — the third,
    /// structural gate on [`log`](Self::log) (alongside the request's own `_meta.logLevel` and
    /// the emitted level being at or above it). Without this, a server that never opted in cannot
    /// advertise `capabilities.logging` and emit `notifications/message` out of sync with each
    /// other: see [`log`](Self::log)'s docs.
    logging_enabled: bool,
    /// The curated HTTP facts of this call (see [`RequestFacts`]); empty for a framework call.
    facts: Arc<RequestFacts>,
    /// Flips to `true` when this call is abandoned (see [`cancelled`](Self::cancelled)).
    /// Shared by every clone of the context; the sender lives in the context, so the channel
    /// never closes while a handler can still observe it.
    cancel: Arc<tokio::sync::watch::Sender<bool>>,
}

/// Trips a call's [`McpCtx::cancelled`] signal on drop; see [`McpCtx::cancel_guard`].
pub(crate) struct CancelGuard(Option<Arc<tokio::sync::watch::Sender<bool>>>);

impl CancelGuard {
    /// The call finished normally: dropping this guard no longer cancels.
    pub(crate) fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            tx.send_replace(true);
        }
    }
}

/// Request facts a handler may read, deliberately curated: only an allowlist of headers is
/// kept (never `authorization`, `cookie`, or anything else credential-shaped), and the client
/// address is the TCP peer, never a spoofable forwarding header.
#[derive(Debug, Default, Clone)]
pub(crate) struct RequestFacts {
    pub(crate) headers: axum::http::HeaderMap,
    pub(crate) client_ip: Option<std::net::IpAddr>,
    pub(crate) http_request_id: Option<String>,
}

/// Headers [`McpCtx::header`] answers for.
const HEADER_ALLOWLIST: &[&str] = &[
    "accept-language",
    "user-agent",
    "origin",
    "referer",
    "x-request-id",
    "mcp-protocol-version",
];

impl RequestFacts {
    pub(crate) fn new(
        headers: &axum::http::HeaderMap,
        client_ip: Option<std::net::IpAddr>,
        http_request_id: Option<String>,
    ) -> Self {
        let mut kept = axum::http::HeaderMap::new();
        for name in HEADER_ALLOWLIST {
            for value in headers.get_all(*name) {
                kept.append(axum::http::HeaderName::from_static(name), value.clone());
            }
        }
        RequestFacts {
            headers: kept,
            client_ip,
            http_request_id,
        }
    }
}

impl McpCtx {
    /// Build a context. Internal: the transport constructs this per request, after
    /// [`RequestMeta::parse`] has already validated the call's `_meta`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        state: AppState,
        session: Session,
        actor: Actor,
        scopes: Vec<String>,
        token: Option<TokenInfo>,
        policy: Option<SharedPolicy>,
        request_id: Option<String>,
        meta: RequestMeta,
        logging_enabled: bool,
    ) -> Self {
        McpCtx {
            state,
            actor,
            scopes,
            session,
            token,
            policy,
            request_id,
            meta,
            mrtr_method: "",
            mrtr_salient: Value::Null,
            mrtr_state: None,
            credential_binding: None,
            mrtr_input_responses: None,
            notifications: Arc::new(Mutex::new(Vec::new())),
            logging_enabled,
            facts: Arc::new(RequestFacts::default()),
            cancel: Arc::new(tokio::sync::watch::channel(false).0),
        }
    }

    /// Completes when this call is abandoned: the client disconnected before the response was
    /// sent, the call hit its [timeout](crate::Mcp::tool_timeout), or the handler panicked. Never
    /// completes for a call that finishes normally.
    ///
    /// A client's `notifications/cancelled` does not trip it yet (planned with M5, which makes
    /// in-flight calls cancellable by id); until then only disconnect, timeout and panic do.
    ///
    /// The handler future is dropped as soon as the call is abandoned, *before* this signal
    /// trips, so a `select!` inside the handler can never see it. It is for work that outlives
    /// the future: hand a clone of the context to a detached task and race the signal there.
    ///
    /// ```ignore
    /// let ctx = ctx.clone();
    /// tokio::spawn(async move {
    ///     tokio::select! {
    ///         () = background_work() => {}
    ///         () = ctx.cancelled() => { /* stop, release the external resource */ }
    ///     }
    /// });
    /// ```
    ///
    /// Cleanup that belongs to the handler itself belongs in a `Drop` guard, which runs when the
    /// future is dropped. A context built by [`for_framework_tools`](Self::for_framework_tools)
    /// is never cancelled.
    pub async fn cancelled(&self) {
        let mut rx = self.cancel.subscribe();
        // The sender is owned by `self`, so `wait_for` can only end by the flag turning true.
        let _ = rx.wait_for(|cancelled| *cancelled).await;
    }

    /// Whether the call has been abandoned (the synchronous form of [`cancelled`](Self::cancelled)).
    pub fn is_cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    /// A guard that marks this call cancelled when dropped, unless [`CancelGuard::disarm`]ed
    /// first. The server holds one across a handler future, so dropping that future (the
    /// client went away, the timeout fired) trips [`cancelled`](Self::cancelled).
    pub(crate) fn cancel_guard(&self) -> CancelGuard {
        CancelGuard(Some(self.cancel.clone()))
    }

    pub(crate) fn with_request_facts(mut self, facts: RequestFacts) -> Self {
        self.facts = Arc::new(facts);
        self
    }

    pub(crate) fn with_credential_binding(mut self, binding: Option<String>) -> Self {
        self.credential_binding = binding;
        self
    }

    /// A context for **in-process, framework-internal** tool invocation — no HTTP request
    /// behind it, no client on the other end.
    ///
    /// The dev agent (`onrush_introspect::agent`) is the one caller: it runs the same
    /// [`ToolDef`](crate::tool::ToolDef) handlers the MCP transport runs, but reaches them
    /// directly from a Rust loop instead of through a JSON-RPC dispatch, so there is no
    /// request to build a ctx from. Rather than make `new` public (it takes
    /// nine arguments, most of which only the transport can supply meaningfully), this is a
    /// narrow constructor whose defaults are all "there is no caller":
    ///
    /// * [`Actor::System`] — a trusted internal caller, per that variant's own contract
    ///   ("set it deliberately in code; it is never produced from external input"). This is
    ///   **not** an authorization bypass to reach for casually: the only routes that build
    ///   one of these are dev-gated (see `onrush_introspect::agent`'s module doc for the
    ///   layers), and the tools it reaches are the same read-only introspection tools the
    ///   MCP endpoint already refuses to run outside development.
    /// * An empty [`Session`], no scopes, no token, and no policy — nothing here came from a
    ///   cookie or a bearer token, so claiming otherwise would be a lie a handler might act on.
    /// * No `request_id`: there is no request. A handler that logs one gets `None`, which is
    ///   the honest answer rather than a synthesized id that correlates to nothing.
    ///
    /// The `_meta` is this server's own current protocol version with default capabilities,
    /// so a handler that consults [`client_capabilities`](Self::client_capabilities) sees
    /// "nothing declared" and refuses rather than assuming a capability no client promised.
    /// `logging_enabled` is `false` for the same reason: there is no stream to log onto.
    pub fn for_framework_tools(state: AppState) -> Self {
        McpCtx::new(
            state,
            Session::empty(),
            Actor::System,
            Vec::new(),
            None,
            None,
            None,
            RequestMeta {
                protocol_version: crate::protocol::PROTOCOL_VERSION[0].to_string(),
                client_info: None,
                client_capabilities: ClientCapabilities::default(),
                log_level: None,
                progress_token: None,
            },
            false,
        )
    }

    /// Attach this call's MRTR binding: internal, called only by
    /// [`mrtr::attach`](crate::mrtr::attach) once it has verified any incoming `requestState`
    /// against `method`/`salient`.
    pub(crate) fn with_mrtr(
        mut self,
        method: &'static str,
        salient: Value,
        state: Option<Value>,
        input_responses: Option<Value>,
    ) -> Self {
        self.mrtr_method = method;
        self.mrtr_salient = salient;
        self.mrtr_state = state;
        self.mrtr_input_responses = input_responses;
        self
    }

    /// The calling client's self-reported identity, when this request's `_meta` declared one
    /// (`io.modelcontextprotocol/clientInfo` is a SHOULD, not a MUST — many callers omit it).
    /// Unverified: display/logging only, never a security decision.
    pub fn client_info(&self) -> Option<&Implementation> {
        self.meta.client_info.as_ref()
    }

    /// The capabilities this request's `_meta` declared
    /// (`io.modelcontextprotocol/clientCapabilities`, required on every request). A handler that
    /// needs a capability the caller didn't declare should refuse rather than assume it.
    pub fn client_capabilities(&self) -> &ClientCapabilities {
        &self.meta.client_capabilities
    }

    /// The shared application state.
    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// The zone of the app (`RUSH_TIME_ZONE`), the same as `state.time_zone()` in a handler.
    pub fn time_zone(&self) -> onrush_core::time::TimeZone {
        self.state.time_zone()
    }

    /// The clock of the app: the system clock, except in a test that set another.
    pub fn clock(&self) -> onrush_core::Clock {
        self.state.clock()
    }

    /// Now, as Unix seconds, by the [clock](Self::clock) of the app.
    pub fn now(&self) -> i64 {
        self.state.now()
    }

    /// The local day that holds now, in the zone of the app, by the clock of the app. The same
    /// as `state.today()` in a handler: `ctx.today().range()` is "today's" epoch range.
    pub fn today(&self) -> onrush_core::time::LocalDay {
        self.state.today()
    }

    /// The database repository — the common case (`ctx.repo().query::<Post>()…`).
    pub fn repo(&self) -> &Repo {
        self.state.repo()
    }

    /// The request's onrush session (an empty one for a token/Bearer client with no cookie).
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// *Who* is calling — resolved from the OAuth token's subject (later phases) or, today,
    /// from the session cookie. Feed this into `onrush_web::authz::enforce` for per-actor
    /// authorization.
    pub fn actor(&self) -> Actor {
        self.actor
    }

    /// The OAuth scopes granted to this call (empty when the endpoint has no OAuth).
    pub fn scopes(&self) -> &[String] {
        &self.scopes
    }

    /// Whether a given OAuth scope was granted.
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }

    /// Require an OAuth scope, returning a `403` error when it is missing. Call at the top of
    /// a tool that needs a specific grant: `ctx.require_scope("orders:refund")?;`. The server
    /// checks the scope of each tool's class (see [`ToolScope`](crate::ToolScope)) before the tool
    /// runs, so call this only for a scope beyond that class.
    pub fn require_scope(&self, scope: &str) -> Result<()> {
        if self.has_scope(scope) {
            Ok(())
        } else {
            Err(Error::forbidden(format!(
                "missing required scope `{scope}`"
            )))
        }
    }

    /// The verified access token's claims beyond the subject/scopes already exposed via
    /// [`actor`](Self::actor)/[`scopes`](Self::scopes) — `None` when this call wasn't
    /// authenticated by an OAuth access token at all (a session cookie, or an endpoint with no
    /// `.oauth(...)` configured).
    ///
    /// A [`TokenInfo`] view rather than a same-named method per claim (`token_issued_at()` today,
    /// `token_expires_at()`/`token_client_id()` whenever those turn out to be needed too): a new
    /// claim gets a new accessor *on `TokenInfo`*, not a new method here. And rather than handing
    /// out onrush's own token-claims type
    /// ([`auth::token::TokenClaims`](crate::auth::token::TokenClaims)) directly: that struct is
    /// the built-in HMAC token's private wire format, free to change shape between releases, and
    /// it has no meaning at all for a token from an external IdP (`oauth-external`'s `JwtVerifier`
    /// never builds one) — `TokenInfo` is what both verifiers agree they can promise.
    pub fn token(&self) -> Option<&TokenInfo> {
        self.token.as_ref()
    }

    /// The authorization [`Policy`](onrush_web::authz::Policy) installed on the endpoint, if any
    /// (an axum `Extension`). The Resource-CRUD bridge consults it; most tools use
    /// [`authorize`](Self::authorize) or [`require_scope`](Self::require_scope) instead.
    pub fn policy(&self) -> Option<&SharedPolicy> {
        self.policy.as_ref()
    }

    /// Enforce the endpoint's [`Policy`](onrush_web::authz::Policy) for `action` on `resource`
    /// (with the call's [`Actor`]). With **no** policy installed this denies (secure by
    /// default), so a generated API is never accidentally world-open. `id` is `Some` for
    /// member actions (show/update/destroy on one record) and `None` for collection
    /// actions; it is the type-erased [`AnyId`] (`Int` for an `i64` key, `Uuid` for a `Uuid` key).
    /// `resource` is `ResourceRef::of::<R>()` for a resource type, or
    /// `ResourceRef::named("reports")` for a thing that has no resource type. The policy asks
    /// `resource.is::<R>()` or `resource.is_named("reports")`: the two never match each other.
    pub async fn authorize(
        &self,
        resource: ResourceRef,
        action: Action,
        id: Option<AnyId>,
    ) -> Result<()> {
        let cx = AuthzContext::with_actor(&self.session, self.actor).with_scopes(&self.scopes);
        enforce(self.policy.as_ref(), &cx, resource, action, id).await
    }

    /// Whether the app is running in development (controls e.g. introspection gating).
    pub fn is_dev(&self) -> bool {
        self.state.is_dev()
    }

    /// The JSON-RPC request id of this call, stringified (`7` and `"7"` both give `"7"`).
    /// `None` only for an in-process framework call, which has no request.
    pub fn request_id(&self) -> Option<&str> {
        self.request_id.as_deref()
    }

    /// The request's `Accept-Language` header, when present and valid text.
    pub fn accept_language(&self) -> Option<&str> {
        self.header("accept-language")
    }

    /// The TCP peer address of the HTTP request. This is the connection's peer, not a
    /// forwarding header, so behind a reverse proxy it is the proxy's address. `None` when the
    /// app was not served with connect info, and for a framework call.
    pub fn client_ip(&self) -> Option<std::net::IpAddr> {
        self.facts.client_ip
    }

    /// The HTTP correlation id that onrush's `observe` middleware assigned (the value of the
    /// `x-request-id` response header), as opposed to the JSON-RPC [`request_id`](Self::request_id).
    /// `None` when that middleware did not run.
    pub fn http_request_id(&self) -> Option<&str> {
        self.facts.http_request_id.as_deref()
    }

    /// A request header's value, answered only for an allowlist (`accept-language`,
    /// `user-agent`, `origin`, `referer`, `x-request-id`, `mcp-protocol-version`); any other
    /// name, notably `authorization` and `cookie`, gives `None`. Case-insensitive.
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        if !HEADER_ALLOWLIST.contains(&name.as_str()) {
            return None;
        }
        self.facts.headers.get(&name)?.to_str().ok()
    }

    /// Queue a `notifications/progress` on this call's own response stream — delivered
    /// immediately before the final result, never on the `subscriptions/listen`
    /// stream (see the module doc). A no-op when this call's `_meta` carried no
    /// [`PROGRESS_TOKEN`](crate::protocol::PROGRESS_TOKEN) — a progress notification is
    /// meaningless without the token the client used to opt in, so there is nothing to build.
    /// `progress` **MUST** increase with each call for the same request (the spec's own
    /// requirement) — onrush does not enforce this for you. Both `progress` and `total`, when
    /// non-finite (`NaN`/`±∞`), silently drop the whole call instead of emitting a value with no
    /// valid JSON encoding.
    ///
    /// A ctx-only `#[mcp_tool]` handler — the shape `docs/src/mcp.md`'s "Progress and
    /// (deprecated) logging" section shows verbatim, compiled here so that snippet can't rot
    /// silently if this method's or `#[mcp_tool]`'s ctx-only shape ever changes:
    ///
    /// ```
    /// use onrush_core::Result;
    /// use onrush_mcp::{McpCtx, ToolDef, mcp_tool};
    ///
    /// #[mcp_tool]
    /// async fn long_running(ctx: McpCtx) -> Result<String> {
    ///     ctx.progress(0.5, Some(1.0), Some("halfway there"));
    ///     // ... do the rest of the work ...
    ///     Ok("done".to_string())
    /// }
    ///
    /// // `#[mcp_tool]` turns the annotated fn into a `ToolDef` factory — the exact form
    /// // `Mcp::tool(long_running)` expects.
    /// let _: fn() -> ToolDef = long_running;
    /// ```
    pub fn progress(&self, progress: f64, total: Option<f64>, message: Option<&str>) {
        let Some(token) = self.meta.progress_token.clone() else {
            return;
        };
        if !progress.is_finite() || total.is_some_and(|t| !t.is_finite()) {
            return;
        }
        let mut params = json!({ "progressToken": token, "progress": progress });
        if let Some(total) = total {
            params["total"] = json!(total);
        }
        if let Some(message) = message {
            params["message"] = json!(message);
        }
        self.push_notification(crate::rpc::notification("notifications/progress", params));
    }

    /// Queue a `notifications/message` (Logging) on this call's own response stream.
    ///
    /// **Deprecated** as of MCP 2026-07-28 (SEP-2577): log to `stderr` (stdio transports) or
    /// emit [OpenTelemetry](https://opentelemetry.io/) instead of adopting Logging in a new
    /// server. Still fully functional during the deprecation window — see
    /// <https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/logging>.
    ///
    /// A no-op — structurally, not by convention — unless **all three** hold: (1) this server
    /// called [`Mcp::logging`](crate::builder::Mcp::logging) (the spec's Capabilities section:
    /// "servers that emit log message notifications MUST declare the `logging` capability" — a
    /// server that never opted in advertises no such capability, so it must never emit either);
    /// (2) this call's `_meta` carried [`META_LOG_LEVEL`](crate::protocol::META_LOG_LEVEL); and
    /// (3) `level` is at or above the level it requested. Together (1)+(2) enforce the spec's
    /// "servers MUST NOT emit `notifications/message` for a request that did not include this
    /// field" *and* the Capabilities MUST right here, so a handler that calls this unconditionally
    /// on every request — on a server that never called `.logging()` — can never violate either.
    #[deprecated(
        note = "Logging is deprecated as of MCP 2026-07-28 (SEP-2577) — log to stderr (stdio \
                transports) or emit OpenTelemetry instead; see \
                https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/logging"
    )]
    pub fn log(&self, level: LoggingLevel, logger: Option<&str>, data: Value) {
        if !self.logging_enabled {
            return; // Capabilities MUST: this server never declared `logging`.
        }
        let Some(requested) = self.meta.log_level else {
            return; // MUST NOT: this request never opted in.
        };
        if level < requested {
            return; // only "at or above the requested level".
        }
        let mut params = json!({ "level": level.as_str(), "data": data });
        if let Some(logger) = logger {
            params["logger"] = json!(logger);
        }
        self.push_notification(crate::rpc::notification("notifications/message", params));
    }

    /// Append one already-built JSON-RPC notification envelope to this call's queue.
    fn push_notification(&self, value: Value) {
        if let Ok(mut buf) = self.notifications.lock() {
            buf.push(value);
        }
    }

    /// Drain this call's queued notifications (empty when neither
    /// [`progress`](Self::progress) nor [`log`](Self::log) was ever called). Called once by the
    /// transport after the handler future returns, via a clone of `self` taken *before* handing
    /// the original to the handler — [`Clone`] shares this buffer (an `Arc`), so the clone
    /// observes everything the handler's own `self` queued.
    pub(crate) fn take_notifications(&self) -> Vec<Value> {
        self.notifications
            .lock()
            .map(|mut buf| std::mem::take(&mut *buf))
            .unwrap_or_default()
    }

    /// This call's whole `inputResponses` object, when the client's retry carried one (`None`
    /// on a first attempt, or on a method that isn't part of an MRTR round trip). Look up one
    /// entry by its server-assigned key with [`input_response`](Self::input_response).
    pub fn input_responses(&self) -> Option<&Value> {
        self.mrtr_input_responses.as_ref()
    }

    /// One entry of [`input_responses`](Self::input_responses) — the client's answer to one of
    /// a prior `InputRequiredResult`'s `inputRequests`, keyed the same way. `None` when there is
    /// no `inputResponses` at all, or it has no entry under `key`.
    pub fn input_response(&self, key: &str) -> Option<&Value> {
        self.mrtr_input_responses.as_ref()?.get(key)
    }

    /// This call's already-verified `requestState` payload, deserialized into `T` — the exact
    /// value a prior call passed to [`mint_request_state`](Self::mint_request_state), round-
    /// tripped through the client. `Ok(None)` when the client's retry carried no `requestState`
    /// (including a first attempt, which never has one). `Err` when it verified but its `data`
    /// doesn't deserialize as `T` — typically the handler's payload shape changed since the
    /// state was minted; treat this the same as "start the round trip over," not as a bug in
    /// the state itself (verification, including tamper/principal/TTL/request checks, already
    /// happened before the handler ever runs — see the [`mrtr`](crate::mrtr) module docs).
    pub fn request_state<T: DeserializeOwned>(&self) -> Result<Option<T>, RpcError> {
        match &self.mrtr_state {
            None => Ok(None),
            Some(data) => serde_json::from_value(data.clone()).map(Some).map_err(|e| {
                RpcError::invalid_params(format!(
                    "requestState verified but its payload does not deserialize into the \
                     expected shape: {e} — treat this as a fresh request rather than trusting \
                     partial data"
                ))
            }),
        }
    }

    /// Mint a signed `requestState` for an
    /// [`InputRequiredResult`](crate::protocol::InputRequiredResult) this call is about to
    /// return, expiring after [`mrtr::DEFAULT_REQUEST_STATE_TTL_SECS`](crate::mrtr::DEFAULT_REQUEST_STATE_TTL_SECS).
    /// Binds this call's method, salient parameters (tool name + arguments / resource uri /
    /// prompt name + arguments), and calling [`Actor`] — see the [`mrtr`](crate::mrtr) module
    /// docs for what that buys. `data` is opaque app state, handed back verbatim via
    /// [`request_state`](Self::request_state) on the client's retry.
    pub fn mint_request_state(&self, data: impl Serialize) -> Result<String, RpcError> {
        self.mint_request_state_with_ttl(data, crate::mrtr::DEFAULT_REQUEST_STATE_TTL_SECS)
    }

    /// Like [`mint_request_state`](Self::mint_request_state), with an explicit TTL in seconds
    /// instead of the default.
    pub fn mint_request_state_with_ttl(
        &self,
        data: impl Serialize,
        ttl_secs: u64,
    ) -> Result<String, RpcError> {
        let data = serde_json::to_value(data).map_err(|e| {
            RpcError::internal(format!("requestState payload failed to serialize: {e}"))
        })?;
        crate::mrtr::mint(
            self.state.secret(),
            self.actor,
            self.mrtr_method,
            &self.mrtr_salient,
            serde_json::json!({"credential": self.credential_binding, "data": data}),
            ttl_secs,
        )
    }
}

/// A read-only view of the verified access token's claims, beyond the subject/scopes already
/// available via [`McpCtx::actor`]/[`McpCtx::scopes`]. Returned by [`McpCtx::token`] — see that
/// method's docs for why this is a small view type rather than either a `token_issued_at()`-style
/// method per claim, or onrush's own token-claims struct.
#[derive(Debug, Clone, Copy)]
pub struct TokenInfo {
    issued_at: Option<i64>,
    auth_time: Option<i64>,
}

impl TokenInfo {
    /// Build the view the transport hands to [`McpCtx::new`] — internal, from an already-
    /// [verified](crate::auth::VerifiedToken) token; nothing outside this crate constructs one.
    /// `TokenInfo` itself is not `#[non_exhaustive]`-constrained the way `VerifiedToken` is (no
    /// outside code builds one), so growing this constructor's parameter list on a future claim
    /// is an internal, `pub(crate)`-only change — never a break for an app or a `TokenVerifier`
    /// implementor.
    pub(crate) fn new(issued_at: Option<i64>, auth_time: Option<i64>) -> Self {
        TokenInfo {
            issued_at,
            auth_time,
        }
    }

    /// When the access token authenticating this call was issued (`iat`, epoch seconds) —
    /// `None` when the verifier couldn't say. That happens for a real reason, not a bug: `iat`
    /// is OPTIONAL in RFC 7519, so a JWT from an external IdP (`oauth-external`'s `JwtVerifier`)
    /// may not carry one. onrush passes through exactly what the verifier certified and never
    /// substitutes a guess — see [`VerifiedToken::issued_at`](crate::auth::VerifiedToken) for the
    /// same rule one layer down, where it's enforced.
    ///
    /// **This is what credential-epoch binding is for.** A password change should kill
    /// credentials minted before it — onrush already gets this right for the session cookie
    /// (`Session` is re-issued on password change), but an OAuth access token is opaque to
    /// onrush: the "changed password" epoch is a column in *your* users table, not something this
    /// crate could check even if it wanted to. `iat` lets your app run the same check itself:
    ///
    /// ```
    /// use onrush_core::{Error, Result};
    /// use onrush_mcp::McpCtx;
    ///
    /// /// Reject a token minted before `pw_changed_secs` (the caller's stamped-at-password-change
    /// /// epoch) — the MCP equivalent of re-checking a session's issue time on every request.
    /// /// Fails closed: no token, or a token with no `iat` at all, is treated as stale too.
    /// fn require_fresh_credential(ctx: &McpCtx, pw_changed_secs: i64) -> Result<()> {
    ///     let issued_at = ctx.token().and_then(|t| t.issued_at());
    ///     match issued_at {
    ///         Some(iat) if iat >= pw_changed_secs => Ok(()),
    ///         _ => Err(Error::forbidden(
    ///             "this credential predates the last password change",
    ///         )),
    ///     }
    /// }
    /// ```
    ///
    /// **Scope of the guarantee:** this check kills access tokens minted before the change, so an
    /// already-issued token's exposure stops scaling with `access_ttl`. It does **not**, by
    /// itself, bound a refresh chain: the built-in AS stamps every rotated access token
    /// `iat = now` at the moment of rotation (that's the point of `iat` — it's *when this token*
    /// was minted), so a check against `issued_at()` alone lets a refresh token leaked before the
    /// password change keep minting passing access tokens after it. For that, compare against
    /// [`authorized_at()`](Self::authorized_at) instead — see its docs for why it doesn't have
    /// this gap. See "Credential-epoch binding" in the MCP guide for the full picture.
    pub fn issued_at(&self) -> Option<i64> {
        self.issued_at
    }

    /// The OIDC Core `auth_time` claim: when the end-user authentication that started this
    /// grant occurred — as opposed to [`issued_at()`](Self::issued_at), which is when *this
    /// particular token* was minted. The difference is the whole reason this accessor exists
    /// (issue #182): a refresh grant mints a brand-new access token — with a brand-new `iat` —
    /// on every rotation, but `auth_time` travels with the grant unchanged, because
    /// `grant_refresh` (`auth::builtin_as`) copies it straight from the presented refresh
    /// token's own `auth_time` rather than restamping it. So a refresh token leaked *before* a
    /// password change keeps producing access tokens whose `iat` looks fresh but whose
    /// `auth_time` still predates the change — and a check against `auth_time` catches that where
    /// a check against `iat` cannot.
    ///
    /// `None` under the same rule as `issued_at()` — a real "don't know", never a guess:
    /// `auth_time` is OPTIONAL in OIDC Core, so an external IdP may not send one; and a refresh
    /// token issued by onrush's own built-in AS *before* this field existed has none to carry
    /// forward. That second case matters for an app upgrading with live refresh tokens in the
    /// wild (`access_ttl`/`allow_refresh` shipped in 0.6.x): such a token's rotated access tokens
    /// read `auth_time` as `None` — which the fail-closed pattern below treats as stale — until
    /// the refresh token itself is replaced by a fresh authorization-code grant. See the
    /// CHANGELOG for this release.
    ///
    /// ```rust
    /// use onrush_core::{Error, Result};
    /// use onrush_mcp::McpCtx;
    ///
    /// /// Like `require_fresh_credential` (see `issued_at()`'s docs), but bounds the whole
    /// /// refresh chain, not just a single already-issued access token: a refresh token leaked
    /// /// before the password change is refused too, on its very next rotation.
    /// fn require_fresh_authentication(ctx: &McpCtx, pw_changed_secs: i64) -> Result<()> {
    ///     let auth_time = ctx.token().and_then(|t| t.authorized_at());
    ///     match auth_time {
    ///         Some(auth_time) if auth_time >= pw_changed_secs => Ok(()),
    ///         _ => Err(Error::forbidden(
    ///             "this credential's authentication predates the last password change",
    ///         )),
    ///     }
    /// }
    /// ```
    ///
    /// **Scope of the guarantee, built-in AS:** `auth_time` is only as trustworthy as the session
    /// cookie the built-in AS accepted when it stamped it. `handle_authorize`/`handle_consent`
    /// resolve that session with `onrush_web::authz::actor_from_session_checked`, which — same as
    /// the always-checked `iss`/PKCE/redirect-URI validation around it — rejects the session
    /// outright when an app-level session-revocation mechanism says it's no longer valid, so no
    /// `auth_time` is ever stamped from a cookie that fails the check (issue #187, closing the
    /// gap #182 documented but could not reach). In particular, `onrush_auth`'s `auth_version`
    /// (bumped by `revoke_sessions`, which is exactly what an app calls on a password change) is
    /// consulted when an app has installed `onrush_auth::SessionRevocationVerifier` as a
    /// `onrush_web::SharedSessionAuthVerifier` via `AppState::manage`. **That installation is
    /// opt-in** — an app that hasn't done it gets exactly the old, unchecked behavior: a session
    /// cookie stolen *before* a password change still authorizes a grant *after* it, and that
    /// grant's `auth_time` reads as fresh, so `require_fresh_authentication` above accepts it and
    /// the whole family carries that (falsely fresh) `auth_time` for its lifetime, rotation
    /// included. Installing the verifier is what turns this from "closes the *rotation* gap only"
    /// into "closes the *rotation* gap **and** the *stolen-session-cookie* gap" — see
    /// `onrush_web::authz::SessionAuthVerifier`'s docs for the trait, and this crate's
    /// `session_revocation` integration test for the end-to-end proof that a rejected session
    /// mints no `auth_time` at all: a session a `SessionAuthVerifier` has rejected gets no
    /// `code=` in the `/authorize` redirect, so `handle_authorize` never reaches the point where
    /// it would stamp one. That test stands in a self-contained fake `SessionAuthVerifier`
    /// (`RevocationList`) rather than calling `onrush_auth::revoke_sessions` — this crate
    /// deliberately doesn't depend on `onrush-auth` (see the test file's module doc) — so it
    /// proves every call site *consults and honors* an installed verifier, not the real
    /// `auth_version` comparison; that comparison has its own end-to-end tests, including against
    /// `revoke_sessions` itself, in `crates/onrush-auth/src/lib.rs`'s `checked_actor_resolution`
    /// tests.
    /// A session-authenticated `tools/call`/`resources/read`/`prompts/get` reached *without* going
    /// through `/authorize` at all is covered the same way, through the identical checked
    /// resolution in `make_ctx`'s session fallback — so this isn't only an AS-shaped fix.
    ///
    /// If your app doesn't install a verifier, the mitigations from before #187 still apply:
    /// bound the exposure with a short session-cookie lifetime, or gate the sensitive action with
    /// an `onrush_auth`-aware check (e.g. `onrush_auth::current_user`) in addition to
    /// `authorized_at()`, since that path has always consulted `auth_version` directly.
    pub fn authorized_at(&self) -> Option<i64> {
        self.auth_time
    }
}
