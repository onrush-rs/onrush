//! Typed errors for [`crate::tool::WebMcpTool`] validation and
//! [`crate::registry::WebMcpRegistry`] registration.
//!
//! Every rejection a `WebMcpTool`/`WebMcpRegistry` can produce is a named variant here, not a
//! `String` or an `anyhow::Error` — the browser gives an app **no useful diagnostic** when a
//! tool it registers turns out to violate the spec (a malformed `registerTool` call just
//! rejects its own promise, silently, in a console most developers never open), so the one
//! place a mistake can be caught loudly is at construction time in Rust, and a loud catch
//! needs a message specific enough to fix on the first read.

use serde_json::Value;

/// Why a [`crate::tool::WebMcpTool`] failed [`validate`](crate::tool::WebMcpTool::validate)
/// against the WebMCP spec — or against this crate's two deliberate strengthenings of it (a
/// whitespace-only description, and requiring an execution to be attached before the tool is
/// usable at all).
///
/// `#[non_exhaustive]`: this enum tracks a Community Group **draft**, and every review pass over
/// this crate so far has added a rule the spec's own text only implies (`EndpointPathNotSameOrigin`,
/// `InputSchemaReservedKey`, `InputSchemaUnderscorePrefixedProperty` all landed in the same review
/// cycle) — the next one will too. Without `#[non_exhaustive]`, each new variant is a semver
/// break for every app `match`ing on this type; with it, `match ... { _ => ... }` (or matching
/// only the variants an app cares about) keeps compiling across a validation-rule addition, the
/// same way it already would across a minor version bump for any other reason.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ToolError {
    /// `ModelContextTool.name` must be 1-128 characters; this name is the empty string.
    #[error(
        "webmcp tool name is empty — the spec requires 1-128 characters matching `[A-Za-z0-9_.-]+`"
    )]
    NameEmpty,

    /// `ModelContextTool.name` must be at most 128 characters. Counted in Unicode scalar
    /// values (`str::chars().count()`), not UTF-16 code units or bytes — see the module doc on
    /// [`crate::tool`] for why the three counts never actually disagree on a name this crate
    /// would otherwise accept.
    #[error(
        "webmcp tool name `{name}` is {char_count} characters long — the spec allows at most 128"
    )]
    NameTooLong {
        /// The offending name, verbatim.
        name: String,
        /// Its length in Unicode scalar values.
        char_count: usize,
    },

    /// `ModelContextTool.name` must match `[A-Za-z0-9_.-]+` — ASCII alphanumerics plus
    /// underscore, hyphen, and period only. Any other character, including any multi-byte
    /// (non-ASCII) one, is rejected; see [`crate::tool`]'s module doc for why ASCII-only is the
    /// correct reading of the grammar rather than an over-strict one.
    #[error(
        "webmcp tool name `{name}` contains {bad_char:?} at character index {index} — names must \
         match `[A-Za-z0-9_.-]+` (ASCII letters, digits, `_`, `-`, `.` only)"
    )]
    NameInvalidChar {
        /// The offending name, verbatim.
        name: String,
        /// The first disallowed character encountered.
        bad_char: char,
        /// Its position, in Unicode scalar values from the start of the name.
        index: usize,
    },

    /// `ModelContextTool.description` must be non-empty per the spec.
    #[error("webmcp tool `{name}`'s description is empty — a model can't use an undescribed tool")]
    DescriptionEmpty {
        /// The tool's name (for locating it among many).
        name: String,
    },

    /// A deliberate strengthening of the spec's plain "non-empty" rule: a description that is
    /// only whitespace passes a naive `is_empty()` check but is exactly as useless to a model
    /// as the empty string, so this crate rejects it too.
    #[error(
        "webmcp tool `{name}`'s description is whitespace-only — as useless to a model as an \
         empty one"
    )]
    DescriptionWhitespaceOnly {
        /// The tool's name.
        name: String,
    },

    /// `ModelContextTool.inputSchema` must serialize to a JSON *object* (or be entirely
    /// absent) — the spec's `object inputSchema` IDL type is JSON Schema, and every JSON
    /// Schema that describes a tool call's arguments is itself an object schema (`tools/call`
    /// arguments are always a JSON object, per MCP and per WebMCP's own `executeTool`
    /// `inputObject`). An array, scalar, or `null` schema can never validate real call
    /// arguments, so it is rejected here rather than shipped to the browser to fail silently
    /// there instead.
    #[error(
        "webmcp tool `{name}`'s inputSchema serializes to a JSON {actual}, not an object — \
         `tools/call` arguments are always a JSON object, so the schema describing them must be too"
    )]
    InputSchemaNotAnObject {
        /// The tool's name.
        name: String,
        /// The JSON type the schema actually serialized to (`"array"`, `"string"`, …).
        actual: &'static str,
    },

    /// `inputSchema` (at any nesting depth) has a literal `__proto__` object key.
    /// [`crate::registry::WebMcpRegistry::script`] splices the tool table as a JS
    /// object/array *literal* rather than `JSON.parse`d text, and `{"__proto__": v}` in
    /// object-literal syntax mutates the object's prototype instead of creating a normal
    /// property — so a schema with this key would not reach the browser as the schema the app
    /// wrote. Rejected here rather than silently reinterpreted there.
    #[error(
        "webmcp tool `{name}`'s inputSchema has a `__proto__` key — that key has special \
         meaning as a JS object-literal property and cannot be carried through safely"
    )]
    InputSchemaReservedKey {
        /// The tool's name.
        name: String,
    },

    /// This crate's own requirement, not the spec's: a `WebMcpTool` with no execution attached
    /// (neither [`endpoint`](crate::tool::WebMcpTool::endpoint) nor
    /// [`page_local`](crate::tool::WebMcpTool::page_local) called) would register a tool whose
    /// `execute` callback has nothing to do — every call would need to reject with an error a
    /// model has no way to have anticipated. Caught here, at build time, instead of at the
    /// first (or every) call.
    #[error(
        "webmcp tool `{name}` has no execution attached — call `.endpoint(...)` or \
         `.page_local(...)` before registering it"
    )]
    MissingExecution {
        /// The tool's name.
        name: String,
    },

    /// [`crate::tool::WebMcpTool::page_local`]'s handler name is empty or all-whitespace. The
    /// generated runtime looks it up as `window[handler_name]` and calls it at call time; a
    /// blank name can never resolve to a real function in any app, so today this always fails
    /// only in the browser, as a thrown "is not a function" a model has no way to have
    /// anticipated. Caught here, at build time, instead — the same "catch it before the
    /// browser has to" premise as [`ToolError::MissingExecution`], just one step further into
    /// the execution the tool declared.
    #[error(
        "webmcp tool `{name}`'s page-local handler name is blank — it's looked up as \
         `window[handler_name]` at call time, and a blank name can never resolve to a real \
         function"
    )]
    PageLocalHandlerBlank {
        /// The tool's name.
        name: String,
    },

    /// [`crate::tool::WebMcpTool::endpoint`]'s doc guarantees `path` is "always same-origin —
    /// this crate never generates a cross-origin `fetch`". Nothing enforced that until this
    /// variant existed: an absolute URL or a protocol-relative path (`"//evil.example/x"`) both
    /// resolve off-origin, and the generated runtime would `fetch` it carrying the session's
    /// CSRF token and every argument the model supplied. A path missing its leading `/`
    /// resolves relative to whatever page happens to embed the script instead of the app's
    /// intended route, which is a quieter but still real correctness bug. Requiring a leading
    /// `/` and rejecting a leading `//` is the whole same-origin guarantee the doc already
    /// claims, enforced at build time instead of trusted on faith.
    #[error(
        "webmcp tool `{name}`'s endpoint path `{path}` is not a same-origin absolute path — it \
         must start with a single `/` (not `//`, and not a scheme like `https://`)"
    )]
    EndpointPathNotSameOrigin {
        /// The tool's name.
        name: String,
        /// The offending path, verbatim.
        path: String,
    },

    /// [`crate::tool::WebMcpTool::endpoint`]'s `path` contains a literal `?` or `#`. The
    /// generated runtime owns the query string — it builds it itself from the model-supplied
    /// arguments (`exec.path + (qs ? "?" + qs : "")`, see [`crate::registry`]) — so a `path`
    /// that already embeds one produces a malformed URL at call time (`/x?a=1?q=2`, which the
    /// server parses as a single `a` value of `"1?q=2"`, silently losing the second argument)
    /// instead of the two-parameter request the app presumably intended. A `#` fragment is
    /// never sent to the server at all under `fetch`, so embedding one is equally never what
    /// the app meant. Rejected here, at build time, rather than producing a URL whose query
    /// string is wrong in a way that's easy to miss in testing and only shows up for whichever
    /// argument the model happens to supply.
    #[error(
        "webmcp tool `{name}`'s endpoint path `{path}` contains a `?` or `#` — the generated \
         runtime builds the query string itself from the tool's arguments, so a path must not \
         embed one"
    )]
    EndpointPathContainsQueryOrFragment {
        /// The tool's name.
        name: String,
        /// The offending path, verbatim.
        path: String,
    },

    /// A top-level `inputSchema.properties` key starts with `_`, on a tool whose execution is
    /// an [`endpoint`](crate::tool::WebMcpTool::endpoint) (never on a
    /// [`page_local`](crate::tool::WebMcpTool::page_local) tool — see below).
    ///
    /// The generated runtime's `appendArg` (see [`crate::registry`]) silently drops any
    /// top-level argument key starting with `_` before it ever reaches `fetch` — a deliberate
    /// defense against a model-supplied `_method`/`_csrf_token` smuggling a verb or forging a
    /// token past `onrush_web`'s routing/CSRF machinery (see
    /// `onrush_view::form::METHOD_FIELD`/`CSRF_FIELD`). That defense has a cost this crate is
    /// built to avoid everywhere else: a schema that *declares* a property named `_query` or
    /// `_page` validates fine, the model dutifully supplies it on every call, and the argument
    /// is dropped on the floor with no error visible to the app author, the model, or an
    /// operator watching the route's traffic — exactly the "browser reports nothing" failure
    /// mode this crate's whole error type exists to convert into a loud one. Caught here, at
    /// build time, instead: a schema declaring a doomed property never reaches `validate()`'s
    /// caller silently.
    ///
    /// This check applies only to endpoint tools. A `page_local` tool's generated `execute`
    /// passes `args` straight to the app's own handler and never calls `appendArg`, so an
    /// `_`-prefixed property reaches that handler exactly as declared — rejecting it there
    /// would be flagging a non-bug.
    #[error(
        "webmcp tool `{name}`'s inputSchema declares a top-level property `{property}` starting \
         with `_` — the generated runtime always drops such argument keys before sending the \
         request (they're reserved for onrush's own method-override/CSRF fields), so this \
         property could never actually reach `{name}`'s endpoint"
    )]
    InputSchemaUnderscorePrefixedProperty {
        /// The tool's name.
        name: String,
        /// The offending top-level property key, verbatim.
        property: String,
    },
}

