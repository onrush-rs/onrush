//! The dev-only browser auto-reload script (`rush dev`'s browser half).
//!
//! Lives in its own integration binary because the dev flag is process-global —
//! the crate's unit tests exercise production behavior (flag off, script absent,
//! see `dev_reload_script_is_absent_outside_dev_mode` in `src/layout.rs`), this
//! binary turns dev mode on for its whole lifetime, same convention as
//! `dev_strict_templates.rs`.

use std::path::PathBuf;

use onrush_view::layout;

/// Render an app page the way `page_template` does: a template that extends the
/// framework shell, against a chrome context. `csp_nonce` is threaded through so
/// both the with- and without-nonce cases go through the identical path.
///
/// Each call gets its own directory, so the engines these tests build never share
/// minijinja's parse memoization.
fn render_page(csp_nonce: Option<&str>, tag: &str) -> String {
    let dir: PathBuf = onrush_test::unique_temp_dir(&format!("dev-reload-script-{tag}"));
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

/// The script is injected with zero wiring the moment `dev_mode()` is on: no app
/// template edit, no `<script>` tag to add — `layout_chrome_context` puts it in the
/// context and the shell emits it.
#[test]
fn the_script_is_injected_and_talks_to_the_dev_reload_endpoint() {
    onrush_core::error::set_dev_mode(true);
    let html = render_page(None, "plain");
    assert!(
        html.contains("EventSource('/__rush/dev/reload')"),
        "got: {html}"
    );
    // Reloads on the server's named event, not a plain `onmessage` — a stray
    // unrelated SSE stream on the same page could never trigger a reload.
    assert!(html.contains("addEventListener('reload'"), "got: {html}");
    assert!(html.contains("location.reload()"), "got: {html}");
    // The page's own content still renders around it.
    assert!(html.contains("<h1>hi</h1>"), "got: {html}");
}

/// The nonce, when the page has a CSP policy, must land on the dev-reload
/// `<script>` tag too — the same requirement `live_js`'s tag already meets — or a
/// `script-src 'nonce-…'` policy would silently block this one script.
#[test]
fn the_script_tag_carries_the_csp_nonce_when_present() {
    onrush_core::error::set_dev_mode(true);
    let html = render_page(Some("tok123"), "nonce");
    let script_start = html
        .find("EventSource('/__rush/dev/reload')")
        .expect("dev-reload script present");
    // Walk back to that `<script` tag's opening bracket and check the nonce sits
    // on it (not merely somewhere earlier in the document, e.g. on live_js's tag).
    let tag_start = html[..script_start]
        .rfind("<script")
        .expect("a <script tag");
    let tag = &html[tag_start..script_start];
    assert!(tag.contains(r#"nonce="tok123""#), "got tag: {tag:?}");
}
