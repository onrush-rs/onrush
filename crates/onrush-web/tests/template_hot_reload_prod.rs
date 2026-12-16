//! In production, `startup()` keeps the templates parsed once and lenient. The
//! engine is process-wide, so this binary holds only production tests.

use onrush_core::Config;
use onrush_core::config::Environment;
use onrush_orm::Repo;
use onrush_view::templating::render_global;
use onrush_web::app::Onrush;

#[tokio::test]
async fn production_app_does_not_reload_and_is_lenient() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hot-reload-prod");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let page = dir.join("page.html");
    std::fs::write(&page, "<p>v1</p>").unwrap();
    std::fs::write(dir.join("typo.html"), "<p>{{ missing }}</p>").unwrap();

    let mut config = Config::for_test();
    config.environment = Environment::Production;
    config.clock = onrush_core::Clock::system();
    config.secret_key_base = "q7Zk2mV9xR4tB8nW3cJ6hY1dF5sL0aGu".to_string();
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    Onrush::new(config, repo)
        .templates(&dir)
        .startup()
        .await
        .unwrap();

    assert_eq!(
        render_global("page.html", minijinja::context! {}).unwrap(),
        "<p>v1</p>"
    );
    assert_eq!(
        render_global("typo.html", minijinja::context! {}).unwrap(),
        "<p></p>"
    );

    std::fs::write(&page, "<p>v2</p>").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(
        render_global("page.html", minijinja::context! {}).unwrap(),
        "<p>v1</p>"
    );
}
