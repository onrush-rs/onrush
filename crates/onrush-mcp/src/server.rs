//! [`McpServer`] — the immutable registry the transport dispatches against.
//!
//! The [`Mcp`](crate::builder::Mcp) builder freezes into one of these (wrapped in an `Arc`)
//! and the transport hands it each request. It owns the registries — tools, readable
//! resources, and prompts — the server identity ([`ServerInfo`]), and an optional [`Guard`]
//! that runs before every `tools/call` (which `onrush-introspect` uses for its dev-gate).

use std::sync::Arc;

use axum::http::HeaderMap;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::ctx::McpCtx;
use crate::mrtr;
use crate::prompt::{self, PromptDef, PromptOutcome};
use crate::protocol::{
    CacheScope, ClientCapabilities, InputRequiredResult, ListCapability, META_SERVER_INFO,
    ResultType, ServerCapabilities, ServerInfo,
};
use crate::resource::{McpResourceDef, ResourceMatch, ResourceOutcome};
use crate::rpc::RpcError;
use crate::tool::{ToolDef, ToolOutcome};
use crate::transport::Strictness;

/// A pre-`tools/call` gate. Returning `Err(message)` turns the call into a tool error
/// (`isError: true`) carrying `message` — not a JSON-RPC error — so the model sees a normal,
/// explained refusal. Used for coarse, server-wide checks (dev-gating, a blanket scope).
pub(crate) type Guard = Arc<dyn Fn(&McpCtx) -> Result<(), String> + Send + Sync>;

/// The frozen MCP server the transport dispatches against.
pub struct McpServer {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) instructions: Option<String>,
    pub(crate) tools: Vec<ToolDef>,
    pub(crate) resources: Vec<McpResourceDef>,
    pub(crate) prompts: Vec<PromptDef>,
    pub(crate) guard: Option<Guard>,
    /// Which scope a token needs for each tool class.
    pub(crate) scopes: crate::builder::ScopePolicy,
    /// The OAuth Resource Server config, when the endpoint is token-protected.
    pub(crate) oauth: Option<Arc<crate::auth::OAuth>>,
    /// Whether [`Mcp::logging`](crate::builder::Mcp::logging) was called: gates both
    /// `capabilities().logging` (a MUST — see [`capabilities`](Self::capabilities)) and, via
    /// [`McpCtx`], whether [`McpCtx::log`](crate::ctx::McpCtx::log) can ever emit anything, so
    /// the two can never drift apart.
    pub(crate) logging_enabled: bool,
    /// Whether
    /// [`Mcp::require_request_metadata`](crate::builder::Mcp::require_request_metadata) was
    /// called: makes the 2026-07-28 request-metadata headers mandatory instead of
    /// validated-when-present. See `transport::headers`'s module doc.
    pub(crate) require_request_metadata: bool,
    /// Whether [`Mcp::modern_only`](crate::builder::Mcp::modern_only) was called: refuses
    /// `initialize` and serves only per-request-`_meta` clients. Off by default — see
    /// [`legacy_enabled`](Self::legacy_enabled).
    pub(crate) modern_only: bool,
    /// Flips to `true` when [`transport::shutdown::wait_for_shutdown_signal`](crate::transport)
    /// resolves (Ctrl-C/SIGTERM) — every open `subscriptions/listen` stream subscribes to this
    /// via [`subscribe_shutdown`](Self::subscribe_shutdown) to send its graceful-closure response
    /// before the process exits. See `transport::shutdown`'s module doc.
    pub(crate) shutdown: watch::Sender<bool>,
    pub(crate) subscription_slots: Arc<tokio::sync::Semaphore>,
    /// [`Mcp::tool_timeout`](crate::builder::Mcp::tool_timeout): the default limit on a handler.
    pub(crate) tool_timeout: Option<std::time::Duration>,
    /// [`Mcp::max_concurrent_calls`](crate::builder::Mcp::max_concurrent_calls): one permit per
    /// running `tools/call`/`resources/read`/`prompts/get`; `None` is unlimited.
    pub(crate) call_slots: Option<Arc<tokio::sync::Semaphore>>,
    /// [`Mcp::idempotency`](crate::builder::Mcp::idempotency): honour `_meta["idempotency-key"]`.
    pub(crate) idempotency: Option<onrush_web::idempotency::IdempotencyConfig>,
    /// The path that this server is mounted at (`.routes("/mcp")`). It is part of the scope of
    /// an idempotency key, so two mounts that share a tool name do not share keys.
    pub(crate) mount: String,
}

/// Why [`McpServer::run_limited`] did not produce the handler's output.
enum Refusal {
    /// Every concurrency slot was taken.
    Busy,
    /// The handler outlived its limit and was dropped.
    TimedOut(std::time::Duration),
}

impl Refusal {
    /// The message the client sees. `what` names the tool, resource or prompt.
    fn message(&self, what: &str) -> String {
        match self {
            Refusal::Busy => format!(
                "the server is busy, retry shortly: too many calls are running (`{what}` was not started)"
            ),
            Refusal::TimedOut(limit) => format!(
                "`{what}` timed out after {}; the work may be partly done, check before retrying",
                fmt_duration(*limit)
            ),
        }
    }
}

