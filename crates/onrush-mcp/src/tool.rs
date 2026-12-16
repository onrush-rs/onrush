//! [`ToolDef`] — a runtime tool descriptor plus its handler.
//!
//! This is the one shape every tool reduces to, no matter how it was authored: the
//! `#[mcp_tool]` macro (Phase 2) emits a `ToolDef`, the Resource-CRUD bridge (Phase 3) builds
//! one per action, and `onrush-introspect`'s built-in tools build them by hand. The server's
//! registry is just a `Vec<ToolDef>`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::ctx::McpCtx;
use crate::protocol::{InputRequiredResult, Tool, ToolAnnotations, ToolResult};
use crate::rpc::RpcError;

/// What a tool handler produces on success: either it's done ([`Complete`](ToolOutcome::Complete)),
/// or it needs more from the client before it can finish
/// ([`InputRequired`](ToolOutcome::InputRequired) — Multi Round-Trip Requests, see the
/// [`mrtr`](crate::mrtr) module). `ToolResult: Into<ToolOutcome>` and
/// `InputRequiredResult: Into<ToolOutcome>`, so an ordinary handler returning
/// `Result<ToolResult, RpcError>` (the pre-MRTR shape) keeps compiling unchanged — the
/// conversion happens for you at [`ToolDef::from_handler`].
#[derive(Debug, Clone)]
pub enum ToolOutcome {
    /// The call completed; the wrapped result is the final content.
    Complete(ToolResult),
    /// The call needs more from the client — see [`McpCtx::mint_request_state`] to build one.
    InputRequired(InputRequiredResult),
}

impl From<ToolResult> for ToolOutcome {
    fn from(result: ToolResult) -> Self {
        ToolOutcome::Complete(result)
    }
}

impl From<InputRequiredResult> for ToolOutcome {
    fn from(result: InputRequiredResult) -> Self {
        ToolOutcome::InputRequired(result)
    }
}

/// The future a tool handler returns. A tool *execution* failure is an `Ok(ToolOutcome::Complete(..))`
/// with `is_error = true`; an `Err(RpcError)` is reserved for protocol-level problems (e.g.
/// arguments that don't even deserialize), which surface as a JSON-RPC error.
pub type ToolFuture = Pin<Box<dyn Future<Output = Result<ToolOutcome, RpcError>> + Send>>;

/// A tool's handler: given the call [`McpCtx`] and the raw `arguments` JSON, produce a result.
pub type ToolHandler = Arc<dyn Fn(McpCtx, Value) -> ToolFuture + Send + Sync>;

/// The scope class of a tool: which OAuth scope a **token** needs to see and call it.
///
/// A call that carries no access token (a session cookie, or an endpoint with no
/// [`Mcp::oauth`](crate::Mcp::oauth)) is never checked: scopes are a token concept.
/// [`Mcp::read_scope`](crate::Mcp::read_scope) and [`Mcp::write_scope`](crate::Mcp::write_scope)
/// name the scopes of the two classes. The generated resource tools use `Read` for `list` and
/// `show`, and `Write` for everything else (create, update, destroy, every action).
///
/// **A tool that declares no class is `Write`.** A hand-written tool that only reads must say so
/// (`#[mcp_tool(read)]` or `with_scope(ToolScope::Read)`), else a token without the write scope
/// cannot see or call it. The `read_only` hint does not change the class: a hint is advice to a
/// client, and the class is a gate.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ToolScope {
    /// A tool that only reads. A token needs [`Mcp::read_scope`](crate::Mcp::read_scope), if
    /// one is set.
    Read,
    /// A tool that changes state. A token needs [`Mcp::write_scope`](crate::Mcp::write_scope)
    /// (default `mcp:write`). The default of every tool.
    #[default]
    Write,
    /// A tool that needs exactly this scope, whatever the read and write scopes are.
    Named(String),
}

