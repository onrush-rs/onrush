//! `use onrush::prelude::*;` is the only import that `ctx.enqueue(..)` (in an action) and
//! `tx.enqueue(..)` (in `repo.transaction`) need. Build with `--features jobs`.
#![cfg(feature = "jobs")]

use onrush::jobs::testing::enqueued;
use onrush::jobs::{Job, JobContext};
use onrush::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
struct Ping {
    n: i64,
}

impl Job for Ping {
    const NAME: &'static str = "prelude_ping";
    async fn perform(self, _ctx: &JobContext) -> Result<()> {
        Ok(())
    }
}

#[onrush::resource]
struct Parcel {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    state: String,
}

#[onrush::actions]
impl Parcel {
    /// Ship it and queue a ping.
    #[action]
    async fn ship(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.enqueue(Ping { n: 1 }).await?;
        Ok(Changeset::new().put(Parcel::STATE, "shipped"))
    }
}

#[tokio::test]
async fn the_prelude_gives_the_enqueue_verbs() {
    let dir = onrush_test::unique_temp_dir("prelude-jobs");
    std::fs::create_dir_all(&dir).unwrap();
    let repo = Repo::builder()
        .register::<Parcel>()
        .connect(&format!("sqlite:{}", dir.join("app.sqlite").display()))
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    onrush::jobs::sync_schema(&repo).await.unwrap();

    let parcel = repo
        .create::<Parcel>(&std::collections::BTreeMap::from([(
            "name".to_string(),
            "a".to_string(),
        )]))
        .await
        .unwrap();
    repo.run(Parcel::ACTION_SHIP, parcel.id).await.unwrap();
    repo.transaction(async |tx| tx.enqueue(Ping { n: 2 }).await)
        .await
        .unwrap();
    let mut seen: Vec<i64> = enqueued::<Ping>(&repo)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.n)
        .collect();
    seen.sort();
    assert_eq!(seen, [1, 2]);
    let _ = std::fs::remove_dir_all(dir);
}
