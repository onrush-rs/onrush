//! Periodic scheduling: [`Schedule`] — fixed-rate intervals and a hand-rolled
//! five-field cron — plus occurrence computation and the
//! process-wide registry of schedules that started runners expose to
//! introspection ([`periodic_schedules`]).
//!
//! ## The cron subset
//!
//! The parser supports the standard five fields — `minute hour day-of-month
//! month day-of-week` — where each field is a comma list of:
//!
//! - `*` — every value
//! - `N` — one value
//! - `a-b` — an inclusive range
//! - `*/n` and `a-b/n` — every `n`-th value over the full range / over `a-b`
//!
//! Day-of-week runs 0–7 with **both 0 and 7 meaning Sunday**. When day-of-month
//! *and* day-of-week are both restricted (neither field starts with `*`), a day
//! matches when **either** does — standard Vixie-cron OR semantics.
//!
//! ## The zone of a cron expression
//!
//! [`Schedule::cron`] reads the expression in the **time zone of the app**
//! (`RUSH_TIME_ZONE`): `0 2 * * *` is 02:00 on the wall clock of the shop, in winter and in
//! summer. [`Schedule::cron_utc`] reads it in UTC. Both are the same when the zone is `UTC`.
//!
//! A clock change never makes a tick fire twice or not at all. The wall-clock rules are:
//!
//! - A reading that exists once fires at its instant.
//! - A **repeated** reading (the clock goes back, `02:00..03:00` happens twice) fires **once**, at
//!   its **first** instant.
//! - A **skipped** reading (the clock goes forward, `02:00..03:00` does not exist) fires **once**,
//!   at the **first instant after the gap** (`03:00`). Several skipped readings, and an expression
//!   that also names the first instant after the gap, give one tick.
//!
//! So a job that must run "every hour" on the wall clock misses the second pass of a repeated
//! hour. Use [`Schedule::every`] for a job that must not follow the wall clock.
//!
//! Everything else is **rejected with a precise parse error** rather than
//! silently misfiring: names (`MON`, `JAN`), macros (`@daily`), `L`/`W`/`#`
//! symbols, seconds fields, `N/step` (a step needs `*` or a range), reversed
//! ranges, and day-of-month/month combinations that can never match
//! (`0 0 30 2 *` — February has at most 29 days).

use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};

use onrush_core::time::TimeZone;
use onrush_core::{Error, Result};

/// When a periodic job fires: a fixed-rate interval ([`every`](Self::every)) or
/// a cron expression ([`cron`](Self::cron)). Register one per job type with
/// [`JobRunner::register_periodic`](crate::JobRunner::register_periodic).
#[derive(Debug, Clone)]
pub struct Schedule {
    kind: Kind,
}

#[derive(Debug, Clone)]
enum Kind {
    /// Fixed-rate, aligned to the Unix epoch: occurrences are exact multiples
    /// of the interval since 1970-01-01T00:00:00Z.
    Every { interval_us: i64 },
    /// A parsed five-field cron expression plus its normalized source text. `utc` pins the
    /// expression to UTC; otherwise it is read in the zone of the app.
    Cron {
        expr: CronExpr,
        source: String,
        utc: bool,
    },
}

impl Schedule {
    /// Fire every `interval`, **fixed-rate** and aligned to the Unix epoch:
    /// occurrences are the exact multiples of the interval since
    /// 1970-01-01T00:00:00Z (`every(15 min)` fires at :00, :15, :30, :45 of
    /// each hour), *not* "interval after the previous run finished". The
    /// alignment is what lets N runner instances agree on the tick timestamp —
    /// and therefore on the unique key — without coordinating.
    ///
    /// # Panics
    ///
    /// Panics when `interval` is shorter than one millisecond (a zero interval
    /// would fire continuously) — a boot-time configuration error.
    pub fn every(interval: Duration) -> Schedule {
        let us = interval.as_micros();
        assert!(
            us >= 1_000,
            "Schedule::every requires an interval of at least 1ms (got {interval:?})"
        );
        assert!(
            us <= i64::MAX as u128,
            "Schedule::every interval is out of range (got {interval:?})"
        );
        Schedule {
            kind: Kind::Every {
                interval_us: us as i64,
            },
        }
    }

    /// Fire on a five-field cron expression, read in the **time zone of the app**
    /// (`RUSH_TIME_ZONE`, `Config::with_time_zone`). `Schedule::cron("0 2 * * *")` fires at 02:00
    /// on the wall clock of the app, in winter and in summer. Use
    /// [`cron_utc`](Self::cron_utc) for UTC. See the module docs for the exact subset and for the
    /// rules of a clock change.
    ///
    /// # Panics
    ///
    /// Panics with the precise parse error when the expression is invalid or
    /// uses unsupported syntax — schedules are boot-time configuration, and a
    /// misparsed schedule must never silently misfire. Use
    /// [`try_cron`](Self::try_cron) for expressions that arrive at runtime.
    pub fn cron(expr: &str) -> Schedule {
        match Schedule::try_cron(expr) {
            Ok(schedule) => schedule,
            Err(e) => panic!("{e}"),
        }
    }

    /// Fire on a five-field cron expression read in **UTC**, whatever the zone of the app is.
    /// Use it for a job that must not move with the wall clock. Panics like
    /// [`cron`](Self::cron).
    pub fn cron_utc(expr: &str) -> Schedule {
        match Schedule::try_cron_utc(expr) {
            Ok(schedule) => schedule,
            Err(e) => panic!("{e}"),
        }
    }

    /// The non-panicking sibling of [`cron`](Self::cron): returns the parse
    /// error instead.
    pub fn try_cron(expr: &str) -> Result<Schedule> {
        Schedule::parse_cron(expr, false)
    }

    /// The non-panicking sibling of [`cron_utc`](Self::cron_utc).
    pub fn try_cron_utc(expr: &str) -> Result<Schedule> {
        Schedule::parse_cron(expr, true)
    }

    fn parse_cron(expr: &str, utc: bool) -> Result<Schedule> {
        let parsed = CronExpr::parse(expr).map_err(|msg| {
            Error::bad_request(format!("invalid cron expression `{expr}`: {msg}"))
        })?;
        let source = expr.split_whitespace().collect::<Vec<_>>().join(" ");
        Ok(Schedule {
            kind: Kind::Cron {
                expr: parsed,
                source,
                utc,
            },
        })
    }