/// A registered tool: its `tools/list` metadata and the handler `tools/call` invokes.
///
/// `#[non_exhaustive]`: construct with [`ToolDef::from_handler`] plus the `with_*` builders; a
/// struct literal only compiles inside this crate:
///
/// ```compile_fail,E0639
/// use onrush_mcp::ToolDef;
/// let _ = ToolDef {
///     name: "t".into(),
///     title: None,
///     description: "d".into(),
///     input_schema: serde_json::json!({}),
///     output_schema: None,
///     annotations: None,
///     timeout: None,
///     scope: Default::default(),
///     handler: unimplemented!(),
/// };
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub struct ToolDef {
    /// The unique tool name (what the client passes to `tools/call`).
    pub name: String,
    /// A short human-facing display name (`title` in `tools/list`).
    pub title: Option<String>,
    /// A human/LLM-readable description.
    pub description: String,
    /// JSON Schema for the `arguments` object.
    pub input_schema: Value,
    /// JSON Schema for the result's `structuredContent` (`outputSchema` in `tools/list`;
    /// withheld from legacy clients).
    pub output_schema: Option<Value>,
    /// Optional behavioural hints (`readOnlyHint`, `destructiveHint`, …).
    pub annotations: Option<ToolAnnotations>,
    /// How long a call may run before it is abandoned with a `timed out` tool error; overrides
    /// [`Mcp::tool_timeout`](crate::Mcp::tool_timeout). `None` defers to the server default;
    /// `Some(Duration::ZERO)` means no timeout for this tool.
    pub timeout: Option<Duration>,
    /// The scope class a token needs for this tool (see [`ToolScope`]).
    pub scope: ToolScope,
    /// The async handler.
    pub handler: ToolHandler,
}

impl ToolDef {
    /// Build a tool from an async handler closure. The macro and the bridges use this; apps
    /// usually write `#[mcp_tool]` instead.
    ///
    /// `R` is generic over anything that converts into a [`ToolOutcome`] — in practice either
    /// `ToolResult` (an ordinary, always-completes handler) or `ToolOutcome` itself (a handler
    /// that may also return [`ToolOutcome::InputRequired`] for MRTR) — so existing handlers
    /// written against the pre-MRTR `Result<ToolResult, RpcError>` shape need no changes.
    pub fn from_handler<F, Fut, R>(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        handler: F,
    ) -> Self
    where
        F: Fn(McpCtx, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, RpcError>> + Send + 'static,
        R: Into<ToolOutcome> + Send + 'static,
    {
        let name = name.into();
        // SEP-2106's denial-of-service bound (see `schema::check_dos_bounds`'s docs): every
        // tool's `inputSchema` is server-authored (this batch's own audit found no path in
        // onrush that ever validates a schema against untrusted *data*, so there is no live
        // attacker here today) — but a schema this pathological is far more likely to be an
        // authoring mistake (a runaway generator, a hand-built `Value`
        // gone wrong) than an intentional shape, and it gets re-serialized into every
        // `tools/list` response for the life of the process. A `tracing::warn!` at registration
        // time (once, at startup) rather than a panic or a rejected build: onrush's error
        // policy is to report and keep serving, never to fail a request (or a boot) over a
        // check whose false-positive cost (an admittedly-unusual but legal schema) coexists
        // uneasily with its true-positive cost (an accidental infinite/huge schema shipped to
        // every caller).
        if let Err(reason) = crate::schema::check_dos_bounds(&input_schema, "inputSchema") {
            tracing::warn!(tool = %name, %reason, "tool inputSchema exceeds SEP-2106 bounds");
        }
        // Issue #172's warning, at the one place it costs nothing: a property whose schema is
        // `{}` ("accepts anything") gives a client no signal that a structured value is wanted
        // — the exact gap that shipped three unusable tools, because the client serialized the
        // object as a string and every call failed the server's own deserialization. Legal and
        // occasionally right (an opaque passthrough blob, a webhook payload), so the same
        // report-and-keep-serving policy as above: warn once at registration, silenceable by
        // log filter.
        if let Some(props) = input_schema.get("properties").and_then(Value::as_object) {
            for (param, schema) in props {
                if schema.as_object().is_some_and(serde_json::Map::is_empty) {
                    tracing::warn!(
                        tool = %name,
                        %param,
                        "parameter schema is empty ({{}}) — clients get no shape and may send \
                         a string; if this argument is a struct, #[derive(ArgSchema)] on its \
                         type; if it is a free-form JSON object, \
                         serde_json::Map<String, Value> (see issues #172, #178)"
                    );
                }
            }
        }
        ToolDef {
            name,
            title: None,
            description: description.into(),
            input_schema,
            output_schema: None,
            annotations: None,
            timeout: None,
            scope: ToolScope::Write,
            handler: Arc::new(move |ctx, args| {
                let fut = handler(ctx, args);
                Box::pin(async move { fut.await.map(Into::into) })
            }),
        }
    }

    /// Attach behavioural hints.
    pub fn with_annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = Some(annotations);
        self
    }

    /// Set the display title.
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Abandon a call to this tool after `limit`, answering with a `timed out` tool error. Wins
    /// over [`Mcp::tool_timeout`](crate::Mcp::tool_timeout). The handler future is dropped at
    /// its next `.await`, so a write that is not inside a transaction may be half done; see
    /// [`McpCtx::cancelled`](crate::ctx::McpCtx::cancelled) for cleanup. `Duration::ZERO` means no
    /// timeout, even when the server sets a default (the macro's `timeout = "0s"` is the same).
    pub fn with_timeout(mut self, limit: Duration) -> Self {
        self.timeout = Some(limit);
        self
    }

