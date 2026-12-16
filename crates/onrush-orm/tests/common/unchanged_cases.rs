//! `Changeset::unchanged()`: an action that finds nothing to do returns the stored row, with
//! no write, no `updated_at` move, no hook and no change notice. Shared by the SQLite test
//! (`unchanged_action.rs`) and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Error, Repo, Resource, toasty};
use onrush_test::ChangeLog;

/// A job with a status that only an action moves.
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = veto)]
pub struct UcJob {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(readonly)]
    pub status: String,
    #[rush(updated_at)]
    pub updated_at: i64,
}

/// A hook that the stored row can break: a job named `frozen` refuses every hooked write.
fn veto(cs: Changeset<UcJob>) -> Changeset<UcJob> {
    if cs.get(UcJob::NAME).as_deref() == Some("frozen") {
        return cs.add_error(UcJob::NAME, "is frozen");
    }
    cs
}

#[onrush_orm::actions]
impl UcJob {
    /// Finish the job. A job that is finished already stays as it is.
    #[action]
    fn finish(&self) -> onrush_orm::Result<Changeset<Self>> {
        if self.status == "done" {
            return Ok(Changeset::unchanged());
        }
        Ok(Changeset::new().put(UcJob::STATUS, "done"))
    }

    /// Always answers "nothing to do", then a `put` after it: the `put` makes it ordinary.
    #[action]
    fn touch(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::unchanged().put(UcJob::STATUS, "touched"))
    }

    /// A collection action cannot answer "nothing to do": it creates a row.
    #[action]
    fn draft() -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::unchanged())
    }
}

pub const TABLES: [&str; 1] = ["uc_jobs"];

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn job(repo: &Repo, name: &str) -> UcJob {
    repo.create::<UcJob>(&params(&[("name", name)]))
        .await
        .unwrap()
}

/// The first run writes; the repeat returns the row as it is and leaves no trace.
pub async fn case_a_repeat_run_is_a_quiet_success(repo: &Repo) {
    let j = job(repo, "build").await;
    let first = repo.run(UcJob::ACTION_FINISH, j.id).await.unwrap();
    assert_eq!(first.status, "done");
    // Make `updated_at` distinguishable from a rewrite within the same second.
    let stored = repo.fetch_or_404::<UcJob>(j.id).await.unwrap();
    let log = ChangeLog::attach_repo(repo);
    let again = repo.run(UcJob::ACTION_FINISH, j.id).await.unwrap();
    assert_eq!(again.status, "done");
    assert_eq!(again.updated_at, stored.updated_at);
    assert!(log.notices().is_empty(), "{:?}", log.notices());
}

/// The hook does not run for "nothing to do": a row that breaks a hook rule still answers.
pub async fn case_the_hook_does_not_run(repo: &Repo) {
    let j = job(repo, "build").await;
    repo.run(UcJob::ACTION_FINISH, j.id).await.unwrap();
    // Break the hook rule behind the framework's back, as an older release could have left it.
    repo.query::<UcJob>()
        .filter(UcJob::ID.eq(j.id))
        .update_all_skipping_hook(Changeset::new().put(UcJob::NAME, "frozen"))
        .await
        .unwrap();
    let again = repo.run(UcJob::ACTION_FINISH, j.id).await.unwrap();
    assert_eq!(again.name, "frozen");
}

/// A `put` after `unchanged()` is an ordinary changeset again.
pub async fn case_a_put_after_unchanged_writes(repo: &Repo) {
    let j = job(repo, "build").await;
    let touched = repo.run(UcJob::ACTION_TOUCH, j.id).await.unwrap();
    assert_eq!(touched.status, "touched");
}

/// The other empty changesets keep their `422`: the action engine only honours the marker.
pub async fn case_an_empty_changeset_is_still_a_422(repo: &Repo) {
    let j = job(repo, "build").await;
    match repo.update_with::<UcJob>(j.id, Changeset::new()).await {
        Err(Error::Validation(errors)) => {
            assert!(
                format!("{errors:?}").contains("no changes to apply"),
                "{errors:?}"
            )
        }
        other => panic!("expected a 422, got {other:?}"),
    }
    match repo.run_collection(UcJob::ACTION_DRAFT).await {
        Err(Error::Validation(_)) => {}
        other => panic!("a collection action must not answer `unchanged`: {other:?}"),
    }
}

/// `run_many` answers every id: the finished ones as they are, the others written.
pub async fn case_run_many_mixes_both(repo: &Repo) {
    let a = job(repo, "a").await;
    let b = job(repo, "b").await;
    repo.run(UcJob::ACTION_FINISH, a.id).await.unwrap();
    let rows = repo
        .run_many(UcJob::ACTION_FINISH, &[a.id, b.id])
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.status == "done"));
}

pub async fn exercise(repo: &Repo) {
    case_a_repeat_run_is_a_quiet_success(repo).await;
    case_the_hook_does_not_run(repo).await;
    case_a_put_after_unchanged_writes(repo).await;
    case_an_empty_changeset_is_still_a_422(repo).await;
    case_run_many_mixes_both(repo).await;
}
