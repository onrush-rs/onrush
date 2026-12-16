//! `sqlite::memory:` connects without toasty's "driver caps max pool size" warning: the
//! driver caps an in-memory pool at one connection, and `RepoBuilder::connect` now asks for
//! exactly that instead of the default size, so nothing is logged on every in-memory boot.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use onrush_orm::{Repo, toasty};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "mem_pool_things"]
struct Thing {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    name: String,
}

/// A subscriber that keeps every WARN-or-worse event's message.
#[derive(Clone, Default)]
struct Warnings {
    messages: Arc<Mutex<Vec<String>>>,
    next_id: Arc<AtomicUsize>,
}

struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl Subscriber for Warnings {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(self.next_id.fetch_add(1, Ordering::SeqCst) as u64 + 1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        if *event.metadata().level() <= Level::WARN {
            let mut message = Message(String::new());
            event.record(&mut message);
            self.messages.lock().unwrap().push(message.0);
        }
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[tokio::test]
async fn an_in_memory_connect_logs_no_pool_cap_warning() {
    let warnings = Warnings::default();
    let _guard = tracing::subscriber::set_default(warnings.clone());
    let repo = Repo::builder()
        .register::<Thing>()
        .connect("sqlite::memory:")
        .await
        .expect("an in-memory database connects");
    repo.sync_schema().await.unwrap();
    // Still one connection, as the driver always had it: the tables are visible afterwards.
    repo.create_with::<Thing>(onrush_orm::Changeset::new().put(Thing::NAME, "a"))
        .await
        .unwrap();
    assert_eq!(repo.query::<Thing>().count().await.unwrap(), 1);
    let seen = warnings.messages.lock().unwrap().clone();
    assert!(
        !seen.iter().any(|m| m.contains("caps max pool size")),
        "toasty warned about the pool cap: {seen:?}"
    );
}
