//! The process-wide engine end-to-end: `configure_dir` → `check()` counts the
//! templates → `render_global` renders them — and a missing template comes back as
//! an actionable error naming the searched (absolute) dir, the number of templates
//! loaded, and the nearest existing name.
//!
//! Lives in its own integration binary because `configure_dir` writes process-global
//! `OnceLock`s (first call wins): the crate's unit tests rely on them staying unset,
//! and `check_missing_dir.rs` locks them to a missing path.

use std::path::PathBuf;
use std::sync::OnceLock;

use minijinja::context;
use onrush_view::templating::{check, configure_dir, render_global};

/// Create the fixture templates dir and point the process-wide engine at it, once
/// for every test in this binary.
fn engine_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("tmpl-engine").remove_at_exit();
        std::fs::create_dir_all(dir.join("pages")).unwrap();
        std::fs::write(dir.join("home.html"), "<h1>{{ heading }}</h1>").unwrap();
        std::fs::write(dir.join("pages/about.html"), "<p>{{ text }}</p>").unwrap();
        configure_dir(&dir);
        dir
    })
}

#[test]
fn check_counts_the_configured_templates() {
    engine_dir();
    assert_eq!(check().unwrap(), 2);
}

#[test]
fn render_global_renders_and_escapes() {
    engine_dir();
    let out = render_global("home.html", context! { heading => "<x>" }).unwrap();
    assert_eq!(out, "<h1>&lt;x&gt;</h1>");
    // Nested names are paths relative to the dir.
    let out = render_global("pages/about.html", context! { text => "hi" }).unwrap();
    assert_eq!(out, "<p>hi</p>");
}

/// The not-found error is actionable: it names the absolute dir that was searched,
/// says how many templates loaded from it, and suggests the nearest existing name.
#[test]
fn missing_template_error_names_dir_count_and_nearest() {
    let dir = engine_dir();
    let err = render_global("hom.html", context! {}).unwrap_err();
    let msg = err.to_string();
    let shown = dir.display().to_string();
    assert!(dir.is_absolute(), "configured dir must be absolutized");
    assert!(msg.contains(&shown), "must name the searched dir: {msg}");
    assert!(
        msg.contains("2 templates loaded"),
        "must say the count: {msg}"
    );
    assert!(
        msg.contains(r#"did you mean "home.html"?"#),
        "must suggest the nearest name: {msg}"
    );
}

/// With no plausible neighbor, the error still explains how names are formed
/// instead of suggesting something absurd.
#[test]
fn missing_template_error_without_a_near_miss_explains_naming() {
    engine_dir();
    let err = render_global("dashboard.html", context! {}).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("paths relative to that dir"),
        "must explain template naming: {msg}"
    );
    assert!(!msg.contains("did you mean"), "no absurd suggestion: {msg}");
}