impl Refusal {
    /// The JSON-RPC error a resource or prompt call (which has no error result) is refused with:
    /// [`SERVER_BUSY`] or [`CALL_TIMED_OUT`].
    fn rpc_error(&self, what: &str) -> RpcError {
        let code = match self {
            Refusal::Busy => crate::protocol::SERVER_BUSY,
            Refusal::TimedOut(_) => crate::protocol::CALL_TIMED_OUT,
        };
        RpcError::new(code, self.message(what))
    }
}

fn fmt_duration(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms.is_multiple_of(1000) {
        format!("{}s", ms / 1000)
    } else {
        format!("{ms}ms")
    }
}

impl McpServer {
    /// Run a handler future under this server's limits: take a concurrency slot (refusing at
    /// once when none is free), apply `limit` (the tool's own, else the server default), and trip
    /// `ctx`'s [`cancelled`](McpCtx::cancelled) if the future is abandoned, by timeout or because
    /// the caller dropped it (client disconnect). The slot is an RAII permit held across the
    /// future, so every exit, including a panic, releases it.
    async fn run_limited<T, Fut>(
        &self,
        ctx: &McpCtx,
        limit: Option<std::time::Duration>,
        make: impl FnOnce() -> Fut,
    ) -> Result<T, Refusal>
    where
        Fut: std::future::Future<Output = T>,
    {
        let _permit = match &self.call_slots {
            Some(slots) => Some(slots.try_acquire().map_err(|_| Refusal::Busy)?),
            None => None,
        };
        let guard = ctx.cancel_guard();
        // The handler future is built here, after the permit is taken and the guard exists: a
        // hand-written handler's synchronous prologue (and anything it spawns) never runs for a
        // call refused as Busy, and the prologue's work sits inside the timeout's future.
        let fut = async move { make().await };
        // A zero limit means "no timeout", like the app's request timeout; a tool's own zero
        // therefore also switches the server default off for that tool.
        let out = match limit.or(self.tool_timeout).filter(|d| !d.is_zero()) {
            Some(limit) => tokio::time::timeout(limit, fut)
                .await
                .map_err(|_| Refusal::TimedOut(limit))?,
            None => fut.await,
        };
        guard.disarm();
        Ok(out)
    }

    /// A new [`watch::Receiver`] observing this server's shutdown flag — cloned once per
    /// `subscriptions/listen` call, never shared across calls (each stream needs its own cursor
    /// into the channel).
    pub(crate) fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// How this server validates the 2026-07-28 request-metadata headers on a **modern**
    /// request — the single place [`require_request_metadata`](Self::require_request_metadata)
    /// turns into a [`Strictness`], so the transport's `Mcp-Method`/`Mcp-Name`/
    /// `MCP-Protocol-Version` checks and [`call_tool`](Self::call_tool)'s `Mcp-Param-{Name}`
    /// check can never disagree about it.
    ///
    /// "On a modern request" is load-bearing: a legacy request is always checked at
    /// [`Strictness::WhenPresent`] regardless of what this returns, because its era predates
    /// every one of these headers — see `transport::dispatch`'s doc for where that composition
    /// happens and why `require_request_metadata` cannot reach backward into an era that has
    /// nothing for it to require.
    pub(crate) fn header_strictness(&self) -> Strictness {
        if self.require_request_metadata {
            Strictness::Required
        } else {
            Strictness::WhenPresent
        }
    }

    /// Whether this server serves [legacy](crate::protocol::LEGACY_PROTOCOL_VERSIONS)
    /// (`initialize`-handshake) clients as well as modern ones — on unless
    /// [`Mcp::modern_only`](crate::builder::Mcp::modern_only) was called.
    pub(crate) fn legacy_enabled(&self) -> bool {
        !self.modern_only
    }

    /// Every revision this server will serve, for `server/discover`'s `supportedVersions` and for
    /// the `data.supported` list on every version refusal.
    pub(crate) fn supported_versions(&self) -> Vec<&'static str> {
        crate::protocol::supported_versions(self.legacy_enabled())
    }

    /// The legacy revision to answer an `initialize` with, or `None` when this server is
    /// modern-only and the handshake gets a refusal instead.
    ///
    /// Version negotiation here is the *legacy* rule, which is not the modern one: "If the server
    /// supports the requested protocol version, it **MUST** respond with the same version.
    /// Otherwise, the server **MUST** respond with another protocol version it supports." So an
    /// unrecognized request doesn't fail — it's answered with our newest legacy revision, and the
    /// client decides (it "**SHOULD** disconnect" if it can't speak it). Erroring instead would
    /// break the one recovery path the legacy era has.
    pub(crate) fn negotiate_legacy(&self, requested: Option<&str>) -> Option<&'static str> {
        if !self.legacy_enabled() {
            return None;
        }
        let legacy = crate::protocol::LEGACY_PROTOCOL_VERSIONS;
        Some(
            requested
                .and_then(|r| legacy.iter().find(|v| **v == r).copied())
                .unwrap_or(legacy[0]),
        )
    }

    /// The `initialize` result for a legacy client, on the revision `negotiated` for it.
    ///
    /// Built raw rather than through [`finish_as`](Self::finish_as): `resultType` and the
    /// `CacheableResult` hints are modern-only fields, and the handshake response is the one place
    /// where emitting them would be gratuitous — a legacy client has no idea what they are, and
    /// this is its first look at the server.
    pub(crate) fn initialize_result(&self, negotiated: &str) -> Value {
        let mut result = json!({
            "protocolVersion": negotiated,
            "capabilities": self.capabilities(),
            "serverInfo": self.server_info(),
        });
        if let Some(instructions) = &self.instructions {
            result["instructions"] = json!(instructions);
        }
        result
    }
}

