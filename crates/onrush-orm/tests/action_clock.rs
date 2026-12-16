//! An action context has the clock, the zone and the day of the app (R6-7): the same clock that
//! stamps `created_at`, and a test can set it.

use onrush_core::{Clock, time::TimeZone};
use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionContext, Actor, Changeset, Repo, Resource, Result, actions, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "ac_shifts"]
struct Shift {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(readonly)]
    closed_at: i64,
    #[rush(readonly)]
    closed_on: String,
    #[rush(readonly)]
    zone: String,
}

#[actions]
impl Shift {
    #[action]
    async fn close(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        assert_eq!(ctx.now(), ctx.clock().now_secs());
        Ok(Changeset::new()
            .put(Shift::CLOSED_AT, ctx.now())
            .put(Shift::CLOSED_ON, ctx.today().date().to_string())
            .put(Shift::ZONE, ctx.time_zone().to_string()))
    }
}

/// 2020-03-09 23:30 UTC is already 2020-03-10 in Warsaw.
const LATE_UTC: i64 = 1_583_796_600;

#[tokio::test]
async fn an_action_reads_the_clock_and_the_day_of_the_app() {
    let repo = Repo::builder()
        .register::<Shift>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let clock = Clock::for_test();
    repo.use_clock(clock.clone());
    repo.use_time_zone(TimeZone::parse("Europe/Warsaw").unwrap());
    clock.set(LATE_UTC);
    let shift = repo
        .create_with::<Shift>(
            Changeset::new()
                .put(Shift::CLOSED_AT, 0)
                .put(Shift::CLOSED_ON, "")
                .put(Shift::ZONE, ""),
        )
        .await
        .unwrap();
    let closed = repo
        .as_actor(Actor::System)
        .run(Shift::ACTION_CLOSE, shift.id)
        .await
        .unwrap();
    assert_eq!(closed.closed_at, LATE_UTC);
    assert_eq!(closed.closed_on, "2020-03-10");
    assert_eq!(closed.zone, "Europe/Warsaw");

    // The test moves the clock: the action follows.
    clock.advance(86_400);
    let again = repo
        .as_actor(Actor::System)
        .run(Shift::ACTION_CLOSE, shift.id)
        .await
        .unwrap();
    assert_eq!(again.closed_at, LATE_UTC + 86_400);
    assert_eq!(again.closed_on, "2020-03-11");
}
