//! U3 follow-up: an INTEGER column that becomes a uuid inside a `toasty::Embed` struct is
//! refused, never copied verbatim into the BLOB column. Own file: the models are registered
//! explicitly, not through the shared inventory.

use onrush_orm::migrate_ids::{self, Options};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, toasty};
use rusqlite::Connection;

#[derive(Clone, toasty::Model)]
struct Owner {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

#[derive(Clone, toasty::Embed)]
struct Link {
    owner_ref: Uuid,
    note: String,
}

#[derive(Clone, toasty::Model)]
struct Card {
    #[key]
    #[auto]
    id: Uuid,
    link: Link,
}

fn builder() -> onrush_orm::RepoBuilder {
    Repo::builder().register::<Owner>().register::<Card>()
}

#[tokio::test]
async fn an_embedded_integer_to_uuid_column_is_refused() {
    let dir = onrush_test::ScratchDir::create("migrate-ids-embed").unwrap();
    let old = dir.join("old.db");
    let new = dir.join("new.db");
    let conn = Connection::open(&old).unwrap();
    conn.execute_batch(
        "CREATE TABLE owners (id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL);
         CREATE TABLE cards (id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
             link_owner_ref BIGINT NOT NULL, link_note TEXT NOT NULL);
         INSERT INTO owners VALUES (1, 'a');
         INSERT INTO cards VALUES (1, 1, 'n');",
    )
    .unwrap();
    drop(conn);

    let options = || {
        Options::new().seed(
            [7u8; 32],
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
        )
    };
    let msg = migrate_ids::check(builder(), &old, &new, options())
        .await
        .expect_err("check must refuse")
        .to_string();
    assert!(msg.contains("cards.link_owner_ref"), "{msg}");
    let msg = migrate_ids::to_uuid(builder(), &old, &new, options())
        .await
        .expect_err("to_uuid must refuse")
        .to_string();
    assert!(msg.contains("cards.link_owner_ref"), "{msg}");
    assert!(!new.exists(), "refused, yet new.db exists");
}
