//! The admin pages of a `#[rush(sign_in_required)]` resource refuse an anonymous browser: the
//! form page too, not only the list (R9-10).

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// A ticket for signed-in staff.
#[derive(Clone, toasty::Model, Resource)]
#[table = "adsi_tickets"]
#[rush(sign_in_required)]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush::actions]
impl Ticket {
    #[policy(read)]
    fn everyone_reads(_actor: &Actor) -> Filter<Ticket> {
        Filter::always()
    }
    #[policy(update)]
    fn everyone_updates(_actor: &Actor, _row: &Ticket) -> Access {
        Access::allow()
    }
}

#[tokio::test]
async fn the_admin_form_pages_refuse_an_anonymous_browser() {
    let repo = Repo::builder()
        .register::<Ticket>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let t = repo
        .create_with::<Ticket>(
            Changeset::new()
                .put(Ticket::TITLE, "t")
                .put(Ticket::OWNER_ID, 1_i64),
        )
        .await
        .unwrap();
    let mut config = Config::for_test();
    config.environment = onrush_core::Environment::Development;
    let app = Onrush::new(config, repo.clone()).startup().await.unwrap();
    let state = app.state().clone();
    let raw = Router::new().admin_resource::<Ticket>("/admin/tickets");
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    let router = router.layer(axum::middleware::from_fn(
        |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.headers_mut()
                .entry(axum::http::header::HOST)
                .or_insert(axum::http::HeaderValue::from_static("localhost"));
            next.run(req).await
        },
    ));
    let client = TestClient::from_final(router, state);
    for path in [
        "/admin/tickets".to_string(),
        "/admin/tickets/new".to_string(),
        format!("/admin/tickets/{}/edit", t.id),
    ] {
        client.get(&path).await.assert_status(401);
    }
    client.log_in(1_i64);
    client.get("/admin/tickets/new").await.assert_ok();
}
