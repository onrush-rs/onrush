//! The dev-only in-page agent overlay (the browser half of `onrush-introspect`'s `AgentServer`).
//!
//! Its own integration binary because the dev flag is process-global — the crate's unit tests
//! exercise production behaviour (flag off, overlay absent, see
//! `dev_agent_script_is_absent_outside_dev_mode` in `src/layout.rs`) and this binary turns dev
//! mode on for its whole lifetime. Same convention as `dev_reload_script.rs`, next door.

use std::path::PathBuf;

use onrush_view::layout;

/// Render an app page the way `page_template` does: a template extending the framework shell,
/// against a chrome context. `csp_nonce` is threaded through so the with- and without-nonce
/// cases go through the identical path.
///
/// Each call gets its own directory so the engines these tests build never share minijinja's
/// parse memoization.
fn render_page(csp_nonce: Option<&str>, tag: &str) -> String {
    let dir: PathBuf = onrush_test::unique_temp_dir(&format!("dev-agent-script-{tag}"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("page.html"),
        r#"{% extends "onrush:layout" %}{% block content %}<h1>hi</h1>{% endblock %}"#,
    )
    .unwrap();
    let env = onrush_view::templating::build_static_env(&dir);
    let chrome = layout::layout_chrome_context(None, Some("tok"), csp_nonce);
    let out = env
        .get_template("page.html")
        .unwrap()
        .render(chrome)
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    out
}

/// The rendered `<body …>` open tag.
///
/// Assertions about `data-onrush-template` must be scoped to this rather than run against the
/// whole document: the overlay's own JavaScript contains the string
/// `getAttribute('data-onrush-template')`, so a document-wide `contains` is true whether or not
/// the attribute was actually emitted.
fn body_tag(html: &str) -> &str {
    let start = html.find("<body").expect("a <body tag");
    let end = html[start..].find('>').expect("the <body tag closes") + start + 1;
    &html[start..end]
}

/// The overlay is injected with zero wiring the moment `dev_mode()` is on: no app template
/// edit, no `<script>` tag to add.
#[test]
fn the_overlay_is_injected_into_every_dev_page() {
    onrush_core::error::set_dev_mode(true);
    let html = render_page(None, "plain");
    assert!(html.contains("__rushDevAgent"), "got: {html}");
    assert!(html.contains("/__rush/dev/agent"), "got: {html}");
    // The page's own content still renders around it.
    assert!(html.contains("<h1>hi</h1>"), "got: {html}");
}

/// The overlay's half of the wire protocol has to reach the browser, not merely exist in the
/// crate's assets. `src/layout.rs` pins the protocol against `DEV_AGENT_JS`; this pins that the
/// bytes the shell actually inlines are those same bytes, so an inlining path that ever served
/// a cached or vendored copy would fail here rather than in a developer's tab.
///
/// The two halves pinned are the ones with no other guard: a turn is one message plus the
/// Claude Code session to resume (a transcript would mean the CLI is being driven the old way),
/// and the browser tools report back over `/tool_result` (the only way a tool that can only run
/// in the page returns an answer).
#[test]
fn the_injected_overlay_carries_the_turn_protocol() {
    onrush_core::error::set_dev_mode(true);
    let html = render_page(None, "protocol");
    assert!(html.contains("session_id: state.sessionId"), "got: {html}");
    assert!(!html.contains("{ messages: wire }"), "got: {html}");
    assert!(html.contains("'/tool_result'"), "got: {html}");
}

/// Both dev scripts must coexist. They are deliberately independent — the agent's edits cause
/// the reload, and the overlay is built to survive it rather than to suppress it — so a change
/// that made one replace the other would break the feature's central workflow silently.
#[test]
fn the_overlay_and_the_reload_client_are_both_present() {
    onrush_core::error::set_dev_mode(true);
    let html = render_page(None, "coexist");
    assert!(
        html.contains("EventSource('/__rush/dev/reload')"),
        "got: {html}"
    );
    assert!(html.contains("__rushDevAgent"), "got: {html}");
}

/// The nonce must land on the overlay's own `<script>` tag — the same requirement `live_js`
/// and the dev-reload client already meet. Without it a `script-src 'nonce-…'` policy blocks
/// this one script, and the failure is silent in the page.
#[test]
fn the_overlay_script_tag_carries_the_csp_nonce_when_present() {
    onrush_core::error::set_dev_mode(true);
    let html = render_page(Some("tok123"), "nonce");
    let marker = html.find("__rushDevAgent").expect("the overlay is present");
    // Walk back to that `<script` tag's opening bracket and check the nonce sits on it — not
    // merely somewhere earlier in the document, e.g. on live_js's or dev-reload's tag.
    let tag_start = html[..marker].rfind("<script").expect("a <script tag");
    let tag = &html[tag_start..marker];
    assert!(tag.contains(r#"nonce="tok123""#), "got tag: {tag:?}");
}

/// `data-onrush-template` is what the element picker reports as the page's origin. The value
/// is supplied by `onrush_web::response::render_page_response` in dev mode; this pins that the
/// shell actually emits it, and escapes it like any other context value.
#[test]
fn the_layout_emits_the_template_name_when_given_one() {
    onrush_core::error::set_dev_mode(true);
    let dir: PathBuf = onrush_test::unique_temp_dir("dev-agent-template-attr");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("page.html"),
        r#"{% extends "onrush:layout" %}{% block content %}x{% endblock %}"#,
    )
    .unwrap();
    let env = onrush_view::templating::build_static_env(&dir);
    let chrome = layout::layout_chrome_context(None, None, None);
    let ctx = onrush_view::minijinja::context! {
        dev_template => "posts/index.html", ..chrome
    };
    let html = env.get_template("page.html").unwrap().render(ctx).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let body = body_tag(&html);
    // Auto-escaped like any other context value — minijinja renders `/` as `&#x2f;`, which the
    // browser decodes back when the overlay reads the attribute. Pinned in its escaped form
    // deliberately: it proves the value goes through escaping rather than being marked `safe`,
    // which is what keeps a template name from being an injection point.
    assert!(
        body.contains(r#"data-onrush-template="posts&#x2f;index.html""#),
        "got body tag: {body}"
    );
}

/// Without a template name the attribute is absent rather than empty — an empty
/// `data-onrush-template=""` would make the picker report a page with no origin instead of
/// reporting that it doesn't know.
#[test]
fn the_layout_omits_the_attribute_when_no_template_name_is_supplied() {
    onrush_core::error::set_dev_mode(true);
    let html = render_page(None, "no-attr");
    let body = body_tag(&html);
    assert!(
        !body.contains("data-onrush-template"),
        "got body tag: {body}"
    );
}
