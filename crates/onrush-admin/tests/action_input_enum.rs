//! A unit-enum action input in the admin: the form has a `<select>` with the wire names, and a
//! chosen name runs the action as the acting user.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_core::Environment;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(InputEnum)]
enum Level {
    Low,
    #[rush(rename = "very-high")]
    VeryHigh,
}

#[derive(ActionInput)]
struct Triage {
    level: Level,
    fallback: Option<Level>,
}

/// A task.
#[derive(Clone, toasty::Model, Resource)]
#[table = "aie_tasks"]
struct Task {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    note: String,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush::actions]
impl Task {
    /// Triage the task.
    #[action(edges(html, json))]
    fn triage(&self, input: &Triage) -> Result<Changeset<Self>> {
        let note = format!(
            "{}/{:?}",
            input.level.wire_name(),
            input.fallback.as_ref().map(|l| l.wire_name())
        );
        Ok(Changeset::new().put(Task::NOTE, note))
    }
}

#[tokio::test]
async fn the_admin_form_has_a_select_and_runs_the_enum() {
    let repo = Repo::builder()
        .register::<Task>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let app = Onrush::new(config, repo.clone()).startup().await.unwrap();
    let state = app.state().clone();
    let raw = Router::new().admin_resource::<Task>("/admin/tasks");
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
    let task = repo
        .create_with::<Task>(
            Changeset::new()
                .put(Task::TITLE, "t")
                .put(Task::OWNER_ID, 1_i64),
        )
        .await
        .unwrap();
    client.log_in(1);
    let show = client.get(&format!("/admin/tasks/{}", task.id)).await;
    show.assert_ok();
    show.assert_text_contains(r#"<select"#);
    show.assert_text_contains(r#"value="very-high""#);
    show.assert_text_contains(r#"name="level""#);

    let url = format!("/admin/tasks/{}/triage", task.id);
    client
        .post_form(&url, &[("level", "urgent")])
        .await
        .assert_status(422);
    client
        .post_form(&url, &[("level", "very-high"), ("fallback", "low")])
        .await
        .assert_status(303);
    let stored = repo.fetch_or_404::<Task>(task.id).await.unwrap();
    assert_eq!(stored.note, "very-high/Some(\"low\")");
}
