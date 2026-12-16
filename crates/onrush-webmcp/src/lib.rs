//! # onrush-webmcp
//!
//! **Experimental:** this crate is outside the compatibility policy of the release.
//!
//! Server-side [WebMCP](https://github.com/webmachinelearning/webmcp) for onrush: describe
//! tools in Rust, validate them against the spec before they ever reach a browser, and emit the
//! JS bootstrap that registers them with `document.modelContext`/`navigator.modelContext`.
//!
//! WebMCP is a W3C Web Machine Learning **Community Group** draft — not on the standards track
//! — implemented today behind a Chrome origin trial. The imperative API this crate targets lets
//! a page register typed tools a browser AI agent can discover and call, in-page, with no
//! second server (no OAuth handshake, no second argument-validation path) the way a standalone
//! MCP server (`onrush-mcp`) needs.
//!
//! **There is no headless browser in onrush's CI or test setup**, which is the whole shape of
//! this crate: everything it does is pure, deterministic Rust — building and validating a
//! [`WebMcpTool`], rendering [`WebMcpRegistry::script`] to a `String`, escaping that string for
//! safe embedding — so all of it is unit-testable without ever running the generated JS. What
//! this crate cannot do, for the same reason, is prove the generated script actually calls
//! `registerTool` correctly against a real (or even simulated) `ModelContext` — that would need
//! an actual WebMCP-capable runtime, and onrush's CI and test setup contain no headless browser
//! to run one.
//!
//! ## The pieces
//!
//! - [`tool::WebMcpTool`] — the Rust mirror of the spec's `ModelContextTool`, built with a
//!   chainable, infallible builder and checked all at once by
//!   [`validate`](tool::WebMcpTool::validate). Give it an [`tool::HttpMethod::Get`]/
//!   [`tool::HttpMethod::Post`] [`endpoint`](tool::WebMcpTool::endpoint) to call an existing
//!   same-origin app route, or a [`page_local`](tool::WebMcpTool::page_local) handler name for a
//!   tool that only touches page state.
//! - [`registry::WebMcpRegistry`] — a duplicate-name-checked collection of tools;
//!   [`script`](registry::WebMcpRegistry::script) renders the whole browser bootstrap as a
//!   `String` of JavaScript (no `<script>` tags of its own — an app embeds it, e.g.
//!   `<script>{{ webmcp_script | safe }}</script>` in an onrush template).
//! - [`script_escape::escape_json_for_inline_script`] — the pure escaper that makes embedding
//!   that JSON inside a `<script>` element safe. Read its module doc; getting this wrong is an
//!   XSS vector in every app that uses this crate.
//! - [`declarative`] — escape-correct `toolname`/`tooldescription`/`toolparamdescription`
//!   attribute rendering, for apps that prefer WebMCP's declarative (form-based) API over the
//!   imperative one above.
//! - [`middleware::webmcp_headers`] — the opt-in `axum` middleware setting
//!   `Origin-Agent-Cluster: ?1` (without which the WebMCP API is simply absent from the
//!   document — not a defense-in-depth header, a functional requirement) and
//!   `Permissions-Policy: tools=(self)`. Mount it yourself, alongside
//!   `onrush_web::middleware::security_headers` — see the module doc for why it isn't folded
//!   into `onrush-web`'s app-wide `harden`.
//! - Behind the `mcp` feature: `impl From<&onrush_mcp::tool::ToolDef> for WebMcpTool`
//!   (`mcp_bridge`) — project an existing MCP tool's metadata into a WebMCP draft. Not an
//!   intra-doc link: the module only exists when `mcp` is on, and a default-feature `cargo doc`
//!   build (no `mcp`) would otherwise warn about a link to an item that isn't in scope.
//!
//! ## A tool, end to end
//!
//! ```
//! use onrush_webmcp::{HttpMethod, WebMcpRegistry, WebMcpTool};
//! use serde_json::json;
//!
//! let mut registry = WebMcpRegistry::new();
//! registry
//!     .add(
//!         WebMcpTool::new("search_posts")
//!             .description("Search posts by title")
//!             .input_schema(json!({
//!                 "type": "object",
//!                 "properties": { "q": { "type": "string" } },
//!                 "required": ["q"],
//!             }))
//!             .endpoint(HttpMethod::Get, "/posts/search"),
//!     )
//!     .expect("a fresh, valid, uniquely-named tool always registers");
//!
//! // Embed `registry.script()` inside a `<script>` element in your page shell.
//! let script = registry.script();
//! assert!(script.contains("search_posts"));
//! ```

pub mod declarative;
pub mod error;
pub mod middleware;
pub mod registry;
pub mod script_escape;
pub mod tool;

#[cfg(feature = "mcp")]
pub mod mcp_bridge;

pub use error::{RegistryError, ToolError};
pub use registry::{TOOL_CALL_HEADER, WebMcpRegistry};
pub use script_escape::escape_json_for_inline_script;
pub use tool::{CsrfLocator, HttpMethod, ToolAnnotations, WebMcpTool};
