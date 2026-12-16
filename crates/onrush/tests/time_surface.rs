//! R7-14: every place that runs app code reads the time the same way: `now()` (`i64`),
//! `clock()` (`Clock`), `time_zone()` (`TimeZone`) and `today()` (`LocalDay`), all by value.
//! The `shape_*` functions fail to compile when an edge drifts back to a reference or a
//! different type. The test then reads one moved clock through each edge that a test can build.

use onrush::core::time::{LocalDay, TimeZone};
use onrush::core::{Clock, Config};
use onrush::orm::{ActionContext, Repo, TxRepo};
use onrush::web::{AppState, Conn};

macro_rules! shape {
    ($name:ident, $ty:ty) => {
        #[allow(dead_code)]
        fn $name(x: &$ty) {
            let _: i64 = x.now();
            let _: Clock = x.clock();
            let _: TimeZone = x.time_zone();
            let _: LocalDay = x.today();
        }
    };
}

shape!(shape_state, AppState);
shape!(shape_conn, Conn);
shape!(shape_live, onrush::live::Socket);
#[cfg(feature = "mcp")]
shape!(shape_mcp, onrush::mcp::McpCtx);
#[cfg(feature = "jobs")]
shape!(shape_job, onrush::jobs::JobContext);

// An action context has a lifetime, so it is checked by hand. A repo and a transaction have
// `now()`, `clock()` and `time_zone()`, but no `today()`.
#[allow(dead_code)]
fn shape_action(x: &ActionContext<'_, '_>) {
    let _: i64 = x.now();
    let _: Clock = x.clock();
    let _: TimeZone = x.time_zone();
    let _: LocalDay = x.today();
}

#[allow(dead_code)]
fn shape_repo(x: &Repo) {
    let _: i64 = x.now();
    let _: Clock = x.clock();
    let _: TimeZone = x.time_zone();
}

#[allow(dead_code)]
fn shape_tx(x: &TxRepo<'_>) {
    let _: i64 = x.now();
    let _: Clock = x.clock();
    let _: TimeZone = x.time_zone();
}

#[tokio::test]
async fn one_clock_and_one_zone_through_the_state_and_the_repo() {
    let config = Config::for_test().with_time_zone("Europe/Warsaw").unwrap();
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let state = AppState::new(&config, repo, onrush::pubsub::PubSub::new());
    state.clock().set(1_900_000_000);
    assert_eq!(state.now(), 1_900_000_000);
    assert_eq!(state.repo().now(), 1_900_000_000);
    assert_eq!(state.time_zone().name(), "Europe/Warsaw");
    assert_eq!(state.repo().time_zone().name(), "Europe/Warsaw");
    assert_eq!(
        state.today().range().start,
        state.time_zone().today_by(&state.clock()).start()
    );
    state.clock().advance(60);
    assert_eq!(state.now(), 1_900_000_060);
}
