//! [`Mcp`] — the fluent builder developers use to declare an MCP server.
//!
//! ```ignore
//! use onrush::prelude::*;
//!
//! let router = Mcp::new("acme-app")
//!     .tool(search)            // a #[mcp_tool] fn (Phase 2)
//!     .add_tool(my_tool_def)   // or a ToolDef built by hand
//!     .routes("/mcp");         // -> Router<AppState>
//! ```
//!
//! `.routes(path)` returns a `Router<AppState>` you `.merge` into your app: the Streamable HTTP
//! transport (2026-07-28) is a single stateless `POST` endpoint — no sessions, no separate
//! server→client stream — plus, when [`oauth`](Mcp::oauth) is configured, the OAuth wiring.

use std::sync::Arc;
use std::time::Duration;

use onrush_web::AppState;
use onrush_web::axum::Router;

use crate::auth::OAuth;
use crate::ctx::McpCtx;
use crate::prompt::PromptDef;
use crate::resource::McpResourceDef;
use crate::server::McpServer;
use crate::tool::{ToolDef, ToolScope};

/// The scope a token needs for a write tool unless the app says otherwise.
pub const DEFAULT_WRITE_SCOPE: &str = "mcp:write";

/// Which OAuth scope a token needs for each [`ToolScope`] class. Frozen at `.routes(..)`.
#[derive(Clone, Debug)]
pub(crate) struct ScopePolicy {
    /// Scope for read tools (`None`: no extra scope).
    pub read: Option<String>,
    /// Scope for write tools (`None`: any token may write; set by `any_scope_may_write`).
    pub write: Option<String>,
}

impl Default for ScopePolicy {
    fn default() -> Self {
        ScopePolicy {
            read: None,
            write: Some(DEFAULT_WRITE_SCOPE.to_string()),
        }
    }
}

/// Panic unless `scope` is one RFC 6749 scope token: not empty, with no space, quote or
/// backslash. A scope with a space can never match a granted scope, so the tools that need it
/// would be closed to every token with no hint why.
pub(crate) fn assert_scope_token(scope: &str, what: &str) {
    assert!(
        !scope.is_empty()
            && scope
                .bytes()
                .all(|b| b == 0x21 || (0x23..=0x5B).contains(&b) || (0x5D..=0x7E).contains(&b)),
        "{what}: `{scope}` is not one OAuth scope (no spaces, no quotes, not empty)"
    );
}

impl ScopePolicy {
    /// The scope a token needs for `tool`, if any.
    pub(crate) fn needed<'a>(&'a self, tool: &'a ToolDef) -> Option<&'a str> {
        match &tool.scope {
            ToolScope::Read => self.read.as_deref(),
            ToolScope::Write => self.write.as_deref(),
            ToolScope::Named(scope) => Some(scope),
        }
    }
}

/// A builder for an MCP server. Start with [`Mcp::new`], register tools, readable resources,
/// and prompts, optionally protect it with [`oauth`](Mcp::oauth), and finish with
/// [`routes`](Mcp::routes).
pub struct Mcp {
    name: String,
    version: String,
    instructions: Option<String>,
    tools: Vec<ToolDef>,
    resources: Vec<McpResourceDef>,
    prompts: Vec<PromptDef>,
    guard: Option<crate::server::Guard>,
    oauth: Option<OAuth>,
    scopes: ScopePolicy,
    logging_enabled: bool,
    require_request_metadata: bool,
    modern_only: bool,
    tool_timeout: Option<Duration>,
    max_concurrent_calls: Option<usize>,
    idempotency: Option<onrush_web::idempotency::IdempotencyConfig>,
}

