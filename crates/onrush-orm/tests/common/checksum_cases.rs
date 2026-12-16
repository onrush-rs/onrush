//! R9-1: the ledger records a checksum for each applied file. An edited applied file shows as
//! `modified` in `status` and `migrate` refuses it. An old ledger (no `checksum` column) is
//! upgraded in place. Shared by `migrations.rs` (SQLite file) and the PostgreSQL lane.

#![allow(dead_code)]

use std::path::Path;

use onrush_orm::{Repo, migrations, toasty};

const FIRST: &str = "20270201000001_create_ck_items";
const SECOND: &str = "20270201000002_add_ck_note";
const THIRD: &str = "20270201000003_add_ck_more";

fn write(dir: &Path, version: &str, text: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{version}.sql")), text).unwrap();
}

const FIRST_TEXT: &str = "CREATE TABLE ck_items (id INTEGER NOT NULL);\n";
const SECOND_TEXT: &str = "CREATE TABLE ck_notes (id INTEGER NOT NULL);\n";

async fn exec(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap();
}

async fn ledger_columns(repo: &Repo, url: &str) -> Vec<String> {
    let sql = if url.starts_with("sqlite") {
        "SELECT name FROM pragma_table_info('schema_migrations')"
    } else {
        "SELECT column_name::text FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = 'schema_migrations'"
    };
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::query(sql.to_string())
        .column_types([toasty::stmt::Type::String])
        .exec(&mut conn)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|row| match row {
            toasty::stmt::Value::Record(r) => match r.into_iter().next() {
                Some(toasty::stmt::Value::String(s)) => Some(s),
                _ => None,
            },
            toasty::stmt::Value::String(s) => Some(s),
            _ => None,
        })
        .collect()
}

fn modified(rows: &[migrations::MigrationStatus]) -> Vec<&str> {
    rows.iter()
        .filter(|r| r.modified)
        .map(|r| r.version.as_str())
        .collect()
}

/// A file that changes after it was applied: `status` flags it, `migrate` refuses and applies
/// nothing, a revert (or a CRLF checkout) passes, and `rehash` accepts a deliberate edit.
pub async fn edited_applied_file(url: &str, dir: &Path) {
    write(dir, FIRST, FIRST_TEXT);
    write(dir, SECOND, SECOND_TEXT);
    let repo = Repo::builder().connect(url).await.unwrap();
    let report = migrations::migrate(&repo, dir).await.unwrap();
    assert_eq!(report.applied.len(), 2);
    assert!(report.checksums_recorded.is_empty());
    assert!(modified(&migrations::status(&repo, dir).await.unwrap()).is_empty());

    // The same text with Windows line endings is the same file.
    write(dir, FIRST, &FIRST_TEXT.replace('\n', "\r\n"));
    assert!(modified(&migrations::status(&repo, dir).await.unwrap()).is_empty());
    migrations::migrate(&repo, dir)
        .await
        .expect("line endings do not count");

    // An edit, and a new pending file behind it.
    write(dir, FIRST, &format!("{FIRST_TEXT}-- an edit\n"));
    write(dir, THIRD, "CREATE TABLE ck_more (id INTEGER NOT NULL);\n");
    let rows = migrations::status(&repo, dir).await.unwrap();
    assert_eq!(modified(&rows), vec![FIRST]);
    let third = rows.iter().find(|r| r.version == THIRD).unwrap();
    assert!(!third.applied && !third.modified);

    let err = migrations::migrate(&repo, dir).await.unwrap_err();
    let text = migrations::cli_message(&err);
    assert!(text.contains(FIRST), "names the file: {text}");
    assert!(!text.contains(SECOND), "names only the edited file: {text}");
    assert!(text.contains("rush db rehash"), "names the way out: {text}");
    assert!(text.contains("Revert"), "names the revert: {text}");
    assert!(!text.starts_with("internal error"), "a refusal: {text}");
    let rows = migrations::status(&repo, dir).await.unwrap();
    assert!(
        !rows.iter().find(|r| r.version == THIRD).unwrap().applied,
        "a refused run applies nothing"
    );

    // Revert: the run applies the third file.
    write(dir, FIRST, FIRST_TEXT);
    let report = migrations::migrate(&repo, dir).await.unwrap();
    assert_eq!(report.applied, vec![THIRD.to_string()]);

    // A deliberate edit, recorded with `rehash`.
    write(dir, SECOND, &format!("{SECOND_TEXT}-- reworded\n"));
    assert_eq!(
        modified(&migrations::status(&repo, dir).await.unwrap()),
        vec![SECOND]
    );
    assert!(migrations::migrate(&repo, dir).await.is_err());
    // The timestamp alone names the file, as the full version does.
    let stamp = SECOND.split('_').next().unwrap();
    migrations::rehash(&repo, dir, stamp).await.unwrap();
    assert!(modified(&migrations::status(&repo, dir).await.unwrap()).is_empty());
    let report = migrations::migrate(&repo, dir).await.unwrap();
    assert!(
        report.checksums_recorded.is_empty(),
        "rehash recorded the checksum itself"
    );

    // `rehash` needs an applied version.
    write(dir, "20270201000009_pending", "SELECT 1;\n");
    let err = migrations::rehash(&repo, dir, "20270201000009_pending")
        .await
        .unwrap_err();
    assert!(migrations::cli_message(&err).contains("not recorded as applied"));
    let err = migrations::rehash(&repo, dir, "20270201000010_nope")
        .await
        .unwrap_err();
    assert!(migrations::cli_message(&err).contains("no migration"));
}

