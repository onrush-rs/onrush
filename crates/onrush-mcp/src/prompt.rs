//! [`PromptDef`] — a reusable MCP **prompt** template.
//!
//! A prompt is a named, parameterized set of messages a client can fetch (`prompts/get`) and
//! surface as a slash-command / starter. `#[mcp_prompt]` builds one from a function returning
//! `Vec<PromptMessage>`, but they can be constructed by hand too.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::ctx::McpCtx;
use crate::protocol::{InputRequiredResult, Prompt, PromptArgument, PromptMessage};
use crate::rpc::RpcError;

/// What a prompt handler produces on success — the `Vec<PromptMessage>` sibling of
/// [`crate::tool::ToolOutcome`]; see that type's docs for the MRTR rationale.
#[derive(Debug, Clone)]
pub enum PromptOutcome {
    /// The render completed; the wrapped messages are the final content.
    Complete(Vec<PromptMessage>),
    /// The render needs more from the client — see [`McpCtx::mint_request_state`].
    InputRequired(InputRequiredResult),
}

impl From<Vec<PromptMessage>> for PromptOutcome {
    fn from(messages: Vec<PromptMessage>) -> Self {
        PromptOutcome::Complete(messages)
    }
}

impl From<InputRequiredResult> for PromptOutcome {
    fn from(result: InputRequiredResult) -> Self {
        PromptOutcome::InputRequired(result)
    }
}

/// The future a prompt handler returns.
pub type PromptFuture = Pin<Box<dyn Future<Output = Result<PromptOutcome, RpcError>> + Send>>;
/// A prompt's handler: given the context and the supplied arguments, produce its messages.
pub type PromptHandler = Arc<dyn Fn(McpCtx, Value) -> PromptFuture + Send + Sync>;

/// A registered prompt template.
#[derive(Clone)]
pub struct PromptDef {
    /// The prompt name the client passes to `prompts/get`.
    pub name: String,
    /// An optional description.
    pub description: Option<String>,
    /// The declared arguments (for `prompts/list`).
    pub arguments: Vec<PromptArgument>,
    /// The handler that renders the messages.
    pub handler: PromptHandler,
}

impl PromptDef {
    /// Build a prompt from a handler. Declare its arguments with [`arg`](Self::arg).
    ///
    /// `R` is generic over anything that converts into a [`PromptOutcome`] — in practice either
    /// `Vec<PromptMessage>` (an ordinary, always-completes handler) or `PromptOutcome` itself (a
    /// handler that may also return [`PromptOutcome::InputRequired`] for MRTR) — so existing
    /// handlers written against the pre-MRTR `Result<Vec<PromptMessage>, RpcError>` shape need
    /// no changes.
    pub fn from_handler<F, Fut, R>(name: impl Into<String>, handler: F) -> Self
    where
        F: Fn(McpCtx, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, RpcError>> + Send + 'static,
        R: Into<PromptOutcome> + Send + 'static,
    {
        PromptDef {
            name: name.into(),
            description: None,
            arguments: Vec::new(),
            handler: Arc::new(move |ctx, args| {
                let fut = handler(ctx, args);
                Box::pin(async move { fut.await.map(Into::into) })
            }),
        }
    }

    /// Set the description.
    pub fn describe(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Declare an argument (name, whether it's required, and an optional description).
    pub fn arg(
        mut self,
        name: impl Into<String>,
        required: bool,
        description: Option<String>,
    ) -> Self {
        self.arguments.push(PromptArgument {
            name: name.into(),
            description,
            required,
        });
        self
    }

    /// The `prompts/list` descriptor.
    pub(crate) fn descriptor_value(&self) -> Value {
        let prompt = Prompt {
            name: self.name.clone(),
            description: self.description.clone(),
            arguments: self.arguments.clone(),
        };
        serde_json::to_value(prompt).unwrap_or_else(|_| json!({}))
    }
}

/// Build the `prompts/get` result from a handler's rendered messages.
pub(crate) fn get_result(description: Option<&str>, messages: Vec<PromptMessage>) -> Value {
    let messages: Vec<Value> = messages
        .iter()
        .map(|m| serde_json::to_value(m).unwrap_or_else(|_| json!({})))
        .collect();
    match description {
        Some(d) => json!({ "description": d, "messages": messages }),
        None => json!({ "messages": messages }),
    }
}
