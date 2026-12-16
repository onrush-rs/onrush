//! `McpCtx` anywhere but first is a spanned error naming the fix — not two raw
//! trait-solver walls. Pinned for both the tool path and the shared
//! resource/prompt parameter splitting.
use onrush_mcp::{mcp_prompt, mcp_tool};

/// Search notes by a query.
#[mcp_tool]
async fn search(query: String, ctx: onrush_mcp::McpCtx) -> onrush_core::Result<String> {
    let _ = ctx;
    Ok(query)
}

/// Draft a summary of a note.
#[mcp_prompt]
fn summarize(title: String, ctx: onrush_mcp::McpCtx) -> Vec<onrush_mcp::PromptMessage> {
    let _ = ctx;
    vec![onrush_mcp::PromptMessage::user(title)]
}

fn main() {}
