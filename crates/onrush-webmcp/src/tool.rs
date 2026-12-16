//! [`WebMcpTool`] — the Rust mirror of the spec's `ModelContextTool` dictionary, plus the two
//! execution shapes this crate knows how to turn into a working browser `execute` callback.
//!
//! # Name grammar: characters, not bytes or UTF-16 units
//!
//! The spec types `ModelContextTool.name` as a WebIDL `DOMString` (1-128 characters, matching
//! `[A-Za-z0-9_-]+`... in practice implementations also allow `.`, matching MCP's own tool-name
//! grammar, which is what this crate enforces: `[A-Za-z0-9_.-]+`). A `DOMString` is UTF-16 in a
//! browser, so "128 characters" could mean UTF-16 code units, Unicode scalar values, or (if you
//! squint) bytes. This crate counts **Unicode scalar values** — `str::chars().count()`, the
//! same notion of "a character" `char` gives Rust code — for one reason: **the grammar already
//! restricts a legal name to ASCII**, and for pure ASCII text, scalar-value count, UTF-16-unit
//! count, and UTF-8 byte count are all the same number. The three interpretations only diverge
//! on a name containing a non-ASCII character — and any such name is rejected by the grammar
//! check regardless of which count let it through the length check first. So the choice never
//! changes whether a *valid* name is accepted; it only changes which [`ToolError`] variant an
//! *invalid* one is reported as (a 130-codepoint, all-non-ASCII name is `NameTooLong` under the
//! scalar-value count, chosen here, but would be `NameTooLong` at a different threshold under a
//! UTF-16 count too — either way it is rejected, just possibly by the other check first).
//! Scalar-value count is what `validate` computes, and it is documented here so nobody
//! "fixes" it into a byte count later and quietly starts rejecting valid multi-byte-adjacent
//! (but still ASCII) names on some other basis.
//!
//! # The two execution shapes
//!
//! A `ModelContextTool`'s `execute` callback is arbitrary JS in the spec; this crate only ever
//! generates one of two shapes for it — see the crate-private `Execution` enum below — because those are the only two
//! shapes [`crate::registry::WebMcpRegistry::script`] can emit without also emitting
//! attacker-influenced code as *executable* JS (rather than as data inside a JSON literal, which
//! is what the escaper in [`crate::script_escape`] exists to make safe). A per-tool bespoke
//! `execute` body would mean templating JS source around app-supplied strings — the exact shape
//! of bug the script escaper is built to avoid needing in the first place.

use serde_json::{Value, json};

use crate::error::ToolError;

/// Behavioural hints on a tool, mirroring the spec's `ToolAnnotations` dictionary.
///
/// Both fields default to `false` (the spec's own defaults) via [`Default`], matching
/// `onrush_mcp::protocol::ToolAnnotations`'s `Option<bool>` fields in spirit but not in shape:
/// WebMCP's `ToolAnnotations` gives both fields non-optional `= false` defaults directly in the
/// IDL, so there is no meaningful "unset" state to preserve here the way there is for MCP's
/// (which also carries `destructiveHint`/`idempotentHint`, hints WebMCP's dictionary doesn't
/// have at all).
///
/// `#[non_exhaustive]`, with chainable setters ([`read_only_hint`](Self::read_only_hint),
/// [`untrusted_content_hint`](Self::untrusted_content_hint)) alongside the public fields — the
/// annotations dictionary is the single part of the draft most likely to grow a third hint (MCP's
/// own already has two WebMCP lacks), and a struct literal naming every field is exactly what
/// breaks the day it does. `Default` plus the setters keeps construction just as terse
/// (`ToolAnnotations::default().read_only_hint(true)`) without pinning the field list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ToolAnnotations {
    /// The tool does not modify state — safe to call speculatively or repeatedly.
    pub read_only_hint: bool,
    /// The tool's result may include content from an untrusted source (page content, a
    /// third-party API response relayed through the endpoint, …) that a model should not treat
    /// as instructions.
    pub untrusted_content_hint: bool,
}

impl ToolAnnotations {
    /// Set [`read_only_hint`](Self::read_only_hint), chainable.
    pub fn read_only_hint(mut self, value: bool) -> Self {
        self.read_only_hint = value;
        self
    }

    /// Set [`untrusted_content_hint`](Self::untrusted_content_hint), chainable. Set this `true`
    /// on any `.endpoint(...)` tool whose route can render content another user (or the public)
    /// authored — a search result, a comment thread, anything backed by user-generated content —
    /// since [`WebMcpRegistry::script`](crate::registry::WebMcpRegistry::script) hands the
    /// model the endpoint's entire response body verbatim, with no way for this crate to tell
    /// "the app's own markup" apart from "text a stranger typed into a form".
    pub fn untrusted_content_hint(mut self, value: bool) -> Self {
        self.untrusted_content_hint = value;
        self
    }
}

