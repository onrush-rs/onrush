//! `Onrush::serve` preflights the template engine: a `configure_dir` pointing at a
//! directory that does not exist aborts the boot with the missing path named —
//! instead of binding and 500ing every page render.
//!
//! Own integration binary: `templating::configure_dir` writes process-global
//! `OnceLock`s (first call wins), so this test must own the process.

use onrush_core::Config;
use onrush_orm::Repo;
use onrush_web::app::Onrush;

#[tokio::test]
async fn serve_fails_at_boot_when_the_configured_templates_dir_is_missing() {
    let missing = onrush_test::unique_temp_dir("web-preflight");
    onrush_view::templating::configure_dir(&missing);

    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let app = Onrush::new(Config::for_test(), repo);
    let err = app
        .serve(axum::Router::new())
        .await
        .expect_err("serve must refuse to boot with a missing templates dir");
    let msg = err.to_string();
    assert!(
        msg.contains("template preflight failed"),
        "boot error should say which preflight failed: {msg}"
    );
    assert!(
        msg.contains(&missing.display().to_string()),
        "boot error should name the missing dir: {msg}"
    );
    // A refusal (the fix is in the deploy or the app's templates, not in onrush): the
    // scaffolded `main` prints it as one `error: <advice>` line.
    assert!(err.is_refusal(), "{err:?}");
    assert!(
        err.cli_line().starts_with("template preflight failed: "),
        "{}",
        err.cli_line()
    );
}
