//! Every autocommit write on a SQLite file queues on the write gate of the repo
//! (`Repo::write_permit`), the gate that `Repo::transaction` holds.
//!
//! A held permit makes each write path wait for `write_wait`, then end with a `503`. A path
//! that skipped the gate would not wait: it would run at once (the permit holds no SQLite
//! lock). Reads skip the gate. In-memory SQLite and PostgreSQL have no gate for these paths.

use std::collections::BTreeMap;
use std::time::Duration;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Error, Repo, Resource, Result, SiblingGuard, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct GateNote {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    group: i64,
    #[rush(actor)]
    author_id: i64,
}

#[derive(Clone, toasty::Model, Resource)]
struct GateSoft {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

fn params(title: &str) -> BTreeMap<String, String> {
    [("title".to_string(), title.to_string())].into()
}

fn busy(what: &str, outcome: Result<()>) {
    match outcome {
        Err(Error::ServiceUnavailable(_)) => {}
        other => panic!("{what} did not wait for the write gate: {other:?}"),
    }
}

async fn file_repo(name: &str) -> (Repo, std::path::PathBuf) {
    let dir = onrush_test::unique_temp_dir(name);
    std::fs::create_dir_all(&dir).unwrap();
    let repo = Repo::builder()
        .register::<GateNote>()
        .register::<GateSoft>()
        .write_wait(Duration::from_millis(150))
        .connect(&format!("sqlite:{}", dir.join("app.sqlite").display()))
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    (repo, dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_autocommit_write_queues_on_the_write_gate() {
    let (repo, dir) = file_repo("orm-write-gate").await;
    let me = Actor::user(7);
    let note = repo
        .as_actor(me)
        .create::<GateNote>(&params("a"))
        .await
        .unwrap();
    let soft = repo.create::<GateSoft>(&params("s")).await.unwrap();
    repo.destroy::<GateSoft>(soft.id).await.unwrap();

    let permit = repo.write_permit().await.unwrap();
    // The repo verbs.
    busy(
        "create",
        repo.create::<GateSoft>(&params("x")).await.map(drop),
    );
    busy(
        "create_with",
        repo.create_with(Changeset::<GateSoft>::new().put(GateSoft::TITLE, "y"))
            .await
            .map(drop),
    );
    busy(
        "update",
        repo.update::<GateNote>(note.id, &params("b"))
            .await
            .map(drop),
    );
    busy(
        "update_with",
        repo.update_with::<GateNote>(note.id, Changeset::new().put(GateNote::TITLE, "c"))
            .await
            .map(drop),
    );
    busy("restore", repo.restore::<GateSoft>(soft.id).await.map(drop));
    busy("purge", repo.purge::<GateSoft>(soft.id).await.map(drop));
    busy("destroy", repo.destroy::<GateNote>(note.id).await.map(drop));
    // The scoped verbs.
    let scoped = repo.as_actor(me);
    busy(
        "as_actor create",
        scoped.create::<GateNote>(&params("d")).await.map(drop),
    );
    busy(
        "as_actor update",
        scoped
            .update::<GateNote>(note.id, &params("e"))
            .await
            .map(drop),
    );
    busy(
        "as_actor destroy",
        scoped.destroy::<GateNote>(note.id).await.map(drop),
    );
    // The bulk writes.
    busy(
        "update_all",
        repo.query::<GateNote>()
            .update_all(Changeset::new().put(GateNote::TITLE, "f"))
            .await
            .map(drop),
    );
    busy(
        "destroy_all (soft)",
        repo.query::<GateSoft>().destroy_all().await.map(drop),
    );
    busy(
        "destroy_all",
        repo.query::<GateNote>().destroy_all().await.map(drop),
    );
    busy(
        "purge_all",
        repo.query::<GateNote>().purge_all().await.map(drop),
    );
    busy(
        "delete_unless_last",
        repo.query::<GateNote>()
            .filter(GateNote::ID.eq(note.id))
            .delete_unless_last(SiblingGuard::Require, "group")
            .await
            .map(drop),
    );
    // Reads are not gated.
    assert_eq!(repo.list::<GateNote>().await.unwrap().len(), 1);
    assert_eq!(repo.as_actor(me).count::<GateNote>().await.unwrap(), 1);
    drop(permit);

    let after = repo
        .update::<GateNote>(note.id, &params("g"))
        .await
        .unwrap();
    assert_eq!(after.title, "g");
    let _ = std::fs::remove_dir_all(dir);
}

/// `sync_schema` creates its tables behind the gate too: the tables of the models, and the
/// tables of the extensions (`FrameworkTable`). Each case leaves only one kind missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_schema_queues_on_the_write_gate() {
    let dir = onrush_test::unique_temp_dir("orm-write-gate-ddl");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("app.sqlite").display());
    // The tables of the extensions first, with no model.
    let bare = Repo::builder().connect(&url).await.unwrap();
    bare.sync_schema().await.unwrap();
    let framework = table_names(&bare).await;
    assert!(
        !framework.is_empty(),
        "this test needs an extension table in the binary"
    );
    let repo = Repo::builder()
        .register::<GateNote>()
        .write_wait(Duration::from_millis(150))
        .connect(&url)
        .await
        .unwrap();
    // Only the model table is missing.
    let permit = repo.write_permit().await.unwrap();
    busy("sync_schema (model tables)", repo.sync_schema().await);
    drop(permit);
    repo.sync_schema().await.unwrap();
    // Only an extension table is missing.
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(format!("DROP TABLE {}", framework[0]))
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);
    let permit = repo.write_permit().await.unwrap();
    busy("sync_schema (extension tables)", repo.sync_schema().await);
    drop(permit);
    repo.sync_schema().await.unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

async fn table_names(repo: &Repo) -> Vec<String> {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::query(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
         ORDER BY name",
    )
    .column_types([toasty::stmt::Type::String])
    .exec(&mut conn)
    .await
    .unwrap()
    .into_iter()
    .filter_map(|row| match row {
        toasty::stmt::Value::Record(r) => r.into_iter().next(),
        other => Some(other),
    })
    .filter_map(|v| match v {
        toasty::stmt::Value::String(s) => Some(s),
        _ => None,
    })
    .collect()
}

/// `sqlite::memory:` has one connection, so its permit is empty: a held permit does not
/// make a write wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_in_memory_database_has_no_autocommit_gate() {
    let repo = Repo::builder()
        .register::<GateSoft>()
        .write_wait(Duration::from_millis(150))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let permit = repo.write_permit().await.unwrap();
    repo.create::<GateSoft>(&params("m")).await.unwrap();
    drop(permit);
}
