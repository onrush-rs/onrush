//! `templates_dir()` mirrors what `configure_dir` recorded. Own binary so setting the
//! first-wins global `TEMPLATES_DIR` here doesn't disturb the unit-test binary's tests
//! (which rely on that global staying unset).

#[test]
fn templates_dir_reports_configured_dir_after_configure() {
    assert!(onrush_view::templating::templates_dir().is_none());
    let dir = std::path::absolute("some_templates_probe_dir").unwrap();
    onrush_view::templating::configure_dir(&dir);
    assert_eq!(onrush_view::templating::templates_dir(), Some(dir));
}
