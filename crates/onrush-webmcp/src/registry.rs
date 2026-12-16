//! [`WebMcpRegistry`] — a duplicate-checked collection of [`WebMcpTool`]s, and
//! [`WebMcpRegistry::script`], the browser bootstrap it renders from them.
//!
//! # Why a registry at all, when `registerTool` already exists
//!
//! `document.modelContext.registerTool` happily accepts two tools with the same `name` — the
//! second call just shadows the first in `getTools()`, with no error, no warning, nothing a
//! developer would ever see short of comparing `getTools()` output against their source by
//! hand. That is exactly the kind of spec violation the WebMCP spec itself lets pass silently:
//! one the browser will never report loudly. [`WebMcpRegistry::add`] is where it's caught instead —
//! at the one point in an app's boot sequence where every tool it means to expose is gathered
//! in one place.
//!
//! # Why the runtime is one static script, not one generated per tool
//!
//! [`script`](WebMcpRegistry::script) does not template a bespoke `execute` function body per
//! tool. It emits one fixed JS runtime (below) plus a JSON *data* table describing each tool's
//! name/description/schema/annotations/execution — and the runtime's own code reads that table
//! and builds every tool's `execute` callback generically, by dispatching on the execution
//! `kind`. This is what makes the escaping in [`crate::script_escape`] sufficient on its own:
//! every byte that ultimately came from an app (a tool name, a description, a route path) only
//! ever appears as a JSON *string value*, never spliced into a position where it would be
//! parsed as JS syntax. A bespoke-per-tool codegen approach would need the escaper to also be
//! correct for arbitrary insertion points in JS source (not just inside one JSON literal), which
//! is a much larger and easier-to-get-wrong surface.
//!
//! One position is still not a string value: `input_schema`'s own JSON object keys (an app's
//! `properties: { "q": ... }`) land in the *key* position of a JS object literal, not a string
//! value — the table is spliced verbatim (`var TOOLS = [...]`), not `JSON.parse`d. That is a
//! narrower surface than "arbitrary JS syntax" (a key can't smuggle statements the way arbitrary
//! code could), but it isn't nothing: `{"__proto__": v}` in object-literal syntax is
//! spec-special-cased to set the prototype rather than create a data property.
//! [`WebMcpTool::validate`](crate::tool::WebMcpTool::validate) rejects that key at build time
//! (see [`crate::error::ToolError::InputSchemaReservedKey`]) precisely because this module can't
//! treat schema keys with the same blanket "always just a string value" guarantee as everything
//! else.

use serde::Serialize;
use serde_json::Value;

use crate::error::RegistryError;
use crate::script_escape::escape_json_for_inline_script;
use crate::tool::{CsrfLocator, ExecutionView, HttpMethod, ToolAnnotations, WebMcpTool};

/// A duplicate-checked collection of [`WebMcpTool`]s, rendered to a browser bootstrap by
/// [`script`](Self::script).
#[derive(Debug, Default)]
pub struct WebMcpRegistry {
    tools: Vec<WebMcpTool>,
    /// The [`CsrfLocator`] any tool without its own [`WebMcpTool::csrf_locator`] override falls
    /// back to — see [`with_csrf_locator`](Self::with_csrf_locator). Defaults to
    /// [`CsrfLocator::default`] (the same `onrush_view` layout convention a bare `WebMcpTool`
    /// falls back to), via the derived [`Default`] impl.
    default_csrf: CsrfLocator,
}

impl WebMcpRegistry {
    /// An empty registry, its default CSRF locator unset (falls back to
    /// [`CsrfLocator::default`]).
    pub fn new() -> Self {
        WebMcpRegistry {
            tools: Vec::new(),
            default_csrf: CsrfLocator::default(),
        }
    }