    /// The next occurrence strictly after `after`. `zone` is the zone of the app: a
    /// [`cron`](Self::cron) expression is read in it (`every` and `cron_utc` ignore it). `None`
    /// only when no occurrence exists within the search horizon (~10 years — practically,
    /// never for a schedule the parser accepted).
    pub fn next_occurrence(&self, after: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
        match &self.kind {
            Kind::Every { interval_us } => {
                let next = (after.as_microsecond().div_euclid(*interval_us) + 1)
                    .checked_mul(*interval_us)?;
                Timestamp::from_microsecond(next).ok()
            }
            Kind::Cron { expr, utc, .. } => expr.next_after(after, &zone_of(*utc, zone)),
        }
    }

    /// The most recent occurrence at or before `now` — the tick that is
    /// currently *due*. This is what the runner's maintenance loop enqueues.
    pub(crate) fn current_tick(&self, now: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
        match &self.kind {
            Kind::Every { interval_us } => {
                let tick = now
                    .as_microsecond()
                    .div_euclid(*interval_us)
                    .checked_mul(*interval_us)?;
                Timestamp::from_microsecond(tick).ok()
            }
            Kind::Cron { expr, utc, .. } => expr.prev_at_or_before(now, &zone_of(*utc, zone)),
        }
    }

    /// The zone that the expression is read in, for introspection: the name of the app zone,
    /// or `UTC` for `every` and `cron_utc`.
    pub(crate) fn zone_name(&self, zone: &TimeZone) -> String {
        match &self.kind {
            Kind::Cron { utc: false, .. } => zone.name().to_string(),
            _ => "UTC".to_string(),
        }
    }
}

/// The zone that a cron expression is read in.
fn zone_of(utc: bool, app: &TimeZone) -> TimeZone {
    if utc { TimeZone::utc() } else { app.clone() }
}

impl fmt::Display for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            Kind::Every { interval_us } => {
                if interval_us % 1_000_000 == 0 {
                    write!(f, "every {}s", interval_us / 1_000_000)
                } else if interval_us % 1_000 == 0 {
                    write!(f, "every {}ms", interval_us / 1_000)
                } else {
                    write!(f, "every {interval_us}µs")
                }
            }
            Kind::Cron { source, utc, .. } => {
                write!(f, "cron {source}")?;
                if *utc {
                    write!(f, " (UTC)")?;
                }
                Ok(())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The cron expression: parse + occurrence search
// ---------------------------------------------------------------------------

/// A parsed five-field cron expression: one bitmask per field (bit `n` set ⇔
/// value `n` allowed) plus the two Vixie "restricted" flags that drive the
/// day-of-month / day-of-week OR rule.
#[derive(Debug, Clone)]
struct CronExpr {
    /// Bits 0–59.
    minutes: u64,
    /// Bits 0–23.
    hours: u64,
    /// Bits 1–31.
    dom: u64,
    /// Bits 1–12.
    months: u64,
    /// Bits 0–6 (Sunday = 0; an input `7` is folded onto 0 at parse time).
    dow: u64,
    /// Whether the day-of-month field was restricted (didn't start with `*`).
    dom_restricted: bool,
    /// Whether the day-of-week field was restricted (didn't start with `*`).
    dow_restricted: bool,
}

/// The day-stepping bound for the occurrence search. A schedule the parser
/// accepted recurs at least once per ~8 years (the worst case is `0 0 29 2 *`
/// across a non-leap century year), and month-skips compress the walk, so ten
/// years of single-day steps is comfortably past every reachable gap.
const MAX_DAY_STEPS: u32 = 3700;

/// Days per month, 1-indexed; February says 29 because leap years exist (the
/// per-date check uses the real calendar — this table only bounds parse-time
/// satisfiability).
const MAX_DAY_IN_MONTH: [u32; 13] = [0, 31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

impl CronExpr {
    fn parse(expr: &str) -> std::result::Result<CronExpr, String> {
        if expr.trim_start().starts_with('@') {
            return Err(
                "macros like `@daily` are not supported; write the five-field form".to_string(),
            );
        }
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "expected 5 fields (minute hour day-of-month month day-of-week), got {}",
                fields.len()
            ));
        }
        let (minutes, _) = parse_field(fields[0], 0, 59, "minute")?;
        let (hours, _) = parse_field(fields[1], 0, 23, "hour")?;
        let (dom, dom_restricted) = parse_field(fields[2], 1, 31, "day-of-month")?;
        let (months, _) = parse_field(fields[3], 1, 12, "month")?;
        let (mut dow, dow_restricted) = parse_field(fields[4], 0, 7, "day-of-week")?;
        // Both 0 and 7 are Sunday: fold bit 7 onto bit 0.
        if dow & (1 << 7) != 0 {
            dow = (dow & !(1 << 7)) | 1;
        }

        // A restricted day-of-month that exceeds every allowed month's length can
        // never fire (unless the OR rule gives day-of-week its own say) — reject
        // at parse time instead of silently never running.
        if dom_restricted && !dow_restricted {
            let satisfiable = (1..=12u32).any(|m| {
                months & (1 << m) != 0
                    && (1..=MAX_DAY_IN_MONTH[m as usize]).any(|d| dom & (1 << d) != 0)
            });
            if !satisfiable {
                return Err(
                    "the day-of-month and month fields can never match (the allowed days \
                     exceed every allowed month's length)"
                        .to_string(),
                );
            }
        }

        Ok(CronExpr {
            minutes,
            hours,
            dom,
            months,
            dow,
            dom_restricted,
            dow_restricted,
        })
    }

    /// Whether `date` matches the day fields, applying the Vixie OR rule: when
    /// both day-of-month and day-of-week are restricted, either may match.
    fn matches_day(&self, date: Date) -> bool {
        if self.months & (1 << date.month()) == 0 {
            return false;
        }
        let dom_ok = self.dom & (1 << date.day()) != 0;
        let dow_ok = self.dow & (1 << date.weekday().to_sunday_zero_offset()) != 0;
        if self.dom_restricted && self.dow_restricted {
            dom_ok || dow_ok
        } else {
            dom_ok && dow_ok
        }
    }

    /// The first occurrence strictly after `after`, with the expression read in `zone`.
    fn next_after(&self, after: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
        // Start at the next whole minute of the wall clock (cron's resolution).
        let civil = zone.local_datetime(after);
        let mut cursor = (
            civil.date(),
            clock_u32(civil.hour()),
            clock_u32(civil.minute()) + 1,
        );
        // A repeated hour maps its second pass to instants that are already past: skip them.
        // The map from wall clock to instant never goes back, so the first hit is the answer.
        for _ in 0..MAX_DAY_STEPS {
            if cursor.2 == 60 {
                cursor = (cursor.0, cursor.1 + 1, 0);
            }
            if cursor.1 == 24 {
                cursor = (cursor.0.tomorrow().ok()?, 0, 0);
            }
            let (date, hour, minute) = self.next_civil(cursor)?;
            let instant = local_instant(zone, date, hour, minute)?;
            if instant > after {
                return Some(instant);
            }
            cursor = (date, hour, minute + 1);
        }
        None
    }

    /// The first wall-clock match at or after `cursor` (date, hour, minute).
    fn next_civil(&self, cursor: (Date, u32, u32)) -> Option<(Date, u32, u32)> {
        let (mut date, mut hour, mut minute) = cursor;
        for _ in 0..MAX_DAY_STEPS {
            if self.months & (1 << date.month()) == 0 {
                // Skip to the first instant of the next month.
                let (y, m) = match date.month() {
                    12 => (date.year() + 1, 1),
                    m => (date.year(), m + 1),
                };
                date = Date::new(y, m, 1).ok()?;
                (hour, minute) = (0, 0);
                continue;
            }
            if !self.matches_day(date) {
                date = date.tomorrow().ok()?;
                (hour, minute) = (0, 0);
                continue;
            }
            // The day matches: find the first (hour, minute) at or after the cursor.
            for h in hour..24 {
                if self.hours & (1 << h) == 0 {
                    continue;
                }
                let from = if h == hour { minute } else { 0 };
                if let Some(m) = lowest_bit_at_or_above(self.minutes, from) {
                    return Some((date, h, m));
                }
            }
            date = date.tomorrow().ok()?;
            (hour, minute) = (0, 0);
        }
        None
    }

    /// The most recent occurrence at or before `now`, with the expression read in `zone`.
    fn prev_at_or_before(&self, now: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
        // Where the clock went back, the wall clock of `now` can be behind readings that
        // already happened (the first pass of a repeated hour). Start the search that far ahead.
        let behind = zone
            .offset_seconds_at(now.checked_sub(SignedDuration::from_hours(6)).ok()?)
            .saturating_sub(zone.offset_seconds_at(now))
            .max(0);
        let start = now
            .checked_add(SignedDuration::from_secs(i64::from(behind)))
            .ok()?;
        let civil = zone.local_datetime(start);
        let mut cursor = (
            civil.date(),
            clock_u32(civil.hour()),
            clock_u32(civil.minute()),
        );
        for _ in 0..MAX_DAY_STEPS {
            let (date, hour, minute) = self.prev_civil(cursor)?;
            let instant = local_instant(zone, date, hour, minute)?;
            if instant <= now {
                return Some(instant);
            }
            // The reading is still in the future of `now` (a repeated hour): go back one minute.
            cursor = if minute > 0 {
                (date, hour, minute - 1)
            } else if hour > 0 {
                (date, hour - 1, 59)
            } else {
                (date.yesterday().ok()?, 23, 59)
            };
        }
        None
    }

    /// The last wall-clock match at or before `cursor` (date, hour, minute).
    fn prev_civil(&self, cursor: (Date, u32, u32)) -> Option<(Date, u32, u32)> {
        let (mut date, mut hour, mut minute) = cursor;
        for _ in 0..MAX_DAY_STEPS {
            if self.months & (1 << date.month()) == 0 {
                // Skip to the last minute of the previous month.
                date = Date::new(date.year(), date.month(), 1)
                    .ok()?
                    .yesterday()
                    .ok()?;
                (hour, minute) = (23, 59);
                continue;
            }
            if !self.matches_day(date) {
                date = date.yesterday().ok()?;
                (hour, minute) = (23, 59);
                continue;
            }
            // The day matches: find the last (hour, minute) at or before the cursor.
            for h in (0..=hour).rev() {
                if self.hours & (1 << h) == 0 {
                    continue;
                }
                let upto = if h == hour { minute } else { 59 };
                if let Some(m) = highest_bit_at_or_below(self.minutes, upto) {
                    return Some((date, h, m));
                }
            }
            date = date.yesterday().ok()?;
            (hour, minute) = (23, 59);
        }
        None
    }
}