/// `mark_applied` records the checksum too: an edit after it is caught.
pub async fn mark_applied_records_checksum(url: &str, dir: &Path) {
    write(dir, FIRST, FIRST_TEXT);
    let repo = Repo::builder().connect(url).await.unwrap();
    exec(&repo, "CREATE TABLE ck_items (id INTEGER NOT NULL)").await;
    // The timestamp prefix names the file, and the ledger records the full version.
    let stamp = FIRST.split('_').next().unwrap();
    migrations::mark_applied(&repo, dir, stamp).await.unwrap();
    let rows = migrations::status(&repo, dir).await.unwrap();
    assert!(
        rows.iter().any(|r| r.version == FIRST && r.applied),
        "{rows:?}"
    );
    assert!(modified(&rows).is_empty());
    write(dir, FIRST, &format!("{FIRST_TEXT}-- an edit\n"));
    assert_eq!(
        modified(&migrations::status(&repo, dir).await.unwrap()),
        vec![FIRST]
    );
    assert!(migrations::migrate(&repo, dir).await.is_err());
}

/// A ledger of 0.36 has no `checksum` column. `status` reads it, `migrate` adds the column and
/// records the checksum of each file as it is now, and later edits are caught.
pub async fn upgrades_a_036_ledger(url: &str, dir: &Path) {
    write(dir, FIRST, FIRST_TEXT);
    write(dir, SECOND, SECOND_TEXT);
    let repo = Repo::builder().connect(url).await.unwrap();
    exec(
        &repo,
        "CREATE TABLE schema_migrations (version TEXT PRIMARY KEY, applied_at TEXT NOT NULL)",
    )
    .await;
    exec(&repo, "CREATE TABLE ck_items (id INTEGER NOT NULL)").await;
    exec(&repo, "CREATE TABLE ck_notes (id INTEGER NOT NULL)").await;
    for version in [FIRST, SECOND] {
        exec(
            &repo,
            &format!(
                "INSERT INTO schema_migrations (version, applied_at) \
                 VALUES ('{version}', '2026-12-01T00:00:00Z')"
            ),
        )
        .await;
    }
    assert!(
        !ledger_columns(&repo, url)
            .await
            .contains(&"checksum".to_string())
    );

    // `status` is read-only and works on the old shape.
    let rows = migrations::status(&repo, dir).await.unwrap();
    assert!(rows.iter().all(|r| r.applied && !r.modified));
    assert!(
        !ledger_columns(&repo, url)
            .await
            .contains(&"checksum".to_string())
    );

    let report = migrations::migrate(&repo, dir).await.unwrap();
    assert!(report.applied.is_empty());
    assert_eq!(report.previously_applied, 2);
    assert_eq!(
        report.checksums_recorded,
        vec![FIRST.to_string(), SECOND.to_string()]
    );
    assert!(
        ledger_columns(&repo, url)
            .await
            .contains(&"checksum".to_string())
    );

    // The checksums are in now: nothing to fill, and an edit is caught.
    let again = migrations::migrate(&repo, dir).await.unwrap();
    assert!(again.checksums_recorded.is_empty());
    write(dir, SECOND, &format!("{SECOND_TEXT}-- edit\n"));
    assert_eq!(
        modified(&migrations::status(&repo, dir).await.unwrap()),
        vec![SECOND]
    );
    assert!(migrations::migrate(&repo, dir).await.is_err());
}
