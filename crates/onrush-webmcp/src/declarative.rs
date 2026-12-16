//! Escape-correct rendering of the spec's declarative (form-based) attributes:
//! `toolname`/`tooldescription`/`toolautosubmit` on `<form>`, and `toolparamdescription` on a
//! form control.
//!
//! This is the other half of WebMCP alongside the imperative `registerTool` API this crate's
//! [`crate::tool`]/[`crate::registry`] modules target: instead of JS building a tool object, the
//! browser itself compiles a `<form>` and its controls into a tool by reading these attributes
//! (and the form's own `min`/`max`/`step`/`<select>` options) into a JSON Schema. An app that
//! already server-renders its forms through `onrush_view::form::Form` can add these attributes
//! to opt an existing form into WebMCP with no imperative registration at all.
//!
//! Every helper here renders a complete ` name="value"` (or bare ` toolautosubmit`) fragment,
//! HTML-attribute-escaped through [`onrush_view::escape_html`] — the same escaper
//! `onrush_view::form::Form` itself renders every other attribute with, so this crate's
//! attribute output looks exactly like hand-authored onrush template output rather than a
//! second, subtly different escaping convention living next to it.

use onrush_view::escape_html;

/// ` toolname="…"` for a `<form>` element — the tool's name (same grammar as
/// [`crate::tool::WebMcpTool::name`]; this function does not itself validate it, since the
/// browser's own form-to-tool compiler is what actually consumes this attribute, not this
/// crate).
pub fn toolname_attr(name: &str) -> String {
    format!(r#" toolname="{}""#, escape_html(name))
}

/// ` tooldescription="…"` for a `<form>` element — the tool's description.
pub fn tooldescription_attr(description: &str) -> String {
    format!(r#" tooldescription="{}""#, escape_html(description))
}

/// ` toolparamdescription="…"` for one form control — describes that control's parameter to the
/// model, the way a JSON Schema property's own description would in the imperative API.
pub fn toolparamdescription_attr(description: &str) -> String {
    format!(r#" toolparamdescription="{}""#, escape_html(description))
}

/// ` toolautosubmit` when `enabled`, or nothing — the boolean attribute controlling whether a
/// tool call submits the form automatically or only fills and focuses it for the user to
/// confirm. Boolean HTML attributes carry no value, so there is nothing to escape here; this
/// exists only so call sites don't have to know that.
pub fn toolautosubmit_attr(enabled: bool) -> &'static str {
    if enabled { " toolautosubmit" } else { "" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolname_attr_renders_a_plain_name() {
        assert_eq!(toolname_attr("search_posts"), r#" toolname="search_posts""#);
    }

    #[test]
    fn toolname_attr_escapes_a_double_quote() {
        let html = toolname_attr(r#"weird"name"#);
        assert!(html.contains("&quot;"));
        assert!(!html.contains(r#""weird"name""#));
    }

    #[test]
    fn toolname_attr_escapes_angle_brackets() {
        let html = toolname_attr("<script>alert(1)</script>");
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn toolname_attr_escapes_ampersand() {
        let html = toolname_attr("search & destroy");
        assert!(html.contains("&amp;"));
        assert!(!html.contains("search & destroy"));
    }

    #[test]
    fn tooldescription_attr_escapes_a_combined_payload() {
        let html = tooldescription_attr(r#"<b>"quoted"</b> & more"#);
        // Exactly the two delimiter quotes survive — none from the payload itself.
        assert_eq!(html.matches('"').count(), 2);
        assert!(!html.contains('<'));
        assert!(!html.contains('>'));
        assert!(html.contains("&lt;b&gt;"));
        assert!(html.contains("&quot;quoted&quot;"));
        assert!(html.contains("&amp;"));
    }

    #[test]
    fn toolparamdescription_attr_escapes_the_same_way_as_the_others() {
        let html = toolparamdescription_attr(r#"<x> & "y""#);
        assert!(html.starts_with(r#" toolparamdescription=""#));
        assert!(html.contains("&lt;x&gt;"));
        assert!(html.contains("&amp;"));
        assert!(html.contains("&quot;y&quot;"));
    }

    #[test]
    fn toolautosubmit_attr_renders_the_bare_attribute_when_enabled() {
        assert_eq!(toolautosubmit_attr(true), " toolautosubmit");
    }

    #[test]
    fn toolautosubmit_attr_renders_nothing_when_disabled() {
        assert_eq!(toolautosubmit_attr(false), "");
    }

    #[test]
    fn attribute_output_can_be_spliced_directly_into_an_opening_tag() {
        let form_tag = format!(
            "<form{}{}{}>",
            toolname_attr("post_create"),
            tooldescription_attr("Create a post"),
            toolautosubmit_attr(true)
        );
        assert_eq!(
            form_tag,
            r#"<form toolname="post_create" tooldescription="Create a post" toolautosubmit>"#
        );
    }
}
