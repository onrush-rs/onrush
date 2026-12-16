//! # onrush-mcp
//!
//! The shared [Model Context Protocol](https://modelcontextprotocol.io) (MCP) core for
//! onrush. Today onrush ships two MCP servers — resources → tools
//! ([`Mcp::resource`], which replaced the separate `onrush-ai` builder) and
//! `onrush-introspect`
//! (framework introspection) — and each hand-rolled the *same* JSON-RPC envelope,
//! dispatch loop, and tool-result wrapping. This crate is the single home for all of it,
//! plus the pieces those two never had: an ergonomic builder for **custom** tools,
//! readable **resources**, and **prompts**; the spec-current, stateless **Streamable HTTP**
//! transport (2026-07-28: a single `POST` endpoint, no sessions); and pluggable **OAuth** (a
//! built-in Authorization Server on onrush-auth primitives, or an external IdP).
//!
//! A resource becomes tools with one call, `Mcp::new("app").resource::<Post>().routes("/mcp")`:
//! its CRUD, its typed member actions (a tool `post_publish` taking an `id`) and its
//! **collection actions** (a receiver-less `#[action]` that creates one row; a tool `post_draft`
//! with no `id`). A resource that marks its foreign key `#[rush(parent)]` takes the parent's id
//! as a required argument on every tool. With `.oauth(..)` the token's user is the actor, and,
//! with a `SessionRevocationVerifier` installed, `revoke_sessions` ends that user's built-in tokens.
//! A token also needs the scope of each tool's class: `mcp:write` for every write tool
//! ([`Mcp::write_scope`], [`Mcp::any_scope_may_write`]).
//!
//! The design is captured in `docs/superpowers/specs/2026-06-25-onrush-mcp-framework-design.md`.
//! The crate is being built up phase by phase; this module's set of `pub mod`s grows as each
//! phase lands.
//!
//! ## Layering today
//!
//! - [`rpc`] — the JSON-RPC 2.0 envelope: ids, inbound message classification, the standard
//!   error codes, and the success/failure response builders. Transport- and MCP-agnostic.
//! - [`protocol`] — the MCP wire types: the supported protocol version(s), per-request `_meta`
//!   parsing/validation (`RequestMeta`, no `initialize` handshake — see the module docs),
//!   server capabilities, `Tool`, `Content`, `ToolResult`, resource and prompt descriptors.
//!   Pure serde types.
//! - [`ctx`] — [`McpCtx`], the per-call context (state/actor/scopes/session) handlers receive.
//! - [`mrtr`] — Multi Round-Trip Requests: the `InputRequiredResult`/`requestState` machinery
//!   behind [`McpCtx::mint_request_state`] that replaces server-initiated
//!   `sampling`/`elicitation`/`roots` requests.
//! - [`tool`] — [`ToolDef`], the runtime tool descriptor + handler every authoring path emits.
//! - [`builder`] — [`Mcp`], the fluent builder that freezes into a server and `.routes(path)`.
//! - `server` / `transport` (internal) — the frozen registry and the POST JSON-RPC handler.
//! - `schema` + `#[mcp_tool]` — the authoring macro and the [`ArgSchema`] trait it builds
//!   `inputSchema`s from.

// The `#[mcp_tool]` macro emits code that refers to this crate as `::onrush_mcp`; the
// self-alias makes that path resolve inside onrush-mcp itself (its own tests and doctests),
// the same trick onrush-orm uses for `#[derive(Resource)]`.
extern crate self as onrush_mcp;

pub mod auth;
pub mod builder;
pub mod crud;
pub mod ctx;
pub mod mrtr;
pub mod prompt;
pub mod protocol;
pub mod resource;
pub mod rpc;
pub mod schema;
pub mod tool;

#[doc(hidden)]
pub mod macro_support;
mod otel;
mod server;
mod transport;

