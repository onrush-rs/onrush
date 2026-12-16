//! K5: the admin lists and writes a `#[key] #[auto] id: Uuid` model (the row links show the
//! canonical hyphenated string, and create, update and destroy work through the admin).
//!
//! Runs on in-memory SQLite, and against PostgreSQL when `TEST_DATABASE_URL` is set and
//! the crate is built with `--features onrush-orm/postgres` (CI's `postgres` job).

use axum::Router;
use onrush_admin::AdminResources;
use onrush_core::{Config, Environment};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;

#[derive(Clone, toasty::Model, Resource)]
#[table = "k5_admin_pages"]
struct Page {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[tokio::test]
async fn lists_a_uuid_keyed_model() {
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = match Repo::builder().register::<Page>().connect(&url).await {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            return;
        }
        Err(e) => panic!("could not connect to {url}: {e}"),
    };
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement("DROP TABLE IF EXISTS k5_admin_pages".to_string())
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);
    repo.sync_schema().await.unwrap();
    let params = [("title".to_string(), "Home".to_string())].into();
    let page = repo.create::<Page>(&params).await.unwrap();

    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let state = AppState::new(&config, repo.clone(), PubSub::new());
    // `AppState::new` resets the process-global dev flag; the listing is dev-gated.
    onrush_core::error::set_dev_mode(true);
    let router = Router::new()
        .admin_resource::<Page>("/admin/pages")
        .layer(axum::Extension(onrush_web::authz::shared(
            onrush_web::authz::AllowAll,
        )))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::browser_pipeline,
        ))
        // `TestClient` sends no `Host`; the development gate needs one.
        .layer(axum::middleware::from_fn(
            |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                req.headers_mut()
                    .entry(axum::http::header::HOST)
                    .or_insert(axum::http::HeaderValue::from_static("localhost"));
                next.run(req).await
            },
        ));
    let client = onrush_test::TestClient::new(router, state);

    let list = client.get("/admin/pages").await;
    list.assert_ok();
    assert!(
        list.text()
            .contains(&format!("/admin/pages/{}", page.id.hyphenated())),
        "{}",
        list.text()
    );
    list.assert_text_contains("Home");

    // Create, update and destroy through the admin: the uuid key round-trips.
    client
        .post_form("/admin/pages", &[("title", "Fresh")])
        .await
        .assert_status(303);
    let rows = repo.list::<Page>().await.unwrap();
    assert_eq!(rows.len(), 2);
    let fresh = rows.iter().find(|p| p.title == "Fresh").unwrap();
    let member = format!("/admin/pages/{}", fresh.id.hyphenated());
    client.get(&member).await.assert_ok();
    client
        .submit("patch", &member, &[("title", "Changed")])
        .await
        .assert_status(303);
    assert_eq!(
        repo.fetch::<Page>(fresh.id).await.unwrap().unwrap().title,
        "Changed"
    );
    client.get(&member).await.assert_ok();
    client
        .submit("delete", &member, &[])
        .await
        .assert_status(303);
    assert!(repo.fetch::<Page>(fresh.id).await.unwrap().is_none());
}