/// Which HTTP method [`WebMcpTool::endpoint`] calls the app route with.
///
/// Only these two: `GET` (parameters become a query string — safe, idempotent, no CSRF token
/// needed, matching `onrush_web`'s own CSRF policy, which never checks GET at all) and `POST`
/// (parameters become a form-encoded body, `application/x-www-form-urlencoded` — the one
/// content type every existing server-rendered form route already accepts without a second
/// validation path). `PUT`/`PATCH`/`DELETE` aren't offered: a rush route reachable by those
/// verbs is a JSON API route (see `onrush_web`'s `api_pipeline`), not the "call an existing
/// form/GET route" shape this crate exists to make cheap — an app with a JSON API surface it
/// wants exposed as WebMCP tools can still do so by pointing `endpoint(Post, ...)` at a route
/// that accepts a method-override `_method` field the way an HTML form does (see
/// `onrush_view::form::METHOD_FIELD`), the same trick a browser itself is limited to.
///
/// `#[non_exhaustive]`: the `PUT`/`PATCH`/`DELETE` exclusion above is a considered position, not
/// an oversight, but it's a position about *this crate's* scope, not the spec's — WebMCP itself
/// places no restriction on the methods a tool's `execute` may use. If that argument ever loses
/// (a future JSON-endpoint mode, say), adding a variant should be a minor-version addition, not a
/// break; apps only ever construct this type (`HttpMethod::Get`/`::Post` at a call site), never
/// match it, so `#[non_exhaustive]` costs a well-behaved caller nothing today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HttpMethod {
    /// Parameters are serialized as a query string; no body, no CSRF token.
    Get,
    /// Parameters are form-encoded into the request body; the CSRF token located by
    /// [`CsrfLocator`] is sent both as the `_csrf_token` body field (what
    /// `onrush_web`'s CSRF middleware actually reads for a form-encoded request) and as the
    /// `X-CSRF-Token` header.
    Post,
}

impl HttpMethod {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            HttpMethod::Get => "GET",
            HttpMethod::Post => "POST",
        }
    }
}

/// Where the generated browser runtime finds the CSRF token to send with a `POST`
/// [`endpoint`](WebMcpTool::endpoint) call.
///
/// Deliberately **not** hardcoded to any one app's convention — a `WebMcpTool` is meant to call
/// into an app's existing routes, and different apps (and different template systems within
/// onrush itself: `onrush_view`'s layout, a hand-rolled page, a page generated by another
/// framework's app embedding this crate) may keep the token in different places. Both halves
/// are configurable independently: [`selector`](Self::selector) is any `document.querySelector`
/// argument locating the element, and [`attribute`](Self::attribute) is which attribute on that
/// element carries the token.
///
/// [`Default`] matches `onrush_view::layout`'s own convention —
/// `<meta name="csrf-token" content="…">`, the Phoenix/Rails-style tag every onrush page shell
/// already emits when rendered with a session (see `onrush_view::layout::layout_chrome_context`)
/// — because that is the one convention an onrush app gets for free without configuring
/// anything. An app that keeps the token somewhere else (a data attribute on `<body>`, a
/// different meta name) overrides it with [`WebMcpTool::csrf_locator`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CsrfLocator {
    /// A `document.querySelector` selector for the element carrying the token.
    pub selector: String,
    /// The attribute on the matched element holding the token value.
    pub attribute: String,
}

impl CsrfLocator {
    /// A locator for a token held in `attribute` on the element matched by `selector`
    /// (`document.querySelector(selector).getAttribute(attribute)` in the generated runtime).
    ///
    /// `#[non_exhaustive]` means this type can no longer be built with a struct literal from
    /// outside the crate — use this constructor (or [`CsrfLocator::default`] for the
    /// `onrush_view`-shell convention) instead.
    pub fn new(selector: impl Into<String>, attribute: impl Into<String>) -> Self {
        CsrfLocator {
            selector: selector.into(),
            attribute: attribute.into(),
        }
    }
}

impl Default for CsrfLocator {
    fn default() -> Self {
        CsrfLocator::new(r#"meta[name="csrf-token"]"#, "content")
    }
}

/// How a `WebMcpTool`'s `execute` callback actually does something, once called.
///
/// Both variants exist for the same reason described in the module doc: they're the two shapes
/// the generated runtime (in [`crate::registry`]) can dispatch generically from data, with no
/// per-tool JS to template (and therefore nothing app-supplied ever becomes *code* rather than
/// *data*).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Execution {
    /// `fetch` an existing, same-origin app route. See [`WebMcpTool::endpoint`].
    Endpoint { method: HttpMethod, path: String },
    /// Dispatch to a JS function the app registered on `window`. See
    /// [`WebMcpTool::page_local`].
    PageLocal { handler: String },
}

