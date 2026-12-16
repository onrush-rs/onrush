//! Development-mode template strictness: with the process-global dev flag on, an
//! undefined variable is a loud render error naming the variable — not a silently
//! blank page — while `{% if maybe_missing %}` checks and `default()` fallbacks keep
//! working (SemiStrict, not Strict).
//!
//! Lives in its own integration binary because the dev flag is process-global: the
//! crate's unit tests exercise production behavior (flag off), this binary turns it
//! on for its whole lifetime.

use minijinja::context;
use onrush_view::templating::base_environment;

/// Build a dev-mode environment with one in-memory template.
fn dev_env(template: &str) -> minijinja::Environment<'static> {
    onrush_core::error::set_dev_mode(true);
    let mut env = base_environment();
    env.add_template_owned("t".to_string(), template.to_string())
        .unwrap();
    env
}

fn render(template: &str, ctx: minijinja::Value) -> Result<String, minijinja::Error> {
    dev_env(template).get_template("t").unwrap().render(ctx)
}

/// The headline behavior: a typo'd context key fails the render, naming the
/// variable, instead of interpolating an empty string with a 200 OK.
#[test]
fn printing_an_undefined_variable_is_a_render_error() {
    let err = render("<p>{{ titel }}</p>", context! { title => "Hi" }).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("undefined"),
        "error should say the value is undefined: {msg}"
    );
}

/// Attribute access on a present object still fails loudly for a missing field —
/// the `{{ record.nonexistent }}` variant of the same typo.
#[test]
fn undefined_attribute_is_a_render_error() {
    let err = render(
        "{{ record.nonexistent }}",
        context! { record => context! { id => 1 } },
    )
    .unwrap_err();
    assert!(err.to_string().contains("undefined"), "got: {err}");
}

/// SemiStrict, not Strict: truthiness checks on possibly-absent values stay allowed,
/// because the framework layout's own chrome (`{% if csrf %}`, `{% if flash_kind %}`)
/// depends on them.
#[test]
fn if_checks_on_undefined_stay_allowed() {
    let out = render("{% if maybe_missing %}x{% endif %}ok", context! {}).unwrap();
    assert_eq!(out, "ok");
}

/// `default()` still supplies fallbacks for undefined values in dev — the layout's
/// `{{ title | default("onrush") }}` must not become an error.
#[test]
fn default_filter_is_undefined_safe_in_dev() {
    let out = render(r#"{{ title | default("onrush") }}"#, context! {}).unwrap();
    assert_eq!(out, "onrush");
}

/// The built-in layout renders under dev strictness with only the chrome context —
/// no page `title` — proving the framework's own shell has no undefined-variable
/// landmines (and ships the title fallback, not an empty tag).
///
/// This is the shape every real page has: an app template extending the shell,
/// rendered with `layout_chrome_context` and whatever the page itself put in the
/// context — which here is deliberately nothing, the worst case for SemiStrict.
#[test]
fn framework_layout_is_semistrict_safe() {
    onrush_core::error::set_dev_mode(true);
    let dir = onrush_test::ScratchDir::create("tmpl-devstrict").unwrap();
    std::fs::write(
        dir.join("page.html"),
        r#"{% extends "onrush:layout" %}{% block content %}<h1>hi</h1>{% endblock %}"#,
    )
    .unwrap();
    let env = onrush_view::templating::build_static_env(&dir);
    let chrome = onrush_view::layout::layout_chrome_context(None, Some("tok"), None);
    let out = env
        .get_template("page.html")
        .unwrap()
        .render(chrome)
        .unwrap();
    assert!(
        out.contains("<title>onrush</title>"),
        "title fallback missing under SemiStrict: {out}"
    );
    assert!(out.contains("<h1>hi</h1>"), "got: {out}");
}
