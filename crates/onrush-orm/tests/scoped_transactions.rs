//! Parent-scoped transactions and optimistic updates on SQLite and PostgreSQL.
use onrush_core::Error;
use onrush_orm::{Actor, Changeset, Repo, Resource, toasty, uuid::Uuid};

#[derive(Clone, toasty::Model, Resource)]
#[table = "scoped_tx_boards"]
struct Board {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(actor)]
    owner_id: i64,
    name: String,
    #[has_many]
    reports: onrush_orm::HasMany<Report>,
}

#[derive(Clone, toasty::Model, Resource)]
#[unique(board_id, day)]
#[table = "scoped_tx_reports"]
struct Report {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    #[rush(parent)]
    board_id: Uuid,
    #[belongs_to(key = board_id, references = id)]
    board: onrush_orm::BelongsTo<Board>,
    day: String,
    total: i64,
    #[rush(lock_version)]
    revision: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

async fn setup() -> (Repo, Board, Board) {
    setup_at("sqlite::memory:").await
}

async fn setup_at(url: &str) -> (Repo, Board, Board) {
    let repo = Repo::builder()
        .register::<Board>()
        .register::<Report>()
        .connect(url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let actor = repo.as_actor(Actor::user(1));
    let a = actor
        .create_with(Changeset::new().put(Board::NAME, "a"))
        .await
        .unwrap();
    let b = actor
        .create_with(Changeset::new().put(Board::NAME, "b"))
        .await
        .unwrap();
    (repo, a, b)
}

fn report(total: i64) -> Changeset<Report> {
    Changeset::new()
        .put(Report::DAY, "Monday")
        .put(Report::TOTAL, total)
}

#[tokio::test]
async fn composite_lookup_and_writes_keep_the_parent_through_commit_and_rollback() {
    let (repo, a, b) = setup().await;
    let actor = repo.as_actor(Actor::user(1));
    let a = actor.under::<Board>(a.id).await.unwrap();
    let b = actor.under::<Board>(b.id).await.unwrap();
    let other = b.create_with(report(9)).await.unwrap();
    let first = a
        .transaction(async |tx| {
            assert_eq!(tx.actor(), Actor::user(1));
            assert!(tx.find_by(Report::DAY, "Monday").await?.is_none());
            let row = tx.create_with(report(1)).await?;
            assert_eq!(row.revision, 1);
            assert_eq!(tx.find_by(Report::DAY, "Monday").await?.unwrap().id, row.id);
            assert!(tx.fetch::<Report>(other.id).await?.is_none());
            assert!(!tx.destroy::<Report>(other.id).await?);
            assert_eq!(
                tx.update_with(other.id, report(8))
                    .await
                    .unwrap_err()
                    .status_code(),
                404
            );
            tx.update_with(row.id, report(2)).await
        })
        .await
        .unwrap();
    assert_eq!(first.revision, 2);
    assert_eq!(
        a.find_by(Report::DAY, "Monday")
            .await
            .unwrap()
            .unwrap()
            .total,
        2
    );
    assert_eq!(
        b.find_by(Report::DAY, "Monday")
            .await
            .unwrap()
            .unwrap()
            .total,
        9
    );
    assert!(a.find_by(Report::TOTAL, 2_i64).await.is_err());
    assert!(repo.find_by(Report::DAY, "Monday").await.is_err());
    let result = a
        .transaction(async |tx| {
            tx.update_with(first.id, report(3)).await?;
            Err::<(), _>(Error::invalid("roll back"))
        })
        .await;
    assert_eq!(result.unwrap_err().status_code(), 422);
    assert_eq!(
        a.fetch_or_404::<Report>(first.id).await.unwrap().revision,
        2
    );
}

#[tokio::test]
async fn parent_access_is_rechecked_before_entering_the_closure() {
    let (repo, a, _) = setup().await;
    let handle = repo
        .as_actor(Actor::user(1))
        .under::<Board>(a.id)
        .await
        .unwrap();
    repo.update_with(a.id, Changeset::new().put(Board::OWNER_ID, 2_i64))
        .await
        .unwrap();
    let result: onrush_core::Result<()> =
        handle.transaction(async |_| panic!("revoked parent")).await;
    assert_eq!(result.unwrap_err().status_code(), 404);
}

#[tokio::test]
async fn only_one_editor_can_commit_the_same_version() {
    race_editors("sqlite::memory:").await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_only_one_editor_can_commit_the_same_version() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping concurrent PostgreSQL edits without TEST_DATABASE_URL");
        return;
    };
    race_editors(&url).await;
}

async fn race_editors(url: &str) {
    let (repo, a, b) = setup_at(url).await;
    let actor = repo.as_actor(Actor::user(1));
    let a = actor.under::<Board>(a.id).await.unwrap();
    let b = actor.under::<Board>(b.id).await.unwrap();
    let row = a.create_with(report(1)).await.unwrap();
    let (left, right) = tokio::join!(
        a.update_with_version(row.id, row.revision, report(2)),
        a.update_with_version(row.id, row.revision, report(3))
    );
    let (winner, stale) = match (left, right) {
        (Ok(row), Err(e)) | (Err(e), Ok(row)) => (row, e),
        other => panic!("expected exactly one winner, got {other:?}"),
    };
    assert_eq!(stale.status_code(), 409);
    assert_eq!(winner.revision, 2);
    assert_eq!(
        a.fetch_or_404::<Report>(row.id).await.unwrap().total,
        winner.total
    );
    assert_eq!(
        b.update_with_version(row.id, 1, report(4))
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    assert_eq!(
        repo.update_with_version(row.id, 1, report(4))
            .await
            .unwrap_err()
            .status_code(),
        409
    );
    let params = |v: &str| [("revision".into(), v.into()), ("total".into(), "8".into())].into();
    for invalid in ["", "abc", "-1", "0"] {
        assert_eq!(
            a.update::<Report>(row.id, &params(invalid))
                .await
                .unwrap_err()
                .status_code(),
            422
        );
    }
    assert_eq!(
        a.update::<Report>(row.id, &params("1"))
            .await
            .unwrap_err()
            .status_code(),
        409
    );
    let edited = a.update::<Report>(row.id, &params("2")).await.unwrap();
    assert_eq!((edited.total, edited.revision), (8, 3));
}

#[tokio::test]
async fn bulk_writes_and_soft_delete_invalidate_an_open_edit() {
    let (repo, board, _) = setup().await;
    let a = repo
        .as_actor(Actor::user(1))
        .under::<Board>(board.id)
        .await
        .unwrap();
    let row = a.create_with(report(1)).await.unwrap();
    a.query::<Report>()
        .unwrap()
        .update_all(Changeset::new().put(Report::TOTAL, 2_i64))
        .await
        .unwrap();
    assert_eq!(a.fetch_or_404::<Report>(row.id).await.unwrap().revision, 2);
    a.destroy::<Report>(row.id).await.unwrap();
    assert!(a.find_by(Report::DAY, "Monday").await.unwrap().is_none());
    a.restore::<Report>(row.id).await.unwrap();
    assert_eq!(a.fetch_or_404::<Report>(row.id).await.unwrap().revision, 4);
    let result = a
        .transaction(async |tx| {
            tx.update_with_version(row.id, 4, report(5)).await?;
            tx.update_with_version(row.id, 4, report(6)).await
        })
        .await;
    assert_eq!(result.unwrap_err().status_code(), 409);
    assert_eq!(a.fetch_or_404::<Report>(row.id).await.unwrap().revision, 4);
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(audited)]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(actor)]
    owner_id: i64,
    #[rush(lock_version)]
    revision: i64,
    title: String,
}