/// The Rust mirror of the spec's `ModelContextTool` dictionary, plus the execution shape that
/// becomes its `execute` callback.
///
/// Built with a consuming, chainable builder (`WebMcpTool::new(...).description(...)...`,
/// [`Form`](onrush_view::form::Form)'s shape) that never fails — every setter is infallible, so
/// a tool under construction is always a value you can keep passing around. All the fallible
/// checks the spec (and this crate's two strengthenings of it) actually require live in one
/// place, [`validate`](Self::validate), which [`WebMcpRegistry::add`](crate::registry::WebMcpRegistry::add)
/// calls for you. Call it yourself too where you want the [`ToolError`] surfaced earlier (a unit
/// test for a hand-built tool table, say).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebMcpTool {
    name: String,
    title: Option<String>,
    description: String,
    input_schema: Value,
    annotations: ToolAnnotations,
    execution: Option<Execution>,
    csrf: Option<CsrfLocator>,
}

impl WebMcpTool {
    /// Start building a tool named `name`. The description starts empty (so an unset one is
    /// caught by [`validate`](Self::validate) rather than silently shipped), the input schema
    /// defaults to `{"type": "object"}` (an object with no declared properties — valid, and the
    /// right default for a tool that takes no arguments), and no execution is attached yet. No
    /// CSRF locator is set either — see [`csrf_locator`](Self::csrf_locator) for what fills the
    /// gap when this tool is actually registered.
    pub fn new(name: impl Into<String>) -> Self {
        WebMcpTool {
            name: name.into(),
            title: None,
            description: String::new(),
            input_schema: json!({ "type": "object" }),
            annotations: ToolAnnotations::default(),
            execution: None,
            csrf: None,
        }
    }

    /// The tool's name, as given to [`new`](Self::new).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A human-readable title, distinct from `name` — the spec's optional `title` field.
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// The tool's description — required (and required non-blank; see [`ToolError`]).
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// The JSON Schema for this tool's arguments. Must serialize to a JSON object; see
    /// [`ToolError::InputSchemaNotAnObject`].
    pub fn input_schema(mut self, schema: Value) -> Self {
        self.input_schema = schema;
        self
    }

    /// Attach behavioural hints.
    pub fn annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = annotations;
        self
    }

    /// Make this tool's `execute` call an existing, same-origin app route with `fetch`,
    /// carrying the session cookie (`credentials: "same-origin"`) — the shape that makes WebMCP
    /// cheaper than standing up a server MCP endpoint: no OAuth handshake, and no second
    /// argument-validation path server-side, because the request lands on the same route (and
    /// runs through the same `browser_pipeline`/CSRF checks) a real form submission or link
    /// would.
    ///
    /// `path` is the route path (e.g. `"/posts/search"`), always same-origin — [`validate`]
    /// enforces it (`path` must start with a single `/`; a scheme or a protocol-relative `//`
    /// is rejected as [`ToolError::EndpointPathNotSameOrigin`]), since a cross-origin `fetch`
    /// couldn't carry the session cookie under `SameSite` anyway and would otherwise hand an
    /// attacker-controlled origin the session's CSRF token and every argument the model
    /// supplied. For [`HttpMethod::Post`], the CSRF token located by
    /// [`csrf_locator`](Self::csrf_locator) (or its default) is sent **both** as the
    /// `_csrf_token` form field (`onrush_web::middleware::enforce_csrf`'s form-content-type
    /// branch reads the token from the body, not the header — see
    /// `onrush_view::form::CSRF_FIELD`) and as the `X-CSRF-Token` header (for a non-form route
    /// that checks the header instead); `HttpMethod::Get` never sends one, matching
    /// `onrush_web`'s own policy of only checking CSRF on state-changing methods.
    ///
    /// [`validate`]: Self::validate
    pub fn endpoint(mut self, method: HttpMethod, path: impl Into<String>) -> Self {
        self.execution = Some(Execution::Endpoint {
            method,
            path: path.into(),
        });
        self
    }

    /// Override where the generated `POST` `execute` finds the CSRF token, for this tool only.
    /// Takes effect only for [`HttpMethod::Post`] endpoints; harmless (and unused) to call on a
    /// `GET`-endpoint or `page_local` tool. Independent of call order relative to
    /// [`endpoint`](Self::endpoint) — it sets a field on the tool, not on the execution variant,
    /// so `.csrf_locator(...)` before `.endpoint(...)` works exactly like after.
    ///
    /// A tool that never calls this uses whichever locator the registry it's added to was built
    /// with ([`WebMcpRegistry::with_csrf_locator`](crate::registry::WebMcpRegistry::with_csrf_locator)),
    /// or [`CsrfLocator::default`] if the registry wasn't given one either — the same
    /// three-level fallback [`onrush_view`] itself would use for a per-app convention with a
    /// framework-wide default underneath it. Call this only for the one POST tool whose route
    /// genuinely keeps its token somewhere unusual; set the registry-level default instead when
    /// every tool in an app shares a nonstandard convention, so it isn't repeated per tool.
    pub fn csrf_locator(mut self, locator: CsrfLocator) -> Self {
        self.csrf = Some(locator);
        self
    }

    /// Make this tool's `execute` dispatch to `window[handler_name]` — a JS function the app
    /// registered itself, for a tool that manipulates pure page/client state (toggling a
    /// details panel, scrolling to a section, reading something out of `localStorage`) where
    /// there is no server route to call at all.
    ///
    /// **Handler contract.** The generated runtime calls `window[handler_name](args, options)`
    /// and returns whatever it returns, unmodified — unlike an [`endpoint`](Self::endpoint)
    /// tool, where the runtime itself wraps the `fetch` response into the
    /// `{ content: [...], isError }` shape the model expects (`toContentResult`, see
    /// [`crate::registry`]), a page-local handler gets no such help: it must build and return
    /// that same result shape itself, e.g. `{ content: [{ type: "text", text: "…" }] }`, adding
    /// `isError: true` when the call failed. Returning a promise is fine — the runtime chains
    /// onto whatever the handler returns before handing the result back to the model. `args` is
    /// the call's arguments (parsed JSON, one property per `inputSchema` property); `options` is
    /// passed through unchanged from whatever WebMCP's own `execute(args, options)` hands the
    /// runtime (this crate itself only ever reads `options.signal`, for the endpoint branch's
    /// `fetch`).
    pub fn page_local(mut self, handler_name: impl Into<String>) -> Self {
        self.execution = Some(Execution::PageLocal {
            handler: handler_name.into(),
        });
        self
    }

    /// Check this tool against the spec's `ModelContextTool` constraints, plus this crate's two
    /// deliberate strengthenings (a non-blank description; an execution must be attached) — see
    /// [`ToolError`] for the full, individually-tested list. Called for you by
    /// [`WebMcpRegistry::add`](crate::registry::WebMcpRegistry::add); call it directly to
    /// surface the error before you even have a registry (constructing a static tool table in a
    /// test, say).
    pub fn validate(&self) -> Result<(), ToolError> {
        validate_name(&self.name)?;
        validate_description(&self.name, &self.description)?;
        validate_input_schema(&self.name, &self.input_schema)?;
        match &self.execution {
            None => {
                return Err(ToolError::MissingExecution {
                    name: self.name.clone(),
                });
            }
            Some(Execution::Endpoint { path, .. }) => {
                validate_endpoint_path(&self.name, path)?;
                validate_endpoint_input_schema(&self.name, &self.input_schema)?;
            }
            Some(Execution::PageLocal { handler }) => {
                validate_page_local_handler(&self.name, handler)?;
            }
        }
        Ok(())
    }

    /// The title, if set.
    pub(crate) fn title_ref(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// The description.
    pub(crate) fn description_ref(&self) -> &str {
        &self.description
    }

    /// The input schema.
    pub(crate) fn input_schema_ref(&self) -> &Value {
        &self.input_schema
    }

    /// The annotations.
    pub(crate) fn annotations_ref(&self) -> ToolAnnotations {
        self.annotations
    }

    /// The execution shape, for the registry's script renderer.
    pub(crate) fn execution_ref(&self) -> Option<&Execution> {
        self.execution.as_ref()
    }

    /// This tool's own CSRF locator override, if [`csrf_locator`](Self::csrf_locator) was ever
    /// called — `None` means "use the registry's default", for the registry's script renderer to
    /// resolve (see [`WebMcpRegistry::with_csrf_locator`](crate::registry::WebMcpRegistry::with_csrf_locator)).
    pub(crate) fn csrf_override(&self) -> Option<&CsrfLocator> {
        self.csrf.as_ref()
    }
}