impl ToolError {
    /// The JSON Schema "type" name a [`serde_json::Value`] serializes as, for
    /// [`InputSchemaNotAnObject`](ToolError::InputSchemaNotAnObject)'s message.
    pub(crate) fn json_type_name(value: &Value) -> &'static str {
        match value {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        }
    }
}

/// Why [`WebMcpRegistry::add`](crate::registry::WebMcpRegistry::add) refused a tool.
///
/// A duplicate tool name is its own variant, separate from [`ToolError`], because it isn't a
/// property of the tool in isolation — the same `WebMcpTool` that's perfectly valid on its own
/// becomes a registration failure only in the context of a registry that already has a tool by
/// that name. The browser gives this failure mode no useful signal at all: two `registerTool`
/// calls with the same `name` both "succeed" (the second silently shadows the first in
/// `getTools()`), so the registry is the only place this is ever caught.
///
/// `#[non_exhaustive]` for the same reason as [`ToolError`]: a registration failure not tied to
/// one tool in isolation is exactly the kind of thing a draft-spec crate adds more of over time
/// (a cross-tool constraint the spec grows, say), and this type shouldn't force a semver break
/// on every app `match`ing it when that happens.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RegistryError {
    /// The tool itself failed [`WebMcpTool::validate`](crate::tool::WebMcpTool::validate).
    #[error(transparent)]
    Tool(#[from] ToolError),

    /// A tool with this name is already registered.
    #[error(
        "webmcp tool name `{0}` is already registered — the browser would silently let the second registration shadow the first"
    )]
    DuplicateName(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_error_messages_name_the_offending_tool() {
        let err = ToolError::DescriptionEmpty {
            name: "search_posts".into(),
        };
        assert!(err.to_string().contains("search_posts"));
    }

    #[test]
    fn registry_error_wraps_tool_error_transparently() {
        let tool_err = ToolError::NameEmpty;
        let reg_err: RegistryError = tool_err.clone().into();
        assert_eq!(reg_err.to_string(), tool_err.to_string());
    }

    #[test]
    fn input_schema_underscore_prefixed_property_error_names_the_property_and_the_tool() {
        let err = ToolError::InputSchemaUnderscorePrefixedProperty {
            name: "search_posts".into(),
            property: "_page".into(),
        };
        let message = err.to_string();
        assert!(message.contains("search_posts"));
        assert!(message.contains("_page"));
    }

    #[test]
    fn json_type_name_covers_every_json_value_shape() {
        assert_eq!(ToolError::json_type_name(&Value::Null), "null");
        assert_eq!(ToolError::json_type_name(&Value::Bool(true)), "boolean");
        assert_eq!(ToolError::json_type_name(&Value::from(1)), "number");
        assert_eq!(ToolError::json_type_name(&Value::from("s")), "string");
        assert_eq!(ToolError::json_type_name(&Value::from(vec![1])), "array");
        assert_eq!(ToolError::json_type_name(&serde_json::json!({})), "object");
    }
}