/// A ready-made HTTPS [`CimdResolver`] (feature `oauth-cimd`).
#[cfg(feature = "oauth-cimd")]
pub use auth::cimd::HttpsResolver;
/// External-IdP JWT verifier (feature `oauth-external`).
#[cfg(feature = "oauth-external")]
pub use auth::external::JwtVerifier;
pub use auth::{
    AuthError, CimdError, CimdResolver, ConsentPage, ConsentRenderer, Fetched, OAuth, OAuthClient,
    TokenVerifier, VerifiedToken, VerifyCtx,
};
pub use builder::Mcp;
pub use ctx::{McpCtx, TokenInfo};
pub use mrtr::DEFAULT_REQUEST_STATE_TTL_SECS;
pub use onrush_web::idempotency::{
    IdempotencyConfig, prune as idempotency_prune, sync_schema as idempotency_sync_schema,
};
pub use prompt::{PromptDef, PromptFuture, PromptHandler, PromptOutcome};
pub use server::{
    META_IDEMPOTENCY_KEY, META_IDEMPOTENT_REPLAYED, META_IDEMPOTENT_RESPONSE_OMITTED,
};
// `SamplingParams`/`InputRequest` (its `Sample`/`ListRoots` variants) are `#[deprecated]` —
// re-exporting a deprecated item at this crate's own root is not itself new adoption, so this
// `pub use` is allowed to reference them without warning.
#[allow(deprecated)]
pub use protocol::{
    CALL_TIMED_OUT, CacheScope, ClientCapabilities, Content, ElicitParams, HEADER_METHOD,
    HEADER_NAME, HEADER_PARAM_PREFIX, HEADER_PROTOCOL_VERSION, Implementation, InputRequest,
    InputRequests, InputRequiredResult, LEGACY_PROTOCOL_VERSIONS, LoggingLevel, PROTOCOL_VERSION,
    Prompt, PromptArgument, PromptMessage, RequestMeta, ResourceDescriptor, ResourceTemplate,
    ResultType, Role, SERVER_BUSY, SamplingParams, ServerCapabilities, ServerInfo, Tool,
    ToolAnnotations, ToolResult, decode_header_value, encode_header_value, header_params,
    param_headers, request_meta, standard_headers, stringify_param_value, supported_versions,
    unsupported_protocol_version, unsupported_protocol_version_among,
};
pub use resource::{
    McpResourceDef, ResourceContents, ResourceFuture, ResourceHandler, ResourceMatch,
    ResourceOutcome,
};
pub use rpc::{Id, Inbound, MessageKind, RpcError};
pub use schema::ArgSchema;
pub use tool::{ToolDef, ToolFuture, ToolHandler, ToolOutcome, ToolScope};

/// Author MCP tools, readable resources, and prompts from functions — see each macro's docs.
/// `#[mcp_tool]` wraps an `async fn` into a [`ToolDef`], `#[mcp_resource]` into an
/// [`McpResourceDef`], `#[mcp_prompt]` into a [`PromptDef`]. `#[derive(ArgSchema)]` builds the
/// [`ArgSchema`] trait above from a struct's named fields — the shared name is deliberate and
/// harmless, the same trick `serde::Serialize` plays on its own derive: a trait and a derive
/// macro live in different namespaces, so `ArgSchema` here resolves to whichever one the syntax
/// (`T: ArgSchema` vs. `#[derive(ArgSchema)]`) asks for.
pub use onrush_macros::{ArgSchema, mcp_prompt, mcp_resource, mcp_tool};

/// Everything you need in scope to declare an MCP server.
pub mod prelude {
    pub use crate::auth::OAuth;
    pub use crate::builder::Mcp;
    pub use crate::ctx::McpCtx;
    pub use crate::prompt::{PromptDef, PromptOutcome};
    #[allow(deprecated)] // see the crate-root `pub use protocol::{...}`'s comment
    pub use crate::protocol::{
        CacheScope, Content, ElicitParams, InputRequest, InputRequiredResult, LoggingLevel,
        PromptMessage, SamplingParams, ToolAnnotations, ToolResult,
    };
    pub use crate::resource::{McpResourceDef, ResourceContents, ResourceOutcome};
    pub use crate::rpc::RpcError;
    pub use crate::schema::ArgSchema;
    pub use crate::tool::{ToolDef, ToolOutcome, ToolScope};
    pub use onrush_macros::{ArgSchema, mcp_prompt, mcp_resource, mcp_tool};
}
