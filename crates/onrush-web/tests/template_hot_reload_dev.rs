//! In development, `startup()` turns template hot reload on, from the app's own
//! `Environment`. No global dev flag is set by hand. The engine is process-wide,
//! so this binary holds only development tests. See `template_hot_reload_prod.rs`.

use std::time::{Duration, Instant};

use onrush_core::Config;
use onrush_core::config::Environment;
use onrush_orm::Repo;
use onrush_view::templating::render_global;
use onrush_web::app::Onrush;

fn scratch_dir() -> std::path::PathBuf {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hot-reload-dev");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn development_app_serves_an_edited_template_and_is_strict() {
    let dir = scratch_dir();
    let page = dir.join("page.html");
    std::fs::write(&page, "<p>v1</p>").unwrap();
    std::fs::write(dir.join("typo.html"), "<p>{{ missing }}</p>").unwrap();
    std::fs::write(dir.join("boom.html"), "{{ boom() }}").unwrap();

    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    Onrush::new(config, repo)
        .templates(&dir)
        .template_env(|env| {
            env.add_function("boom", || -> String { panic!("template function bug") });
        })
        .startup()
        .await
        .unwrap();

    assert_eq!(
        render_global("page.html", minijinja::context! {}).unwrap(),
        "<p>v1</p>"
    );

    // Printing an undefined value is an error in development (SemiStrict).
    assert!(render_global("typo.html", minijinja::context! {}).is_err());

    std::fs::write(&page, "<p>v2</p>").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let body = render_global("page.html", minijinja::context! {}).unwrap();
        if body == "<p>v2</p>" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "edited template never served: {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A panic inside a render must not poison the reloading engine: later renders
    // still work, and an edit is still served.
    let panicked = std::panic::catch_unwind(|| render_global("boom.html", minijinja::context! {}));
    assert!(panicked.is_err());
    assert_eq!(
        render_global("page.html", minijinja::context! {}).unwrap(),
        "<p>v2</p>"
    );
    std::fs::write(&page, "<p>v3</p>").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let body = render_global("page.html", minijinja::context! {}).unwrap();
        if body == "<p>v3</p>" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "edit after a panic never served: {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