/// Parse one whole field (a comma list of items) into a bitmask, plus whether
/// the field is "restricted" — Vixie semantics: a field is unrestricted when
/// its text starts with `*` (so `*` and `*/n` are unrestricted; everything
/// else, including a written-out full range, is restricted).
fn parse_field(
    text: &str,
    min: u32,
    max: u32,
    field: &str,
) -> std::result::Result<(u64, bool), String> {
    if text.is_empty() {
        return Err(format!("the {field} field is empty"));
    }
    let mut mask = 0u64;
    for item in text.split(',') {
        mask |= parse_item(item, min, max, field)?;
    }
    Ok((mask, !text.starts_with('*')))
}

/// Parse one list item: `*`, `N`, `a-b`, `*/n`, or `a-b/n`.
fn parse_item(item: &str, min: u32, max: u32, field: &str) -> std::result::Result<u64, String> {
    if item.is_empty() {
        return Err(format!("the {field} field has an empty list item"));
    }
    let (range_part, step) = match item.split_once('/') {
        Some((range_part, step_text)) => {
            let step = parse_value(step_text, 1, u32::MAX, field)
                .map_err(|_| format!("`{item}` in the {field} field has an invalid step"))?;
            (range_part, step)
        }
        None => (item, 1),
    };
    let (lo, hi) = if range_part == "*" {
        (min, max)
    } else if let Some((a, b)) = range_part.split_once('-') {
        let a = parse_value(a, min, max, field)?;
        let b = parse_value(b, min, max, field)?;
        if a > b {
            return Err(format!(
                "reversed range `{range_part}` in the {field} field ({a} > {b})"
            ));
        }
        (a, b)
    } else {
        let v = parse_value(range_part, min, max, field)?;
        if item.contains('/') {
            return Err(format!(
                "`{item}` in the {field} field: a step requires `*` or a range \
                 (`*/n`, `a-b/n`), not a single number"
            ));
        }
        (v, v)
    };
    let mut mask = 0u64;
    let mut v = lo;
    while v <= hi {
        mask |= 1 << v;
        match v.checked_add(step) {
            Some(next) => v = next,
            None => break,
        }
    }
    Ok(mask)
}

