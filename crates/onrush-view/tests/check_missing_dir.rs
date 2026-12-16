//! `configure_dir` pointed at a directory that doesn't exist: `check()` (which
//! `Onrush::serve` runs at boot) must fail loudly, naming the missing absolute path
//! — not report `Ok(0)` and let every page 500.
//!
//! Own integration binary: `configure_dir` writes process-global `OnceLock`s (first
//! call wins), so this test can't share a process with `configured_engine.rs`.

#[test]
fn check_errors_when_the_configured_dir_is_missing() {
    let missing = onrush_test::ScratchDir::new("tmpl-missing");

    onrush_view::templating::configure_dir(&missing);
    let err = onrush_view::templating::check().unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains(&missing.display().to_string()),
        "must name the missing dir: {msg}"
    );
    assert!(
        msg.contains("create the directory"),
        "must name the fix: {msg}"
    );
}
