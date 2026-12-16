#![cfg(feature = "asset-digest")]
use onrush::prelude::*;
use onrush::view::assets::{asset, digest};
use onrush_test::{ScratchDir, TestClient};
use std::fs;

#[tokio::test]
async fn production_serves_exact_versions_and_negotiates_precompressed_files() {
    let dir = ScratchDir::create("asset-build").unwrap();
    let css = dir.join("app.css");
    fs::write(&css, "body{color:red}").unwrap();
    fs::write(dir.join(".env"), "hidden").unwrap();
    let mount = "/built";
    assert_eq!(digest::digest(dir.path()).unwrap(), 1);
    digest::load(mount, dir.path()).unwrap();
    assert_eq!(digest::check(dir.path()).unwrap(), 1);
    let first = asset("/built/app.css");
    fs::write(&css, "body{color:blue}").unwrap();
    assert!(digest::check(dir.path()).is_err());
    digest::digest(dir.path()).unwrap();
    assert_eq!(digest::check(dir.path()).unwrap(), 1);
    let manifest = dir.join(digest::DIRECTORY).join("manifest.json");
    let bytes = fs::read(&manifest).unwrap();
    digest::digest(dir.path()).unwrap();
    assert_eq!(bytes, fs::read(&manifest).unwrap());
    assert_eq!(digest::clean(dir.path(), true).unwrap(), 1);
    let app = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .startup()
        .await
        .unwrap();
    let state = app.state().clone();
    let router = Router::new()
        .static_assets(mount, dir.path(), Environment::Production)
        .unwrap();
    let router = PolicyRouter::independently_authenticated(router);
    let client = TestClient::from_final(app.final_router(router).await.unwrap(), state);
    let current = asset("/built/app.css");
    assert_ne!(first, current);
    client
        .get(&first)
        .await
        .assert_ok()
        .assert_text_contains("red");
    client
        .get(&current)
        .await
        .assert_ok()
        .assert_text_contains("blue");
    client
        .get("/built/app.css")
        .await
        .assert_ok()
        .assert_text_contains("blue");
    client
        .get("/built/.rush-digest/manifest.json")
        .await
        .assert_status(404);
    for encoding in ["gzip", "br"] {
        let r = client
            .request("GET", &current, &[("accept-encoding", encoding)], "")
            .await;
        r.assert_ok();
        assert_eq!(r.header("content-encoding"), Some(encoding));
        assert!(r.header("cache-control").unwrap().contains("immutable"));
        assert!(
            r.header("vary")
                .unwrap()
                .to_lowercase()
                .contains("accept-encoding")
        );
    }
    assert_eq!(digest::clean(dir.path(), false).unwrap(), 1);
    client.get(&first).await.assert_status(404);
    client.get(&current).await.assert_ok();
    assert!(css.exists());
    let br = dir
        .join(digest::DIRECTORY)
        .join("files")
        .join(current.strip_prefix("/built/").unwrap())
        .with_added_extension("br");
    fs::write(&br, "corrupt").unwrap();
    assert!(digest::check(dir.path()).is_err());
    fs::write(&manifest, "broken").unwrap();
    assert!(
        Router::new()
            .static_assets(mount, dir.path(), Environment::Production)
            .is_err()
    );
    assert!(
        Router::new()
            .static_assets(mount, dir.path(), Environment::Development)
            .is_ok()
    );
}