/// A read-only view onto an [`Execution`], for [`crate::registry`]'s JSON entry builder — kept
/// crate-private (unlike a `pub` accessor returning `&Execution` directly) so `Execution`'s
/// variants can stay unlisted from `WebMcpTool`'s public API surface; the registry is the only
/// other thing in this crate that needs to look inside one.
pub(crate) enum ExecutionView<'a> {
    Endpoint { method: HttpMethod, path: &'a str },
    PageLocal { handler: &'a str },
}

impl Execution {
    pub(crate) fn view(&self) -> ExecutionView<'_> {
        match self {
            Execution::Endpoint { method, path } => ExecutionView::Endpoint {
                method: *method,
                path,
            },
            Execution::PageLocal { handler } => ExecutionView::PageLocal { handler },
        }
    }
}

/// `ModelContextTool.name`: 1-128 Unicode scalar values, `[A-Za-z0-9_.-]+`. See the module doc
/// for why scalar values (not bytes, not UTF-16 units) is the count that matters here.
fn validate_name(name: &str) -> Result<(), ToolError> {
    if name.is_empty() {
        return Err(ToolError::NameEmpty);
    }
    let char_count = name.chars().count();
    if char_count > 128 {
        return Err(ToolError::NameTooLong {
            name: name.to_string(),
            char_count,
        });
    }
    for (index, ch) in name.chars().enumerate() {
        let allowed = ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.');
        if !allowed {
            return Err(ToolError::NameInvalidChar {
                name: name.to_string(),
                bad_char: ch,
                index,
            });
        }
    }
    Ok(())
}

