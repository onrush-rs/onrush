//! A wrong return shape is a spanned error naming what each macro needs — not an
//! E0308 at the attribute with rustc suggesting the nonsense `Ok(#[mcp_tool])`.
//! Tools and resources must return `Result`; prompts must *not* (the macro wraps).
use onrush_mcp::{mcp_prompt, mcp_resource, mcp_tool};

/// Add two integers.
#[mcp_tool]
async fn add(a: i64, b: i64) -> i64 {
    a + b
}

/// The most recent notes.
#[mcp_resource(uri = "notes://recent")]
async fn recent_notes() -> String {
    "recent".to_string()
}

/// Draft a summary of a note.
#[mcp_prompt]
fn summarize(title: String) -> onrush_core::Result<Vec<onrush_mcp::PromptMessage>> {
    Ok(vec![onrush_mcp::PromptMessage::user(title)])
}

fn main() {}
