//! `From<&onrush_mcp::ToolDef> for WebMcpTool` — projecting an MCP tool descriptor onto a
//! WebMCP one. Behind the `mcp` feature: an app that only ever hand-writes `WebMcpTool`s has no
//! reason to pull in the whole MCP framework.
//!
//! # Why `From`, not `TryFrom`, given the two grammars genuinely differ
//!
//! MCP tool names (as `onrush-mcp` generates them — see `onrush_mcp::tool`/`Mcp::resource`,
//! `{snake_case_resource}_{action}`) and WebMCP tool names (this crate's `[A-Za-z0-9_.-]+`,
//! ≤128 chars) are close in practice but not the same grammar, and MCP itself places no
//! character restriction on tool names at all — a hand-built `ToolDef` could legally be named
//! anything. A conversion that *fails* on a name WebMCP would reject sounds like it wants
//! `TryFrom`. This crate deliberately implements plain, infallible `From` instead, because the
//! `Result` a `TryFrom` would return doesn't actually have anywhere useful to go at the point of
//! conversion: this `From` impl maps *metadata only* (name, description, input schema,
//! annotations) — it has no route or page-local handler to attach, since a `ToolDef` is an MCP
//! JSON-RPC tool with a Rust-side async handler, not an HTTP endpoint or a page-local JS
//! function, and only the caller knows which of those two shapes (if either) is the right
//! target for a given tool.
//!
//! So every `From<&ToolDef>` conversion already produces a **draft** [`WebMcpTool`] the caller
//! must still call [`endpoint`](WebMcpTool::endpoint) or [`page_local`](WebMcpTool::page_local)
//! on before it's usable — [`validate`](WebMcpTool::validate) already rejects a tool with
//! neither attached (`ToolError::MissingExecution`). A bad name is exactly the same kind of
//! "not yet usable" as a missing execution: both are caught by the **same** call to `validate`
//! (directly, or via [`WebMcpRegistry::add`](crate::registry::WebMcpRegistry::add)) that the
//! caller has to make anyway to finish building the tool. Adding a second, earlier fallible step
//! (`TryFrom`) would only mean handling the "invalid name" error in one place and the "missing
//! execution" error in another, for what is, from the app's point of view, the same class of
//! mistake ("this tool isn't ready yet") at the same point in the code (right after bridging,
//! before registering). This keeps to the "return an error, don't silently mangle" contract this
//! crate holds elsewhere — the error still surfaces, just from `validate`, on the same footing as
//! every other reason a tool might not be ready.

use crate::tool::{ToolAnnotations, WebMcpTool};

