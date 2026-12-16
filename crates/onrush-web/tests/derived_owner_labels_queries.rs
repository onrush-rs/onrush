//! R9-18: the user labels of the owner column come from one query for each page, never one for
//! each row. The test counts the statements that the SQLite driver runs (its `driver exec`
//! trace event) for an index of one row and an index of twenty rows with twenty distinct
//! owners. The counts must be equal.
//!
//! The process-wide subscriber counts every event, so this binary holds one test only.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use onrush::prelude::*;
use onrush_test::TestClient;
use tracing_subscriber::layer::SubscriberExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "drql_users"]
struct Member {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "drql_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[rush(actor)]
    cashier_id: Uuid,
}

#[onrush::actions]
impl Note {
    /// Everybody reads every note.
    #[policy(read)]
    fn everyone(_actor: &Actor) -> Filter<Note> {
        Filter::always()
    }
}

onrush::routes! {
    resources "/members" => derived Member;
    resources "/notes" => derived Note;
}

/// Counts the statements of the SQLite driver.
struct Statements(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Statements {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event
            .metadata()
            .target()
            .starts_with("toasty_driver_sqlite")
        {
            struct Message(bool);
            impl tracing::field::Visit for Message {
                fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                    if f.name() == "message" && format!("{v:?}") == "driver exec" {
                        self.0 = true;
                    }
                }
            }
            let mut m = Message(false);
            event.record(&mut m);
            if m.0 {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

async fn statements_for(client: &TestClient, count: &AtomicUsize, path: &str) -> (usize, String) {
    let before = count.load(Ordering::SeqCst);
    let page = client.get(path).await;
    page.assert_ok();
    (
        count.load(Ordering::SeqCst) - before,
        page.text().to_string(),
    )
}

#[tokio::test]
async fn an_index_reads_the_labels_of_a_column_in_one_query() {
    let count = Arc::new(AtomicUsize::new(0));
    let filter = tracing_subscriber::filter::Targets::new()
        .with_target("toasty_driver_sqlite", tracing::Level::TRACE);
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry()
            .with(Statements(count.clone()))
            .with(filter),
    )
    .unwrap();

    let repo = Repo::builder()
        .register::<Member>()
        .register::<Note>()
        .actor_model::<Member>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);

    let add = async |i: usize| {
        let m = repo
            .create_with::<Member>(Changeset::new().put(Member::NAME, format!("Cashier {i:02}")))
            .await
            .unwrap();
        repo.create_with::<Note>(
            Changeset::new()
                .put(Note::BODY, format!("Note {i:02}"))
                .put(Note::CASHIER_ID, m.id),
        )
        .await
        .unwrap();
        m
    };
    let first = add(0).await;
    client.log_in(first.id);
    // Warm up: the first request may prepare what later requests reuse.
    statements_for(&client, &count, "/notes").await;
    let (one, html) = statements_for(&client, &count, "/notes").await;
    assert!(html.contains("Cashier 00</a>"), "{html}");
    for i in 1..20 {
        add(i).await;
    }
    // The viewer reads every owner: all twenty labels show.
    let (twenty, html) = statements_for(&client, &count, "/notes").await;
    let shown = (0..20)
        .filter(|i| html.contains(&format!("Cashier {i:02}")))
        .count();
    assert_eq!(shown, 20, "{html}");
    assert!(
        one > 0,
        "the counter saw no statement: the trace target changed"
    );
    assert_eq!(
        one, twenty,
        "an index of 20 rows ran {twenty} statements, an index of 1 row ran {one}: the owner \
         labels must be one query for each page, not one for each row"
    );
}
