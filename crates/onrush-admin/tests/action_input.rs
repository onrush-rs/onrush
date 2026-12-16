//! The admin runs a struct-form action through the same engine as the derived pages: the form
//! has a password input for a `Secret`, a bad value is a 422 that does not echo it, and a good
//! one writes the row as the acting user.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_core::Environment;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(ActionInput)]
struct Rename {
    #[rush(min_length = 3)]
    reason: String,
    #[rush(min_length = 10)]
    token: Secret,
}

/// A task.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ai_tasks"]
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
    /// Rename with a reason and a token.
    #[action(edges(html, json))]
    fn annotate(&self, input: &Rename) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(
            Task::NOTE,
            format!("{}:{}", input.reason, input.token.expose().len()),
        ))
    }
}

#[derive(Clone, Default)]
struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> LogBuf {
        self.clone()
    }
}

#[tokio::test]
async fn the_admin_form_and_run_use_the_input_struct() {
    use tracing_subscriber::util::SubscriberInitExt;
    let logs = LogBuf::default();
    let _guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .finish()
        .set_default();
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
    show.assert_text_contains(r#"type="password""#);
    show.assert_text_contains(r#"name="reason""#);

    let url = format!("/admin/tasks/{}/annotate", task.id);
    let typed = "typed-secret-token";
    let bad = client
        .post_form(&url, &[("reason", "ok"), ("token", typed)])
        .await;
    bad.assert_status(422);
    assert!(!bad.text().contains(typed), "the secret was echoed");
    client
        .post_form(&url, &[("reason", "fine"), ("token", typed)])
        .await
        .assert_status(303);
    let stored = repo.fetch_or_404::<Task>(task.id).await.unwrap();
    assert_eq!(stored.note, format!("fine:{}", typed.len()));
    // Two copies of the value are zeroed for each call (the request params, then the argument
    // map), on the 422 and on the success alike; the log never holds the value.
    let log = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert_eq!(log.matches("zeroed=1").count(), 4, "{log}");
    assert!(!log.contains(typed), "a secret reached the log");
}