/// Parse one numeric value (ASCII digits only — no names, no symbols), range-checked.
fn parse_value(s: &str, min: u32, max: u32, field: &str) -> std::result::Result<u32, String> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "`{s}` in the {field} field is not a number (names like MON/JAN and \
             symbols like L/W/# are not supported)"
        ));
    }
    let v: u32 = s
        .parse()
        .map_err(|_| format!("`{s}` in the {field} field is out of range ({min}-{max})"))?;
    if v < min || v > max {
        return Err(format!(
            "{v} is out of range for the {field} field ({min}-{max})"
        ));
    }
    Ok(v)
}

/// The lowest set bit of `mask` at position `from` or above.
fn lowest_bit_at_or_above(mask: u64, from: u32) -> Option<u32> {
    let shifted = mask & !((1u64 << from) - 1);
    (shifted != 0).then(|| shifted.trailing_zeros())
}

/// A civil clock reading (hour 0..=23, minute 0..=59) as the unsigned value the
/// bit-mask arithmetic uses.
fn clock_u32(v: i8) -> u32 {
    u32::from(v.unsigned_abs())
}

/// `date` at `hour:minute:00` on the wall clock of `zone`, as an instant (see
/// [`TimeZone::local_instant`] for a repeated or a skipped reading).
fn local_instant(zone: &TimeZone, date: Date, hour: u32, minute: u32) -> Option<Timestamp> {
    let at = date.at(i8::try_from(hour).ok()?, i8::try_from(minute).ok()?, 0, 0);
    zone.local_instant(at)
}

/// The highest set bit of `mask` at position `upto` or below.
fn highest_bit_at_or_below(mask: u64, upto: u32) -> Option<u32> {
    let clipped = if upto >= 63 {
        mask
    } else {
        mask & ((1u64 << (upto + 1)) - 1)
    };
    (clipped != 0).then(|| 63 - clipped.leading_zeros())
}

// ---------------------------------------------------------------------------
// The process-wide schedule registry (what introspection reads)
// ---------------------------------------------------------------------------

/// One registered periodic schedule, as [`periodic_schedules`] reports it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PeriodicScheduleInfo {
    /// The job's [`NAME`](crate::Job::NAME).
    pub job: String,
    /// The queue its ticks are enqueued on.
    pub queue: String,
    /// The human-readable schedule: `"cron */5 * * * *"`, `"cron 0 3 * * * (UTC)"` or
    /// `"every 300s"`.
    pub schedule: String,
    /// The time zone that the schedule is read in: the zone of the app for `Schedule::cron`,
    /// else `UTC`.
    pub zone: String,
    /// The next occurrence (RFC 3339 UTC), computed at call time.
    pub next_at: Option<String>,
}

/// A registry entry, tagged with the id of the runner that owns it.
pub(crate) struct RegisteredSchedule {
    pub(crate) runner: u64,
    pub(crate) job: &'static str,
    pub(crate) queue: &'static str,
    pub(crate) schedule: Schedule,
    /// The repo of the runner: the clock and the zone of the app, read at call time.
    pub(crate) repo: onrush_orm::Repo,
}

static REGISTRY: Mutex<Vec<RegisteredSchedule>> = Mutex::new(Vec::new());

/// Publish a started runner's schedules (called by `JobRunner::start`).
pub(crate) fn register_runner(entries: Vec<RegisteredSchedule>) {
    REGISTRY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(entries);
}

/// Withdraw a runner's schedules (called when its handle is dropped).
pub(crate) fn unregister_runner(runner: u64) {
    REGISTRY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|entry| entry.runner != runner);
}

