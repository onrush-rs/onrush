//! A bulk write over many rows must not pull every affected id into memory for its change
//! notice: a notice names at most `MAX_BULK_IDS` ids, so `RETURNING` runs only when a bounded
//! probe shows that the write stays under the cap. One test in its own binary, because it
//! reads the process's peak RSS (Linux only).

#![cfg(target_os = "linux")]

#[path = "common/change_cases.rs"]
mod cases;

use onrush_orm::{BulkOp, ChangeKind, Repo};
use onrush_test::ChangeLog;

fn status_kb(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    status
        .lines()
        .find(|l| l.starts_with(field))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse().ok())
        .unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn a_huge_purge_does_not_hold_every_id_in_memory() {
    const ROWS: u64 = 200_000;
    let dir = onrush_test::unique_temp_dir("orm-bulk-memory");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bulk.db");
    let repo = cases::register(Repo::builder())
        .connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let log = ChangeLog::attach_repo(&repo);
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(format!(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {ROWS}) \
         INSERT INTO cn_tags (id, label) SELECT randomblob(16), 'many' FROM c"
    ))
    .exec(&mut conn)
    .await
    .unwrap();
    drop(conn);

    // Reset the peak RSS, purge, and read how far the peak rose.
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    let before = status_kb("VmRSS:");
    let removed = repo
        .query::<cases::CnTag>()
        .filter(cases::CnTag::LABEL.eq("many"))
        .purge_all()
        .await
        .unwrap();
    let grew_kb = status_kb("VmHWM:").saturating_sub(before);
    assert_eq!(removed, ROWS);
    // `RETURNING` all 200,000 ids costs about 40 MB here; the bounded probe costs nothing.
    assert!(
        grew_kb < 16 * 1024,
        "a purge of {ROWS} rows grew the peak RSS by {grew_kb} kB"
    );
    let notice = log.notices().pop().unwrap();
    assert_eq!(notice.kind, ChangeKind::Bulk(BulkOp::Purge));
    assert_eq!(notice.count, ROWS, "the coarse notice keeps the true count");
    let _ = std::fs::remove_dir_all(&dir);
}