    /// Set the scope class of this tool: a token needs the matching scope to see and call it
    /// (see [`ToolScope`]). `#[mcp_tool(read)]`, `#[mcp_tool(write)]` and
    /// `#[mcp_tool(scope = "x")]` do the same.
    pub fn with_scope(mut self, scope: ToolScope) -> Self {
        self.scope = scope;
        self
    }

    /// Declare the JSON Schema of the tool's `structuredContent`.
    pub fn with_output_schema(mut self, schema: Value) -> Self {
        if let Err(reason) = crate::schema::check_dos_bounds(&schema, "outputSchema") {
            tracing::warn!(tool = %self.name, %reason, "tool outputSchema exceeds SEP-2106 bounds");
        }
        self.output_schema = Some(schema);
        self
    }

    /// The `tools/list` descriptor for this tool, as a JSON value. `legacy` is the era of the
    /// requesting client (see [`Tool::for_legacy`]).
    pub(crate) fn descriptor_value(&self, legacy: bool) -> Value {
        let mut tool = Tool::new(
            self.name.clone(),
            self.description.clone(),
            self.input_schema.clone(),
        );
        tool.title = self.title.clone();
        tool.output_schema = self.output_schema.clone();
        tool.annotations = self.annotations.clone();
        if legacy {
            tool = tool.for_legacy();
        }
        serde_json::to_value(tool).unwrap_or_else(|_| json!({}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    /// A `tracing_subscriber::fmt::MakeWriter` that captures everything written to it, so a test
    /// can assert on the actual log line rather than trusting the code path ran.
    #[derive(Clone, Default)]
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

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

    /// `ToolDef::from_handler` never rejects a pathological `inputSchema` — it logs a
    /// `tracing::warn!` naming SEP-2106 and still builds a working tool — the same "report, keep
    /// serving" policy the rest of onrush uses instead of a startup-time panic (see the doc
    /// comment on the check inside `from_handler`). This asserts on the actual captured log
    /// line, not merely on "the constructor didn't panic," so deleting the `check_dos_bounds`
    /// call fails it.
    #[test]
    fn from_handler_warns_on_a_pathological_schema_but_still_builds_the_tool() {
        let buf = Arc::new(Mutex::new(Vec::new()));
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

        let tool = tracing::subscriber::with_default(subscriber, || {
            ToolDef::from_handler(
                "pathological_tool",
                "a tool whose schema nests absurdly deep",
                pathological,
                |_ctx, _args| async move { Ok(ToolResult::json(json!("ok"))) },
            )
        });

        // Still a perfectly usable ToolDef — never rejected, never panicked.
        assert_eq!(tool.name, "pathological_tool");

        let logged = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("SEP-2106"),
            "expected a SEP-2106 warning in the captured log, got: {logged:?}"
        );
        assert!(
            logged.contains("pathological_tool"),
            "expected the tool name in the captured log, got: {logged:?}"
        );
    }

    /// `with_output_schema` applies the same SEP-2106 check to the output schema, and logs
    /// rather than rejects; deleting that `check_dos_bounds` call fails this.
    #[test]
    fn with_output_schema_warns_on_a_pathological_schema_but_keeps_it() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CaptureWriter(buf.clone()))
            .without_time()
            .finish();
        let mut pathological = json!({ "type": "string" });
        for _ in 0..100 {
            pathological = json!({ "type": "object", "properties": { "p": pathological } });
        }
        let tool = tracing::subscriber::with_default(subscriber, || {
            ToolDef::from_handler(
                "deep_output_tool",
                "a tool whose output schema nests absurdly deep",
                json!({ "type": "object" }),
                |_ctx, _args| async move { Ok(ToolResult::json(json!("ok"))) },
            )
            .with_output_schema(pathological)
        });
        assert!(tool.output_schema.is_some());
        let logged = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("outputSchema") && logged.contains("deep_output_tool"),
            "expected an outputSchema SEP-2106 warning naming the tool, got: {logged:?}"
        );
    }

    /// An ordinary tool schema logs nothing.
    #[test]
    fn from_handler_is_silent_for_an_ordinary_schema() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CaptureWriter(buf.clone()))
            .without_time()
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            ToolDef::from_handler(
                "ordinary_tool",
                "an ordinary tool",
                json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
                |_ctx, _args| async move { Ok(ToolResult::json(json!("ok"))) },
            )
        });

        let logged = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(logged.is_empty(), "expected no log output, got: {logged:?}");
    }
}