/// `ModelContextTool.description`: non-empty per the spec, non-blank per this crate's own
/// strengthening (see [`ToolError::DescriptionWhitespaceOnly`]).
fn validate_description(name: &str, description: &str) -> Result<(), ToolError> {
    if description.is_empty() {
        return Err(ToolError::DescriptionEmpty {
            name: name.to_string(),
        });
    }
    if description.trim().is_empty() {
        return Err(ToolError::DescriptionWhitespaceOnly {
            name: name.to_string(),
        });
    }
    Ok(())
}

/// `ModelContextTool.inputSchema`: must serialize to a JSON object. Checked for every tool
/// regardless of execution shape.
fn validate_input_schema(name: &str, schema: &Value) -> Result<(), ToolError> {
    if !schema.is_object() {
        return Err(ToolError::InputSchemaNotAnObject {
            name: name.to_string(),
            actual: ToolError::json_type_name(schema),
        });
    }
    if schema_contains_proto_key(schema) {
        return Err(ToolError::InputSchemaReservedKey {
            name: name.to_string(),
        });
    }
    Ok(())
}

/// This crate's own strengthening, and **endpoint-only**: an `inputSchema` whose top-level
/// `properties` declares an `_`-prefixed key would validate fine but the generated runtime's
/// `appendArg` (see [`crate::registry`]) silently drops any such argument key before an
/// endpoint's `fetch` ever sees it. A `page_local` tool never goes through `appendArg` — its
/// `args` are passed straight to the app's own handler — so the same property reaches that
/// handler exactly as declared and is deliberately not rejected here; see
/// [`ToolError::InputSchemaUnderscorePrefixedProperty`].
fn validate_endpoint_input_schema(name: &str, schema: &Value) -> Result<(), ToolError> {
    if let Some(property) = first_underscore_prefixed_top_level_property(schema) {
        return Err(ToolError::InputSchemaUnderscorePrefixedProperty {
            name: name.to_string(),
            property,
        });
    }
    Ok(())
}

/// The first (in iteration order) top-level `properties` key starting with `_`, if any.
///
/// Deliberately **not** recursive, unlike [`schema_contains_proto_key`]: the generated runtime's
/// `appendArg` only ever drops a key from `Object.keys(args)` — the tool call's top-level
/// argument names — never anything nested inside an object-valued argument (those are
/// `JSON.stringify`d whole, verbatim, and the route on the other end decides what to do with
/// them). A nested `_`-prefixed property inside a `properties.filter.properties` sub-schema, say,
/// describes a key inside a JSON blob the runtime never inspects, so it reaches the endpoint
/// exactly as declared and isn't the silent-drop bug this check exists to catch.
fn first_underscore_prefixed_top_level_property(schema: &Value) -> Option<String> {
    let properties = schema.get("properties")?.as_object()?;
    properties.keys().find(|key| key.starts_with('_')).cloned()
}

/// Whether `value` (or anything nested inside it) is a JSON object with a literal `"__proto__"`
/// key. [`crate::registry::WebMcpRegistry::script`] splices the tool table as a JS object/array
/// *literal*, not `JSON.parse`d text, and a quoted `"__proto__"` key in object-literal syntax is
/// special-cased by the language: `{"__proto__": v}` sets the object's prototype to `v` rather
/// than creating an own data property named `__proto__` (ECMA-262 `PropertyDefinitionEvaluation`
/// for `PropertyName : StringLiteral`). An app-supplied schema containing that key would
/// therefore reach the browser as a prototype mutation, not as the schema the app wrote — caught
/// here instead.
fn schema_contains_proto_key(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key("__proto__") || map.values().any(schema_contains_proto_key)
        }
        Value::Array(items) => items.iter().any(schema_contains_proto_key),
        _ => false,
    }
}

/// [`WebMcpTool::page_local`]'s `handler_name` becomes `window[handler_name]` in the generated
/// runtime, looked up (and called) at call time. Bracket property access accepts any string —
/// unlike a `window.foo` dotted lookup, it isn't restricted to valid JS identifier syntax — so
/// there's no character class worth enforcing here the way [`validate_name`] enforces one for
/// the tool name itself. A blank (empty or all-whitespace) handler name is different: `window[""]`
/// and `window["   "]` are never a real function in any app, so a blank name is always a mistake,
/// and today it surfaces only in the browser as a thrown "is not a function" — exactly the class
/// of failure this crate exists to catch at build time instead. That is deliberately as far as
/// this check goes: nothing about a *non-blank* handler name can be shown wrong without actually
/// having the page's `window` to look it up against, which this crate never has.
fn validate_page_local_handler(name: &str, handler: &str) -> Result<(), ToolError> {
    if handler.trim().is_empty() {
        return Err(ToolError::PageLocalHandlerBlank {
            name: name.to_string(),
        });
    }
    Ok(())
}

