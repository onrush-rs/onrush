//! The clock of the app: a test back-dates a write and runs a report over "yesterday".
//!
//! The report test runs on SQLite, and on PostgreSQL when `TEST_DATABASE_URL` is a
//! `postgres://` URL (build with `--features postgres`).

use axum::Router;
use onrush_core::{Clock, Config};
use onrush_orm::prelude::*;
use onrush_pubsub::PubSub;
use onrush_test::TestClient;
use onrush_web::AppState;

#[derive(Clone, toasty::Model, Resource)]
#[table = "clock_sales"]
#[rush(audited)]
struct Sale {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    total: i64,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

async fn app_with(config: &Config) -> (TestClient, AppState) {
    let repo = Repo::builder()
        .register::<Sale>()
        .audit_trail()
        .connect(&config.database_url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(config, repo, PubSub::new());
    (TestClient::new(Router::new(), state.clone()), state)
}

async fn sell(state: &AppState, total: i64) -> Sale {
    state
        .repo()
        .create_with::<Sale>(Changeset::new().put(Sale::TOTAL, total))
        .await
        .unwrap()
}

/// 2020-03-09 12:00 in Warsaw (CET). Far from the system date, so a report that reads the
/// system clock instead of the clock of the app finds another day.
const MAR_9_NOON_WARSAW: i64 = 1_583_751_600;

async fn yesterdays_report(config: Config) {
    let config = config.with_time_zone("Europe/Warsaw").unwrap();
    let (client, state) = app_with(&config).await;

    client.set_time(MAR_9_NOON_WARSAW);
    let old = sell(&state, 10).await;
    client.advance(86_400); // 2020-03-10 12:00: "today"
    let today = sell(&state, 5).await;
    client.advance(86_400 * 5);

    assert_eq!(old.created_at, MAR_9_NOON_WARSAW);
    assert_eq!(old.updated_at, MAR_9_NOON_WARSAW);
    assert_eq!(today.created_at, MAR_9_NOON_WARSAW + 86_400);

    // Move the clock to the day after the second sale: yesterday is the day of `today`.
    client.set_time(MAR_9_NOON_WARSAW + 2 * 86_400);
    assert_eq!(state.today().date(), "2020-03-11");
    let yesterday = state.today().previous().unwrap().range();
    assert_eq!(state.today().previous().unwrap().date(), "2020-03-10");
    let rows = state
        .repo()
        .query::<Sale>()
        .filter(Sale::CREATED_AT.ge(yesterday.start))
        .filter(Sale::CREATED_AT.lt(yesterday.end))
        .all()
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].total, 5);
    let total = state
        .repo()
        .query::<Sale>()
        .filter(Sale::CREATED_AT.ge(yesterday.start))
        .filter(Sale::CREATED_AT.lt(yesterday.end))
        .sum(Sale::TOTAL)
        .await
        .unwrap();
    assert_eq!(total, Some(5));

    // An update stamps `updated_at` by the clock, a soft delete its marker.
    let updated = state
        .repo()
        .update_with::<Sale>(old.id, Changeset::new().put(Sale::TOTAL, 11))
        .await
        .unwrap();
    assert_eq!(updated.updated_at, MAR_9_NOON_WARSAW + 2 * 86_400);
    assert_eq!(updated.created_at, MAR_9_NOON_WARSAW);
    assert!(state.repo().destroy::<Sale>(old.id).await.unwrap());
    let trashed = state
        .repo()
        .query::<Sale>()
        .with_trashed()
        .filter(Sale::ID.eq(old.id))
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(trashed.deleted_at, Some(MAR_9_NOON_WARSAW + 2 * 86_400));

    // The audit rows carry the clock too.
    let log = state.repo().audit_log::<Sale>(old.id).await.unwrap();
    assert!(
        log.iter()
            .any(|e| e.operation == "create" && e.at == MAR_9_NOON_WARSAW)
    );
    assert!(
        log.iter()
            .any(|e| e.operation == "update" && e.at == MAR_9_NOON_WARSAW + 2 * 86_400)
    );

    // A bulk write stamps by the clock too.
    client.set_time(MAR_9_NOON_WARSAW + 3 * 86_400);
    state
        .repo()
        .query::<Sale>()
        .filter(Sale::ID.eq(today.id))
        .update_all(Changeset::new().put(Sale::TOTAL, 6))
        .await
        .unwrap();
    let bulk = state.repo().fetch::<Sale>(today.id).await.unwrap().unwrap();
    assert_eq!(bulk.updated_at, MAR_9_NOON_WARSAW + 3 * 86_400);
    state
        .repo()
        .query::<Sale>()
        .filter(Sale::ID.eq(today.id))
        .destroy_all()
        .await
        .unwrap();
    let gone = state
        .repo()
        .query::<Sale>()
        .with_trashed()
        .filter(Sale::ID.eq(today.id))
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gone.deleted_at, Some(MAR_9_NOON_WARSAW + 3 * 86_400));
}

#[tokio::test]
async fn a_report_over_yesterday_runs_on_the_test_clock_sqlite() {
    yesterdays_report(Config::for_test()).await;
}

#[tokio::test]
async fn a_report_over_yesterday_runs_on_the_test_clock_postgres() {
    let raw = std::env::var("TEST_DATABASE_URL").unwrap_or_default();
    if !raw.starts_with("postgres") {
        return;
    }
    yesterdays_report(onrush_test::postgres_test_config().await).await;
}

#[tokio::test]
async fn the_test_clients_state_is_the_state_of_the_app() {
    let (client, state) = app_with(&Config::for_test()).await;
    assert!(
        std::ptr::eq(client.state().repo(), state.repo()),
        "client.state() is the AppState that the client wraps"
    );
    client.set_time(1_000_000);
    assert_eq!(state.clock().now_secs(), 1_000_000);
    assert_eq!(client.clock().now_secs(), 1_000_000);
    assert_eq!(state.repo().clock().now_secs(), 1_000_000);
}

#[test]
fn a_production_config_refuses_a_clock_that_tests_can_set() {
    let mut config = Config::for_test();
    config.environment = onrush_core::Environment::Production;
    config.secret_key_base = "aZ3k9QpLm2Xv8Rt5Wy7Uc1Bn4Hd6Jf0Sg".repeat(2);
    config.local_dev_run = false;
    config.database_url = "sqlite:prod.db".into();
    let err = config.validate().unwrap_err().to_string();
    assert!(err.contains("system clock"), "{err}");
    let ok = config.with_clock(Clock::system());
    ok.validate().unwrap();
}

#[test]
#[should_panic(expected = "system clock")]
fn a_config_that_uses_the_system_clock_cannot_be_set() {
    let config = Config::for_test().with_clock(Clock::system());
    config.clock().set(5);
}
