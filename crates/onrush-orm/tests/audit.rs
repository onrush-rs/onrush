//! The audit trail (ADR 0033) on SQLite. The cases live in `common/audit_cases.rs`;
//! `postgres.rs` runs them on PostgreSQL.

#[path = "common/audit_cases.rs"]
mod cases;

use onrush_orm::{Changeset, Repo};

macro_rules! sqlite_case {
    ($($name:ident),* $(,)?) => {$(
        #[tokio::test]
        async fn $name() {
            let repo = cases::sqlite_repo().await;
            cases::$name(&repo).await;
        }
    )*};
}

sqlite_case!(
    case_every_write_leaves_a_row,
    case_a_refused_write_leaves_no_row,
    case_a_private_field_is_recorded_without_its_values,
    case_a_rolled_back_transaction_leaves_no_row,
    case_actions_leave_rows,
    case_bulk_writes_leave_a_row_for_each_row,
    case_a_big_bulk_write_leaves_a_summary,
    case_a_cascade_leaves_rows,
    case_an_impersonated_write_names_the_operator,
    case_the_trail_can_be_queried,
    case_the_actor_kinds_are_told_apart,
    case_a_failing_audit_row_undoes_the_write,
    case_trusted_as_names_the_actor,
    case_writes_under_a_parent_name_the_actor,
    case_nested_workspace_history,
    case_workspace_reads_and_metadata,
    case_a_cascade_that_detaches_leaves_rows,
    case_the_skipping_hook_paths_leave_rows,
    case_a_scoped_query_in_a_trusted_transaction_names_its_actor,
    case_a_scoped_create_names_its_actor,
    case_delete_unless_last_leaves_a_row,
    case_a_null_value_reads_back_as_null,
);

/// A Repo that registers an audited model by hand, with no audit table, refuses the write with a
/// message that names the fix. `audit_trail()` is the fix.
#[tokio::test]
async fn an_audited_model_without_the_audit_table_is_refused() {
    let repo = Repo::builder()
        .register::<cases::AuBoard>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let refused = repo
        .create_with::<cases::AuBoard>(Changeset::new().put(cases::AuBoard::TITLE, "B"))
        .await
        .unwrap_err();
    let text = format!("{refused:?}");
    assert!(
        text.contains("audit_trail") && text.contains("register_all"),
        "{text}"
    );
    // Reading the trail says the same.
    assert!(repo.audit_entries().all().await.is_err());
}

/// The table is created by `sync_schema` next to the model tables, and is absent when no model is
/// audited.
#[tokio::test]
async fn the_audit_table_exists_only_for_an_audited_app() {
    let repo = cases::sqlite_repo().await;
    assert_eq!(
        repo.audit_entries().all().await.unwrap().len(),
        0,
        "an empty trail reads as empty"
    );
}

/// `rush db diff` plans the audit table for an app that adopts the flag, and `rush db baseline`
/// includes it (a file database: the migrations keep a ledger).
#[tokio::test]
async fn migrations_plan_the_audit_table() {
    let dir = onrush_test::unique_temp_dir("audit-migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let repo = cases::register(Repo::builder())
        .connect(&format!("sqlite:{}", db.display()))
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let migrations = dir.join("migrations");
    std::fs::create_dir_all(&migrations).unwrap();
    cases::case_migrations_plan_the_audit_table(&repo, &migrations).await;
    drop(repo);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A repo with change notices off still writes the trail: on a single-row write, a bulk write,
/// a coarse bulk write and a cascade.
#[tokio::test]
async fn the_trail_does_not_turn_off_with_the_notices() {
    let repo = cases::register(Repo::builder())
        .change_notices(false)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let board = repo
        .create_with::<cases::AuBoard>(Changeset::new().put(cases::AuBoard::TITLE, "B"))
        .await
        .unwrap();
    let card = repo
        .create_with::<cases::AuCard>(
            Changeset::new()
                .put(cases::AuCard::TEXT, "c")
                .put(cases::AuCard::BOARD_ID, board.id),
        )
        .await
        .unwrap();
    repo.query::<cases::AuBoard>()
        .update_all(Changeset::new().put(cases::AuBoard::TITLE, "B2"))
        .await
        .unwrap();
    repo.query::<cases::AuBoard>()
        .coarse_notice()
        .update_all(Changeset::new().put(cases::AuBoard::TITLE, "B3"))
        .await
        .unwrap();
    assert!(repo.destroy::<cases::AuBoard>(board.id).await.unwrap());
    let ops = |log: Vec<onrush_orm::audit::AuditEntry>| -> Vec<String> {
        log.into_iter().map(|e| e.operation).collect()
    };
    assert_eq!(
        ops(repo.audit_log::<cases::AuBoard>(board.id).await.unwrap()),
        ["create", "update", "update", "destroy"]
    );
    assert_eq!(
        ops(repo.audit_log::<cases::AuCard>(card.id).await.unwrap()),
        ["create", "cascade_destroy"]
    );
}

#[tokio::test]
async fn upgrading_a_legacy_audit_table_preserves_history_without_guessing_a_workspace() {
    use onrush_orm::{migrations, toasty};
    let dir = onrush_test::ScratchDir::create("audit-upgrade").unwrap();
    let repo = cases::register(Repo::builder())
        .connect(&format!("sqlite:{}", dir.join("app.db").display()))
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    {
        let mut conn = repo.db().connection().await.unwrap();
        for sql in [
            "DROP TABLE onrush_audit",
            "CREATE TABLE onrush_audit (id INTEGER PRIMARY KEY AUTOINCREMENT, resource TEXT NOT NULL, row_id TEXT NOT NULL, operation TEXT NOT NULL, actor_kind TEXT NOT NULL, actor_id TEXT, impersonator_id TEXT, at INTEGER NOT NULL, rows INTEGER NOT NULL, changes TEXT NOT NULL)",
            "INSERT INTO onrush_audit (resource,row_id,operation,actor_kind,at,rows,changes) VALUES ('old','1','create','system',1,1,'[]')",
        ] {
            toasty::sql::statement(sql.to_owned())
                .exec(&mut conn)
                .await
                .unwrap();
        }
    }
    let plan = migrations::diff(&repo).await.unwrap();
    assert!(plan.to_sql().contains("workspace"), "{}", plan.to_sql());
    let path = dir.join("migrations");
    std::fs::create_dir(&path).unwrap();
    migrations::write_migration(&path, "audit_workspace", &plan).unwrap();
    migrations::migrate(&repo, &path).await.unwrap();
    repo.check_schema().await.unwrap();
    let log = repo.audit_entries().all().await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].resource, "old");
    assert_eq!(log[0].workspace, None);
}