/// The `_meta` key of the idempotency key of a `tools/call`.
pub const META_IDEMPOTENCY_KEY: &str = "idempotency-key";
/// The `_meta` key that marks a replayed result.
pub const META_IDEMPOTENT_REPLAYED: &str = "idempotent-replayed";

/// The `_meta` key on a replayed result whose first result was too large to keep. The value
/// is `too-large`. The replay says that the first call succeeded and carries no result.
pub const META_IDEMPOTENT_RESPONSE_OMITTED: &str = "idempotent-response-omitted";

/// What the idempotency check decided for one call.
enum IdempotencyStep {
    /// Run the tool. `Some` holds the claim to settle afterwards.
    Run(Option<onrush_web::idempotency::Scope>),
    /// Answer with this tool error and do not run.
    Answer(String),
    /// Answer with the stored result.
    Replay(Value),
}

/// How to settle an idempotency claim after a tool returned.
#[derive(Clone, Copy)]
enum Settle {
    Store,
    Release,
    Unknown,
}

/// A tool that only reads. A key on it is ignored.
fn is_read_tool(tool: &ToolDef) -> bool {
    tool.scope == crate::tool::ToolScope::Read
        || tool
            .annotations
            .as_ref()
            .is_some_and(|a| a.read_only_hint == Some(true))
}

/// `ttlMs` for the four static registry listings (`tools/list`, `resources/list`,
/// `resources/templates/list`, `prompts/list`) and `server/discover`: onrush's registries are
/// fixed at build time (`.routes(...)` freezes them), so the same answer is correct for the
/// life of the process — an hour is a conservative, still-clearly-bounded freshness window
/// rather than claiming they never change.
const REGISTRY_TTL_MS: i64 = 3_600_000;

/// The default `ttlMs` for `resources/read`, when a resource didn't opt into
/// [`McpResourceDef::cache`]: a resource handler runs arbitrary app code against the caller's
/// [`McpCtx`], so onrush has no way to know whether its output is stable — `0` ("immediately
/// stale", the spec's own default-when-absent) is the conservative choice rather than guessing a
/// positive TTL that could serve a caller stale, wrong-caller-scoped data. An author who knows a
/// given resource is genuinely caller-independent widens this per-resource with
/// [`McpResourceDef::cache`] rather than onrush guessing on their behalf.
const READ_RESOURCE_TTL_MS: i64 = 0;

impl McpServer {
    /// The capabilities advertised by this server, derived from what's registered.
    ///
    /// `logging` is set precisely when [`Mcp::logging`](crate::builder::Mcp::logging) was called
    /// — the spec's Logging Capabilities section is a MUST ("servers that emit log message
    /// notifications MUST declare the `logging` capability"), and
    /// [`McpCtx::log`](crate::ctx::McpCtx::log) is structurally incapable of emitting anything
    /// unless that same flag is set (see its own docs), so this server can never advertise
    /// logging it doesn't back, or emit logging it didn't advertise.
    #[allow(deprecated)] // populating the deprecated-but-still-functional `logging` field is the point
    fn capabilities(&self) -> ServerCapabilities {
        ServerCapabilities {
            tools: (!self.tools.is_empty()).then(ListCapability::default),
            resources: (!self.resources.is_empty()).then(ListCapability::default),
            prompts: (!self.prompts.is_empty()).then(ListCapability::default),
            logging: self
                .logging_enabled
                .then(crate::protocol::EmptyCapability::default),
            ..Default::default()
        }
    }