    /// Set the [`CsrfLocator`] every `POST` [`endpoint`](WebMcpTool::endpoint) tool in this
    /// registry uses, unless it set its own with [`WebMcpTool::csrf_locator`]. Chainable, for
    /// the same `WebMcpRegistry::new().with_csrf_locator(...).tool(a)?.tool(b)?` expression style
    /// as [`tool`](Self::tool).
    ///
    /// Exists because the per-tool override alone means an app whose token lives somewhere
    /// nonstandard repeats the same [`CsrfLocator`] literal at every `POST` tool it registers —
    /// a registry-wide default is the common case; [`WebMcpTool::csrf_locator`] stays for the
    /// tool whose route genuinely is the odd one out. Call order relative to
    /// [`add`](Self::add)/[`tool`](Self::tool) doesn't matter: this only affects what
    /// [`script`](Self::script) reads at render time, not anything stored per tool.
    pub fn with_csrf_locator(mut self, locator: CsrfLocator) -> Self {
        self.default_csrf = locator;
        self
    }

    /// Validate `tool` ([`WebMcpTool::validate`]) and add it, rejecting a name already present.
    pub fn add(&mut self, tool: WebMcpTool) -> Result<(), RegistryError> {
        tool.validate()?;
        if self.tools.iter().any(|t| t.name() == tool.name()) {
            return Err(RegistryError::DuplicateName(tool.name().to_string()));
        }
        self.tools.push(tool);
        Ok(())
    }

    /// [`add`](Self::add), chainable — for building a registry as one expression:
    /// `WebMcpRegistry::new().tool(a)?.tool(b)?`.
    pub fn tool(mut self, tool: WebMcpTool) -> Result<Self, RegistryError> {
        self.add(tool)?;
        Ok(self)
    }

    /// How many tools are registered.
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// Whether no tools are registered.
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Render the browser bootstrap: a self-contained JavaScript program (no `<script>` tags of
    /// its own — see the crate docs for how to embed it) that:
    ///
    /// - reads `document.modelContext ?? navigator.modelContext` (the getter moved from
    ///   `navigator` to `document` on 2026-07-21; Chrome 150 deprecated the old location while
    ///   the origin trial still serves it, so both are checked) and returns immediately, doing
    ///   nothing, if neither exists — every non-Chrome browser today, and Chrome without the
    ///   origin trial;
    /// - creates exactly one `AbortController` and passes its `signal` to every `registerTool`
    ///   call, aborting it on `pagehide` so every tool this script registered unregisters
    ///   together on navigation;
    /// - `.catch()`es each `registerTool` call independently, so one tool the browser rejects
    ///   (a future stricter validation this crate doesn't yet enforce, say) never stops the rest
    ///   from registering;
    /// - embeds the tool table as one JSON literal, escaped by
    ///   [`escape_json_for_inline_script`] for safe embedding inside a `<script>` element.
    ///
    /// An **empty** registry renders `""`, not the ~5.7KB runtime with an empty `TOOLS` array —
    /// there is nothing for that runtime to do (`TOOLS.forEach` over `[]` registers nothing), so
    /// shipping it would only be dead weight on every page render. This is also this crate's
    /// answer to "how do I turn WebMCP off for this deploy": build the registry conditionally
    /// (behind a config flag, an env var, whatever the app already uses) and `script()` on an
    /// empty one costs nothing.
    ///
    /// This is pure and deterministic — the same registry always renders the same `String` — so
    /// an app whose registry doesn't change per request (the overwhelmingly common case: tools
    /// are usually a fixed, boot-time table) should call `script()` once at boot and reuse the
    /// `String` across every response, rather than re-rendering it on every request.
    pub fn script(&self) -> String {
        if self.tools.is_empty() {
            return String::new();
        }
        let entries: Vec<ToolEntry<'_>> = self
            .tools
            .iter()
            .map(|tool| build_tool_entry(tool, &self.default_csrf))
            .collect();
        // `to_string`, not `to_string_pretty`: this is machine-read JS source, and pretty output
        // would only make the escaper's job larger for no reader's benefit — nobody reads the
        // generated bootstrap in a browser's view-source, they read *this* source file.
        let json = serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string());
        let escaped = escape_json_for_inline_script(&json);
        RUNTIME_TEMPLATE
            .replace(TOOLS_PLACEHOLDER, &escaped)
            .replace(TOOL_CALL_HEADER_PLACEHOLDER, TOOL_CALL_HEADER)
    }
}

/// The token [`WebMcpRegistry::script`] substitutes the escaped tool-table JSON into. Bare (no
/// surrounding quotes) — the substituted value is a JSON *array* literal (`[...]`), not a
/// string, so it must land where `RUNTIME_TEMPLATE` names it unquoted (`var TOOLS = __TOKEN__;`).
const TOOLS_PLACEHOLDER: &str = "__ONRUSH_WEBMCP_TOOLS__";