impl From<&onrush_mcp::tool::ToolDef> for WebMcpTool {
    /// Maps `name`, `description`, `input_schema`, and `annotations` straight across;
    /// the tool's `title` (falling back to `annotations.title`) becomes
    /// [`WebMcpTool::title`]. WebMCP has no output-schema slot, so `output_schema` is not
    /// carried. `read_only_hint` maps directly;
    /// `untrusted_content_hint` has no MCP equivalent (MCP's own annotations are
    /// `destructive_hint`/`idempotent_hint` instead, neither of which WebMCP's dictionary has a
    /// slot for) and defaults to `false` — override it after the fact with
    /// [`WebMcpTool::annotations`] if the bridged tool's result can include untrusted content.
    ///
    /// Sets **no execution** — see the module doc for why that's `From`'s job to leave undone,
    /// not `TryFrom`'s job to refuse.
    fn from(def: &onrush_mcp::tool::ToolDef) -> Self {
        let mcp_annotations = def.annotations.as_ref();
        let mut tool = WebMcpTool::new(def.name.clone()).description(def.description.clone());
        if let Some(title) = def
            .title
            .clone()
            .or_else(|| mcp_annotations.and_then(|a| a.title.clone()))
        {
            tool = tool.title(title);
        }
        tool = tool
            .input_schema(def.input_schema.clone())
            .annotations(ToolAnnotations {
                read_only_hint: mcp_annotations
                    .and_then(|a| a.read_only_hint)
                    .unwrap_or(false),
                untrusted_content_hint: false,
            });
        tool
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ToolError;
    use crate::tool::HttpMethod;
    use onrush_mcp::protocol::{ToolAnnotations as McpToolAnnotations, ToolResult};
    use onrush_mcp::tool::ToolDef;
    use serde_json::json;

    #[test]
    fn maps_name_description_and_schema_straight_across() {
        let def = ToolDef::from_handler(
            "search_posts",
            "Search posts by title",
            json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
            |_ctx, _args| async move { Ok(ToolResult::json(json!("ok"))) },
        );
        let bridged = WebMcpTool::from(&def);
        assert_eq!(bridged.name(), "search_posts");
        assert_eq!(bridged.description_ref(), "Search posts by title");
        assert_eq!(
            bridged.input_schema_ref(),
            &json!({ "type": "object", "properties": { "q": { "type": "string" } } })
        );
    }

    #[test]
    fn maps_the_read_only_hint_and_title_from_mcp_annotations() {
        let def = ToolDef::from_handler(
            "list_posts",
            "List posts",
            json!({ "type": "object" }),
            |_ctx, _args| async move { Ok(ToolResult::json(json!("ok"))) },
        )
        .with_annotations(McpToolAnnotations {
            title: Some("List Posts".into()),
            read_only_hint: Some(true),
            destructive_hint: None,
            idempotent_hint: None,
        });
        let bridged = WebMcpTool::from(&def);
        assert_eq!(bridged.title_ref(), Some("List Posts"));
        assert!(bridged.annotations_ref().read_only_hint);
        // No MCP equivalent — defaults false regardless of MCP's own hints.
        assert!(!bridged.annotations_ref().untrusted_content_hint);
    }

    #[test]
    fn the_tool_title_wins_over_the_annotation_title() {
        let def = ToolDef::from_handler(
            "list_posts",
            "List posts",
            json!({ "type": "object" }),
            |_ctx, _args| async move { Ok(ToolResult::json(json!("ok"))) },
        )
        .with_title("Posts")
        .with_output_schema(json!({ "type": "object" }))
        .with_annotations(McpToolAnnotations {
            title: Some("Old".into()),
            ..Default::default()
        });
        assert_eq!(WebMcpTool::from(&def).title_ref(), Some("Posts"));
    }

    #[test]
    fn a_tool_with_no_mcp_annotations_at_all_still_bridges() {
        let def = ToolDef::from_handler(
            "plain",
            "A plain tool",
            json!({ "type": "object" }),
            |_ctx, _args| async move { Ok(ToolResult::json(json!("ok"))) },
        );
        let bridged = WebMcpTool::from(&def);
        assert_eq!(bridged.title_ref(), None);
        assert!(!bridged.annotations_ref().read_only_hint);
    }

    #[test]
    fn a_bridged_tool_with_no_execution_attached_fails_validation_not_the_conversion() {
        // The conversion itself never fails (see the module doc); the caller must still attach
        // an execution, and forgetting to is caught by `validate`, same as any other WebMcpTool.
        let def = ToolDef::from_handler(
            "search_posts",
            "Search posts",
            json!({ "type": "object" }),
            |_ctx, _args| async move { Ok(ToolResult::json(json!("ok"))) },
        );
        let bridged = WebMcpTool::from(&def);
        assert_eq!(
            bridged.validate(),
            Err(ToolError::MissingExecution {
                name: "search_posts".into()
            })
        );
    }

    #[test]
    fn a_bridged_tool_whose_mcp_name_webmcp_would_reject_fails_validation_not_the_conversion() {
        // MCP itself places no character restriction on tool names — a hand-built ToolDef can
        // legally be named anything, including something with a space, which WebMCP's grammar
        // rejects. The bridge does not mangle it into something that would pass; it carries the
        // name through verbatim and lets `validate` report it, same as a hand-built WebMcpTool
        // with a bad name would.
        let def = ToolDef::from_handler(
            "search posts", // space: illegal for WebMCP, legal for MCP
            "Search posts",
            json!({ "type": "object" }),
            |_ctx, _args| async move { Ok(ToolResult::json(json!("ok"))) },
        );
        let bridged = WebMcpTool::from(&def).endpoint(HttpMethod::Get, "/posts/search");
        assert_eq!(bridged.name(), "search posts"); // carried through verbatim, not mangled
        assert!(matches!(
            bridged.validate(),
            Err(ToolError::NameInvalidChar { .. })
        ));
    }

    #[test]
    fn a_bridged_tool_completed_with_an_endpoint_validates() {
        let def = ToolDef::from_handler(
            "search_posts",
            "Search posts by title",
            json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
            |_ctx, _args| async move { Ok(ToolResult::json(json!("ok"))) },
        );
        let bridged = WebMcpTool::from(&def).endpoint(HttpMethod::Get, "/posts/search");
        assert!(bridged.validate().is_ok());
    }
}