#[tokio::test]
async fn scoped_edits_authorize_before_comparing_and_audit_only_committed_writes() {
    use onrush_orm::audit::AuditActor;
    let repo = Repo::builder()
        .register::<Memo>()
        .audit_trail()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let owner = repo.as_actor(Actor::user(7));
    let title = |s: &str| Changeset::new().put(Memo::TITLE, s);
    let memo = owner
        .transaction(async |tx| {
            let created = tx.create_with(title("draft")).await?;
            tx.update_with_version(created.id, created.revision, title("edited"))
                .await
        })
        .await
        .unwrap();
    assert_eq!(memo.revision, 2);
    let hidden = repo
        .as_actor(Actor::user(8))
        .update_with_version(memo.id, 1, title("hidden"))
        .await
        .unwrap_err();
    assert_eq!(hidden.status_code(), 404);
    let stale = owner
        .update_with_version(memo.id, 1, title("stale"))
        .await
        .unwrap_err();
    assert_eq!(stale.status_code(), 409);
    let denied = owner
        .transaction(async |tx| {
            tx.update_with(memo.id, Changeset::new().put(Memo::OWNER_ID, 9_i64))
                .await
        })
        .await
        .unwrap_err();
    assert_eq!(denied.status_code(), 403);
    let entries = repo.audit_log::<Memo>(memo.id).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .all(|e| e.actor == AuditActor::User("7".into()))
    );
    assert_eq!(
        owner.fetch_or_404::<Memo>(memo.id).await.unwrap().title,
        "edited"
    );
}

#[tokio::test]
async fn scoped_destroy_checks_owner_and_rolls_back_the_audit_too() {
    use onrush_orm::audit::AuditActor;
    let repo = Repo::builder()
        .register::<Memo>()
        .audit_trail()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let owner = repo.as_actor(Actor::user(7));
    let memo = owner
        .create_with(Changeset::new().put(Memo::TITLE, "draft"))
        .await
        .unwrap();
    assert!(
        !repo
            .as_actor(Actor::user(8))
            .transaction(async |tx| tx.destroy::<Memo>(memo.id).await)
            .await
            .unwrap()
    );
    let refused: onrush_core::Result<()> = owner
        .transaction(async |tx| {
            assert!(tx.destroy::<Memo>(memo.id).await?);
            Err(Error::invalid("roll back"))
        })
        .await;
    assert_eq!(refused.unwrap_err().status_code(), 422);
    repo.transaction(async |tx| {
        let mut scoped = tx.as_actor(Actor::user(7));
        assert!(scoped.destroy::<Memo>(memo.id).await?);
        assert!(!scoped.destroy::<Memo>(memo.id).await?);
        Ok(())
    })
    .await
    .unwrap();
    let log = repo.audit_log::<Memo>(memo.id).await.unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[1].operation, "destroy");
    assert_eq!(log[1].actor, AuditActor::User("7".into()));
}

#[tokio::test]
async fn scoped_destroy_hides_soft_deleted_rows() {
    let (repo, board, _) = setup().await;
    let parent = repo
        .as_actor(Actor::user(1))
        .under::<Board>(board.id)
        .await
        .unwrap();
    let row = parent.create_with(report(1)).await.unwrap();
    parent
        .transaction(async |tx| {
            assert!(tx.destroy::<Report>(row.id).await?);
            assert!(!tx.destroy::<Report>(row.id).await?);
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        repo.with_trashed()
            .fetch_or_404::<Report>(row.id)
            .await
            .unwrap()
            .deleted_at
            .is_some()
    );
}