#[tokio::test]
async fn nested_summaries_only_name_a_workspace_with_a_parent_scope() {
    use cases::{AuBatch, AuLine, AuOrder};
    let repo = cases::sqlite_repo().await;
    let actor = repo.as_actor(onrush_orm::Actor::user(9));
    let order = actor
        .create_with::<AuOrder>(Changeset::new().put(AuOrder::LABEL, "order"))
        .await
        .unwrap();
    let line = actor
        .under::<AuOrder>(order.id)
        .await
        .unwrap()
        .create_with::<AuLine>(Changeset::new().put(AuLine::QTY, 1_i64))
        .await
        .unwrap();
    repo.transaction(async |tx| {
        for _ in 0..1001 {
            tx.create_with::<AuBatch>(
                Changeset::new()
                    .put(AuBatch::LINE_ID, line.id)
                    .put(AuBatch::QTY, 1_i64),
            )
            .await?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let scope = actor.under::<AuLine>(line.id).await.unwrap();
    let n = scope
        .query::<AuBatch>()
        .unwrap()
        .update_all(Changeset::new().put(AuBatch::QTY, 2_i64))
        .await
        .unwrap();
    assert_eq!(n, 1001);
    repo.query::<AuBatch>()
        .update_all(Changeset::new().put(AuBatch::QTY, 3_i64))
        .await
        .unwrap();
    let log = repo
        .audit_entries()
        .resource::<AuBatch>()
        .operation("update")
        .all()
        .await
        .unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].row_id, "*");
    assert_eq!(log[0].workspace, Some(format!("au_orders/{}", order.id)));
    assert_eq!(log[1].workspace, None);
}

#[tokio::test]
async fn metadata_preview_and_write_share_utf8_byte_limits() {
    use onrush_orm::audit::{AuditMetadata, with_metadata};
    let mut meta = AuditMetadata {
        reason: Some("é".repeat(AuditMetadata::MAX_REASON_BYTES / 2)),
        employee_id: Some("x".repeat(AuditMetadata::MAX_ID_BYTES)),
        device_id: Some("y".repeat(AuditMetadata::MAX_ID_BYTES)),
    };
    meta.validate().unwrap();
    with_metadata(meta.clone(), async { Ok(()) }).await.unwrap();
    for field in 0..3 {
        let mut bad = meta.clone();
        let value = match field {
            0 => &mut bad.reason,
            1 => &mut bad.employee_id,
            _ => &mut bad.device_id,
        };
        value.as_mut().unwrap().push('!');
        assert!(bad.validate().is_err());
        assert!(
            with_metadata::<()>(bad, async { panic!("write ran") })
                .await
                .is_err()
        );
    }
    let reason = meta.reason.as_mut().unwrap();
    AuditMetadata::validate_reason(reason).unwrap();
    reason.push('!');
    assert!(AuditMetadata::validate_reason(reason).is_err());
}
