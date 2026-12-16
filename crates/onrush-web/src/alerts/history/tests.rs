use super::*;
use std::path::Path;

fn rules(path: &Path) -> Alerts {
    Alerts::new("store")
        .anomaly(Metric::Gauge("backlog"), Boundary::Above, 5, 5.0)
        .above(Metric::Gauge("orders"), 100.0)
        .interval(Duration::from_secs(1))
        .consecutive(2)
        .persist(path, Duration::from_secs(600))
}

async fn tick(rules: &Alerts, at: u64, value: Option<f64>) -> Vec<Alert> {
    if let Some(value) = value {
        rules.status.record("backlog", value).unwrap();
    }
    let events = rules.sample(at, None, None);
    rules
        .status
        .save_history(rules.status.snapshot(), events.clone())
        .await;
    events
}

#[tokio::test]
async fn restart_keeps_incident_and_baseline_without_replaying_alerts() -> Result<()> {
    let dir = onrush_test::ScratchDir::create("metric-history").unwrap();
    let path = dir.path().join("alerts.sqlite");
    let start = now() - 100;
    let mut monitor = rules(&path);
    monitor.open_history(start).await?;
    for i in 1..=5 {
        tick(&monitor, start + i, Some(10.0)).await;
    }
    tick(&monitor, start + 6, Some(50.0)).await;
    let event = tick(&monitor, start + 7, Some(55.0)).await.remove(0);
    tick(&monitor, start + 8, None).await;
    tick(&monitor, start + 9, Some(11.0)).await;
    drop(monitor);

    let mut monitor = rules(&path);
    monitor.open_history(start + 12).await?;
    let status = &monitor.status;
    let saved = status.snapshot();
    assert_eq!(saved.persistence.unwrap().last_saved_at, Some(start + 9));
    assert_eq!(saved.recent[0].id, event.id);
    let r = &saved.readings[0];
    assert_eq!(r.active_since, Some(start + 7));
    assert_eq!(r.value, None);
    assert_eq!(r.history.back(), Some(&None));
    assert_eq!(r.threshold, 15.0);
    assert_eq!(r.baseline.as_ref().unwrap().median, Some(10.0));
    // A pre-restart recovery streak cannot combine with a new one.
    assert!(tick(&monitor, start + 13, Some(10.0)).await.is_empty());
    assert!(tick(&monitor, start + 14, Some(99.0)).await.is_empty());
    assert!(tick(&monitor, start + 15, Some(10.0)).await.is_empty());
    let recovery = tick(&monitor, start + 16, Some(10.0)).await.remove(0);
    assert!(!recovery.firing);
    assert_eq!(recovery.started_at, event.started_at);
    let points = status.history("backlog", start + 7, 100).await?;
    assert_eq!(points.len(), 7);
    assert_eq!(points[0].event_id, Some(event.id.to_string()));
    assert_eq!(points[1].value, None);
    assert_eq!(points[6].active_since, None);
    assert_eq!(status.history("backlog", 0, 2).await?[0].at, start + 15);
    assert!(status.history("unknown", 0, 10).await.is_err());
    assert!(status.history("backlog", 0, 1001).await.is_err());
    drop(monitor);

    // A change to the rule resets its state but keeps the original series.
    let mut changed = rules(&path).consecutive(3);
    changed.open_history(start + 20).await?;
    assert!(changed.status.snapshot().recent.is_empty());
    assert!(changed.status.snapshot().readings[0].threshold.is_nan());
    assert_eq!(changed.status.history("backlog", 0, 100).await?.len(), 13);
    Ok(())
}

#[tokio::test]
async fn retention_expires_old_samples_and_an_active_limit_survives_without_training_data()
-> Result<()> {
    let dir = onrush_test::ScratchDir::create("metric-history").unwrap();
    let path = dir.path().join("history.db");
    let start = now() - 100;
    let mut monitor = rules(&path);
    monitor.open_history(start).await?;
    for i in 1..=5 {
        tick(&monitor, start + i, Some(10.0)).await;
    }
    for i in 6..=8 {
        tick(&monitor, start + i, Some(50.0)).await;
    }
    drop(monitor);
    let mut restored = rules(&path).persist(&path, Duration::from_secs(3));
    restored.open_history(start + 10).await?;
    assert_eq!(
        restored.status.snapshot().readings[0].active_since,
        Some(start + 7)
    );
    assert!(tick(&restored, start + 11, Some(50.0)).await.is_empty());
    assert!(tick(&restored, start + 12, Some(10.0)).await.is_empty());
    assert!(!tick(&restored, start + 13, Some(10.0)).await[0].firing);
    drop(restored);
    let mut fresh = rules(&path);
    fresh.open_history(start + 15).await?;
    let points = fresh.status.history("backlog", 0, 100).await?;
    assert_eq!(points.len(), 3);
    assert_eq!(points[0].at, start + 11);
    assert_eq!(
        fresh.status.snapshot().readings[0]
            .baseline
            .as_ref()
            .unwrap()
            .remaining,
        5
    );
    Ok(())
}

#[tokio::test]
async fn refuses_a_second_writer_an_unrelated_database_and_a_different_service() -> Result<()> {
    let dir = onrush_test::ScratchDir::create("metric-history").unwrap();
    let path = dir.path().join("history.sqlite");
    let mut first = rules(&path);
    first.open_history(now()).await?;
    assert!(rules(&path).open_history(now()).await.is_err());
    drop(first);
    let mut other = Alerts::new("other")
        .above(Metric::CpuPercent, 90.0)
        .persist(&path, Duration::from_secs(60));
    assert!(other.open_history(now()).await.is_err());
    let app = dir.path().join("app.db");
    Connection::open(&app)
        .unwrap()
        .execute_batch("CREATE TABLE purchases(id INTEGER)")
        .unwrap();
    assert!(rules(&app).open_history(now()).await.is_err());
    assert!(
        rules(&path)
            .persist(&path, Duration::ZERO)
            .open_history(now())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn failed_transaction_rolls_back_all_metrics_and_does_not_stop_sampling() -> Result<()> {
    let dir = onrush_test::ScratchDir::create("metric-history").unwrap();
    let mut monitor = rules(&dir.path().join("history.db"));
    monitor.open_history(now() - 10).await?;
    let db = &monitor.status.store.get().unwrap().db;
    db.lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_orders BEFORE INSERT ON samples
       WHEN NEW.metric = 'orders' BEGIN SELECT RAISE(FAIL, 'test'); END",
        )
        .unwrap();
    tick(&monitor, now() - 5, Some(2.0)).await;
    assert!(monitor.status.history("backlog", 0, 10).await?.is_empty());
    assert_eq!(
        monitor
            .status
            .snapshot()
            .persistence
            .unwrap()
            .write_failures,
        1
    );
    db.lock()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_orders")
        .unwrap();
    tick(&monitor, now() - 3, Some(3.0)).await;
    assert_eq!(
        monitor.status.history("backlog", 0, 10).await?[0].value,
        Some(3.0)
    );
    Ok(())
}
