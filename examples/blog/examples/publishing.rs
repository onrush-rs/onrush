//! Run with `cargo run -p blog --example publishing`. No external delivery.
use onrush::{
    data::{Dataset, Selection},
    jobs::{self, JobContext, JobRunner},
    prelude::*,
    scheduled::{Delivery, DeliveryJob, Scheduled},
    time::LocalDay,
};
use std::sync::Mutex;

#[onrush::resource]
struct Draft {
    #[rush(actor)]
    author_id: i64,
    title: String,
    ready: bool,
    #[rush(read_if = editors)]
    note: Option<String>,
    #[rush(private)]
    token: Option<String>,
}

fn editors(actor: &Actor) -> bool {
    actor.has_role("editor")
}

// Keep the definition reusable. Only execution takes the current viewer.
fn drafts() -> Selection<'static, Draft> {
    Selection::new("My drafts", [Draft::TITLE.name(), Draft::READY.name()])
        .filter(Draft::READY.eq(false))
        .order_by(Draft::TITLE, SortDir::Asc)
}

struct Digest;
struct Recipient(i64);
#[derive(Default)]
struct Inbox(Mutex<Vec<Vec<u8>>>);

impl Scheduled for Digest {
    const NAME: &'static str = "draft_digest";
    type Output = Dataset;

    async fn viewer(ctx: &JobContext) -> Result<Actor> {
        // A real app also checks that the account still wants this delivery.
        Ok(Actor::user(ctx.get::<Recipient>()?.0))
    }

    async fn build(db: ActorRepo<'_>, _: LocalDay) -> Result<Dataset> {
        drafts().load(&db).await
    }

    async fn deliver(ctx: &JobContext, delivery: Delivery<Dataset>) -> Result<()> {
        ctx.get::<Inbox>()?
            .0
            .lock()
            .unwrap()
            .push(delivery.payload.csv());
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let repo = Repo::builder()
        .register::<Draft>()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    jobs::sync_schema(&repo).await?;
    let author = repo.as_actor(Actor::user(1_i64).with_claims(Claims::none()));
    // Check access even before the first row exists.
    for field in [Draft::NOTE.name(), Draft::TOKEN.name()] {
        assert!(
            Dataset::select::<Draft>(&author, "Restricted", &[field])
                .await
                .is_err()
        );
    }
    for (id, title) in [(1_i64, "First edition"), (2, "Another author")] {
        repo.as_actor(Actor::user(id))
            .create_with(
                Changeset::new()
                    .put(Draft::TITLE, title)
                    .put(Draft::READY, false)
                    .put(Draft::NOTE, Some("Embargo".to_owned())),
            )
            .await?;
    }
    // A role can reveal a field without widening the row scope.
    let editor = repo.as_actor(Actor::user(1_i64).with_claims(Claims::roles(["editor"])));
    let notes = Dataset::select::<Draft>(&editor, "Notes", &[Draft::NOTE.name()]).await?;
    assert_eq!(notes.csv(), b"note\r\nEmbargo\r\n");
    assert!(
        Dataset::select::<Draft>(&author, "Notes", &[Draft::NOTE.name()])
            .await
            .is_err()
    );
    let data = drafts().load(&author).await?;
    assert_eq!(data.csv(), b"title,ready\r\nFirst edition,false\r\n");
    #[cfg(feature = "duckdb-linked")]
    {
        let pending =
            onrush::analytics::query(&data, "SELECT title FROM dataset WHERE NOT ready").await?;
        assert_eq!(pending.csv(), b"title\r\nFirst edition\r\n");
        assert!(
            onrush::analytics::query(&data, "SELECT note FROM dataset")
                .await
                .is_err()
        );
    }

    // Drain a single job so the example does not need to wait for a timer.
    let app = Onrush::new(Config::for_test(), repo.clone())
        .manage(Recipient(1))
        .manage(Inbox::default());
    let runner = JobRunner::new(repo.clone())
        .state(app.state().handle())
        .register::<DeliveryJob<Digest>>();
    jobs::enqueue(&repo, DeliveryJob::<Digest>::default()).await?;
    assert_eq!(jobs::testing::drain(&repo, &runner).await?.completed, 1);
    let inbox = app.state().get::<Inbox>().unwrap();
    assert_eq!(*inbox.0.lock().unwrap(), vec![data.csv()]);
    print!("{}", String::from_utf8(data.csv()).unwrap());
    Ok(())
}