/// The request header every tool-initiated `fetch` [`WebMcpRegistry::script`] generates carries,
/// naming the calling tool (`{TOOL_CALL_HEADER}: <tool name>`) — see `RUNTIME_TEMPLATE`'s doc
/// for why it exists. Exported so an app wiring up logging, rate-limiting, or any other
/// "was this an agent's request" check can key off the same name this crate emits, instead of
/// retyping the literal `"X-Onrush-WebMCP"` and risking the two drifting apart.
pub const TOOL_CALL_HEADER: &str = "X-Onrush-WebMCP";

/// The token [`RUNTIME_TEMPLATE`] substitutes [`TOOL_CALL_HEADER`] into, so the header name has
/// exactly one literal home (this const) instead of being baked into the JS text twice.
const TOOL_CALL_HEADER_PLACEHOLDER: &str = "__ONRUSH_WEBMCP_TOOL_CALL_HEADER__";

/// The static browser runtime. Every app-supplied byte reaches this template only through the
/// [`TOOLS_PLACEHOLDER`] substitution — the one other substitution,
/// [`TOOL_CALL_HEADER_PLACEHOLDER`], splices in a crate-owned constant and never app data —
/// which is what keeps the escaping analysis in [`crate::script_escape`] confined to one
/// substitution site.
///
/// Deliberately **uncommented** — this text is shipped to every browser that loads a page
/// embedding it, on every render, and a prior version's ~2KB of explanatory JS comments were
/// pure production dead weight (never read in a browser's view-source; a maintainer reads *this*
/// `.rs` file instead). The reasoning that would otherwise live inline as JS comments is kept
/// here, next to the code it explains, since nothing downstream of this const ever needs it read
/// back out of the string:
///
/// - **`appendArg`** drops any key starting with `"_"` before it ever reaches `fetch`. This is
///   deliberate, not incidental: `onrush_web`'s own routing/CSRF machinery treats `_method` and
///   `_csrf_token` as reserved form fields, and forwarding a model-supplied `_method` verbatim
///   would let a declared-`GET`-looking `POST` tool smuggle a `DELETE`/`PUT` past the app's own
///   route (see `onrush_view::form::METHOD_FIELD`). A schema that *declares* such a property is
///   rejected earlier, at `validate()` time — see [`crate::error::ToolError::InputSchemaUnderscorePrefixedProperty`]
///   — so this runtime drop is defense-in-depth, not the only line of defense.
///   `undefined`/`null` values are skipped (nothing to encode); an array argument is appended
///   once per element, matching how a repeated HTML form field is parsed server-side
///   (`?tags=a&tags=b`, not `?tags=a,b`); a plain object is JSON-encoded rather than stringified
///   into the useless literal `"[object Object]"` `URLSearchParams`' own coercion would
///   otherwise produce.
/// - **`toContentResult`** sets `isError` whenever `!resp.ok`. The model must be able to tell a
///   4xx/5xx response's body (an error page, a CSRF rejection, a stack-free 500) apart from a
///   genuine successful result — see [`crate::error`]'s module doc on catching what the browser
///   reports quietly. `isError` is the MCP/WebMCP-shaped signal for exactly this.
/// - **Every `fetch` carries a [`TOOL_CALL_HEADER`]`: <tool name>` header.** Otherwise a
///   tool-initiated request is byte-identical to ordinary human browser traffic — same cookie,
///   same CSRF, same content type — leaving an operator with no way to see agent traffic in logs,
///   rate-limit it separately, or answer "did an agent make this call" after the fact. The header
///   name is deliberately outside the reserved-`_`-prefix convention above (it's a *header*, not
///   a form/query argument `appendArg` ever sees) and carries no secret, so there's nothing here
///   for a hostile page to spoof that it couldn't already spoof by calling `fetch` directly.
/// - **The `POST` branch sends the CSRF token on two channels.** `onrush_web`'s CSRF middleware
///   reads the token from the `_csrf_token` body field for a form-encoded
///   (`application/x-www-form-urlencoded`) request — the header is only consulted for a
///   *non*-form content type — so a form `POST` carrying the token solely in the header is
///   rejected 403 by onrush's own middleware. The header is kept too, harmlessly, for an app
///   whose route isn't form-shaped.
/// - **The `pagehide` handler checks `event.persisted`.** `persisted: true` means the document is
///   entering the back/forward cache, not being torn down — a bfcache restore does **not** re-run
///   this script (no parse, no `DOMContentLoaded`), so aborting unconditionally would
///   unregister every tool for the rest of the page's life the moment it's restored. Only a real,
///   non-bfcache teardown aborts the controller.
const RUNTIME_TEMPLATE: &str = r#"(function () {
  "use strict";
  var mc = (typeof document !== "undefined" && document.modelContext) ||
    (typeof navigator !== "undefined" && navigator.modelContext);
  if (!mc) {
    return;
  }

  var TOOLS = __ONRUSH_WEBMCP_TOOLS__;

  function readCsrfToken(locator) {
    if (!locator) {
      return null;
    }
    var el = document.querySelector(locator.selector);
    if (!el) {
      return null;
    }
    return el.getAttribute(locator.attribute);
  }

  function appendArg(params, key, value) {
    if (key.charAt(0) === "_" || value === undefined || value === null) {
      return;
    }
    if (Array.isArray(value)) {
      value.forEach(function (item) {
        appendArg(params, key, item);
      });
    } else if (typeof value === "object") {
      params.append(key, JSON.stringify(value));
    } else {
      params.append(key, value);
    }
  }

  function toContentResult(resp, text) {
    var result = { content: [{ type: "text", text: text }] };
    if (!resp.ok) {
      result.isError = true;
    }
    return result;
  }

  function buildExecute(entry) {
    var exec = entry.execution;
    if (exec.kind === "page_local") {
      return function (args, options) {
        var handler = window[exec.handler];
        if (typeof handler !== "function") {
          throw new Error(
            "onrush-webmcp: page-local handler `" + exec.handler + "` is not a function"
          );
        }
        return handler(args, options);
      };
    }
    return function (args, options) {
      args = args || {};
      var signal = options && options.signal;
      if (exec.method === "GET") {
        var query = new URLSearchParams();
        Object.keys(args).forEach(function (key) {
          appendArg(query, key, args[key]);
        });
        var qs = query.toString();
        var url = exec.path + (qs ? "?" + qs : "");
        return fetch(url, {
          method: "GET",
          credentials: "same-origin",
          headers: { "__ONRUSH_WEBMCP_TOOL_CALL_HEADER__": entry.name },
          signal: signal,
        })
          .then(function (resp) {
            return resp.text().then(function (text) {
              return toContentResult(resp, text);
            });
          });
      }
      var body = new URLSearchParams();
      Object.keys(args).forEach(function (key) {
        appendArg(body, key, args[key]);
      });
      var headers = {
        "Content-Type": "application/x-www-form-urlencoded",
        "__ONRUSH_WEBMCP_TOOL_CALL_HEADER__": entry.name,
      };
      var token = readCsrfToken(exec.csrf);
      if (token) {
        body.append(exec.csrf.field, token);
        headers["X-CSRF-Token"] = token;
      }
      return fetch(exec.path, {
        method: "POST",
        credentials: "same-origin",
        headers: headers,
        body: body.toString(),
        signal: signal,
      })
        .then(function (resp) {
          return resp.text().then(function (text) {
            return toContentResult(resp, text);
          });
        });
    };
  }

  var controller = new AbortController();

  TOOLS.forEach(function (entry) {
    var tool = {
      name: entry.name,
      description: entry.description,
      inputSchema: entry.inputSchema,
      annotations: entry.annotations,
      execute: buildExecute(entry),
    };
    if (entry.title) {
      tool.title = entry.title;
    }
    mc.registerTool(tool, { signal: controller.signal }).catch(function (err) {
      if (typeof console !== "undefined" && console.warn) {
        console.warn("onrush-webmcp: registerTool failed for `" + entry.name + "`", err);
      }
    });
  });

  if (typeof window !== "undefined" && window.addEventListener) {
    window.addEventListener("pagehide", function (event) {
      if (!event.persisted) {
        controller.abort();
      }
    });
  }
})();"#;

