//! U3: `startup()` on a uuid registry over a SQLite file that was never migrated stops with the
//! error that names `migrate_ids` and the SQLite migration guide, before the app serves anything.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;

#[derive(Clone, toasty::Model, Resource)]
#[table = "unm_web_posts"]
struct UPost {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[tokio::test]
async fn startup_on_an_unmigrated_file_names_the_migrator_and_the_guide() {
    let path = onrush_test::unique_temp_dir("web-unmigrated").with_extension("sqlite");
    let repo = Repo::builder()
        .register::<UPost>()
        .connect(&format!("sqlite:{}", path.display()))
        .await
        .expect("a uuid registry connects to any file");
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(
        "CREATE TABLE unm_web_posts (id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, \
         title TEXT NOT NULL)"
            .to_string(),
    )
    .exec(&mut conn)
    .await
    .unwrap();
    drop(conn);

    let err = Onrush::new(Config::for_test(), repo)
        .startup()
        .await
        .err()
        .expect("an unmigrated file must stop the boot")
        .to_string();
    assert!(err.contains("unm_web_posts.id"), "names the column: {err}");
    assert!(err.contains("migrate_ids"), "names the migrator: {err}");
    assert!(
        err.contains("Moving an existing SQLite app to uuid"),
        "names the guide: {err}"
    );
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}
