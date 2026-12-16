//! A resource parameter that is not a `{var}` in the uri template can never be
//! filled (resource arguments only come from the matched URI), so the mismatch is
//! reported at expansion — both sides at once for the classic rename mistake.
use onrush_mcp::mcp_resource;

/// A single note by id — but the parameter and the template variable disagree.
#[mcp_resource(uri = "note://{id}")]
async fn one_note(note_id: i64) -> onrush_core::Result<String> {
    Ok(format!("note #{note_id}"))
}

fn main() {}
