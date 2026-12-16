//! Grouping by the local day of a date-time column (ADR 0030), shared by the SQLite test
//! (`local_day.rs`) and the PostgreSQL lane (`postgres.rs`). Both backends must give the
//! same buckets, including on the days a clock change makes 23 or 25 hours long.

#![allow(dead_code)]

use onrush_core::time::TimeZone;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "tz_tills"]
pub struct Till {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(datetime)]
    pub paid_at: i64,
    #[rush(datetime)]
    pub voided_at: Option<i64>,
    pub cents: i64,
    pub method: String,
}

fn utc(text: &str) -> i64 {
    TimeZone::utc().parse_local(text).expect(text)
}

async fn add(repo: &Repo, at: &str, voided: Option<&str>, cents: i64, method: &str) {
    let mut cs = Changeset::<Till>::new()
        .put(Till::PAID_AT, utc(at))
        .put(Till::CENTS, cents)
        .put(Till::METHOD, method);
    if let Some(v) = voided {
        cs = cs.put(Till::VOIDED_AT, utc(v));
    }
    repo.create_with::<Till>(cs).await.unwrap();
}

/// Rows next to local midnight in `Europe/Warsaw`: the 23 hour day (2026-03-29), the 25 hour
/// day (2026-10-25) and an ordinary one. Every time below is **UTC**.
pub async fn seed(repo: &Repo) {
    for (at, cents, method) in [
        // 2026-03-28 23:59:59 CET, then local midnight of the 23 hour day.
        ("2026-03-28T22:59:59", 1, "card"),
        ("2026-03-28T23:00:00", 2, "card"),
        // Last second of the 23 hour day (23:59:59 CEST), then the next local midnight.
        ("2026-03-29T21:59:59", 4, "cash"),
        ("2026-03-29T22:00:00", 8, "cash"),
        // The 25 hour day: it starts 2026-10-24T22:00Z and ends 2026-10-25T23:00Z.
        ("2026-10-24T21:59:59", 16, "card"),
        ("2026-10-24T22:00:00", 32, "card"),
        ("2026-10-25T22:59:59", 64, "cash"),
        ("2026-10-25T23:00:00", 128, "cash"),
    ] {
        add(repo, at, None, cents, method).await;
    }
}