/// Every periodic schedule registered on a currently-running
/// [`JobRunner`](crate::JobRunner) in this process, sorted by job name. Entries
/// appear at `start()` and disappear when the runner's handle is dropped —
/// `onrush-introspect`'s `jobs_stats` tool reads this without holding a runner
/// handle.
pub fn periodic_schedules() -> Vec<PeriodicScheduleInfo> {
    let mut schedules: Vec<PeriodicScheduleInfo> = REGISTRY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|entry| {
            let zone = entry.repo.time_zone();
            PeriodicScheduleInfo {
                job: entry.job.to_string(),
                queue: entry.queue.to_string(),
                schedule: entry.schedule.to_string(),
                zone: entry.schedule.zone_name(&zone),
                next_at: entry
                    .schedule
                    .next_occurrence(entry.repo.clock().timestamp(), &zone)
                    .map(crate::db::ts),
            }
        })
        .collect();
    schedules.sort_by(|a, b| a.job.cmp(&b.job));
    schedules
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::SignedDuration;

    fn at(s: &str) -> Timestamp {
        s.parse()
            .unwrap_or_else(|e| panic!("bad test time {s}: {e}"))
    }

    fn next(expr: &str, after: &str) -> String {
        Schedule::cron(expr)
            .next_occurrence(at(after), &TimeZone::utc())
            .unwrap_or_else(|| panic!("no next occurrence for `{expr}` after {after}"))
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }

    fn tick(expr: &str, now: &str) -> String {
        Schedule::cron(expr)
            .current_tick(at(now), &TimeZone::utc())
            .unwrap_or_else(|| panic!("no current tick for `{expr}` at {now}"))
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }

    // --- characterization pins at the microsecond level --------------------
    // Instants cross this boundary as Unix microseconds, so these assertions are
    // independent of the date-time library behind `Schedule`.

    fn at_us(us: i64) -> Timestamp {
        Timestamp::from_microsecond(us).unwrap()
    }

    fn us_of(t: Timestamp) -> i64 {
        t.as_microsecond()
    }

    #[test]
    fn pin_schedule_occurrences_in_unix_micros() {
        // 2023-11-14T22:13:20.999999Z, 2023-12-31T23:59:59.999999Z, 2024-02-28T23:59:59.5Z
        const MICROS: [i64; 4] = [
            1_700_000_000_999_999,
            1_704_067_199_999_999,
            1_709_164_799_500_000,
            -86_400_000_000, // 1969-12-31T00:00:00Z
        ];
        let cases = [
            (
                Schedule::cron("* * * * *"),
                [
                    Some(1_700_000_040_000_000),
                    Some(1_704_067_200_000_000),
                    Some(1_709_164_800_000_000),
                    Some(-86_340_000_000),
                ],
                [
                    Some(1_699_999_980_000_000),
                    Some(1_704_067_140_000_000),
                    Some(1_709_164_740_000_000),
                    Some(-86_400_000_000),
                ],
            ),
            (
                Schedule::cron("0 0 1 1 *"),
                [
                    Some(1_704_067_200_000_000),
                    Some(1_704_067_200_000_000),
                    Some(1_735_689_600_000_000),
                    Some(0),
                ],
                [
                    Some(1_672_531_200_000_000),
                    Some(1_672_531_200_000_000),
                    Some(1_704_067_200_000_000),
                    Some(-31_536_000_000_000),
                ],
            ),
            (
                Schedule::cron("0 0 29 2 *"),
                [
                    Some(1_709_164_800_000_000),
                    Some(1_709_164_800_000_000),
                    Some(1_709_164_800_000_000),
                    Some(68_169_600_000_000),
                ],
                [
                    Some(1_582_934_400_000_000),
                    Some(1_582_934_400_000_000),
                    Some(1_582_934_400_000_000),
                    Some(-58_060_800_000_000),
                ],
            ),
            (
                Schedule::every(Duration::from_secs(300)),
                [
                    Some(1_700_000_100_000_000),
                    Some(1_704_067_200_000_000),
                    Some(1_709_164_800_000_000),
                    Some(-86_100_000_000),
                ],
                [
                    Some(1_699_999_800_000_000),
                    Some(1_704_066_900_000_000),
                    Some(1_709_164_500_000_000),
                    Some(-86_400_000_000),
                ],
            ),
            (
                Schedule::every(Duration::from_millis(7)),
                [
                    Some(1_700_000_001_000_000),
                    Some(1_704_067_200_003_000),
                    Some(1_709_164_799_503_000),
                    Some(-86_399_999_000),
                ],
                [
                    Some(1_700_000_000_993_000),
                    Some(1_704_067_199_996_000),
                    Some(1_709_164_799_496_000),
                    Some(-86_400_006_000),
                ],
            ),
        ];
        for (schedule, nexts, ticks) in cases {
            for (i, m) in MICROS.into_iter().enumerate() {
                assert_eq!(
                    schedule
                        .next_occurrence(at_us(m), &TimeZone::utc())
                        .map(us_of),
                    nexts[i],
                    "next of `{schedule}` after {m}us"
                );
                assert_eq!(
                    schedule.current_tick(at_us(m), &TimeZone::utc()).map(us_of),
                    ticks[i],
                    "tick of `{schedule}` at {m}us"
                );
            }
        }
    }

    // --- next-occurrence table -------------------------------------------

    #[test]
    fn next_occurrence_table() {
        for (expr, now, expected) in [
            // Steps over the full range.
            (
                "*/15 * * * *",
                "2026-06-10T12:07:13Z",
                "2026-06-10T12:15:00Z",
            ),
            // Strictly after: an exact hit moves to the next occurrence.
            (
                "*/15 * * * *",
                "2026-06-10T12:15:00Z",
                "2026-06-10T12:30:00Z",
            ),
            // Plain numbers + day rollover.
            ("0 0 * * *", "2026-06-10T13:00:00Z", "2026-06-11T00:00:00Z"),
            (
                "59 23 * * *",
                "2026-06-10T23:59:00Z",
                "2026-06-11T23:59:00Z",
            ),
            // Day-of-month + month rollover.
            ("30 4 1 * *", "2026-06-10T00:00:00Z", "2026-07-01T04:30:00Z"),
            ("0 0 1 1 *", "2026-06-10T00:00:00Z", "2027-01-01T00:00:00Z"),
            // Comma lists and stepped ranges (hours {8, 11, 14, 17}).
            (
                "5,35 8-17/3 * * *",
                "2026-06-10T08:36:00Z",
                "2026-06-10T11:05:00Z",
            ),
            (
                "5,35 8-17/3 * * *",
                "2026-06-10T17:36:00Z",
                "2026-06-11T08:05:00Z",
            ),
            // Ranges.
            (
                "0 9-17 * * *",
                "2026-06-10T18:30:00Z",
                "2026-06-11T09:00:00Z",
            ),
            // Day-of-week: 2026-06-10 is a Wednesday.
            (
                "0 9 * * 1-5",
                "2026-06-13T10:00:00Z",
                "2026-06-15T09:00:00Z",
            ),
            ("0 0 * * 0", "2026-06-10T00:00:00Z", "2026-06-14T00:00:00Z"),
            // 7 is Sunday too.
            ("0 0 * * 7", "2026-06-10T00:00:00Z", "2026-06-14T00:00:00Z"),
            // dom/dow OR rule: the 13th *or* a Friday, whichever is sooner…
            (
                "0 12 13 * 5",
                "2026-06-10T00:00:00Z",
                "2026-06-12T12:00:00Z",
            ),
            // …and from past the Friday, the dom side fires.
            (
                "0 12 13 * 5",
                "2026-06-12T12:00:00Z",
                "2026-06-13T12:00:00Z",
            ),
            // dom restricted, dow `*`: only the 13th fires (no OR).
            (
                "0 12 13 * *",
                "2026-06-10T00:00:00Z",
                "2026-06-13T12:00:00Z",
            ),
            // Leap day: the next Feb 29 after 2025 is 2028…
            ("0 0 29 2 *", "2025-03-01T00:00:00Z", "2028-02-29T00:00:00Z"),
            // …and after 2028's, 2032's (strictly after an exact hit).
            ("0 0 29 2 *", "2028-02-29T00:00:00Z", "2032-02-29T00:00:00Z"),
            // Minute list across an hour boundary.
            (
                "0,30 * * * *",
                "2026-06-10T11:45:00Z",
                "2026-06-10T12:00:00Z",
            ),
        ] {
            assert_eq!(next(expr, now), expected, "next of `{expr}` after {now}");
        }
    }

    #[test]
    fn current_tick_table() {
        for (expr, now, expected) in [
            // The most recent occurrence at or before now…
            (
                "*/15 * * * *",
                "2026-06-10T12:07:13Z",
                "2026-06-10T12:00:00Z",
            ),
            // …including an exact hit (at-or-before is inclusive).
            (
                "*/15 * * * *",
                "2026-06-10T12:15:00Z",
                "2026-06-10T12:15:00Z",
            ),
            // Crossing a day backwards.
            ("0 2 * * *", "2026-06-10T01:00:00Z", "2026-06-09T02:00:00Z"),
            // Crossing months and years backwards (leap day).
            ("0 0 29 2 *", "2026-06-10T00:00:00Z", "2024-02-29T00:00:00Z"),
            // Day-of-week backwards: the Friday before Wednesday 2026-06-10.
            ("0 9 * * 5", "2026-06-10T00:00:00Z", "2026-06-05T09:00:00Z"),
        ] {
            assert_eq!(tick(expr, now), expected, "tick of `{expr}` at {now}");
        }
    }

    #[test]
    fn every_is_fixed_rate_and_epoch_aligned() {
        let schedule = Schedule::every(Duration::from_secs(300));
        let now = at("2026-06-10T12:07:13Z");

        // The current tick is the epoch-aligned floor, regardless of when it's
        // sampled within the bucket (fixed-rate, not fixed-delay)…
        let tick = schedule.current_tick(now, &TimeZone::utc()).unwrap();
        assert_eq!(tick.as_second() % 300, 0);
        assert!(tick <= now && now < tick + SignedDuration::from_secs(300));
        assert_eq!(
            schedule
                .current_tick(at("2026-06-10T12:09:59Z"), &TimeZone::utc())
                .unwrap(),
            tick,
            "same bucket, same tick, independent of sampling phase"
        );

        // …and consecutive occurrences are exactly one interval apart.
        let next = schedule.next_occurrence(now, &TimeZone::utc()).unwrap();
        assert_eq!(next, tick + SignedDuration::from_secs(300));
        let after = schedule.next_occurrence(next, &TimeZone::utc()).unwrap();
        assert_eq!(after.duration_since(next), SignedDuration::from_secs(300));
    }

    #[test]
    #[should_panic(expected = "at least 1ms")]
    fn every_rejects_a_zero_interval() {
        let _ = Schedule::every(Duration::ZERO);
    }

    // --- parser: accepted forms ------------------------------------------

    #[test]
    fn parser_accepts_every_supported_form() {
        for expr in [
            "* * * * *",
            "0 0 1 1 0",
            "59 23 31 12 7",
            "*/5 * * * *",
            "1,2,3 * * * *",
            "1-5 * * * *",
            "1-59/2 * * * *",
            "0-59 0-23 1-31 1-12 0-7",
            "*,30 * * * *",
            "*/10,7 * * * *",
            "0 0 29 2 *",   // Feb 29 exists in leap years
            "0 0 31 2,3 *", // March rescues the dom
            "0 0 31 2 1",   // dow restricted: OR semantics keep it satisfiable
        ] {
            assert!(Schedule::try_cron(expr).is_ok(), "should parse: `{expr}`");
        }
        // Whitespace is normalized, not significant.
        assert_eq!(
            Schedule::cron("  */5   *  * *   *  ").to_string(),
            "cron */5 * * * *"
        );
    }

    #[test]
    fn day_of_week_seven_equals_zero() {
        let from = "2026-06-10T00:00:00Z";
        assert_eq!(next("0 0 * * 7", from), next("0 0 * * 0", from));
        // A range reaching 7 covers Sunday too: 5-7 = Fri, Sat, Sun. Strictly
        // after Sunday 2026-06-14T00:00, the next match is Friday the 19th.
        assert_eq!(
            next("0 0 * * 5-7", "2026-06-14T00:00:00Z"),
            "2026-06-19T00:00:00Z"
        );
    }

    // --- parser: precise rejections ---------------------------------------

    #[test]
    fn parser_rejects_unsupported_syntax_with_precise_errors() {
        for (expr, fragment) in [
            ("", "got 0"),
            ("* * * *", "got 4"),
            ("* * * * * *", "got 6"),
            ("@daily", "macros"),
            ("60 * * * *", "out of range for the minute field (0-59)"),
            ("* 24 * * *", "out of range for the hour field (0-23)"),
            (
                "* * 0 * *",
                "out of range for the day-of-month field (1-31)",
            ),
            (
                "* * 32 * *",
                "out of range for the day-of-month field (1-31)",
            ),
            ("* * * 0 *", "out of range for the month field (1-12)"),
            ("* * * 13 *", "out of range for the month field (1-12)"),
            ("* * * * 8", "out of range for the day-of-week field (0-7)"),
            ("*/0 * * * *", "invalid step"),
            ("1-5/0 * * * *", "invalid step"),
            ("*/x * * * *", "invalid step"),
            ("5-1 * * * *", "reversed range"),
            ("MON * * * *", "not a number"),
            ("* * * JAN *", "not a number"),
            ("? * * * *", "not a number"),
            ("* * L * *", "not a number"),
            ("* * * * 5#3", "not a number"),
            ("1/2 * * * *", "a step requires `*` or a range"),
            ("1,,2 * * * *", "empty list item"),
            ("0 0 31 2,4,6,9,11 *", "can never match"),
            ("99999999999999 * * * *", "out of range"),
        ] {
            let err = Schedule::try_cron(expr).expect_err(&format!("should reject `{expr}`"));
            let text = err.to_string();
            assert!(
                text.contains(fragment),
                "error for `{expr}` should mention `{fragment}`, got: {text}"
            );
            assert!(
                text.contains("invalid cron expression"),
                "error should name the failure: {text}"
            );
        }
    }

    #[test]
    #[should_panic(expected = "invalid cron expression")]
    fn cron_constructor_panics_with_the_parse_error() {
        let _ = Schedule::cron("not a cron line");
    }

    // --- display ------------------------------------------------------------

    #[test]
    fn schedules_display_for_humans() {
        assert_eq!(
            Schedule::every(Duration::from_secs(300)).to_string(),
            "every 300s"
        );
        assert_eq!(
            Schedule::every(Duration::from_millis(1500)).to_string(),
            "every 1500ms"
        );
        assert_eq!(Schedule::cron("0 2 * * *").to_string(), "cron 0 2 * * *");
    }

    // --- cron in the zone of the app --------------------------------------------

    fn warsaw() -> TimeZone {
        TimeZone::parse("Europe/Warsaw").unwrap()
    }

    fn z(t: Timestamp) -> String {
        t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
    }

    fn next_in(schedule: &Schedule, after: &str) -> String {
        z(schedule.next_occurrence(at(after), &warsaw()).unwrap())
    }

    fn tick_in(schedule: &Schedule, now: &str) -> String {
        z(schedule.current_tick(at(now), &warsaw()).unwrap())
    }

    #[test]
    fn cron_follows_the_zone_of_the_app_in_winter_and_summer() {
        let nightly = Schedule::cron("0 2 * * *");
        // CET (UTC+1) in winter, CEST (UTC+2) in summer: 02:00 on the wall clock both times.
        assert_eq!(
            next_in(&nightly, "2026-01-10T00:00:00Z"),
            "2026-01-10T01:00:00Z"
        );
        assert_eq!(
            next_in(&nightly, "2026-07-10T00:00:00Z"),
            "2026-07-11T00:00:00Z"
        );
        assert_eq!(
            tick_in(&nightly, "2026-07-10T12:00:00Z"),
            "2026-07-10T00:00:00Z"
        );
        // `cron_utc` and the UTC zone do not move.
        let utc = Schedule::cron_utc("0 2 * * *");
        assert_eq!(
            next_in(&utc, "2026-07-10T00:00:00Z"),
            "2026-07-10T02:00:00Z"
        );
        assert_eq!(utc.to_string(), "cron 0 2 * * * (UTC)");
        assert_eq!(utc.zone_name(&warsaw()), "UTC");
        assert_eq!(nightly.zone_name(&warsaw()), "Europe/Warsaw");
        assert_eq!(
            z(nightly
                .next_occurrence(at("2026-07-10T00:00:00Z"), &TimeZone::utc())
                .unwrap()),
            "2026-07-10T02:00:00Z"
        );
    }

    #[test]
    fn a_skipped_local_time_fires_once_at_the_end_of_the_gap() {
        // 2026-03-29: 02:00 CET jumps to 03:00 CEST (01:00Z). 02:xx does not exist.
        let at_two = Schedule::cron("0 2 * * *");
        assert_eq!(
            next_in(&at_two, "2026-03-28T01:30:00Z"),
            "2026-03-29T01:00:00Z"
        );
        assert_eq!(
            next_in(&at_two, "2026-03-29T01:00:00Z"),
            "2026-03-30T00:00:00Z"
        );
        assert_eq!(
            tick_in(&at_two, "2026-03-29T05:00:00Z"),
            "2026-03-29T01:00:00Z"
        );
        assert_eq!(
            tick_in(&at_two, "2026-03-29T00:59:59Z"),
            "2026-03-28T01:00:00Z"
        );
        // A time inside the gap goes to its end, not to its own length past the gap.
        let half = Schedule::cron("30 2 * * *");
        assert_eq!(
            next_in(&half, "2026-03-28T23:00:00Z"),
            "2026-03-29T01:00:00Z"
        );
        // Several skipped times, and a time at the end of the gap, are one tick.
        let many = Schedule::cron("0,30 2-3 * * *");
        assert_eq!(
            next_in(&many, "2026-03-29T00:30:00Z"),
            "2026-03-29T01:00:00Z"
        );
        assert_eq!(
            next_in(&many, "2026-03-29T01:00:00Z"),
            "2026-03-29T01:30:00Z"
        );
    }

    #[test]
    fn a_repeated_local_time_fires_once_at_its_first_instant() {
        // 2026-10-25: 03:00 CEST goes back to 02:00 CET (01:00Z). 02:xx happens twice.
        let half = Schedule::cron("30 2 * * *");
        assert_eq!(
            next_in(&half, "2026-10-24T23:00:00Z"),
            "2026-10-25T00:30:00Z"
        );
        assert_eq!(
            next_in(&half, "2026-10-25T00:30:00Z"),
            "2026-10-26T01:30:00Z"
        );
        // `now` is in the second pass, 02:40 CET: the tick of the day is still the first 02:30.
        assert_eq!(
            tick_in(&half, "2026-10-25T01:40:00Z"),
            "2026-10-25T00:30:00Z"
        );
        // The wall clock of `now` (02:10) is behind a reading that already happened (02:30 CEST).
        let thirty = Schedule::cron("*/30 2 * * *");
        assert_eq!(
            tick_in(&thirty, "2026-10-25T01:10:00Z"),
            "2026-10-25T00:30:00Z"
        );
        // An hourly wall-clock job fires once in the repeated hour, and not in its second pass.
        let hourly = Schedule::cron("0 * * * *");
        assert_eq!(
            next_in(&hourly, "2026-10-24T23:30:00Z"),
            "2026-10-25T00:00:00Z"
        );
        assert_eq!(
            next_in(&hourly, "2026-10-25T00:00:00Z"),
            "2026-10-25T02:00:00Z"
        );
        assert_eq!(
            tick_in(&hourly, "2026-10-25T01:30:00Z"),
            "2026-10-25T00:00:00Z"
        );
    }

    #[test]
    fn next_and_tick_agree_over_both_clock_changes() {
        let zone = warsaw();
        for expr in [
            "0 2 * * *",
            "30 2 * * *",
            "*/20 * * * *",
            "0,30 1-3 * * *",
            "5 3 * * *",
        ] {
            let schedule = Schedule::cron(expr);
            for (from, to) in [
                ("2026-03-27T12:00:00Z", "2026-03-31T12:00:00Z"),
                ("2026-10-23T12:00:00Z", "2026-10-27T12:00:00Z"),
            ] {
                let end = at(to);
                let mut prev = schedule.current_tick(at(from), &zone).unwrap();
                let mut cursor = prev;
                let mut seen = 0;
                while let Some(n) = schedule.next_occurrence(cursor, &zone) {
                    if n > end {
                        break;
                    }
                    assert!(n > prev, "`{expr}`: {n} does not follow {prev}");
                    assert_eq!(
                        schedule.current_tick(n, &zone),
                        Some(n),
                        "`{expr}`: tick at {n}"
                    );
                    let before = n.checked_sub(jiff::SignedDuration::from_micros(1)).unwrap();
                    assert_eq!(
                        schedule.current_tick(before, &zone),
                        Some(prev),
                        "`{expr}`: tick just before {n}"
                    );
                    prev = n;
                    cursor = n;
                    seen += 1;
                }
                assert!(seen > 0, "`{expr}` made no tick");
            }
        }
    }

    // --- odd expressions and odd zones (validation) ------------------------------

    fn next_z(schedule: &Schedule, zone: &str, after: &str) -> String {
        z(schedule
            .next_occurrence(at(after), &TimeZone::parse(zone).unwrap())
            .unwrap())
    }

    fn tick_z(schedule: &Schedule, zone: &str, now: &str) -> String {
        z(schedule
            .current_tick(at(now), &TimeZone::parse(zone).unwrap())
            .unwrap())
    }

    #[test]
    fn every_quarter_of_a_skipped_or_repeated_hour() {
        let quarter = Schedule::cron("*/15 2 * * *");
        // Spring: the four readings of the skipped hour are one tick, at 03:00 CEST.
        assert_eq!(
            next_in(&quarter, "2026-03-28T23:00:00Z"),
            "2026-03-29T01:00:00Z"
        );
        assert_eq!(
            next_in(&quarter, "2026-03-29T01:00:00Z"),
            "2026-03-30T00:00:00Z"
        );
        assert_eq!(
            tick_in(&quarter, "2026-03-29T05:00:00Z"),
            "2026-03-29T01:00:00Z"
        );
        // Autumn: the four readings fire in the first pass (CEST) only.
        assert_eq!(
            next_in(&quarter, "2026-10-25T00:30:00Z"),
            "2026-10-25T00:45:00Z"
        );
        assert_eq!(
            next_in(&quarter, "2026-10-25T00:45:00Z"),
            "2026-10-26T01:00:00Z"
        );
        assert_eq!(
            tick_in(&quarter, "2026-10-25T01:50:00Z"),
            "2026-10-25T00:45:00Z"
        );
        // From inside the second pass (02:10 CET), the next tick is never in the past: the
        // readings 02:15..02:45 already fired in the first pass.
        assert_eq!(
            next_in(&quarter, "2026-10-25T01:10:00Z"),
            "2026-10-26T01:00:00Z"
        );
    }

    #[test]
    fn day_of_month_or_day_of_week_on_the_day_of_a_clock_change() {
        // 2026-03-29 and 2026-10-25 are Sundays. Day 29 OR Sunday: one tick on each change day.
        let either = Schedule::cron("0 2 29 * 0");
        assert_eq!(
            next_in(&either, "2026-03-28T12:00:00Z"),
            "2026-03-29T01:00:00Z"
        );
        assert_eq!(
            next_in(&either, "2026-03-29T01:00:00Z"),
            "2026-04-05T00:00:00Z"
        );
        let either = Schedule::cron("30 2 25 * 0");
        assert_eq!(
            next_in(&either, "2026-10-24T12:00:00Z"),
            "2026-10-25T00:30:00Z"
        );
        assert_eq!(
            next_in(&either, "2026-10-25T00:30:00Z"),
            "2026-11-01T01:30:00Z"
        );
        // The first of the month at midnight, across the month of a change.
        let monthly = Schedule::cron("0 0 1 * *");
        assert_eq!(
            next_in(&monthly, "2026-03-15T00:00:00Z"),
            "2026-03-31T22:00:00Z"
        );
        assert_eq!(
            next_in(&monthly, "2026-10-15T00:00:00Z"),
            "2026-10-31T23:00:00Z"
        );
    }

    #[test]
    fn a_skipped_midnight_fires_at_the_end_of_the_gap() {
        // America/Santiago, 2026-09-06: 00:00 (-04) jumps to 01:00 (-03), at 04:00Z.
        let midnight = Schedule::cron("0 0 * * *");
        assert_eq!(
            next_z(&midnight, "America/Santiago", "2026-09-05T12:00:00Z"),
            "2026-09-06T04:00:00Z"
        );
        assert_eq!(
            next_z(&midnight, "America/Santiago", "2026-09-06T04:00:00Z"),
            "2026-09-07T03:00:00Z"
        );
    }

    #[test]
    fn zones_with_half_hour_offsets_and_a_half_hour_change() {
        // Asia/Kolkata is +05:30 all year.
        let nightly = Schedule::cron("0 2 * * *");
        assert_eq!(
            next_z(&nightly, "Asia/Kolkata", "2026-06-01T00:00:00Z"),
            "2026-06-01T20:30:00Z"
        );
        assert_eq!(
            tick_z(&nightly, "Asia/Kolkata", "2026-06-01T20:29:00Z"),
            "2026-05-31T20:30:00Z"
        );
        // Australia/Lord_Howe: +10:30, and +11 in summer; the clock moves by 30 minutes.
        // 2026-10-04: 02:00 jumps to 02:30 (at 15:30Z of the 3rd). 02:15 is skipped.
        let skipped = Schedule::cron("15 2 * * *");
        assert_eq!(
            next_z(&skipped, "Australia/Lord_Howe", "2026-10-03T12:00:00Z"),
            "2026-10-03T15:30:00Z"
        );
        assert_eq!(
            next_z(&skipped, "Australia/Lord_Howe", "2026-10-03T15:30:00Z"),
            "2026-10-04T15:15:00Z"
        );
        // 2026-04-05: 02:00 (+11) goes back to 01:30 (+10:30). 01:45 happens twice.
        let repeated = Schedule::cron("45 1 * * *");
        assert_eq!(
            next_z(&repeated, "Australia/Lord_Howe", "2026-04-04T12:00:00Z"),
            "2026-04-04T14:45:00Z"
        );
        assert_eq!(
            next_z(&repeated, "Australia/Lord_Howe", "2026-04-04T14:45:00Z"),
            "2026-04-05T15:15:00Z"
        );
        // 01:50 of the second pass (15:20Z): the tick of the day is still the first 01:45.
        assert_eq!(
            tick_z(&repeated, "Australia/Lord_Howe", "2026-04-04T15:20:00Z"),
            "2026-04-04T14:45:00Z"
        );
    }

    // --- bit helpers ----------------------------------------------------------

    #[test]
    fn bit_scans_find_bounds() {
        let mask = (1u64 << 5) | (1 << 20) | (1 << 59);
        assert_eq!(lowest_bit_at_or_above(mask, 0), Some(5));
        assert_eq!(lowest_bit_at_or_above(mask, 5), Some(5));
        assert_eq!(lowest_bit_at_or_above(mask, 6), Some(20));
        assert_eq!(lowest_bit_at_or_above(mask, 59), Some(59));
        assert_eq!(lowest_bit_at_or_above(1 << 3, 4), None);
        assert_eq!(highest_bit_at_or_below(mask, 59), Some(59));
        assert_eq!(highest_bit_at_or_below(mask, 58), Some(20));
        assert_eq!(highest_bit_at_or_below(mask, 19), Some(5));
        assert_eq!(highest_bit_at_or_below(mask, 4), None);
    }
}