/// [`WebMcpTool::endpoint`]'s doc guarantees `path` is always same-origin. Enforce it: `path`
/// must start with a single `/` (a same-origin absolute path) — not a scheme (`https://...`,
/// which `starts_with('/')` already excludes) and not a protocol-relative `//host/...` (which
/// resolves off-origin exactly like a scheme-prefixed URL does).
fn validate_endpoint_path(name: &str, path: &str) -> Result<(), ToolError> {
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.contains('\\')
        || path.chars().any(|c| c.is_ascii_control())
    {
        return Err(ToolError::EndpointPathNotSameOrigin {
            name: name.to_string(),
            path: path.to_string(),
        });
    }
    if path.contains('?') || path.contains('#') {
        return Err(ToolError::EndpointPathContainsQueryOrFragment {
            name: name.to_string(),
            path: path.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_rejects_browser_url_normalization_escapes() {
        for path in [
            "/\\evil.example/x",
            "/\t/evil.example/x",
            "/\r/evil.example/x",
            "/\n/evil.example/x",
        ] {
            assert!(validate_endpoint_path("test", path).is_err(), "{path:?}");
        }
        assert!(validate_endpoint_path("test", "/tools/search").is_ok());
    }

    fn valid_tool() -> WebMcpTool {
        WebMcpTool::new("search_posts")
            .description("Search posts by title")
            .endpoint(HttpMethod::Get, "/posts/search")
    }

    // --- name grammar: bounds ---

    #[test]
    fn a_one_char_name_is_accepted() {
        let tool = WebMcpTool::new("a").description("d").page_local("h");
        assert!(tool.validate().is_ok());
    }

    #[test]
    fn a_128_char_name_is_accepted() {
        let name = "a".repeat(128);
        let tool = WebMcpTool::new(name).description("d").page_local("h");
        assert!(tool.validate().is_ok());
    }

    #[test]
    fn a_129_char_name_is_rejected() {
        let name = "a".repeat(129);
        let tool = WebMcpTool::new(name).description("d").page_local("h");
        match tool.validate() {
            Err(ToolError::NameTooLong { char_count, .. }) => assert_eq!(char_count, 129),
            other => panic!("expected NameTooLong, got {other:?}"),
        }
    }

    #[test]
    fn an_empty_name_is_rejected() {
        let tool = WebMcpTool::new("").description("d").page_local("h");
        assert_eq!(tool.validate(), Err(ToolError::NameEmpty));
    }

    // --- name grammar: rejection cases ---

    #[test]
    fn a_name_with_a_space_is_rejected() {
        let tool = WebMcpTool::new("search posts")
            .description("d")
            .page_local("h");
        match tool.validate() {
            Err(ToolError::NameInvalidChar {
                bad_char, index, ..
            }) => {
                assert_eq!(bad_char, ' ');
                assert_eq!(index, 6);
            }
            other => panic!("expected NameInvalidChar, got {other:?}"),
        }
    }

    #[test]
    fn a_multibyte_char_in_the_name_is_rejected_not_silently_counted_differently() {
        // "café" — the 'é' is non-ASCII (2 UTF-8 bytes, 1 scalar value); it must be rejected
        // as an invalid character, not merely counted oddly by the length check.
        let tool = WebMcpTool::new("café").description("d").page_local("h");
        match tool.validate() {
            Err(ToolError::NameInvalidChar {
                bad_char, index, ..
            }) => {
                assert_eq!(bad_char, 'é');
                assert_eq!(index, 3); // scalar-value index: c-a-f-é
            }
            other => panic!("expected NameInvalidChar, got {other:?}"),
        }
    }

    #[test]
    fn a_name_longer_than_128_chars_is_rejected() {
        let name = "x".repeat(200);
        let tool = WebMcpTool::new(name).description("d").page_local("h");
        assert!(matches!(
            tool.validate(),
            Err(ToolError::NameTooLong {
                char_count: 200,
                ..
            })
        ));
    }

    #[test]
    fn names_with_underscore_hyphen_and_period_are_all_accepted() {
        let tool = WebMcpTool::new("search_posts-v2.beta")
            .description("d")
            .page_local("h");
        assert!(tool.validate().is_ok());
    }

    #[test]
    fn uppercase_ascii_letters_are_accepted() {
        let tool = WebMcpTool::new("SearchPosts")
            .description("d")
            .page_local("h");
        assert!(tool.validate().is_ok());
    }

    // --- description ---

    #[test]
    fn an_empty_description_is_rejected() {
        let tool = WebMcpTool::new("t").page_local("h");
        assert_eq!(
            tool.validate(),
            Err(ToolError::DescriptionEmpty { name: "t".into() })
        );
    }

    #[test]
    fn a_whitespace_only_description_is_rejected() {
        let tool = WebMcpTool::new("t").description("   \n\t").page_local("h");
        assert_eq!(
            tool.validate(),
            Err(ToolError::DescriptionWhitespaceOnly { name: "t".into() })
        );
    }

    #[test]
    fn a_real_description_is_accepted() {
        assert!(valid_tool().validate().is_ok());
    }

    // --- input schema shape ---

    #[test]
    fn the_default_input_schema_is_a_valid_empty_object_schema() {
        let tool = WebMcpTool::new("t").description("d").page_local("h");
        assert!(tool.validate().is_ok());
    }

    #[test]
    fn an_array_input_schema_is_rejected() {
        let tool = WebMcpTool::new("t")
            .description("d")
            .input_schema(json!(["not", "an", "object"]))
            .page_local("h");
        assert_eq!(
            tool.validate(),
            Err(ToolError::InputSchemaNotAnObject {
                name: "t".into(),
                actual: "array",
            })
        );
    }

    #[test]
    fn a_null_input_schema_is_rejected() {
        let tool = WebMcpTool::new("t")
            .description("d")
            .input_schema(Value::Null)
            .page_local("h");
        assert_eq!(
            tool.validate(),
            Err(ToolError::InputSchemaNotAnObject {
                name: "t".into(),
                actual: "null",
            })
        );
    }

    #[test]
    fn a_scalar_input_schema_is_rejected() {
        let tool = WebMcpTool::new("t")
            .description("d")
            .input_schema(json!("nope"))
            .page_local("h");
        assert!(matches!(
            tool.validate(),
            Err(ToolError::InputSchemaNotAnObject {
                actual: "string",
                ..
            })
        ));
    }

    #[test]
    fn an_object_input_schema_with_properties_is_accepted() {
        let tool = WebMcpTool::new("t")
            .description("d")
            .input_schema(json!({ "type": "object", "properties": { "q": { "type": "string" } } }))
            .page_local("h");
        assert!(tool.validate().is_ok());
    }

    #[test]
    fn a_top_level_proto_property_key_is_rejected() {
        // script() splices the table as a JS object *literal*, where a quoted "__proto__" key
        // mutates the object's prototype instead of creating a data property — see
        // `ToolError::InputSchemaReservedKey`'s doc.
        let tool = WebMcpTool::new("t")
            .description("d")
            .input_schema(
                json!({ "type": "object", "properties": { "__proto__": { "type": "string" } } }),
            )
            .page_local("h");
        assert_eq!(
            tool.validate(),
            Err(ToolError::InputSchemaReservedKey { name: "t".into() })
        );
    }

    #[test]
    fn a_nested_proto_property_key_is_also_rejected() {
        let tool = WebMcpTool::new("t")
            .description("d")
            .input_schema(json!({
                "type": "object",
                "properties": { "filter": { "type": "object", "properties": { "__proto__": {} } } }
            }))
            .page_local("h");
        assert!(matches!(
            tool.validate(),
            Err(ToolError::InputSchemaReservedKey { .. })
        ));
    }

    #[test]
    fn a_top_level_underscore_prefixed_property_is_rejected_on_an_endpoint_tool() {
        // Regression test: the generated runtime's `appendArg` silently drops any top-level
        // argument key starting with "_" — a schema that *declares* one would validate, the
        // model would dutifully supply it, and the argument would vanish with no error anyone
        // could see. Caught at build time instead. `appendArg` only runs for endpoint tools, so
        // this must be built with `.endpoint(...)`, not `.page_local(...)` — see the sibling
        // test below for why a page-local tool is exempt.
        let tool = WebMcpTool::new("t")
            .description("d")
            .input_schema(
                json!({ "type": "object", "properties": { "_page": { "type": "integer" } } }),
            )
            .endpoint(HttpMethod::Get, "/t");
        assert_eq!(
            tool.validate(),
            Err(ToolError::InputSchemaUnderscorePrefixedProperty {
                name: "t".into(),
                property: "_page".into(),
            })
        );
    }

    #[test]
    fn a_page_local_tool_may_declare_an_underscore_prefixed_property() {
        // The page-local branch of the generated runtime passes `args` straight to the app's
        // own handler and never calls `appendArg` — so, unlike an endpoint tool, an
        // `_`-prefixed top-level property is never silently dropped and must not be rejected.
        let tool = WebMcpTool::new("t")
            .description("d")
            .input_schema(
                json!({ "type": "object", "properties": { "_page": { "type": "integer" } } }),
            )
            .page_local("h");
        assert!(tool.validate().is_ok());
    }

    #[test]
    fn a_nested_underscore_prefixed_property_is_not_rejected() {
        // Only the top level matters: a nested property lives inside a JSON blob the runtime
        // `JSON.stringify`s and sends whole — it's never inspected key-by-key, so it isn't
        // dropped, and rejecting it here would be flagging a non-bug.
        let tool = WebMcpTool::new("t")
            .description("d")
            .input_schema(json!({
                "type": "object",
                "properties": {
                    "filter": {
                        "type": "object",
                        "properties": { "_internal": { "type": "string" } }
                    }
                }
            }))
            .endpoint(HttpMethod::Get, "/t");
        assert!(tool.validate().is_ok());
    }

    // --- execution required ---

    #[test]
    fn a_tool_with_no_execution_attached_is_rejected() {
        let tool = WebMcpTool::new("t").description("d");
        assert_eq!(
            tool.validate(),
            Err(ToolError::MissingExecution { name: "t".into() })
        );
    }

    #[test]
    fn an_endpoint_tool_validates() {
        let tool = valid_tool();
        assert!(tool.validate().is_ok());
    }

    #[test]
    fn a_page_local_tool_validates() {
        let tool = WebMcpTool::new("toggle_theme")
            .description("Toggle the page theme")
            .page_local("toggleTheme");
        assert!(tool.validate().is_ok());
    }

    // --- page-local handler name ---

    #[test]
    fn an_empty_page_local_handler_name_is_rejected() {
        let tool = WebMcpTool::new("t").description("d").page_local("");
        assert_eq!(
            tool.validate(),
            Err(ToolError::PageLocalHandlerBlank { name: "t".into() })
        );
    }

    #[test]
    fn a_whitespace_only_page_local_handler_name_is_rejected() {
        let tool = WebMcpTool::new("t").description("d").page_local("   ");
        assert!(matches!(
            tool.validate(),
            Err(ToolError::PageLocalHandlerBlank { .. })
        ));
    }

    // --- endpoint path same-origin ---

    #[test]
    fn an_absolute_url_endpoint_path_is_rejected() {
        let tool = WebMcpTool::new("t")
            .description("d")
            .endpoint(HttpMethod::Post, "https://evil.example/collect");
        assert_eq!(
            tool.validate(),
            Err(ToolError::EndpointPathNotSameOrigin {
                name: "t".into(),
                path: "https://evil.example/collect".into(),
            })
        );
    }

    #[test]
    fn a_protocol_relative_endpoint_path_is_rejected() {
        let tool = WebMcpTool::new("t")
            .description("d")
            .endpoint(HttpMethod::Get, "//evil.example/collect");
        assert!(matches!(
            tool.validate(),
            Err(ToolError::EndpointPathNotSameOrigin { .. })
        ));
    }

    #[test]
    fn a_path_missing_its_leading_slash_is_rejected() {
        let tool = WebMcpTool::new("t")
            .description("d")
            .endpoint(HttpMethod::Get, "posts/search");
        assert!(matches!(
            tool.validate(),
            Err(ToolError::EndpointPathNotSameOrigin { .. })
        ));
    }

    #[test]
    fn a_same_origin_absolute_endpoint_path_is_accepted() {
        let tool = WebMcpTool::new("t")
            .description("d")
            .endpoint(HttpMethod::Get, "/posts/search");
        assert!(tool.validate().is_ok());
    }

    // --- endpoint path owns its own query string ---

    #[test]
    fn an_endpoint_path_with_an_embedded_query_string_is_rejected() {
        // The generated runtime appends its own query string built from the tool's arguments
        // (`exec.path + "?" + qs`); a path that already has one produces `/x?a=1?q=2`, silently
        // corrupting whichever argument comes second.
        let tool = WebMcpTool::new("t")
            .description("d")
            .endpoint(HttpMethod::Get, "/x?a=1");
        assert_eq!(
            tool.validate(),
            Err(ToolError::EndpointPathContainsQueryOrFragment {
                name: "t".into(),
                path: "/x?a=1".into(),
            })
        );
    }

    #[test]
    fn an_endpoint_path_with_an_embedded_fragment_is_rejected() {
        let tool = WebMcpTool::new("t")
            .description("d")
            .endpoint(HttpMethod::Get, "/x#section");
        assert!(matches!(
            tool.validate(),
            Err(ToolError::EndpointPathContainsQueryOrFragment { .. })
        ));
    }

    // --- builder plumbing ---

    #[test]
    fn csrf_locator_can_be_set_before_endpoint_is_called() {
        // Order independence: csrf() sets a field on WebMcpTool, not inside the Execution
        // variant, so calling it before `.endpoint(...)` must not be silently dropped.
        let tool = WebMcpTool::new("t")
            .description("d")
            .csrf_locator(CsrfLocator::new("#csrf", "data-token"))
            .endpoint(HttpMethod::Post, "/x");
        let locator = tool.csrf_override().expect("csrf_locator was called");
        assert_eq!(locator.selector, "#csrf");
        assert_eq!(locator.attribute, "data-token");
    }

    #[test]
    fn a_tool_that_never_calls_csrf_locator_has_no_override() {
        // `None` here is what tells the registry's script renderer to fall back to the
        // registry-level default (or the spec default underneath that) — a tool built with no
        // override must not silently carry `CsrfLocator::default()` itself, or the registry
        // could never tell "unset" apart from "explicitly set to the default".
        let tool = WebMcpTool::new("t")
            .description("d")
            .endpoint(HttpMethod::Post, "/x");
        assert!(tool.csrf_override().is_none());
    }

    #[test]
    fn the_default_csrf_locator_matches_onrush_views_meta_tag_convention() {
        let locator = CsrfLocator::default();
        assert_eq!(locator.selector, r#"meta[name="csrf-token"]"#);
        assert_eq!(locator.attribute, "content");
    }

    #[test]
    fn name_and_title_accessors_round_trip() {
        let tool = WebMcpTool::new("t")
            .title("Human Title")
            .description("d")
            .page_local("h");
        assert_eq!(tool.name(), "t");
        assert_eq!(tool.title_ref(), Some("Human Title"));
        assert_eq!(tool.description_ref(), "d");
    }
}
