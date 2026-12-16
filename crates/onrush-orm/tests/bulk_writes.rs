//! Bulk writes (M-33): `destroy_all` / `purge_all` / `update_all` push one
//! statement to the database, reuse the query builder's filter translation,
//! respect soft-delete semantics, and refuse the query parts a bulk write can't
//! express instead of ignoring them.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Error, FieldRef, Repo, Resource, SortDir, ValidationErrors, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Task {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    done: bool,
    views: i64,
}

/// Soft-delete + updated_at, for the marker/stamping semantics.
#[derive(Clone, toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    archived: bool,
    #[rush(updated_at)]
    updated_at: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Task>()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn seed_tasks(repo: &Repo, n: i64) {
    for i in 1..=n {
        let done = if i % 2 == 0 { "true" } else { "false" };
        repo.create::<Task>(&params(&[
            ("title", &format!("t{i}")),
            ("done", done),
            ("views", &i.to_string()),
        ]))
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn destroy_all_removes_only_matching_rows() {
    let repo = setup().await;
    seed_tasks(&repo, 6).await;

    let removed = repo
        .query::<Task>()
        .filter(Task::DONE.eq(true))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(removed, 3);
    assert_eq!(repo.count::<Task>().await.unwrap(), 3);
    // The survivors are exactly the not-done rows.
    assert_eq!(
        repo.query::<Task>()
            .filter(Task::DONE.eq(true))
            .count()
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn update_all_writes_constants_and_counts_rows() {
    let repo = setup().await;
    seed_tasks(&repo, 5).await;

    let written = repo
        .query::<Task>()
        .filter(Task::VIEWS.ge(4))
        .update_all(
            Changeset::new()
                .put(Task::DONE, true)
                .put(Task::VIEWS, 0_i64),
        )
        .await
        .unwrap();
    assert_eq!(written, 2);

    let zeroed = repo
        .query::<Task>()
        .filter(Task::VIEWS.eq(0_i64))
        .all()
        .await
        .unwrap();
    assert_eq!(zeroed.len(), 2);
    assert!(zeroed.iter().all(|t| t.done));
}

#[tokio::test]
async fn destroy_all_on_a_soft_resource_stamps_and_is_restorable() {
    let repo = setup().await;
    for i in 1..=3 {
        repo.create::<Note>(&params(&[("title", &format!("n{i}"))]))
            .await
            .unwrap();
    }

    let hidden = repo.query::<Note>().destroy_all().await.unwrap();
    assert_eq!(hidden, 3);
    // Hidden from default reads, but physically present (visible with_trashed)…
    assert_eq!(repo.count::<Note>().await.unwrap(), 0);
    assert_eq!(
        repo.query::<Note>().with_trashed().count().await.unwrap(),
        3
    );
    // …and restorable, because the bulk delete only stamped the marker.
    let first = repo
        .query::<Note>()
        .with_trashed()
        .first()
        .await
        .unwrap()
        .unwrap();
    assert!(repo.restore::<Note>(first.id).await.unwrap());
    assert_eq!(repo.count::<Note>().await.unwrap(), 1);

    // Already-hidden rows are not re-stamped by a second destroy_all.
    assert_eq!(repo.query::<Note>().destroy_all().await.unwrap(), 1);
}

#[tokio::test]
async fn destroy_all_on_a_soft_resource_is_a_filtered_stamp() {
    let repo = setup().await;
    for i in 1..=3 {
        repo.create::<Note>(&params(&[("title", &format!("n{i}"))]))
            .await
            .unwrap();
    }
    // Same semantics: stamps the marker (soft-delete-aware), recoverable.
    let hidden = repo
        .query::<Note>()
        .filter(Note::TITLE.ne("n3"))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(hidden, 2);
    assert_eq!(repo.count::<Note>().await.unwrap(), 1);
    assert_eq!(
        repo.query::<Note>().with_trashed().count().await.unwrap(),
        3
    );
    // with_trashed on a soft resource stays ambiguous, and still an error.
    let err = repo
        .query::<Note>()
        .with_trashed()
        .destroy_all()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("purge_all"), "{err}");
}

#[tokio::test]
async fn destroy_all_hard_deletes_a_plain_resource() {
    let repo = setup().await;
    seed_tasks(&repo, 4).await;
    let n = repo
        .query::<Task>()
        .filter(Task::DONE.eq(true))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(repo.count::<Task>().await.unwrap(), 2);
}

#[tokio::test]
async fn purge_all_hard_deletes_even_trashed_rows() {
    let repo = setup().await;
    for i in 1..=2 {
        repo.create::<Note>(&params(&[("title", &format!("n{i}"))]))
            .await
            .unwrap();
    }
    repo.query::<Note>().destroy_all().await.unwrap(); // trash both

    let purged = repo.query::<Note>().purge_all().await.unwrap();
    assert_eq!(purged, 2);
    assert_eq!(
        repo.query::<Note>().with_trashed().count().await.unwrap(),
        0
    );
}

#[tokio::test]
async fn update_all_stamps_updated_at() {
    let repo = setup().await;
    let note: Note = repo
        .create::<Note>(&params(&[("title", "n")]))
        .await
        .unwrap();
    let before = note.updated_at;

    repo.query::<Note>()
        .update_all(Changeset::new().put(Note::ARCHIVED, true))
        .await
        .unwrap();
    let n = repo.fetch_or_404::<Note>(note.id).await.unwrap();
    assert!(
        n.updated_at >= before,
        "stamped fresh, got {}",
        n.updated_at
    );

    // No bulk write backdates `updated_at`: an explicit value is refused, like the per-row paths.
    // The typed `put(Note::UPDATED_AT, ..)` does not compile, so this builds the handle by hand:
    // the runtime guard still covers generic code and raw changesets.
    let updated_at: FieldRef<Note, i64> = FieldRef::new("updated_at");
    let err = repo
        .query::<Note>()
        .update_all(
            Changeset::new()
                .put(Note::ARCHIVED, false)
                .put(updated_at, 1_i64),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Internal(_)), "got {err:?}");
    assert!(err.to_string().contains("`updated_at` is a managed column"));
    let n = repo.fetch_or_404::<Note>(note.id).await.unwrap();
    assert!(n.archived, "the refused write changed nothing");
    assert_ne!(n.updated_at, 1);
}

#[tokio::test]
async fn update_all_runs_changeset_validations() {
    let repo = setup().await;
    seed_tasks(&repo, 2).await;

    // A validation failure aborts the bulk write with the usual Validation error.
    let err = repo
        .query::<Task>()
        .update_all(
            Changeset::new()
                .cast(&params(&[("title", "")]), Task::TITLE)
                .validate_required(Task::TITLE),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err}");
    // Nothing was written.
    assert_eq!(
        repo.query::<Task>()
            .filter(Task::TITLE.eq(""))
            .count()
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn bulk_writes_refuse_unexpressible_query_parts() {
    let repo = setup().await;
    let err = repo
        .query::<Task>()
        .order_by(Task::ID, SortDir::Desc)
        .destroy_all()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("order_by"), "{err}");

    let err = repo
        .query::<Task>()
        .limit(5)
        .update_all(Changeset::new().put(Task::DONE, true))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("bulk write"), "{err}");

    // An empty changeset is an explicit error, not a no-op UPDATE — and (like any
    // other changeset failure) a 422 `Error::Validation`, not a separate status code.
    // Assert on the structured `ValidationErrors`, not on the `Display` text.
    let err = repo
        .query::<Task>()
        .update_all(Changeset::new())
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    match err {
        Error::Validation(errors) => {
            let base = errors.get(ValidationErrors::BASE).expect("a base error");
            assert!(base.iter().any(|m| m.contains("no changes")), "{base:?}");
        }
        other => panic!("expected Error::Validation, got {other:?}"),
    }
}

#[tokio::test]
async fn empty_in_list_folds_to_zero_without_touching_the_db() {
    let repo = setup().await;
    seed_tasks(&repo, 2).await;
    let n = repo
        .query::<Task>()
        .filter(Task::ID.is_in(Vec::<Uuid>::new()))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert_eq!(repo.count::<Task>().await.unwrap(), 2);
}
