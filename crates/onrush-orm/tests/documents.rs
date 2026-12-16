use onrush_orm::{Json, prelude::*, resource};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Day {
    cents: i64,
}
#[resource(id=i64)]
#[rush(history=payload)]
struct Report {
    #[rush(private)]
    payload: Json<Day>,
    #[rush(readonly, read_if = can_read_summary)]
    summary: Json<Day>,
    #[rush(readonly)]
    extra: Option<Json<Day>>,
    #[rush(lock_version)]
    revision: i64,
}

fn can_read_summary(actor: &onrush_core::Actor) -> bool {
    actor.is(7_i64)
}

#[tokio::test]
async fn typed_documents() {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let data = Day { cents: 100 };
    let row = repo
        .create_with(
            Changeset::new()
                .put_json(Report::PAYLOAD, &data)
                .unwrap()
                .put_json(Report::SUMMARY, &data)
                .unwrap(),
        )
        .await
        .unwrap();
    let saved = repo.fetch_or_404::<Report>(row.id).await.unwrap();
    assert_eq!(saved.payload.0, data);
    let public = serde_json::to_value(&row).unwrap();
    assert!(public.get("payload").is_none());
    assert_eq!(public["summary"], r#"{"cents":100}"#);
    assert!(public["extra"].is_null());
    // A negative amount cannot match a row ID or the Unix timestamp in the log.
    let changed = Day { cents: -135 };
    let new = repo
        .update_with_version(
            row.id,
            row.revision,
            Changeset::new()
                .put_json(Report::PAYLOAD, &changed)
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(new.payload.0, changed);
    let rollback: onrush_orm::Result<()> = repo
        .transaction(async |tx| {
            tx.update_with_version(
                row.id,
                new.revision,
                Changeset::new().put_json(Report::PAYLOAD, &data)?,
            )
            .await?;
            Err(onrush_orm::Error::invalid("Cancel this edit."))
        })
        .await;
    assert!(matches!(rollback, Err(onrush_orm::Error::Validation(_))));
    assert_eq!(
        repo.fetch_or_404::<Report>(row.id).await.unwrap().payload.0,
        changed
    );
    let log = repo.audit_log::<Report>(row.id).await.unwrap();
    assert_eq!(log.len(), 2);
    for event in &log {
        let payload = event.change("payload").unwrap();
        assert!(payload.redacted);
        assert!(payload.before.is_none() && payload.after.is_none());
    }
    let private_amount = changed.cents.to_string();
    let json = serde_json::to_string(&log).unwrap();
    assert!(!json.contains(&private_amount));
    assert!(!format!("{log:?}").contains(&private_amount));
    let query = || repo.audit_entries().for_row::<Report>(row.id);
    assert!(
        query()
            .readable_by(onrush_core::Actor::System)
            .revisions(None, 1)
            .await
            .is_err()
    );
    let page = query().revisions(None, 1).await.unwrap();
    let rev = &page.entries[0];
    assert_eq!(rev.after.version, Some(new.revision));
    let before = rev.before.as_ref().unwrap();
    assert_eq!(before.version, Some(row.revision));
    let diff = onrush_orm::audit::document_diff(&before.document, &rev.after.document);
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].after.unwrap(), changed.cents);
    assert!(page.next.is_some());
    let first = query().revisions(page.next, 1).await.unwrap();
    assert!(first.next.is_none());
    assert!(first.entries[0].before.is_none());
    assert!(repo.audit_entries().revisions(None, 1).await.is_err());
    let cs = Changeset::new().put_json(Report::PAYLOAD, &data).unwrap();
    assert!(
        repo.query::<Report>()
            .update_all_skipping_hook(cs)
            .await
            .is_err()
    );
}

#[test]
fn diff_distinguishes_null_keys_and_indices() {
    use onrush_orm::audit::{PathPart::*, document_diff};
    let old = serde_json::json!({"0":[false,null]});
    let new = serde_json::json!({"0":[false]});
    let changes = document_diff(&old, &new);
    assert_eq!(changes[0].path, [Key("0".into()), Index(1)]);
    assert!(changes[0].before.unwrap().is_null());
    assert!(changes[0].after.is_none());
}

#[tokio::test]
async fn history_keeps_events_and_documents_together() {
    use onrush_core::Actor;
    use onrush_orm::audit::{AuditMetadata, with_metadata};
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let data = Day { cents: 100 };
    let meta = AuditMetadata {
        reason: Some("First entry".into()),
        ..Default::default()
    };
    let row = with_metadata(
        meta.clone(),
        repo.create_with(
            Changeset::new()
                .put_json(Report::PAYLOAD, &data)
                .unwrap()
                .put_json(Report::SUMMARY, &data)
                .unwrap(),
        ),
    )
    .await
    .unwrap();
    let query = || repo.audit_entries().for_row::<Report>(row.id);
    let viewer = Actor::user(9_i64);
    let trusted = query()
        .trusted_history(Actor::System, None, 1)
        .await
        .unwrap();
    assert_eq!(trusted.entries[0].event.metadata, Some(meta));
    assert!(repo.destroy::<Report>(row.id).await.unwrap());

    // Deletion has no snapshot, but still occupies a full page.
    let deleted = query().trusted_history(viewer, None, 1).await.unwrap();
    assert_eq!(deleted.entries[0].event.operation, "destroy");
    assert!(deleted.entries[0].revision.is_none());
    assert_eq!(deleted.next, Some(deleted.entries[0].event.id));
    let created = query()
        .trusted_history(viewer, deleted.next, 1)
        .await
        .unwrap();
    assert_eq!(created.entries.len(), 1);
    assert!(created.next.is_none());
    let item = &created.entries[0];
    assert_eq!(item.event.operation, "create");
    assert!(item.event.metadata.is_none());
    assert!(item.event.change("summary").unwrap().redacted);
    assert!(item.event.change("payload").unwrap().redacted);
    assert_eq!(item.revision.as_ref().unwrap().after.document["cents"], 100);
    let ordinary = query()
        .readable_by(viewer)
        .newest_first()
        .page(deleted.next, 1)
        .await
        .unwrap();
    assert_eq!(ordinary.entries[0], item.event);
    let filtered = query()
        .operation("create")
        .trusted_history(Actor::user(7_i64), None, 10)
        .await
        .unwrap();
    assert_eq!(filtered.entries.len(), 1);
    assert!(
        !filtered.entries[0]
            .event
            .change("summary")
            .unwrap()
            .redacted
    );

    for bad in [
        repo.audit_entries().resource::<Report>(),
        repo.audit_entries().row(row.id),
        query().readable_by(Actor::System),
        query().limit(2),
    ] {
        assert!(bad.trusted_history(viewer, None, 1).await.is_err());
    }
    for (cursor, size) in [(Some(0), 1), (None, 0), (None, 101)] {
        assert!(query().trusted_history(viewer, cursor, size).await.is_err());
    }
}