    /// This server's identity (`serverInfo`).
    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: self.name.clone(),
            version: self.version.clone(),
        }
    }

    /// The `server/discover` result payload: `supportedVersions`, `capabilities`,
    /// `instructions` (when configured), and (via [`finish_cacheable`](Self::finish_cacheable))
    /// `_meta['io.modelcontextprotocol/serverInfo']`, `resultType`, `ttlMs`, and `cacheScope`.
    /// A [`CacheableResult`]: onrush's registries are static per process, so a long,
    /// publicly-shareable TTL is safe — the same answer is correct for every caller and doesn't
    /// change until the process restarts.
    ///
    /// [`CacheableResult`]: https://modelcontextprotocol.io/specification/2026-07-28/schema#cacheableresult
    pub(crate) fn discover_result(&self) -> Value {
        let mut result = json!({
            "supportedVersions": self.supported_versions(),
            "capabilities": self.capabilities(),
        });
        if let Some(instructions) = &self.instructions {
            result["instructions"] = json!(instructions);
        }
        self.finish_cacheable(result, REGISTRY_TTL_MS, CacheScope::Public)
    }

    /// Attach the two fields every MCP result now carries: `resultType` (always
    /// [`ResultType::Complete`] here — see that type's docs for the MRTR seam) and, when the
    /// result is a JSON object, `_meta['io.modelcontextprotocol/serverInfo']` (a SHOULD).
    /// Applied once by every method below, so no individual result builder hand-writes either
    /// field.
    fn finish(&self, result: Value) -> Value {
        self.finish_as(result, ResultType::Complete)
    }

    /// [`finish`](Self::finish), naming the `resultType` explicitly — [`input_required`](Self::input_required)
    /// is the one caller that passes [`ResultType::InputRequired`] instead of relying on the
    /// [`finish`](Self::finish)/[`finish_cacheable`](Self::finish_cacheable) shorthands, which
    /// are always [`ResultType::Complete`].
    ///
    /// `pub(crate)` (rather than private, like every other builder here) because
    /// [`subscriptions::listen`](crate::transport::subscriptions::listen) also calls this
    /// directly for the `subscriptions/listen` graceful-closure response — the one JSON-RPC
    /// result built outside `dispatch`, which would otherwise be the one result in the crate to
    /// hand-write its `_meta` and skip `serverInfo`.
    pub(crate) fn finish_as(&self, mut result: Value, kind: ResultType) -> Value {
        if let Value::Object(map) = &mut result {
            map.insert("resultType".to_string(), json!(kind.as_str()));
            let meta = map.entry("_meta").or_insert_with(|| json!({}));
            if let Value::Object(meta_map) = meta {
                meta_map.insert(
                    META_SERVER_INFO.to_string(),
                    serde_json::to_value(self.server_info()).unwrap_or(Value::Null),
                );
            }
        }
        result
    }

    /// [`finish_as`](Self::finish_as) (always as [`ResultType::Complete`]) plus the
    /// [`CacheableResult`] hints (`ttlMs`, `cacheScope`) the caching spec requires on
    /// `server/discover`, the four `.../list` operations, and `resources/read` — see
    /// <https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/caching>.
    /// Only stamped on a `"complete"` result: an MRTR `"input_required"` interim result must
    /// carry no caching hints per that same spec, which is why [`input_required`](Self::input_required)
    /// never calls this — it goes through [`finish_as`](Self::finish_as) directly.
    ///
    /// [`CacheableResult`]: https://modelcontextprotocol.io/specification/2026-07-28/schema#cacheableresult
    fn finish_cacheable(&self, result: Value, ttl_ms: i64, scope: CacheScope) -> Value {
        let mut result = self.finish_as(result, ResultType::Complete);
        if let Value::Object(map) = &mut result
            && map.get("resultType") == Some(&json!(ResultType::Complete.as_str()))
        {
            map.insert("ttlMs".to_string(), json!(ttl_ms));
            map.insert("cacheScope".to_string(), json!(scope.as_str()));
        }
        result
    }

    /// Finish an [`InputRequiredResult`] a handler returned: reject it (`-32021`) if it asks for
    /// a capability `caps` didn't declare (MRTR Server Requirement #7) or if the caller is
    /// legacy, otherwise wrap it as a `resultType: "input_required"` result. Shared by
    /// `call_tool`/`read_resource`/`get_prompt` — the only three methods MRTR permits (spec:
    /// Supported Requests).
    ///
    /// The `is_legacy` check runs *after* `check_capabilities`, not instead of it, and the order
    /// is load-bearing. A legacy caller asking for elicitation fails both, and the capability
    /// error is the better one: it names what to declare, in the same words a modern client
    /// missing that capability would get, so the diagnostic doesn't shift meaning with the
    /// caller's era. Only the case `check_capabilities` correctly passes — an empty
    /// `inputRequests` carrying just a `requestState` — reaches the era check.
    ///
    /// That gap is what #175 was. A legacy client received `resultType: "input_required"` with
    /// no `content`, which its revision requires, so its own validator rejected a tool that had
    /// already run. Refusing rather than degrading to a tool error is deliberate:
    /// `ReadResourceResult` and `GetPromptResult` carry no `isError` channel, so a soft result
    /// would have to fabricate `contents`/`messages` — reporting success for work not done.
    fn input_required(
        &self,
        result: InputRequiredResult,
        caps: &ClientCapabilities,
        is_legacy: bool,
    ) -> Result<Value, RpcError> {
        mrtr::check_capabilities(&result, caps)?;
        if is_legacy {
            return Err(mrtr::refuse_legacy_input_required());
        }
        let payload = result.to_value()?;
        Ok(self.finish_as(payload, ResultType::InputRequired))
    }

    // --- tools ---------------------------------------------------------------

    /// The `tools/list` result payload. A [`CacheableResult`]: the registry is fixed at
    /// `.routes(...)` time and identical for every caller, so `"public"` is safe.
    ///
    /// [`CacheableResult`]: https://modelcontextprotocol.io/specification/2026-07-28/schema#cacheableresult
    ///
    /// `legacy` withholds `outputSchema` (see [`Tool::for_legacy`](crate::protocol::Tool)).
    pub(crate) fn list_tools(&self, legacy: bool, token_scopes: Option<&[String]>) -> Value {
        // A token sees only the tools its scopes allow, so the answer depends on the caller:
        // it is `private` whenever a scope could hide a tool, `public` otherwise.
        let filtered =
            token_scopes.is_some() && self.tools.iter().any(|t| self.needed_scope(t).is_some());
        let tools: Vec<Value> = self
            .tools
            .iter()
            .filter(|t| token_scopes.is_none_or(|have| self.missing_scope(t, have).is_none()))
            .map(|t| t.descriptor_value(legacy))
            .collect();
        let cache = if filtered {
            CacheScope::Private
        } else {
            CacheScope::Public
        };
        self.finish_cacheable(json!({ "tools": tools }), REGISTRY_TTL_MS, cache)
    }

    /// The scope a token needs for `tool`, if any.
    fn needed_scope<'a>(&'a self, tool: &'a ToolDef) -> Option<&'a str> {
        self.scopes.needed(tool)
    }

    /// The scope `tool` needs that `have` lacks, if any.
    fn missing_scope<'a>(&'a self, tool: &'a ToolDef, have: &[String]) -> Option<&'a str> {
        self.needed_scope(tool)
            .filter(|needed| !have.iter().any(|s| s == needed))
    }

    /// Handle a `tools/call`: run the guard, find the tool, validate any `x-mcp-header`-declared
    /// parameter headers against `headers`, invoke it, and serialize the outcome. A
    /// missing/unknown tool or malformed `params` is a JSON-RPC error (`-32602`); a header that
    /// disagrees with the body is `-32020` (`HeaderMismatch`); an execution failure is a tool
    /// error inside an otherwise-`Ok` result. A handler may instead return
    /// [`ToolOutcome::InputRequired`] (Multi Round-Trip Requests) — see [`mrtr`]. The second
    /// element of a successful return is any `notifications/progress`/`notifications/message`
    /// the handler queued via [`McpCtx::progress`]/[`McpCtx::log`] — empty for a handler that
    /// never calls either, which is every handler predating this batch, so the transport's
    /// existing single-JSON-object response shape is unaffected unless a handler opts in.
    ///
    /// `strictness` is the one `transport::dispatch` already computed for this request's era —
    /// [`Strictness::WhenPresent`] for a legacy request (its era predates `Mcp-Param-{Name}`
    /// headers entirely), [`header_strictness`](Self::header_strictness) for a modern one —
    /// passed in rather than re-derived here, so the era→strictness rule lives in exactly one
    /// place and this check can never disagree with the transport's own header checks.
    ///
    /// `is_legacy` is that same `dispatch` computation's other output — [`Strictness`] governs
    /// only *request* header validation, and reusing it to also decide the *result*'s wire shape
    /// would make one enum answer two unrelated questions (a legacy request under
    /// `Mcp::require_request_metadata` is still `WhenPresent`, never `Required`, so `Strictness`
    /// alone can't even distinguish the eras this needs to). `is_legacy` is `transport::dispatch`'s
    /// already-made `is_legacy_request` answer, threaded down rather than re-derived, for the same
    /// reason `strictness` is: one place decides a request's era, everything downstream just reads
    /// the answer. See [`ToolResult::for_legacy`] for what it changes and why.
    pub(crate) async fn call_tool(
        &self,
        ctx: McpCtx,
        headers: &HeaderMap,
        params: &Value,
        strictness: Strictness,
        is_legacy: bool,
    ) -> Result<(Value, Vec<Value>), RpcError> {
        // Every `ToolResult` this method emits — the guard rejection just below and the
        // `Complete` arm at the end alike — leaves through this one era adaptation, so a new
        // exit path can't silently skip it. For the guard error it is identity today (an error
        // carries no `structuredContent`), but that is a property of `ToolResult::error`, not
        // of this call site.
        let adapt = |result: crate::protocol::ToolResult| {
            if is_legacy {
                result.for_legacy()
            } else {
                result
            }
        };

        // Server-wide gate (e.g. introspection's dev-gate) runs first, as a tool error.
        if let Some(guard) = &self.guard
            && let Err(message) = guard(&ctx)
        {
            return Ok((
                self.finish(to_value(adapt(crate::protocol::ToolResult::error(message)))),
                Vec::new(),
            ));
        }

        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("missing tool `name`"))?;
        let tool = self
            .tools
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| RpcError::invalid_params(format!("unknown tool `{name}`")))?;

        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        // The scope of the tool's class. Only a call that came in on an access token is
        // checked: a session-cookie call carries no scopes.
        if ctx.token().is_some()
            && let Some(missing) = self.missing_scope(tool, ctx.scopes())
        {
            return Ok((
                self.finish(to_value(adapt(crate::protocol::ToolResult::error(
                    format!(
                        "the token is missing the scope `{missing}` that tool `{name}` requires"
                    ),
                )))),
                Vec::new(),
            ));
        }

        crate::transport::check_param_headers(headers, &tool.input_schema, &args, strictness)?;

        let repo = ctx.repo().clone();
        // `_meta["idempotency-key"]` on a mutating tool: claim it, or answer from the store.
        let idem = match self.claim_idempotency(&ctx, tool, params, &args).await? {
            IdempotencyStep::Run(scope) => scope,
            IdempotencyStep::Answer(message) => {
                return Ok((
                    self.finish(to_value(adapt(crate::protocol::ToolResult::error(message)))),
                    Vec::new(),
                ));
            }
            IdempotencyStep::Replay(value) => return Ok((value, Vec::new())),
        };

        let salient = json!({ "name": name, "arguments": args });
        let ctx = match mrtr::attach(ctx, "tools/call", salient, params) {
            Ok(ctx) => ctx,
            Err(e) => {
                self.release_idempotency(&repo, &idem).await;
                return Err(e);
            }
        };
        let caps = ctx.client_capabilities().clone();
        let notify = ctx.clone();
        let outcome = match self
            .run_limited(&notify, tool.timeout, || (tool.handler)(ctx, args))
            .await
        {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(rpc)) => {
                // An internal error can come after the write committed: keep the key.
                if rpc.code == crate::rpc::INTERNAL_ERROR {
                    self.abandon_idempotency(&repo, &idem).await;
                } else {
                    self.release_idempotency(&repo, &idem).await;
                }
                return Err(rpc);
            }
            Err(refusal) => {
                // A call that was not started frees its key. A timeout keeps it as "unknown":
                // the work may be partly done, so a retry must not run it again.
                if matches!(refusal, Refusal::Busy) {
                    self.release_idempotency(&repo, &idem).await;
                } else {
                    self.abandon_idempotency(&repo, &idem).await;
                }
                let message = refusal.message(&tool.name);
                return Ok((
                    self.finish(to_value(adapt(crate::protocol::ToolResult::error(message)))),
                    notify.take_notifications(),
                ));
            }
        };
        let notifications = notify.take_notifications();
        let value = match outcome {
            ToolOutcome::Complete(mut result) => {
                // A tool that advertises an `outputSchema` must have every `structuredContent`
                // it sends conform to it ("Servers MUST provide structured results that
                // conform to this schema"), and the spec does not exempt `isError` results. An
                // error's `{"errors": ...}` payload never matches the success shape, and a
                // validating client turns the mismatch into a client-side exception that hides
                // the message. So an error result of such a tool carries its explanation in
                // `content` only (the text already lists the failing fields).
                if result.is_error && tool.output_schema.is_some() && !is_legacy {
                    result.structured_content = None;
                }
                let settle = if crate::macro_support::hides_server_error(&result) {
                    Settle::Unknown
                } else if result.is_error {
                    Settle::Release
                } else {
                    Settle::Store
                };
                let value = self.finish(to_value(adapt(result)));
                self.settle_idempotency(&repo, &idem, &value, settle).await;
                value
            }
            ToolOutcome::InputRequired(result) => {
                self.release_idempotency(&repo, &idem).await;
                self.input_required(result, &caps, is_legacy)?
            }
        };
        Ok((value, notifications))
    }

    /// Claim the idempotency key of a `tools/call`, when the server has the feature on, the
    /// call carries `_meta["idempotency-key"]`, the tool mutates and the caller has an
    /// identity. Every other call runs as before.
    async fn claim_idempotency(
        &self,
        ctx: &McpCtx,
        tool: &ToolDef,
        params: &Value,
        args: &Value,
    ) -> Result<IdempotencyStep, RpcError> {
        use onrush_web::idempotency as idem;
        let none = IdempotencyStep::Run(None);
        let Some(config) = &self.idempotency else {
            return Ok(none);
        };
        let key = match params
            .get("_meta")
            .and_then(|m| m.get(META_IDEMPOTENCY_KEY))
        {
            None => {
                return if config.is_required() && !is_read_tool(tool) {
                    Err(RpcError::invalid_params(format!(
                        "this tool needs `_meta[\"{META_IDEMPOTENCY_KEY}\"]`"
                    )))
                } else {
                    Ok(none)
                };
            }
            Some(Value::String(key)) if idem::valid_key(key) => key.clone(),
            Some(_) => {
                return Err(RpcError::invalid_params(format!(
                    "`_meta[\"{META_IDEMPOTENCY_KEY}\"]` must be 1 to 255 visible ASCII characters"
                )));
            }
        };
        if is_read_tool(tool) {
            return Ok(none);
        }
        let Some(scope) = idem::Scope::new(
            &ctx.actor(),
            &key,
            "tools/call",
            &format!("{}#{}", self.mount, tool.name),
        ) else {
            return Ok(none);
        };
        let fingerprint = idem::digest(&[args.to_string().as_bytes()]);
        let claim = idem::claim(ctx.repo(), &scope, &fingerprint, config)
            .await
            .map_err(|e| {
                // The error can carry raw database text: log it, never send it.
                tracing::error!(error = %e, "could not claim an MCP idempotency key");
                RpcError::internal("could not check the idempotency key")
            })?;
        Ok(match claim {
            idem::Claim::Claimed => IdempotencyStep::Run(Some(scope)),
            idem::Claim::Mismatch => IdempotencyStep::Answer(
                "idempotency_key_reused: this idempotency key was used with different arguments"
                    .to_string(),
            ),
            idem::Claim::InFlight => IdempotencyStep::Answer(
                "idempotency_key_in_flight: a call with this idempotency key is still running; \
                 retry shortly"
                    .to_string(),
            ),
            idem::Claim::Replay(stored) => {
                let omitted = stored
                    .headers
                    .iter()
                    .find(|(name, _)| name == idem::OMITTED_HEADER)
                    .map(|(_, reason)| reason.clone());
                if let Some(reason) = omitted {
                    return Ok(IdempotencyStep::Replay(self.finish(json!({
                        "content": [{
                            "type": "text",
                            "text": "The first call with this idempotency key succeeded. Its \
                                     result was too large to keep, so this replay has no result.",
                        }],
                        "isError": false,
                        "_meta": {
                            META_IDEMPOTENT_REPLAYED: true,
                            META_IDEMPOTENT_RESPONSE_OMITTED: reason,
                        },
                    }))));
                }
                let mut value: Value = serde_json::from_str(&stored.body).unwrap_or(Value::Null);
                if let Some(obj) = value.as_object_mut() {
                    let meta = obj.entry("_meta").or_insert_with(|| json!({}));
                    if let Some(meta) = meta.as_object_mut() {
                        meta.insert(META_IDEMPOTENT_REPLAYED.into(), Value::Bool(true));
                    }
                }
                IdempotencyStep::Replay(value)
            }
            // `Claim::Unknown`, and any later state: never run the call again.
            _ => IdempotencyStep::Answer(
                "idempotency_key_outcome_unknown: the first call with this idempotency key did \
                 not finish, and its outcome is unknown; read the state to check, and send a \
                 new key to try again"
                    .to_string(),
            ),
        })
    }

    /// Settle the claim after the tool returned: store a success, release a refused call
    /// (an error that onrush raises before or instead of the write), or keep the claim as
    /// "unknown" when the error hides a server error that can follow a committed write.
    async fn settle_idempotency(
        &self,
        repo: &onrush_orm::Repo,
        scope: &Option<onrush_web::idempotency::Scope>,
        value: &Value,
        settle: Settle,
    ) {
        use onrush_web::idempotency as idem;
        let Some(scope) = scope else { return };
        let max = self
            .idempotency
            .as_ref()
            .map_or(usize::MAX, |c| c.max_response_bytes_value());
        let outcome = match settle {
            Settle::Release => idem::release(repo, scope).await,
            Settle::Unknown => idem::abandon(repo, scope).await,
            Settle::Store => {
                let body = value.to_string();
                // A result that is too large is kept as a marker: the call succeeded, so a
                // retry must not run it again.
                let stored = if body.len() > max {
                    idem::omitted(axum::http::StatusCode::OK, "too-large")
                } else {
                    idem::StoredResponse {
                        status: 200,
                        headers: Vec::new(),
                        body,
                    }
                };
                idem::complete(repo, scope, &stored).await
            }
        };
        if let Err(e) = outcome {
            tracing::error!(error = %e, "could not settle an MCP idempotency key");
        }
    }

    async fn abandon_idempotency(
        &self,
        repo: &onrush_orm::Repo,
        scope: &Option<onrush_web::idempotency::Scope>,
    ) {
        if let Some(scope) = scope
            && let Err(e) = onrush_web::idempotency::abandon(repo, scope).await
        {
            // The claim stays in flight: also the safe side.
            tracing::error!(error = %e, "could not mark an MCP idempotency key as unknown");
        }
    }

    async fn release_idempotency(
        &self,
        repo: &onrush_orm::Repo,
        scope: &Option<onrush_web::idempotency::Scope>,
    ) {
        if let Some(scope) = scope
            && let Err(e) = onrush_web::idempotency::release(repo, scope).await
        {
            // The claim stays until it expires: the safe side.
            tracing::error!(error = %e, "could not release an MCP idempotency key");
        }
    }

    // --- resources -----------------------------------------------------------

    /// The `resources/list` result payload (fixed-URI resources only). A [`CacheableResult`]:
    /// the registry is fixed at `.routes(...)` time and identical for every caller.
    ///
    /// [`CacheableResult`]: https://modelcontextprotocol.io/specification/2026-07-28/schema#cacheableresult
    pub(crate) fn list_resources(&self) -> Value {
        let resources: Vec<Value> = self
            .resources
            .iter()
            .filter(|r| !r.is_template())
            .map(McpResourceDef::descriptor_value)
            .collect();
        self.finish_cacheable(
            json!({ "resources": resources }),
            REGISTRY_TTL_MS,
            CacheScope::Public,
        )
    }

    /// The `resources/templates/list` result payload (templated resources only). A
    /// [`CacheableResult`], for the same reason as [`list_resources`](Self::list_resources).
    ///
    /// [`CacheableResult`]: https://modelcontextprotocol.io/specification/2026-07-28/schema#cacheableresult
    pub(crate) fn list_resource_templates(&self) -> Value {
        let templates: Vec<Value> = self
            .resources
            .iter()
            .filter(|r| r.is_template())
            .map(McpResourceDef::template_value)
            .collect();
        self.finish_cacheable(
            json!({ "resourceTemplates": templates }),
            REGISTRY_TTL_MS,
            CacheScope::Public,
        )
    }

    /// Handle a `resources/read`: find the resource whose pattern matches `uri`, run its
    /// handler, and wrap the contents. An unknown URI is a `-32602`. A handler may instead
    /// return [`ResourceOutcome::InputRequired`] (Multi Round-Trip Requests) — see [`mrtr`]. See
    /// [`call_tool`](Self::call_tool)'s doc for what the second element of the return carries.
    ///
    /// The `ttlMs`/`cacheScope` stamped on a `"complete"` result are [`READ_RESOURCE_TTL_MS`]/
    /// [`CacheScope::Private`] unless the matched resource opted into wider caching via
    /// [`McpResourceDef::cache`] — **except** when `params` is an MRTR retry (carries
    /// `inputResponses` and/or `requestState`, per [`mrtr::is_retry`]), in which case the safe
    /// default is forced regardless of any per-resource override: the caching spec's Cache Key
    /// section says a result produced by retrying through MRTR "MUST NOT be cached, as
    /// [it depends] on inputs that are not part of the cache key" — the very `inputResponses`
    /// this retry carries.
    pub(crate) async fn read_resource(
        &self,
        ctx: McpCtx,
        params: &Value,
        is_legacy: bool,
    ) -> Result<(Value, Vec<Value>), RpcError> {
        let uri = params
            .get("uri")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("missing resource `uri`"))?;
        let (resource, vars) = self
            .resources
            .iter()
            .find_map(|r| r.matches(uri).map(|vars| (r, vars)))
            .ok_or_else(|| RpcError::invalid_params(format!("unknown resource `{uri}`")))?;

        let salient = json!({ "uri": uri });
        let ctx = mrtr::attach(ctx, "resources/read", salient, params)?;
        let caps = ctx.client_capabilities().clone();
        let notify = ctx.clone();
        let outcome = self
            .run_limited(&notify, None, || {
                (resource.handler)(
                    ctx,
                    ResourceMatch {
                        uri: uri.to_string(),
                        vars,
                    },
                )
            })
            .await
            .map_err(|refusal| refusal.rpc_error(uri))??;
        let notifications = notify.take_notifications();
        let (ttl_ms, scope) = if mrtr::is_retry(params) {
            (READ_RESOURCE_TTL_MS, CacheScope::Private)
        } else {
            resource
                .cache
                .map(|(ttl_ms, scope)| (i64::from(ttl_ms), scope))
                .unwrap_or((READ_RESOURCE_TTL_MS, CacheScope::Private))
        };
        let value = match outcome {
            ResourceOutcome::Complete(contents) => {
                self.finish_cacheable(json!({ "contents": [to_value(contents)] }), ttl_ms, scope)
            }
            ResourceOutcome::InputRequired(result) => {
                self.input_required(result, &caps, is_legacy)?
            }
        };
        Ok((value, notifications))
    }

    // --- prompts -------------------------------------------------------------

    /// The `prompts/list` result payload. A [`CacheableResult`], for the same reason as
    /// [`list_resources`](Self::list_resources).
    ///
    /// [`CacheableResult`]: https://modelcontextprotocol.io/specification/2026-07-28/schema#cacheableresult
    pub(crate) fn list_prompts(&self) -> Value {
        let prompts: Vec<Value> = self
            .prompts
            .iter()
            .map(PromptDef::descriptor_value)
            .collect();
        self.finish_cacheable(
            json!({ "prompts": prompts }),
            REGISTRY_TTL_MS,
            CacheScope::Public,
        )
    }

    /// Handle a `prompts/get`: find the prompt, render its messages, and wrap them. An unknown
    /// prompt is a `-32602`. A handler may instead return [`PromptOutcome::InputRequired`]
    /// (Multi Round-Trip Requests) — see [`mrtr`]. See [`call_tool`](Self::call_tool)'s doc for
    /// what the second element of the return carries.
    pub(crate) async fn get_prompt(
        &self,
        ctx: McpCtx,
        params: &Value,
        is_legacy: bool,
    ) -> Result<(Value, Vec<Value>), RpcError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("missing prompt `name`"))?;
        let prompt = self
            .prompts
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(|| RpcError::invalid_params(format!("unknown prompt `{name}`")))?;
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let salient = json!({ "name": name, "arguments": args });
        let ctx = mrtr::attach(ctx, "prompts/get", salient, params)?;
        let caps = ctx.client_capabilities().clone();
        let notify = ctx.clone();
        let outcome = self
            .run_limited(&notify, None, || (prompt.handler)(ctx, args))
            .await
            .map_err(|refusal| refusal.rpc_error(name))??;
        let notifications = notify.take_notifications();
        let value = match outcome {
            PromptOutcome::Complete(messages) => {
                self.finish(prompt::get_result(prompt.description.as_deref(), messages))
            }
            PromptOutcome::InputRequired(result) => {
                self.input_required(result, &caps, is_legacy)?
            }
        };
        Ok((value, notifications))
    }
}

/// Serialize a value to JSON (it never fails in practice; fall back to an empty object rather
/// than panicking).
fn to_value(value: impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or_else(|_| json!({}))
}
