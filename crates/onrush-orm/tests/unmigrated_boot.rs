//! U3: a uuid registry over a SQLite file that was never migrated. `Repo::connect` succeeds
//! (U1's refusal reads the models, not the file), and `check_schema()` right after it refuses
//! with an error that names `migrate_ids` and the SQLite migration guide, for the key and for a foreign
//! key alike. Raw DDL builds the old file in the exact shape toasty wrote for i64 models.

use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "unm_posts"]
struct UPost {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[has_many(pair = post)]
    comments: toasty::Deferred<Vec<UComment>>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "unm_comments"]
struct UComment {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: toasty::Deferred<UPost>,
}

async fn run(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn assert_names_the_fix(err: &str, column: &str) {
    assert!(err.contains(column), "names {column}: {err}");
    assert!(
        err.contains("predates the move to uuid ids"),
        "says why: {err}"
    );
    assert!(
        err.contains("onrush::orm::migrate_ids::to_uuid"),
        "names the migrator: {err}"
    );
    assert!(
        err.contains("Moving an existing SQLite app to uuid"),
        "names the guide: {err}"
    );
    assert!(
        err.contains("check_schema"),
        "says how to get it early: {err}"
    );
}

#[tokio::test]
async fn a_uuid_app_on_an_unmigrated_file_is_told_to_migrate() {
    let path = onrush_test::unique_temp_dir("orm-unmigrated").with_extension("sqlite");
    let url = format!("sqlite:{}", path.display());
    let repo = Repo::builder()
        .register::<UPost>()
        .register::<UComment>()
        .connect(&url)
        .await
        .expect("U1's refusal reads the models, so a uuid registry connects");

    // Negative: nothing has migrated the file, and the key is the first thing refused.
    run(
        &repo,
        "CREATE TABLE unm_posts (id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, \
         title TEXT NOT NULL)",
    )
    .await;
    run(
        &repo,
        "CREATE TABLE unm_comments (id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, \
         post_id BIGINT NOT NULL)",
    )
    .await;
    run(
        &repo,
        "CREATE INDEX unm_comments_post_id ON unm_comments (post_id)",
    )
    .await;
    run(&repo, "INSERT INTO unm_posts (title) VALUES ('kept')").await;
    let err = repo.check_schema().await.unwrap_err().to_string();
    let column = ["unm_posts.id", "unm_comments.id"]
        .into_iter()
        .find(|c| err.contains(c))
        .unwrap_or_else(|| panic!("names an integer key column: {err}"));
    assert_names_the_fix(&err, column);

    // The foreign key alone (both keys are uuid tables already).
    run(&repo, "DROP TABLE unm_posts").await;
    run(&repo, "DROP TABLE unm_comments").await;
    run(
        &repo,
        "CREATE TABLE unm_comments (id BLOB NOT NULL PRIMARY KEY, post_id BIGINT NOT NULL)",
    )
    .await;
    run(
        &repo,
        "CREATE INDEX unm_comments_post_id ON unm_comments (post_id)",
    )
    .await;
    run(
        &repo,
        "CREATE TABLE unm_posts (id BLOB NOT NULL PRIMARY KEY, title TEXT NOT NULL)",
    )
    .await;
    let err = repo.check_schema().await.unwrap_err().to_string();
    assert_names_the_fix(&err, "unm_comments.post_id");

    // A schema that has no integer under a uuid column does not get the migrator hint.
    run(&repo, "DROP TABLE unm_comments").await;
    run(
        &repo,
        "CREATE TABLE unm_comments (id TEXT NOT NULL PRIMARY KEY, post_id BLOB NOT NULL)",
    )
    .await;
    let err = repo.check_schema().await.unwrap_err().to_string();
    assert!(
        !err.contains("migrate_ids"),
        "text is not an old key: {err}"
    );

    drop(repo);
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}