pub async fn exercise(repo: &Repo) {
    seed(repo).await;
    // A void time on one row only: the other rows form the `None` group.
    add(
        repo,
        "2026-07-01T10:00:00",
        Some("2026-07-01T22:30:00"),
        256,
        "card",
    )
    .await;

    let warsaw = TimeZone::parse("Europe/Warsaw").unwrap();

    // Count per local day.
    let counts = repo
        .query::<Till>()
        .filter(Till::CENTS.lt(256))
        .group_count(Till::PAID_AT.local_day(&warsaw))
        .await
        .unwrap();
    let days: Vec<(&str, u64)> = counts.iter().map(|(d, n)| (d.as_str(), *n)).collect();
    assert_eq!(
        days,
        vec![
            ("2026-03-28", 1),
            ("2026-03-29", 2), // the 23 hour day holds both its first and its last second
            ("2026-03-30", 1),
            ("2026-10-24", 1),
            ("2026-10-25", 2), // the 25 hour day
            ("2026-10-26", 1),
        ]
    );

    // Sum per local day: the buckets agree with `LocalDay::range` for every key.
    let sums = repo
        .query::<Till>()
        .filter(Till::CENTS.lt(256))
        .group_sum(Till::PAID_AT.local_day(&warsaw), Till::CENTS)
        .await
        .unwrap();
    let sums: Vec<(String, Option<i64>)> = sums;
    assert_eq!(sums[1], ("2026-03-29".to_string(), Some(2 + 4)));
    assert_eq!(sums[4], ("2026-10-25".to_string(), Some(32 + 64)));
    for (date, total) in &sums {
        let range = warsaw.day(date).unwrap().range();
        let direct = repo
            .query::<Till>()
            .filter(Till::PAID_AT.ge(range.start))
            .filter(Till::PAID_AT.lt(range.end))
            .filter(Till::CENTS.lt(256))
            .sum(Till::CENTS)
            .await
            .unwrap();
        assert_eq!(&direct, total, "{date}");
    }

    // The same instants in UTC fall on other days: the zone is part of the key.
    let utc_days = repo
        .query::<Till>()
        .filter(Till::CENTS.lt(256))
        .group_count(Till::PAID_AT.local_day(&TimeZone::utc()))
        .await
        .unwrap();
    assert_eq!(utc_days.iter().map(|(_, n)| n).sum::<u64>(), 8);
    assert_eq!(utc_days[0].0, "2026-03-28");
    assert_eq!(utc_days[0].1, 2);

    // A zone west of UTC, with its own change dates (America/New_York leaves DST 2026-11-01).
    let ny = TimeZone::parse("America/New_York").unwrap();
    let ny_days = repo
        .query::<Till>()
        .filter(Till::CENTS.ge(256))
        .group_count(Till::PAID_AT.local_day(&ny))
        .await
        .unwrap();
    assert_eq!(ny_days, vec![("2026-07-01".to_string(), 1)]);

    // A nullable column: the `NULL` rows form one `None` group, last.
    let voided = repo
        .query::<Till>()
        .group_count(Till::VOIDED_AT.local_day(&warsaw))
        .await
        .unwrap();
    assert_eq!(
        voided,
        vec![(Some("2026-07-02".to_string()), 1), (None, 8)],
        "22:30Z on 1 July is 00:30 on 2 July in Warsaw"
    );

    // Min, max and avg group by a day as well, and a plain column key still works.
    let max = repo
        .query::<Till>()
        .filter(Till::CENTS.lt(256))
        .group_max(Till::PAID_AT.local_day(&warsaw), Till::CENTS)
        .await
        .unwrap();
    assert_eq!(max[1], ("2026-03-29".to_string(), Some(4)));
    let by_method = repo
        .query::<Till>()
        .group_count(Till::METHOD)
        .await
        .unwrap();
    assert_eq!(by_method.len(), 2);

    // A column that is not an epoch-second integer cannot be a day key.
    // (`METHOD` is text: `local_day` does not compile for it, so the proof is the type system.)
}

/// The exact instants of a clock change, and the local midnights around them, in zones with
/// unusual rules: a change at local midnight (`America/Santiago`, `America/Havana`), a
/// 30-minute change (`Australia/Lord_Howe`), a 45-minute offset (`Asia/Kathmandu`) and a
/// southern zone (`Australia/Sydney`). Each row must land in the day that
/// [`TimeZone::day_containing`] names: on SQLite that checks the offset table in the
/// statement, on PostgreSQL it checks its tz database against the bundled one.
pub async fn exercise_transitions(repo: &Repo) {
    let from = utc("2025-01-01T00:00:00");
    let to = utc("2027-01-01T00:00:00");
    for name in [
        "America/Santiago",
        "America/Havana",
        "Australia/Lord_Howe",
        "Asia/Kathmandu",
        "Australia/Sydney",
        "Europe/Warsaw",
    ] {
        let tz = TimeZone::parse(name).unwrap();
        let (_, changes) = tz.offset_table(from, to);
        let mut instants: Vec<i64> = Vec::new();
        for (at, _) in &changes {
            instants.extend([at - 1, *at, at + 1]);
            let day = tz.day_containing(*at).unwrap();
            instants.extend([day.start() - 1, day.start(), day.end() - 1, day.end()]);
        }
        instants.extend([from, to]);
        for at in &instants {
            repo.create_with::<Till>(
                Changeset::new()
                    .put(Till::PAID_AT, *at)
                    .put(Till::CENTS, 1)
                    .put(Till::METHOD, name),
            )
            .await
            .unwrap();
        }
        let mut expected = std::collections::BTreeMap::<String, u64>::new();
        for at in &instants {
            *expected
                .entry(tz.day_containing(*at).unwrap().date())
                .or_default() += 1;
        }
        let got = repo
            .query::<Till>()
            .filter(Till::METHOD.eq(name))
            .group_count(Till::PAID_AT.local_day(&tz))
            .await
            .unwrap();
        assert_eq!(
            got,
            expected.into_iter().collect::<Vec<_>>(),
            "{name}: the database buckets differ from the bundled tz database"
        );
    }
}
