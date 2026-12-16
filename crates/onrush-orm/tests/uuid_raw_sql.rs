//! K4: Uuid keys and foreign keys through the raw-SQL paths (aggregates, bulk writes,
//! `delete_unless_last`) on SQLite, in BLOB and text storage. The cases live in
//! `common/uuid_raw_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same
//! assertions.

#[path = "common/uuid_raw_cases.rs"]
mod cases;

use onrush_orm::Repo;

#[tokio::test]
async fn raw_sql_over_blob_stored_uuids() {
    let repo = Repo::builder()
        .register::<cases::RwPost>()
        .register::<cases::RwComment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.check_schema().await.unwrap();
    cases::exercise_default(&repo).await;
}

#[tokio::test]
async fn raw_sql_over_text_stored_uuids() {
    let repo = Repo::builder()
        .register::<cases::RwTxtPost>()
        .register::<cases::RwTxtComment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.check_schema().await.unwrap();
    cases::exercise_text(&repo).await;
}

/// toasty-driver-sqlite `expect`s valid text under a uuid hint and `todo!()`s a BLOB under
/// anything but `Bytes`; onrush decodes by storage and checks the bytes itself, so a bad
/// value in the column is an error, never a panic.
#[tokio::test]
async fn garbage_in_a_uuid_column_is_an_error_not_a_panic() {
    use onrush_orm::toasty;
    let repo = Repo::builder()
        .register::<cases::RwPost>()
        .register::<cases::RwComment>()
        .register::<cases::RwTxtPost>()
        .register::<cases::RwTxtComment>()
        // The test writes garbage into key columns on purpose.
        .foreign_keys(false)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    {
        let mut conn = repo.db().connection().await.unwrap();
        for sql in [
            "INSERT INTO rw_txt_comments (id, body, post_id) VALUES ('x', 'b', 'not a uuid')",
            "INSERT INTO rw_comments (id, body, post_id) VALUES (x'0102', 'b', x'0304')",
        ] {
            toasty::sql::statement(sql).exec(&mut conn).await.unwrap();
        }
    }
    let err = repo
        .query::<cases::RwTxtComment>()
        .group_count(cases::RwTxtComment::POST_ID)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("uuid"), "got: {err}");
    let err = repo
        .query::<cases::RwComment>()
        .group_count(cases::RwComment::POST_ID)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("uuid"), "got: {err}");
}

/// A cell whose storage class differs from its column's (a BLOB in a text uuid column, an
/// INTEGER in a BLOB one) used to hit a `todo!()` under a typed decode hint. Uuid reads on
/// SQLite are decoded by runtime class now: an error, never a panic.
#[tokio::test]
async fn mismatched_storage_class_is_an_error_not_a_panic() {
    use onrush_orm::{SiblingGuard, toasty};
    let repo = Repo::builder()
        .register::<cases::RwPost>()
        .register::<cases::RwComment>()
        .register::<cases::RwTxtPost>()
        .register::<cases::RwTxtComment>()
        // The test writes garbage into key columns on purpose.
        .foreign_keys(false)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    {
        let mut conn = repo.db().connection().await.unwrap();
        for sql in [
            // a 16-byte BLOB in a text uuid FK (what `id_value` binds)
            "INSERT INTO rw_txt_comments (id, body, post_id) VALUES ('a', 'b', x'00112233445566778899aabbccddeeff')",
            // INTEGER / REAL in BLOB uuid columns
            "INSERT INTO rw_comments (id, body, post_id) VALUES (x'00112233445566778899aabbccddeeff', 'b', 5)",
            "INSERT INTO rw_comments (id, body, post_id) VALUES (7, 'b', 1.5)",
        ] {
            toasty::sql::statement(sql).exec(&mut conn).await.unwrap();
        }
    }
    // The text FK holding a BLOB still decodes to its uuid (bytes are accepted).
    let groups = repo
        .query::<cases::RwTxtComment>()
        .group_count(cases::RwTxtComment::POST_ID)
        .await
        .unwrap();
    assert_eq!(groups.len(), 1);
    // INTEGER / REAL in BLOB uuid columns: Err, and the connection survives.
    let err = repo
        .query::<cases::RwComment>()
        .group_count(cases::RwComment::POST_ID)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("uuid"), "got: {err}");
    let err = repo
        .query::<cases::RwComment>()
        .group_count(cases::RwComment::ID)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("uuid"), "got: {err}");
    // delete_unless_last reads sibling + PK: the BLOB sibling in the text table decodes, the
    // garbage PK 'a' is an Err; the BLOB table's INTEGER cells are an Err too.
    let err = repo
        .query::<cases::RwTxtComment>()
        .filter(cases::RwTxtComment::BODY.eq("b"))
        .delete_unless_last(SiblingGuard::Require, "post_id")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("uuid"), "got: {err}");
    let r = repo
        .query::<cases::RwComment>()
        .filter(cases::RwComment::BODY.eq("b"))
        .delete_unless_last(SiblingGuard::Require, "post_id")
        .await;
    assert!(r.is_err());
    let again = repo
        .query::<cases::RwTxtComment>()
        .group_count(cases::RwTxtComment::POST_ID)
        .await
        .unwrap();
    assert_eq!(again.len(), 1);
}