/// The JSON shape one tool takes in the embedded table — a small, deliberately flat schema the
/// static runtime above dispatches on directly.
#[derive(Serialize)]
struct ToolEntry<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    description: &'a str,
    #[serde(rename = "inputSchema")]
    input_schema: &'a Value,
    annotations: AnnotationsEntry,
    execution: ExecutionEntry<'a>,
}

#[derive(Serialize)]
struct AnnotationsEntry {
    #[serde(rename = "readOnlyHint")]
    read_only_hint: bool,
    #[serde(rename = "untrustedContentHint")]
    untrusted_content_hint: bool,
}

impl From<ToolAnnotations> for AnnotationsEntry {
    fn from(a: ToolAnnotations) -> Self {
        AnnotationsEntry {
            read_only_hint: a.read_only_hint,
            untrusted_content_hint: a.untrusted_content_hint,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ExecutionEntry<'a> {
    Endpoint {
        method: &'static str,
        path: &'a str,
        /// Only present for `POST` — `GET` never sends a CSRF token (see `HttpMethod`'s doc).
        #[serde(skip_serializing_if = "Option::is_none")]
        csrf: Option<CsrfEntry<'a>>,
    },
    PageLocal {
        handler: &'a str,
    },
}

#[derive(Serialize)]
struct CsrfEntry<'a> {
    selector: &'a str,
    attribute: &'a str,
    /// The body field name the generated runtime writes the token to, in addition to the
    /// `X-CSRF-Token` header. Always [`onrush_view::form::CSRF_FIELD`] (`"_csrf_token"`) —
    /// not app-configurable, unlike [`selector`](Self::selector)/[`attribute`](Self::attribute):
    /// this is the field name `onrush_web`'s own CSRF middleware reads for a form-encoded
    /// request, not a convention that varies by app.
    field: &'a str,
}

/// Build one [`ToolEntry`] from a validated tool, resolving its effective CSRF locator against
/// the registry's `default_csrf`.
///
/// Panics if `tool` has no execution attached. Never reachable in practice:
/// [`WebMcpRegistry::add`] calls [`WebMcpTool::validate`] (which rejects a missing execution)
/// before a tool ever enters `self.tools`, so every tool [`script`](WebMcpRegistry::script)
/// iterates over has already been proven to have one.
///
/// A plain function rather than `impl From<&WebMcpTool> for ToolEntry` (an earlier version of
/// this code) because building an entry now genuinely needs a second input — the registry's
/// `default_csrf` — that a tool alone doesn't carry; `From` only ever takes the one value it's
/// converting.
fn build_tool_entry<'a>(tool: &'a WebMcpTool, default_csrf: &'a CsrfLocator) -> ToolEntry<'a> {
    let execution = match tool
        .execution_ref()
        .expect("registry only ever holds validated tools")
        .view()
    {
        ExecutionView::Endpoint { method, path } => ExecutionEntry::Endpoint {
            method: method.as_str(),
            path,
            csrf: match method {
                HttpMethod::Post => {
                    // Per-tool override wins when set ([`WebMcpTool::csrf_locator`]); otherwise
                    // fall back to the registry's default ([`WebMcpRegistry::with_csrf_locator`]
                    // or, underneath that, the spec-matching [`CsrfLocator::default`] every fresh
                    // registry starts with).
                    let locator = tool.csrf_override().unwrap_or(default_csrf);
                    Some(CsrfEntry {
                        selector: &locator.selector,
                        attribute: &locator.attribute,
                        field: onrush_view::form::CSRF_FIELD,
                    })
                }
                HttpMethod::Get => None,
            },
        },
        ExecutionView::PageLocal { handler } => ExecutionEntry::PageLocal { handler },
    };
    ToolEntry {
        name: tool.name(),
        title: tool.title_ref(),
        description: tool.description_ref(),
        input_schema: tool.input_schema_ref(),
        annotations: tool.annotations_ref().into(),
        execution,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{CsrfLocator, HttpMethod};
    use serde_json::json;

    fn get_tool(name: &str) -> WebMcpTool {
        WebMcpTool::new(name)
            .description("d")
            .endpoint(HttpMethod::Get, "/x")
    }

    #[test]
    fn a_new_registry_is_empty() {
        let reg = WebMcpRegistry::new();
        assert!(reg.is_empty());
        assert_eq!(reg.len(), 0);
    }

    #[test]
    fn add_accepts_a_valid_tool() {
        let mut reg = WebMcpRegistry::new();
        reg.add(get_tool("a")).unwrap();
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn add_rejects_an_invalid_tool_with_the_tool_error() {
        let mut reg = WebMcpRegistry::new();
        let invalid = WebMcpTool::new("").description("d").page_local("h");
        let err = reg.add(invalid).unwrap_err();
        assert_eq!(err, RegistryError::Tool(crate::error::ToolError::NameEmpty));
        assert!(reg.is_empty());
    }

    #[test]
    fn add_rejects_a_duplicate_name() {
        let mut reg = WebMcpRegistry::new();
        reg.add(get_tool("dup")).unwrap();
        let err = reg.add(get_tool("dup")).unwrap_err();
        assert_eq!(err, RegistryError::DuplicateName("dup".into()));
        // The first registration is untouched — a rejected duplicate doesn't clobber it.
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn the_chainable_tool_builder_propagates_errors() {
        let result = WebMcpRegistry::new()
            .tool(get_tool("a"))
            .and_then(|r| r.tool(get_tool("a")));
        assert!(result.is_err());
    }

    #[test]
    fn the_chainable_tool_builder_actually_builds_a_registry_on_the_success_path() {
        // The test above only ever exercises the failure path — an implementation of `tool`
        // that unconditionally returned `Err` (discarding the tool) would leave it green too.
        // Assert the success path actually accumulates tools.
        let reg = WebMcpRegistry::new()
            .tool(get_tool("a"))
            .and_then(|r| r.tool(get_tool("b")))
            .unwrap();
        assert_eq!(reg.len(), 2);
    }

    // --- script() structure ---

    #[test]
    fn an_empty_registry_renders_no_script_at_all() {
        // Regression test: an earlier version shipped the full ~5.7KB runtime (`var TOOLS =
        // [];`) even with nothing to register — dead weight on every render of a page that
        // hasn't opted any tool in yet. An empty registry now renders nothing.
        let script = WebMcpRegistry::new().script();
        assert_eq!(script, "");
    }

    #[test]
    fn a_non_empty_registry_produces_a_script_that_checks_for_modelcontext() {
        let mut reg = WebMcpRegistry::new();
        reg.add(get_tool("a")).unwrap();
        let script = reg.script();
        assert!(script.contains("document.modelContext"));
        assert!(script.contains("navigator.modelContext"));
    }

    #[test]
    fn script_creates_exactly_one_abortcontroller_and_aborts_it_on_pagehide() {
        let mut reg = WebMcpRegistry::new();
        reg.add(get_tool("a")).unwrap();
        let script = reg.script();
        assert_eq!(script.matches("new AbortController()").count(), 1);
        assert!(script.contains(r#"addEventListener("pagehide""#));
        assert!(script.contains("controller.abort()"));
    }

    #[test]
    fn the_pagehide_handler_skips_abort_on_a_bfcache_entry() {
        // A restored bfcache document never re-runs this script, so aborting on a `persisted`
        // pagehide would permanently strip every tool from the restored page. The abort must be
        // guarded on `!event.persisted`, not unconditional.
        let mut reg = WebMcpRegistry::new();
        reg.add(get_tool("a")).unwrap();
        let script = reg.script();
        assert!(script.contains("if (!event.persisted)"));
    }

    #[test]
    fn buildexecute_takes_a_second_options_argument_and_forwards_its_signal() {
        // Per the spec, `execute` is `(inputObject, options)` with `options.signal` an
        // `AbortSignal`; both fetch calls must receive it so an agent-side cancellation actually
        // cancels the in-flight request instead of leaving the write to complete regardless.
        let mut reg = WebMcpRegistry::new();
        reg.add(get_tool("a")).unwrap();
        let script = reg.script();
        assert!(script.contains("function (args, options)"));
        assert!(script.contains("var signal = options && options.signal;"));
        assert_eq!(script.matches("signal: signal").count(), 2);
    }

    #[test]
    fn script_catches_registertool_failures_individually() {
        let mut reg = WebMcpRegistry::new();
        reg.add(get_tool("a")).unwrap();
        let script = reg.script();
        assert!(script.contains("registerTool(tool, { signal: controller.signal }).catch"));
    }

    #[test]
    fn every_fetch_call_carries_a_marker_header_naming_the_tool() {
        // Without this, a tool-initiated request is byte-identical to ordinary browser traffic —
        // same cookie, same CSRF, same content type — leaving an operator with no way to see,
        // log, or rate-limit agent-initiated calls separately.
        let mut reg = WebMcpRegistry::new();
        reg.add(
            WebMcpTool::new("get_tool")
                .description("d")
                .endpoint(HttpMethod::Get, "/x"),
        )
        .unwrap();
        reg.add(
            WebMcpTool::new("post_tool")
                .description("d")
                .endpoint(HttpMethod::Post, "/y"),
        )
        .unwrap();
        let script = reg.script();
        assert_eq!(script.matches("X-Onrush-WebMCP").count(), 2);
        assert!(script.contains(r#"headers: { "X-Onrush-WebMCP": entry.name }"#));
        assert!(script.contains(r#""X-Onrush-WebMCP": entry.name,"#));
    }

    #[test]
    fn script_embeds_the_tool_table_with_names_and_descriptions() {
        let mut reg = WebMcpRegistry::new();
        reg.add(
            WebMcpTool::new("search_posts")
                .title("Search Posts")
                .description("Search posts by title")
                .endpoint(HttpMethod::Get, "/posts/search"),
        )
        .unwrap();
        let script = reg.script();
        assert!(script.contains("search_posts"));
        assert!(script.contains("Search posts by title"));
        assert!(script.contains("Search Posts"));
        assert!(script.contains("\"kind\":\"endpoint\""));
        assert!(script.contains("\"method\":\"GET\""));
        assert!(script.contains("\"path\":\"/posts/search\""));
    }

    #[test]
    fn a_get_endpoint_carries_no_csrf_entry() {
        let mut reg = WebMcpRegistry::new();
        reg.add(get_tool("get_tool")).unwrap();
        let script = reg.script();
        assert!(!script.contains("\"csrf\""));
    }

    #[test]
    fn a_post_endpoint_carries_the_default_csrf_locator() {
        let mut reg = WebMcpRegistry::new();
        reg.add(
            WebMcpTool::new("post_tool")
                .description("d")
                .endpoint(HttpMethod::Post, "/x"),
        )
        .unwrap();
        let script = reg.script();
        assert!(script.contains("\"csrf\""));
        assert!(script.contains(r#"meta[name=\"csrf-token\""#));
        assert!(script.contains("\"attribute\":\"content\""));
        // The field the runtime actually writes the token into, in the request body —
        // `onrush_web`'s CSRF middleware only ever reads this field for a form-encoded POST.
        assert!(script.contains("\"field\":\"_csrf_token\""));
    }

    #[test]
    fn the_runtime_writes_the_csrf_token_into_the_form_body_not_only_the_header() {
        // Regression test for the critical finding: sending the token only in the
        // `X-CSRF-Token` header is dead on arrival against `onrush_web::middleware::enforce_csrf`,
        // which reads `_csrf_token` from the body for an `application/x-www-form-urlencoded`
        // POST and never looks at the header in that branch. The generated runtime must append
        // the token to the body via `exec.csrf.field`, in addition to setting the header.
        let mut reg = WebMcpRegistry::new();
        reg.add(get_tool("a")).unwrap();
        let script = reg.script();
        assert!(script.contains("body.append(exec.csrf.field, token)"));
        assert!(script.contains(r#"headers["X-CSRF-Token"] = token;"#));
    }

    #[test]
    fn a_post_endpoint_honors_a_custom_csrf_locator() {
        let mut reg = WebMcpRegistry::new();
        reg.add(
            WebMcpTool::new("post_tool")
                .description("d")
                .csrf_locator(CsrfLocator::new("#token", "data-value"))
                .endpoint(HttpMethod::Post, "/x"),
        )
        .unwrap();
        let script = reg.script();
        assert!(script.contains("#token"));
        assert!(script.contains("data-value"));
    }

    #[test]
    fn with_csrf_locator_applies_to_a_post_tool_with_no_override_of_its_own() {
        let mut reg =
            WebMcpRegistry::new().with_csrf_locator(CsrfLocator::new("body", "data-csrf-token"));
        reg.add(
            WebMcpTool::new("post_tool")
                .description("d")
                .endpoint(HttpMethod::Post, "/x"),
        )
        .unwrap();
        let script = reg.script();
        assert!(script.contains(r#""selector":"body""#));
        assert!(script.contains(r#""attribute":"data-csrf-token""#));
    }

    #[test]
    fn a_tools_own_csrf_locator_override_wins_over_the_registrys_default() {
        let mut reg =
            WebMcpRegistry::new().with_csrf_locator(CsrfLocator::new("body", "data-csrf-token"));
        reg.add(
            WebMcpTool::new("post_tool")
                .description("d")
                .csrf_locator(CsrfLocator::new("#token", "data-value"))
                .endpoint(HttpMethod::Post, "/x"),
        )
        .unwrap();
        let script = reg.script();
        assert!(script.contains("\"selector\":\"#token\""));
        assert!(script.contains(r#""attribute":"data-value""#));
        assert!(!script.contains("data-csrf-token"));
    }

    #[test]
    fn a_page_local_tool_carries_its_handler_name_and_no_endpoint_fields() {
        let mut reg = WebMcpRegistry::new();
        reg.add(
            WebMcpTool::new("toggle_theme")
                .description("Toggle the theme")
                .page_local("toggleTheme"),
        )
        .unwrap();
        let script = reg.script();
        assert!(script.contains("\"kind\":\"page_local\""));
        assert!(script.contains("\"handler\":\"toggleTheme\""));
        assert!(!script.contains("\"method\""));
    }

    #[test]
    fn a_non_ok_response_is_reported_as_iserror_not_a_silent_success() {
        // Regression test: previously `resp.text()` was handed straight to the model with no
        // status check at all, so a 403 CSRF rejection (or any 4xx/5xx) came back indistinguishable
        // from a successful call.
        let mut reg = WebMcpRegistry::new();
        reg.add(get_tool("a")).unwrap();
        let script = reg.script();
        assert!(script.contains("if (!resp.ok)"));
        assert!(script.contains("result.isError = true;"));
    }

    #[test]
    fn argument_encoding_drops_reserved_keys_and_encodes_arrays_and_objects_safely() {
        // Regression test: `URLSearchParams.append(key, value)` used to run directly on every
        // raw argument, which (a) let a model-supplied "_method"/"_csrf_token" key ride straight
        // into the request, and (b) stringified an array/object argument via `ToString` into
        // useless output ("[object Object]", a comma-joined array indistinguishable from a
        // single string). `appendArg` is the shared fix for both.
        let mut reg = WebMcpRegistry::new();
        reg.add(get_tool("a")).unwrap();
        let script = reg.script();
        assert!(script.contains(r#"if (key.charAt(0) === "_""#));
        assert!(script.contains("Array.isArray(value)"));
        assert!(script.contains("JSON.stringify(value)"));
    }

    #[test]
    fn annotations_are_embedded_per_tool() {
        let mut reg = WebMcpRegistry::new();
        reg.add(
            WebMcpTool::new("t")
                .description("d")
                .annotations(ToolAnnotations {
                    read_only_hint: true,
                    untrusted_content_hint: true,
                })
                .endpoint(HttpMethod::Get, "/x"),
        )
        .unwrap();
        let script = reg.script();
        assert!(script.contains("\"readOnlyHint\":true"));
        assert!(script.contains("\"untrustedContentHint\":true"));
    }

    #[test]
    fn a_malicious_tool_description_never_produces_a_closing_script_tag_in_the_output() {
        let mut reg = WebMcpRegistry::new();
        reg.add(
            WebMcpTool::new("evil")
                .description("</script><script>alert(document.cookie)</script>")
                .input_schema(json!({ "type": "object" }))
                .endpoint(HttpMethod::Get, "/x"),
        )
        .unwrap();
        let script = reg.script();
        assert!(!script.to_ascii_lowercase().contains("</script"));
        // The value survives, just de-fanged for the HTML tokenizer.
        assert!(script.contains(r"<\/script"));
    }

    #[test]
    fn the_default_registry_via_default_trait_is_empty() {
        let reg = WebMcpRegistry::default();
        assert!(reg.is_empty());
    }
}
