//! `Repo::transaction` against a real (in-memory) database: commit on `Ok`,
//! rollback on `Err` — including validation errors, which must propagate
//! unchanged so the form re-render pattern still matches on
//! `Error::Validation` at the call site. Nested transactions are savepoints:
//! an inner failure rolls back only the inner scope.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Error, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[index]
    post_id: Uuid,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Post>()
        .register::<Comment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

/// The transaction future must be `Send` — controllers and jobs run on a
/// multithreaded runtime, and a non-`Send` future would fail to compile there.
fn assert_send<T: Send>(fut: T) -> T {
    fut
}

#[tokio::test]
async fn commit_persists_all_writes() {
    let repo = setup().await;
    let (post, comment) = repo
        .transaction(async |tx| {
            let post: Post = tx.create(&params(&[("title", "hello")])).await?;
            let comment: Comment = tx
                .create_with(
                    Comment::changeset(&params(&[("body", "first!")]))
                        .put(Comment::POST_ID, post.id),
                )
                .await?;
            Ok((post, comment))
        })
        .await
        .unwrap();

    assert_eq!(comment.post_id, post.id);
    assert_eq!(repo.count::<Post>().await.unwrap(), 1);
    assert_eq!(repo.count::<Comment>().await.unwrap(), 1);
}

#[tokio::test]
async fn err_rolls_back_earlier_writes() {
    let repo = setup().await;
    let result: Result<(), Error> = assert_send(repo.transaction(async |tx| {
        let _post: Post = tx.create(&params(&[("title", "doomed")])).await?;
        // A blank required field — the changeset fails, which must abort the
        // whole transaction, not just this create.
        let _comment: Comment = tx.create(&params(&[("body", "")])).await?;
        Ok(())
    }))
    .await;

    let err = result.unwrap_err();
    assert!(
        matches!(err, Error::Validation(_)),
        "the validation error must propagate unchanged, got: {err}"
    );
    // The post created before the failure is gone with the rollback.
    assert_eq!(repo.count::<Post>().await.unwrap(), 0);
    assert_eq!(repo.count::<Comment>().await.unwrap(), 0);
}

#[tokio::test]
async fn reads_inside_see_uncommitted_writes() {
    let repo = setup().await;
    repo.transaction(async |tx| {
        let post: Post = tx.create(&params(&[("title", "visible in tx")])).await?;
        let fetched = tx.fetch::<Post>(post.id).await?.expect("visible inside tx");
        assert_eq!(fetched.title, "visible in tx");
        assert_eq!(tx.count::<Post>().await?, 1);
        assert_eq!(tx.list::<Post>().await?.len(), 1);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(repo.count::<Post>().await.unwrap(), 1);
}

#[tokio::test]
async fn update_and_destroy_roll_back_too() {
    let repo = setup().await;
    let post: Post = repo
        .create(&params(&[("title", "original")]))
        .await
        .unwrap();
    let other: Post = repo.create(&params(&[("title", "other")])).await.unwrap();

    let result: Result<(), Error> = repo
        .transaction(async |tx| {
            let _: Post = tx.update(post.id, &params(&[("title", "renamed")])).await?;
            assert!(tx.destroy::<Post>(other.id).await?);
            Err(Error::internal("abort"))
        })
        .await;
    assert!(result.is_err());

    // Both the update and the destroy were rolled back.
    let reloaded = repo.fetch_or_404::<Post>(post.id).await.unwrap();
    assert_eq!(reloaded.title, "original");
    assert_eq!(repo.count::<Post>().await.unwrap(), 2);
}

#[tokio::test]
async fn nested_transaction_is_a_savepoint() {
    let repo = setup().await;
    repo.transaction(async |tx| {
        let _: Post = tx.create(&params(&[("title", "outer")])).await?;

        // The inner scope fails: only its work is rolled back.
        let inner: Result<(), Error> = tx
            .transaction(async |inner| {
                let _: Post = inner.create(&params(&[("title", "inner, doomed")])).await?;
                assert_eq!(inner.count::<Post>().await?, 2);
                Err(Error::internal("inner abort"))
            })
            .await;
        assert!(inner.is_err());

        // The outer transaction continues, with the inner create undone.
        assert_eq!(tx.count::<Post>().await?, 1);
        Ok(())
    })
    .await
    .unwrap();

    let titles: Vec<String> = repo
        .list::<Post>()
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.title)
        .collect();
    assert_eq!(titles, vec!["outer".to_string()]);
}

#[tokio::test]
async fn commit_returns_the_closure_value() {
    let repo = setup().await;
    let n = repo
        .transaction(async |tx| {
            let _: Post = tx.create(&params(&[("title", "a")])).await?;
            let _: Post = tx.create(&params(&[("title", "b")])).await?;
            tx.count::<Post>().await
        })
        .await
        .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn unregistered_model_fails_with_named_error() {
    // A repo that never registered Comment: the tx verb fails with the same
    // actionable message the plain repo gives, not a Toasty panic.
    let repo = Repo::builder()
        .register::<Post>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    let result: Result<(), Error> = repo
        .transaction(async |tx| {
            let _ = tx.list::<Comment>().await?;
            Ok(())
        })
        .await;
    let msg = result.unwrap_err().to_string();
    assert!(msg.contains("Comment") && msg.contains("register"), "{msg}");
}