impl Mcp {
    /// A new, empty server named `name` (surfaced as `serverInfo.name`). `serverInfo.version` is
    /// the onrush version until you call [`version`](Mcp::version). Pass the version of your app:
    /// `.version(env!("CARGO_PKG_VERSION"))` (what `rush gen mcp` writes).
    pub fn new(name: impl Into<String>) -> Self {
        Mcp {
            name: name.into(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            instructions: None,
            tools: Vec::new(),
            resources: Vec::new(),
            prompts: Vec::new(),
            guard: None,
            oauth: None,
            scopes: ScopePolicy::default(),
            logging_enabled: false,
            require_request_metadata: false,
            modern_only: false,
            tool_timeout: None,
            max_concurrent_calls: None,
            idempotency: None,
        }
    }

    /// Set the advertised server version (`serverInfo.version`). Pass the version of your app,
    /// `env!("CARGO_PKG_VERSION")`: a client shows it as the version of this server.
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    /// Natural-language guidance for an LLM on how to use this server effectively (e.g. in a
    /// system prompt) — returned in `server/discover`'s result. Focus on what isn't already in
    /// each tool's own description; omit entirely (the default) to send none.
    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    /// Register a tool from a factory — the form the `#[mcp_tool]` macro produces, so you
    /// write `.tool(search)` with `search` the annotated function.
    pub fn tool(self, make: impl FnOnce() -> ToolDef) -> Self {
        self.add_tool(make())
    }

    /// Register a pre-built [`ToolDef`].
    pub fn add_tool(mut self, tool: ToolDef) -> Self {
        assert!(
            !self.tools.iter().any(|t| t.name == tool.name),
            "duplicate MCP tool: {}",
            tool.name
        );
        if let ToolScope::Named(scope) = &tool.scope {
            assert_scope_token(scope, &format!("the scope of MCP tool `{}`", tool.name));
        }
        self.tools.push(tool);
        self
    }

    /// Expose a resource's actions as tools — one per action (CRUD plus typed actions), with the
    /// same descriptions, annotations and authorization the resource has everywhere else:
    /// `Mcp::new("app").resource::<Post>().routes("/mcp")`. Requires `R: Actions + Serialize`
    /// (both come with `#[derive(Resource)]`).
    ///
    /// Because this is the same builder as [`oauth`](Mcp::oauth), a resource mounted here is
    /// served to authenticated clients: an actor-aware resource sees the token's user, an
    /// anonymous caller stays anonymous. A tool name already registered (the same resource
    /// twice, or a hand-written `post_list`) is a startup panic, like [`add_tool`](Mcp::add_tool).
    pub fn resource<R>(self) -> Self
    where
        R: onrush_orm::Actions + onrush_orm::Resource + serde::Serialize,
    {
        self.add_tools(crate::crud::tools_for_resource::<R>(|_| true))
    }

    /// Like [`resource`](Mcp::resource), but register only the read tools of `R`
    /// (`{name}_list` and `{name}_show`). The create, update and destroy tools and every
    /// typed action stay unregistered, so no token and no policy can reach them on this
    /// endpoint. Reads still follow the scope and the edge `Policy` of the resource. Other
    /// edges are not affected (see ADR 0020).
    pub fn resource_read_only<R>(self) -> Self
    where
        R: onrush_orm::Actions + onrush_orm::Resource + serde::Serialize,
    {
        self.add_tools(crate::crud::tools_for_resource::<R>(|a| {
            !a.typed && matches!(a.name, "list" | "show")
        }))
    }

    /// Like [`resource`](Mcp::resource), but leave out the tools of the listed operations on
    /// this endpoint: `.resource_without::<Order>([Action::Create, Action::Destroy])`.
    ///
    /// Use it when a CRUD tool would always refuse its caller, for example `order_create`
    /// beside a collection action `order_open` that is the only way to make an order. A
    /// listed tool is not registered, so no token and no policy can reach it here. A typed
    /// action is `Action::Custom("name")`, and its `{name}_many` twin goes with it. Other
    /// edges are not affected: `#[rush(operations(..))]` narrows every edge instead. An
    /// operation that the resource does not have, or a name that is no typed action, is a
    /// startup panic, so a typo cannot leave a tool exposed. See ADR 0023.
    pub fn resource_without<R>(self, hidden: impl IntoIterator<Item = onrush_core::Action>) -> Self
    where
        R: onrush_orm::Actions + onrush_orm::Resource + serde::Serialize,
    {
        let schema = R::resource_schema();
        let names: Vec<&'static str> = hidden
            .into_iter()
            .map(|action| {
                let (name, typed) = match action {
                    onrush_core::Action::List => ("list", false),
                    onrush_core::Action::Show => ("show", false),
                    onrush_core::Action::Create => ("create", false),
                    onrush_core::Action::Update => ("update", false),
                    onrush_core::Action::Destroy => ("destroy", false),
                    onrush_core::Action::Custom(name) => (name, true),
                };
                assert!(
                    schema
                        .actions
                        .iter()
                        .any(|a| a.name == name && a.typed == typed),
                    "Mcp::resource_without::<{}>: the resource has no {} `{name}`",
                    schema.name,
                    if typed { "typed action" } else { "operation" },
                );
                name
            })
            .collect();
        self.add_tools(crate::crud::tools_for_resource::<R>(|a| {
            !names.contains(&a.name)
        }))
    }

    /// Register many pre-built tools at once (e.g. a Resource's whole CRUD set).
    pub fn add_tools(mut self, tools: impl IntoIterator<Item = ToolDef>) -> Self {
        for tool in tools {
            self = self.add_tool(tool);
        }
        self
    }

    /// Register a readable resource from a factory — the form `#[mcp_resource]` produces, so
    /// you write `.mcp_resource(recent_posts)`.
    pub fn mcp_resource(self, make: impl FnOnce() -> McpResourceDef) -> Self {
        self.add_mcp_resource(make())
    }

    /// Register a pre-built [`McpResourceDef`].
    pub fn add_mcp_resource(mut self, resource: McpResourceDef) -> Self {
        assert!(
            !self
                .resources
                .iter()
                .any(|r| r.uri == resource.uri || r.name == resource.name),
            "duplicate MCP resource: {}",
            resource.uri
        );
        self.resources.push(resource);
        self
    }

    /// Register a prompt from a factory — the form `#[mcp_prompt]` produces, so you write
    /// `.prompt(summarize)`.
    pub fn prompt(self, make: impl FnOnce() -> PromptDef) -> Self {
        self.add_prompt(make())
    }

    /// Register a pre-built [`PromptDef`].
    pub fn add_prompt(mut self, prompt: PromptDef) -> Self {
        assert!(
            !self.prompts.iter().any(|p| p.name == prompt.name),
            "duplicate MCP prompt: {}",
            prompt.name
        );
        self.prompts.push(prompt);
        self
    }

    /// Install a server-wide gate run before every `tools/call`. Returning `Err(message)`
    /// makes the call a tool error carrying `message`. `onrush-introspect` uses this for its
    /// dev-gate; apps generally prefer a tool scope class (`#[mcp_tool(write)]`) or
    /// `ctx.require_scope(..)`.
    pub fn guard(
        mut self,
        guard: impl Fn(&McpCtx) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.guard = Some(Arc::new(guard));
        self
    }

    /// Opt in to the Logging capability: declares `capabilities.logging` in `server/discover`
    /// (the spec's "servers that emit log message notifications **MUST** declare the `logging`
    /// capability") and lets [`McpCtx::log`](crate::ctx::McpCtx::log) actually emit
    /// `notifications/message` when a request's `_meta` asked for it. Without calling this,
    /// `ctx.log` is *structurally* a no-op no matter what a handler does — see its own docs — so
    /// a server can never advertise logging it doesn't back, or emit logging it never advertised.
    ///
    /// **Deprecated** as of MCP 2026-07-28 (SEP-2577): log to `stderr` (stdio transports) or
    /// emit OpenTelemetry instead of adopting Logging in a new server; see
    /// <https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/logging>. Still
    /// fully functional during the deprecation window.
    #[deprecated(
        note = "Logging is deprecated as of MCP 2026-07-28 (SEP-2577) — log to stderr (stdio \
                transports) or emit OpenTelemetry instead; see \
                https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/logging"
    )]
    pub fn logging(mut self) -> Self {
        self.logging_enabled = true;
        self
    }

    /// Serve **only** modern (2026-07-28 and later) clients: refuse the `initialize` handshake and
    /// require every request to declare its own `_meta`.
    ///
    /// By default onrush is *dual-era* — it answers `initialize` and serves
    /// [legacy](crate::protocol::LEGACY_PROTOCOL_VERSIONS) clients too, because the spec's own
    /// compatibility matrix rates a legacy client against a modern-only server as **"Fails"**,
    /// with "legacy clients have no fall-forward mechanism". Most MCP clients in the wild have not
    /// migrated yet, so a modern-only endpoint is simply unreachable from them; the whole point of
    /// mounting one is that clients can reach it.
    ///
    /// Serving legacy clients is a **MAY** in the spec, so turning it off is entirely conformant.
    /// Reasons you might: you control every client and they're all modern; you want exactly one
    /// code path on a security-sensitive endpoint; or you'd rather a stale client fail loudly than
    /// be served under a revision whose fidelity gaps (below) you haven't reviewed.
    ///
    /// **What a legacy client gets, and doesn't.** onrush assigns no session id (the spec makes it
    /// a **MAY**), so nothing about the deleted session machinery comes back: no `Mcp-Session-Id`,
    /// no server→client `GET` stream, no resumability. Three fidelity gaps come with that, none of
    /// which a tools/resources/prompts client hits in normal use:
    ///
    /// - **Client capabilities are forgotten.** They're declared once at `initialize` and there is
    ///   no session to hold them, so every request is served with none declared. Only MRTR reads
    ///   them, and MRTR is modern-only — every `InputRequiredResult` a handler returns is refused
    ///   outright for a legacy caller, not merely the ones that ask for an undeclared capability,
    ///   since no legacy result schema has anywhere for `resultType: "input_required"` to go
    ///   (issue #175). Either way, a legacy client is refused something it could not have
    ///   consumed.
    /// - **Results carry modern-only fields** (`resultType`, `ttlMs`, `cacheScope`). Additive, and
    ///   JSON-RPC clients ignore members they don't know, but they are not part of the legacy wire
    ///   shape. The `initialize` response is built without them.
    /// - **`resources/read` reports a missing resource as `-32602`**, which 2026-07-28 mandates,
    ///   where the legacy revision used `-32002`. onrush emits one code for both eras rather than
    ///   branching, and 2026-07-28 explicitly forbids emitting `-32002` at all.
    pub fn modern_only(mut self) -> Self {
        self.modern_only = true;
        self
    }

    /// Require the 2026-07-28 Streamable-HTTP request-metadata headers — `MCP-Protocol-Version`,
    /// `Mcp-Method`, `Mcp-Name`, and every `Mcp-Param-{Name}` a tool's `inputSchema` declares via
    /// `x-mcp-header` (SEP-2243) — on every POST, rather than validating each one only when the
    /// client sent it.
    ///
    /// **Off by default, and it should stay off unless you know your clients send them.** These
    /// headers exist so a proxy or gateway can see what a request intends without parsing the
    /// JSON-RPC body; their security value is in catching a header that *disagrees* with the body,
    /// and that check runs either way. A header that isn't there asserts nothing — rejecting the
    /// request for its absence just makes the endpoint unreachable from every client that predates
    /// (or doesn't implement) SEP-2243, which today includes most real-world MCP clients.
    ///
    /// Turn it on when something in front of this server — a header-aware gateway, an internal
    /// client fleet you control — is supposed to always set them, so a request arriving without
    /// them is a misrouting worth failing loudly instead of serving. With it on, a missing header
    /// is the same `400 Bad Request` + `HeaderMismatch` (`-32020`) a disagreeing one produces.
    ///
    /// **Applies to modern (2026-07-28) requests only — never to legacy ones.** These headers are
    /// a 2026-07-28 addition; a legacy client's era has no `Mcp-Method`, `Mcp-Name`, or
    /// `MCP-Protocol-Version` header to send, having predated all three. Requiring one from a
    /// client whose revision doesn't have it is not strictness, it's unreachability: `initialize`
    /// is exempt and would still succeed, and the client's very next request would then be
    /// refused for a header it is structurally incapable of sending — which is exactly what
    /// happened before this composition was defined (see #157). A legacy request is therefore
    /// always validated at the default, lenient strictness, whatever this flag says; only a
    /// modern one is held to it. To exclude legacy clients from this server entirely, say so
    /// directly with [`Mcp::modern_only`](Self::modern_only) — the two flags then compose the
    /// way their names suggest: `modern_only()` decides who's served at all,
    /// `require_request_metadata()` decides how strict the modern ones served here must be.
    pub fn require_request_metadata(mut self) -> Self {
        self.require_request_metadata = true;
        self
    }

    /// Abandon any `tools/call`, `resources/read` or `prompts/get` that runs longer than
    /// `limit`. A tool answers with an `isError` result saying it `timed out`; a resource or
    /// prompt, which have no error result, with the JSON-RPC error
    /// [`CALL_TIMED_OUT`](crate::CALL_TIMED_OUT) (`-32011`). A tool's own
    /// [`ToolDef::with_timeout`] / `#[mcp_tool(timeout = "30s")]` wins over this default.
    ///
    /// `Duration::ZERO` means no timeout, like the app's request timeout. Tools built by
    /// [`McpCtx::for_framework_tools`](crate::McpCtx::for_framework_tools) (the dev agent,
    /// introspection) run outside this server's limits and are not bounded by it.
    ///
    /// Off by default: this endpoint is exempt from the app's request timeout (a call may
    /// legitimately run for minutes), so without this a stuck handler holds its connection until
    /// the client gives up.
    ///
    /// Expiry drops the handler future at its next `.await`; the call's
    /// [`McpCtx::cancelled`](crate::ctx::McpCtx::cancelled) also fires. A write that is not
    /// inside a transaction may therefore be half done: make handlers that must not be torn
    /// transactional.
    ///
    /// Progress and log notifications are buffered until the call returns (they are not yet
    /// streamed live). Those queued before a tool call times out arrive together with the
    /// timed-out result; a refused (busy) call has none, and a timed-out `resources/read` or
    /// `prompts/get` drops them.
    pub fn tool_timeout(mut self, limit: Duration) -> Self {
        self.tool_timeout = Some(limit);
        self
    }

    /// Allow at most `n` `tools/call`, `resources/read` and `prompts/get` calls to run at once
    /// across this server. The `n + 1`th is refused at once, not queued, and its handler is not
    /// started: a tool answers with an `isError` result saying the server is `busy, retry`; a
    /// resource or prompt with the JSON-RPC error [`SERVER_BUSY`](crate::SERVER_BUSY)
    /// (`-32010`). A slot is released when the call finishes, times out, panics or is abandoned
    /// by its client. Unlimited by default; `0` means unlimited too (not "refuse everything"),
    /// consistent with a zero [`tool_timeout`](Self::tool_timeout) meaning none.
    pub fn max_concurrent_calls(mut self, n: usize) -> Self {
        self.max_concurrent_calls = (n > 0).then_some(n);
        self
    }

    /// Honour an idempotency key on mutating tool calls (ADR 0032).
    ///
    /// A client sets `params._meta["idempotency-key"]` on a `tools/call`. The first call with
    /// a key runs, and its successful result is stored for the caller, the key, the mount path
    /// (two mounts with a tool of one name do not share keys) and the tool.
    /// A retry with the same arguments gets the stored result, marked
    /// `_meta["idempotent-replayed"] = true`. The same key with other arguments is a tool
    /// error. A retry while the first call runs is a tool error too. An error that onrush
    /// raises before or instead of the write (a validation failure, a refusal, an input
    /// request, a busy server) frees the key. An internal error and a timeout keep it as
    /// "unknown": the work may be done, so a retry gets `idempotency_key_outcome_unknown`.
    ///
    /// The key lives in `_meta`, not in the tool arguments, so it is not in any tool schema,
    /// a model cannot invent it, and it does not change the arguments that onrush validates.
    /// A read-only tool ignores the key. A caller with no identity (anonymous) gets no
    /// idempotency. Create the table once at boot with
    /// [`idempotency_sync_schema`](crate::idempotency_sync_schema).
    pub fn idempotency(mut self, config: onrush_web::idempotency::IdempotencyConfig) -> Self {
        self.idempotency = Some(config);
        self
    }

    /// Protect the endpoint with OAuth: it becomes an OAuth 2.1 **Resource Server** that
    /// requires a valid Bearer token (audience-bound to this endpoint), serves protected-resource
    /// discovery, and resolves the token's subject + scopes into each call's [`McpCtx`] (so
    /// `ctx.require_scope(..)` and the [`Policy`](onrush_web::authz::Policy) path work for token
    /// clients).
    ///
    /// A call on an access token must also hold the scope of each tool's class: `mcp:write` for
    /// a write tool (see [`write_scope`](Self::write_scope) and
    /// [`any_scope_may_write`](Self::any_scope_may_write)). [`OAuth::require_scope`] alone gates
    /// the whole endpoint, not one tool.
    pub fn oauth(mut self, oauth: OAuth) -> Self {
        self.oauth = Some(oauth);
        self
    }

    /// Require this scope of a **token** for every read tool (`list` and `show` of a resource,
    /// and a `#[mcp_tool(read)]`). Off by default: a read tool needs no scope beyond
    /// [`OAuth::require_scope`]. The scope is advertised in `scopes_supported`.
    ///
    /// Only a call authenticated by an OAuth access token is checked. A call that carries no
    /// token (a session cookie, or an endpoint with no [`oauth`](Self::oauth)) is not.
    ///
    /// # Panics
    ///
    /// If `scope` is not one scope token (empty, or with a space or a quote).
    pub fn read_scope(mut self, scope: impl Into<String>) -> Self {
        let scope = scope.into();
        assert_scope_token(&scope, "Mcp::read_scope");
        self.scopes.read = Some(scope);
        self
    }

    /// Require this scope of a **token** for every write tool: `create`, `update`, `destroy`
    /// and every action of a resource, and a `#[mcp_tool(write)]`. The default is
    /// [`DEFAULT_WRITE_SCOPE`] (`mcp:write`). The scope is advertised in `scopes_supported`, so
    /// the built-in authorization server can grant it. `tools/list` hides a write tool from a
    /// token without it, and a direct `tools/call` is refused with a tool error.
    ///
    /// # Panics
    ///
    /// If `scope` is not one scope token (empty, or with a space or a quote).
    pub fn write_scope(mut self, scope: impl Into<String>) -> Self {
        let scope = scope.into();
        assert_scope_token(&scope, "Mcp::write_scope");
        self.scopes.write = Some(scope);
        self
    }

    /// Opt out of the write scope: any token that passes the endpoint check may call every
    /// write tool. Use it only when the token carries no scope worth checking (for example an
    /// external issuer that sets none) and the data layer is the only gate. A token that holds
    /// `mcp:read` can then write.
    pub fn any_scope_may_write(mut self) -> Self {
        self.scopes.write = None;
        self
    }

    /// Mount the MCP endpoint at `path`, returning a `Router<AppState>` to `.merge` into your
    /// app. The route is registered with `onrush_web::routes` so introspection's `list_routes`
    /// can see it; when OAuth is configured, the protected-resource discovery route is mounted
    /// alongside.
    ///
    /// **Requires a running Tokio runtime to enable graceful `subscriptions/listen` closure.**
    /// This spawns a background task that watches for Ctrl-C/SIGTERM so any open
    /// `subscriptions/listen` stream can send its closing response before the process exits.
    /// Every current call site sits inside `#[tokio::main]`, so this is normally invisible;
    /// called with no runtime running at all (e.g. from a plain `fn main()`, or a `build.rs`),
    /// `routes` does **not** panic — it simply skips that task, and every `subscriptions/listen`
    /// stream this server ever opens stays open until the client disconnects rather than closing
    /// gracefully. Called from *inside* a runtime, this also installs a process-wide SIGINT/
    /// SIGTERM handler the first time any `.routes(..)` call runs anywhere in the process —
    /// harmless under [`Onrush::serve`](onrush_web::Onrush::serve), which installs the same
    /// handlers for its own graceful shutdown.
    pub fn routes(self, path: &str) -> Router<AppState> {
        // Pin the resource (audience) to the mounted path, then freeze the OAuth config.
        let scopes = self.scopes;
        let tools = self.tools;
        let oauth = self.oauth.map(|mut o| {
            o.set_path(path);
            // Advertise the class scopes a tool needs, so a client can ask for them and the
            // built-in AS (which treats `scopes_supported` as a ceiling) can grant them.
            for tool in &tools {
                if let Some(scope) = scopes.needed(tool) {
                    o.advertise_scope(scope);
                }
            }
            Arc::new(o)
        });
        // Graceful closure (spec: `subscriptions/listen`) — see `transport::shutdown`'s module
        // doc for why this listens independently rather than sharing `Onrush::serve`'s own.
        // Every open `subscriptions/listen` stream subscribes to `shutdown_tx` and sends its
        // closing response the moment this flips, instead of holding the process open forever.
        // A `watch::Sender` keeps its value even with zero live receivers — every future
        // `subscribe_shutdown()` call gets a fresh, correctly-initialized `Receiver` regardless
        // of this one's fate, so the initial receiver is simply dropped.
        let (shutdown_tx, _initial_receiver) = tokio::sync::watch::channel(false);
        // `tokio::spawn` panics ("there is no reactor running") outside a Tokio runtime — a new,
        // easy-to-hit precondition for a public, synchronous builder method. Every in-repo call
        // site happens to run inside `#[tokio::main]`, but nothing enforces that for a
        // downstream caller, so this degrades instead of panicking: no runtime means no graceful
        // closure (every `subscriptions/listen` stream stays open until the client disconnects),
        // not a crash at server-construction time.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn({
                let shutdown_tx = shutdown_tx.clone();
                async move {
                    crate::transport::wait_for_shutdown_signal().await;
                    let _ = shutdown_tx.send(true);
                }
            });
        }
        let server = Arc::new(McpServer {
            name: self.name,
            version: self.version,
            instructions: self.instructions,
            tools,
            scopes,
            resources: self.resources,
            prompts: self.prompts,
            guard: self.guard,
            oauth: oauth.clone(),
            logging_enabled: self.logging_enabled,
            require_request_metadata: self.require_request_metadata,
            modern_only: self.modern_only,
            shutdown: shutdown_tx,
            subscription_slots: Arc::new(tokio::sync::Semaphore::new(128)),
            tool_timeout: self.tool_timeout,
            call_slots: self
                .max_concurrent_calls
                .map(|n| Arc::new(tokio::sync::Semaphore::new(n))),
            idempotency: self.idempotency,
            mount: path.to_string(),
        });
        let mut router = crate::transport::router(path, server);
        if let Some(oauth) = oauth {
            router = router.merge(crate::auth::protected_resource_routes(oauth.clone()));
            // When onrush is itself the Authorization Server, mount /authorize + /token + the
            // RFC 8414 metadata alongside.
            if oauth.is_builtin_as() {
                router = router.merge(crate::auth::builtin_as::routes(oauth));
            }
        }
        // MCP mounts live outside browser_pipeline/api_pipeline by design (JSON-RPC/token
        // callers carry no CSRF token; the guard/OAuth is the authentication story, and the
        // built-in AS consent flow carries its own CSRF), so certify every response to
        // `pipeline_coverage_guard` instead of tripping its missing-pipeline alarm.
        router.layer(axum::middleware::from_fn(
            onrush_web::middleware::mark_pipeline_covered,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "duplicate MCP tool")]
    fn duplicate_tools_fail_during_registration() {
        let tool = || {
            ToolDef::from_handler(
                "same",
                "test",
                serde_json::json!({"type":"object"}),
                |_, _| async { Ok(crate::protocol::ToolResult::json(serde_json::json!({}))) },
            )
        };
        let _ = Mcp::new("test").add_tools([tool(), tool()]);
    }

    /// `Mcp::routes` used to unconditionally `tokio::spawn` its graceful-closure watcher, which
    /// panics ("there is no reactor running") outside a Tokio runtime — a new, easy-to-hit
    /// precondition for a public, synchronous builder method with no documentation to warn
    /// callers. Deliberately **not** a `#[tokio::test]`: there is no runtime running at all here,
    /// which is the point — `routes` must degrade (skip the watcher, no graceful closure) rather
    /// than crash.
    #[test]
    fn routes_does_not_panic_without_a_running_tokio_runtime() {
        let _router = Mcp::new("outside-runtime").routes("/mcp");
    }
}
