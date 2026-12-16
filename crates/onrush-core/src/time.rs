//! The app time zone: how onrush shows a stored instant and where a local day starts and ends.
//!
//! onrush stores every date-time as Unix epoch seconds (UTC). The zone changes only how the
//! framework **shows** an instant and how it reads a **zone-less** one. It never changes what
//! the database holds.
//!
//! [`Config::time_zone`](crate::Config::time_zone) is the zone of the app. The default is `UTC`.
//! Set it with `RUSH_TIME_ZONE=Europe/Warsaw` or [`Config::with_time_zone`](crate::Config::with_time_zone).
//! An unknown name is an error at boot.
//!
//! ```
//! use onrush_core::time::TimeZone;
//!
//! let tz = TimeZone::parse("Europe/Warsaw")?;
//! // 2026-07-04 22:30 UTC is already 00:30 on 5 July in Warsaw.
//! assert_eq!(tz.format(1_783_204_200), "2026-07-05 00:30 CEST");
//! // A winter day has 24 hours. The day the clocks go back has 25.
//! let day = tz.day("2026-10-25")?;
//! assert_eq!(day.hours(), 25.0);
//! # Ok::<(), onrush_core::Error>(())
//! ```

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use jiff::Timestamp;
use jiff::civil::{Date, DateTime};

use crate::{Error, Result};

mod business;
pub use business::{BusinessDate, BusinessMonth};

/// An IANA time zone, such as `Europe/Warsaw`. Clone it freely: the clone is cheap.
///
/// `TimeZone::default()` is `UTC`.
#[derive(Clone)]
pub struct TimeZone {
    name: Arc<str>,
    tz: jiff::tz::TimeZone,
}

impl TimeZone {
    /// The `UTC` zone.
    pub fn utc() -> Self {
        Self {
            name: Arc::from("UTC"),
            tz: jiff::tz::TimeZone::UTC,
        }
    }

    /// Look up an IANA zone by name (`UTC`, `Europe/Warsaw`, `America/New_York`).
    /// The tz database is bundled with onrush, so the answer does not depend on the host.
    /// An unknown name is an error.
    pub fn parse(name: &str) -> Result<Self> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::refusal(
                "invalid time zone: the name is empty (use an IANA name such as Europe/Warsaw)",
            ));
        }
        let tz = jiff::tz::TimeZone::get(name).map_err(|_| {
            Error::refusal(format!(
                "invalid time zone {name:?}: use an IANA name such as UTC or Europe/Warsaw"
            ))
        })?;
        // The canonical spelling of the database (`europe/warsaw` is `Europe/Warsaw`): the name
        // is shown, compared and sent to PostgreSQL.
        // The aliases of UTC are UTC, so `is_utc` holds for them.
        let canonical = tz.iana_name().unwrap_or(name);
        let name = if matches!(
            canonical,
            "UTC"
                | "Etc/UTC"
                | "Etc/UCT"
                | "UCT"
                | "Etc/Universal"
                | "Universal"
                | "Etc/Zulu"
                | "Zulu"
        ) {
            "UTC"
        } else {
            canonical
        };
        Ok(Self {
            name: Arc::from(name),
            tz,
        })
    }

    /// The name this zone was created with (`Europe/Warsaw`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `true` when this zone is `UTC`, so no conversion changes a value.
    pub fn is_utc(&self) -> bool {
        &*self.name == "UTC"
    }

    fn civil(&self, epoch: i64) -> Option<(DateTime, String)> {
        let ts = Timestamp::from_second(epoch).ok()?;
        let info = self.tz.to_offset_info(ts);
        Some((self.tz.to_datetime(ts), info.abbreviation().to_string()))
    }

    /// An instant as `YYYY-MM-DD HH:MM ABBR` in this zone: `2026-12-03 15:05 CET`.
    /// An instant that no calendar can spell is returned as its number.
    pub fn format(&self, epoch: i64) -> String {
        match self.civil(epoch) {
            Some((dt, abbr)) => format!("{} {abbr}", civil_minutes(dt)),
            None => epoch.to_string(),
        }
    }

    /// An instant as ISO 8601 with its offset in this zone: `2026-12-03T15:05:07+01:00`. The
    /// offset is always numeric (`+00:00` for UTC), so a program can read it back. An instant
    /// that no calendar can spell is returned as its number.
    pub fn format_iso(&self, epoch: i64) -> String {
        let Ok(ts) = Timestamp::from_second(epoch) else {
            return epoch.to_string();
        };
        let offset = self.tz.to_offset_info(ts).offset().seconds();
        let dt = self.tz.to_datetime(ts);
        let sign = if offset < 0 { '-' } else { '+' };
        let abs = offset.unsigned_abs();
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{sign}{:02}:{:02}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            abs / 3600,
            abs % 3600 / 60
        )
    }

    /// An instant as `YYYY-MM-DD HH:MM` in this zone, with **no** abbreviation. To print the
    /// abbreviation as the derived pages do, use [`format`](Self::format) (date and time) or
    /// [`format_time`](Self::format_time) (time only).
    pub fn format_local(&self, epoch: i64) -> String {
        self.civil(epoch)
            .map_or_else(|| epoch.to_string(), |(dt, _)| civil_minutes(dt))
    }

    /// The time of day of an instant in this zone, with the abbreviation: `15:05 CET`. For a
    /// receipt that prints no date.
    pub fn format_time(&self, epoch: i64) -> String {
        match self.civil(epoch) {
            Some((dt, abbr)) => format!("{:02}:{:02} {abbr}", dt.hour(), dt.minute()),
            None => epoch.to_string(),
        }
    }

    /// The local date of an instant, as `YYYY-MM-DD`.
    pub fn format_date(&self, epoch: i64) -> String {
        self.civil(epoch).map_or_else(
            || epoch.to_string(),
            |(dt, _)| format!("{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.day()),
        )
    }

    /// An instant as the value of an `<input type="datetime-local">` in this zone:
    /// `YYYY-MM-DDTHH:MM`, or `YYYY-MM-DDTHH:MM:SS` when the local second is not `0` (the input
    /// then needs `step="1"`). [`read_local`](Self::read_local) reads it back.
    pub fn format_input(&self, epoch: i64) -> String {
        match self.civil(epoch) {
            Some((dt, _)) if dt.second() != 0 => {
                format!("{}:{:02}", civil_minutes(dt), dt.second()).replace(' ', "T")
            }
            Some((dt, _)) => civil_minutes(dt).replace(' ', "T"),
            None => epoch.to_string(),
        }
    }

    /// The short name of the zone at an instant (`CET`, `CEST`, `UTC`). A zone with no
    /// letter name gives its offset (`+03`).
    pub fn abbreviation(&self, epoch: i64) -> String {
        self.civil(epoch).map_or_else(String::new, |(_, a)| a)
    }

    /// Read a **zone-less** date or date-time as local time in this zone and give the instant:
    /// `YYYY-MM-DD` (the first instant of that local day) or `YYYY-MM-DDTHH:MM[:SS]` (also with
    /// a space). `None` for anything else, also for a value with an offset or a `Z`. A time that
    /// a clock change skips is read as the later instant. A time that happens twice is read as
    /// the earlier one. [`read_local`](Self::read_local) tells a skipped time apart.
    pub fn parse_local(&self, text: &str) -> Option<i64> {
        match self.read_local(text)? {
            LocalTime::At(epoch) => Some(epoch),
            LocalTime::Skipped { later } => Some(later),
        }
    }

    /// Read a **zone-less** date or date-time as local time in this zone, as
    /// [`parse_local`](Self::parse_local) does, but keep a skipped time apart.
    ///
    /// - `Some(LocalTime::At(epoch))`: the instant. A time that happens twice (the hour after
    ///   the clocks go back) gives the **earlier** instant.
    /// - `Some(LocalTime::Skipped { .. })`: a clock change skips this time (the hour after the
    ///   clocks go forward), so it never happens in this zone.
    /// - `None`: the text is not `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM[:SS]` (a plain number, a
    ///   value with an offset or a `Z`, junk, or an impossible date).
    ///
    /// The derived HTML forms read a `datetime-local` input with it.
    ///
    /// ```
    /// use onrush_core::time::{LocalTime, TimeZone};
    ///
    /// let tz = TimeZone::parse("Europe/Warsaw")?;
    /// assert!(matches!(tz.read_local("2026-03-29T02:30"), Some(LocalTime::Skipped { .. })));
    /// assert!(matches!(tz.read_local("2026-10-25T02:30"), Some(LocalTime::At(_))));
    /// assert_eq!(tz.read_local("2026-10-25T02:30Z"), None);
    /// # Ok::<(), onrush_core::Error>(())
    /// ```
    pub fn read_local(&self, text: &str) -> Option<LocalTime> {
        let text = text.trim();
        if !is_zone_less(text) {
            return None;
        }
        if text.len() == 10 {
            let date: Date = text.parse().ok()?;
            return self.start_of(date).ok().map(LocalTime::At);
        }
        let normal = text.replacen([' ', 't'], "T", 1);
        let with_seconds = if normal.len() == 16 {
            format!("{normal}:00")
        } else {
            normal
        };
        let dt: DateTime = with_seconds.parse().ok()?;
        let ambiguous = self.tz.to_ambiguous_timestamp(dt);
        match ambiguous.offset() {
            jiff::tz::AmbiguousOffset::Gap { .. } => {
                let later = ambiguous.compatible().ok()?.as_second();
                Some(LocalTime::Skipped { later })
            }
            _ => ambiguous
                .earlier()
                .ok()
                .map(|t| LocalTime::At(t.as_second())),
        }
    }

    fn start_of(&self, date: Date) -> Result<i64> {
        date.to_zoned_datetime(self.tz.clone())
            .map(|z| z.timestamp().as_second())
            .map_err(|e| Error::internal(format!("time zone {}: {e}", self.name)))
    }

    /// The local day `date` (`YYYY-MM-DD`) in this zone.
    pub fn day(&self, date: &str) -> Result<LocalDay> {
        let parsed: Date = date
            .trim()
            .parse()
            .map_err(|_| Error::bad_request(format!("{date:?} is not a date: use YYYY-MM-DD")))?;
        self.day_of(parsed)
    }

    fn day_of(&self, date: Date) -> Result<LocalDay> {
        let next = date
            .tomorrow()
            .map_err(|e| Error::internal(format!("time zone {}: {e}", self.name)))?;
        Ok(LocalDay {
            tz: self.clone(),
            date,
            start: self.start_of(date)?,
            end: self.start_of(next)?,
        })
    }

    /// The wall-clock reading of the instant `at` in this zone.
    pub fn local_datetime(&self, at: jiff::Timestamp) -> jiff::civil::DateTime {
        self.tz.to_datetime(at)
    }

    /// The UTC offset of this zone, in seconds, at the instant `at`.
    pub fn offset_seconds_at(&self, at: jiff::Timestamp) -> i32 {
        self.tz.to_offset(at).seconds()
    }

    /// The instant of a wall-clock reading in this zone, with a fixed rule for a clock change:
    ///
    /// - A reading that exists once maps to its instant.
    /// - A **repeated** reading (the clock goes back) maps to the **first** of its two instants.
    /// - A **skipped** reading (the clock goes forward) maps to the **first instant after the
    ///   gap**. So `02:30` on the day that `02:00..03:00` is skipped maps to `03:00`.
    ///
    /// The map never goes back in time: a later reading never gives an earlier instant.
    /// `None` only when the instant is out of range.
    pub fn local_instant(&self, dt: jiff::civil::DateTime) -> Option<jiff::Timestamp> {
        let ambiguous = self.tz.to_ambiguous_timestamp(dt);
        let earlier = ambiguous.earlier().ok()?;
        match ambiguous.offset() {
            jiff::tz::AmbiguousOffset::Gap { .. } => self
                .tz
                .following(earlier)
                .next()
                .map(|transition| transition.timestamp()),
            _ => Some(earlier),
        }
    }

    /// The UTC offset of this zone, in seconds, at the start of `from..=to`, and every change of
    /// that offset inside the range as `(instant, offset after it)`. A database that has no
    /// tz database of its own (SQLite) buckets instants into local days with this table.
    pub fn offset_table(&self, from: i64, to: i64) -> (i32, Vec<(i64, i32)>) {
        let clamp = |e: i64| Timestamp::from_second(e).unwrap_or(Timestamp::MAX);
        let start = clamp(from);
        let first = self.tz.to_offset_info(start).offset().seconds();
        let end = to;
        let changes = self
            .tz
            .following(start)
            .take_while(|t| t.timestamp().as_second() <= end)
            .map(|t| (t.timestamp().as_second(), t.offset().seconds()))
            .collect();
        (first, changes)
    }

    /// The local day that holds the instant `epoch`.
    pub fn day_containing(&self, epoch: i64) -> Result<LocalDay> {
        let ts = Timestamp::from_second(epoch)
            .map_err(|_| Error::bad_request(format!("{epoch} is not a valid instant")))?;
        self.day_of(self.tz.to_datetime(ts).date())
    }

    /// The local day that holds now, by the system clock. In an app, use `state.today()`: it
    /// reads the clock of the app, which a test can set.
    pub fn today(&self) -> LocalDay {
        self.today_by(&crate::Clock::system())
    }

    /// The local day that holds now by `clock`.
    pub fn today_by(&self, clock: &crate::Clock) -> LocalDay {
        self.day_containing(clock.now_secs())
            .expect("the clock is inside the supported range")
    }

    /// The epoch-second range of the local day that holds now, by the system clock: `start..end`,
    /// `end` excluded. Same as `self.today().range()`. In an app, use `state.today().range()`.
    pub fn today_range(&self) -> Range<i64> {
        self.today().range()
    }
}

/// The result of [`TimeZone::read_local`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LocalTime {
    /// The instant, in epoch seconds. A time that happens twice gives the earlier instant.
    At(i64),
    /// A clock change skips this local time. `later` is the instant that the same clock reading
    /// gives with the offset from before the change (`02:30` read as `03:30`), for a caller that
    /// wants a value anyway.
    Skipped {
        /// The instant one gap later (what [`TimeZone::parse_local`] returns).
        later: i64,
    },
}

/// `true` for exactly `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM` or `YYYY-MM-DDTHH:MM:SS` (`T`, `t` or a
/// space between): a value with no offset and no `Z`. The digits are checked by the parse.
fn is_zone_less(text: &str) -> bool {
    let b = text.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    let date = b.len() >= 10
        && digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10);
    if !date {
        return false;
    }
    match b.len() {
        10 => true,
        16 | 19 => {
            matches!(b[10], b'T' | b't' | b' ')
                && digits(11..13)
                && b[13] == b':'
                && digits(14..16)
                && (b.len() == 16 || (b[16] == b':' && digits(17..19)))
        }
        _ => false,
    }
}

fn civil_minutes(dt: DateTime) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute()
    )
}

impl Default for TimeZone {
    fn default() -> Self {
        Self::utc()
    }
}

impl fmt::Debug for TimeZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TimeZone({})", self.name)
    }
}

impl fmt::Display for TimeZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

impl PartialEq for TimeZone {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

/// One calendar day in a [`TimeZone`], as the half-open range of epoch seconds
/// `start..end` that it covers. A day is 24 hours long, except on the day a clock change
/// happens (23 or 25 hours, in rare zones 23.5 or 24.5).
///
/// ```
/// use onrush_core::time::TimeZone;
///
/// let tz = TimeZone::parse("America/New_York")?;
/// let day = tz.day("2026-03-08")?; // clocks go forward
/// assert_eq!(day.end() - day.start(), 23 * 3600);
/// assert_eq!(day.next()?.date(), "2026-03-09");
/// # Ok::<(), onrush_core::Error>(())
/// ```
#[derive(Clone, Debug)]
pub struct LocalDay {
    tz: TimeZone,
    date: Date,
    start: i64,
    end: i64,
}

impl LocalDay {
    /// The first instant of the day (epoch seconds, included).
    pub fn start(&self) -> i64 {
        self.start
    }

    /// The first instant of the next day (epoch seconds, **excluded**).
    pub fn end(&self) -> i64 {
        self.end
    }

    /// `start..end`. A filter reads `col.ge(range.start)` and `col.lt(range.end)`.
    pub fn range(&self) -> Range<i64> {
        self.start..self.end
    }

    /// The date, as `YYYY-MM-DD`.
    pub fn date(&self) -> String {
        format!(
            "{:04}-{:02}-{:02}",
            self.date.year(),
            self.date.month(),
            self.date.day()
        )
    }

    /// The length of the day in hours (`24.0`, or `23.0` and `25.0` on a clock change).
    pub fn hours(&self) -> f64 {
        (self.end - self.start) as f64 / 3600.0
    }

    /// The day after this one.
    pub fn next(&self) -> Result<LocalDay> {
        let date = self
            .date
            .tomorrow()
            .map_err(|e| Error::internal(format!("time zone {}: {e}", self.tz)))?;
        self.tz.day_of(date)
    }

    /// The day before this one.
    pub fn previous(&self) -> Result<LocalDay> {
        let date = self
            .date
            .yesterday()
            .map_err(|e| Error::internal(format!("time zone {}: {e}", self.tz)))?;
        self.tz.day_of(date)
    }
}

/// A day prints as its date, `YYYY-MM-DD`, the same as [`LocalDay::date`] and the key of
/// a `local_day` group.
impl std::fmt::Display for LocalDay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(&self.date())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_day_displays_as_its_date() {
        let day = TimeZone::parse("Europe/Warsaw")
            .unwrap()
            .day("2026-03-08")
            .unwrap();
        assert_eq!(day.to_string(), "2026-03-08");
        assert_eq!(format!("{day:>12}"), "  2026-03-08");
    }

    fn warsaw() -> TimeZone {
        TimeZone::parse("Europe/Warsaw").unwrap()
    }

    #[test]
    fn utc_is_the_default_and_changes_nothing() {
        let tz = TimeZone::default();
        assert!(tz.is_utc());
        assert!(TimeZone::parse("utc").unwrap().is_utc());
        assert_eq!(tz.format(1_764_770_707), "2025-12-03 14:05 UTC");
        assert_eq!(tz.format_input(0), "1970-01-01T00:00");
    }

    #[test]
    fn a_name_takes_the_spelling_of_the_database() {
        assert_eq!(
            TimeZone::parse("europe/warsaw").unwrap().name(),
            "Europe/Warsaw"
        );
        assert_eq!(
            TimeZone::parse(" Europe/Warsaw ").unwrap().name(),
            "Europe/Warsaw"
        );
        assert!(TimeZone::parse("Etc/UTC").unwrap().is_utc());
        for bad in [
            "Europe/Warsaw'",
            "../etc/passwd",
            "/usr/share/zoneinfo/UTC",
            "Europe/Warsaw;",
        ] {
            assert!(TimeZone::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_unknown_zone_is_an_error() {
        let err = TimeZone::parse("Mars/Olympus").unwrap_err().to_string();
        assert!(err.contains("Mars/Olympus"), "{err}");
        assert!(TimeZone::parse("  ").is_err());
    }

    #[test]
    fn formats_in_the_zone_with_its_abbreviation() {
        assert_eq!(warsaw().format(1_796_306_707), "2026-12-03 15:05 CET");
        assert_eq!(warsaw().format(1_783_166_400), "2026-07-04 14:00 CEST");
        assert_eq!(warsaw().format_time(1_796_306_707), "15:05 CET");
        assert_eq!(warsaw().format_time(1_783_166_400), "14:00 CEST");
        assert_eq!(warsaw().format_local(1_796_306_707), "2026-12-03 15:05");
        assert_eq!(warsaw().format_date(1_783_204_200), "2026-07-05");
        assert_eq!(warsaw().format_input(1_783_166_400), "2026-07-04T14:00");
        assert_eq!(warsaw().format_input(1_783_166_407), "2026-07-04T14:00:07");
    }

    #[test]
    fn a_dst_day_is_23_or_25_hours() {
        let tz = warsaw();
        assert_eq!(tz.day("2026-03-29").unwrap().hours(), 23.0);
        assert_eq!(tz.day("2026-10-25").unwrap().hours(), 25.0);
        assert_eq!(tz.day("2026-03-30").unwrap().hours(), 24.0);
        // The days are adjacent: no instant belongs to two days or to none.
        let a = tz.day("2026-10-25").unwrap();
        assert_eq!(a.end(), a.next().unwrap().start());
        assert_eq!(a.start(), a.previous().unwrap().end());
        let ny = TimeZone::parse("America/New_York").unwrap();
        assert_eq!(ny.day("2026-03-08").unwrap().hours(), 23.0);
        assert_eq!(ny.day("2026-11-01").unwrap().hours(), 25.0);
    }

    #[test]
    fn day_boundaries_are_local_midnights() {
        let tz = warsaw();
        let day = tz.day("2026-12-03").unwrap();
        // Local midnight in Warsaw (CET, +01:00) is 23:00 UTC the day before.
        assert_eq!(day.start(), 1_796_306_707 - (14 * 3600 + 5 * 60 + 7) - 3600);
        assert_eq!(day.range(), day.start()..day.start() + 86_400);
        assert_eq!(day.date(), "2026-12-03");
        assert_eq!(tz.day_containing(day.start()).unwrap().date(), "2026-12-03");
        assert_eq!(
            tz.day_containing(day.start() - 1).unwrap().date(),
            "2026-12-02"
        );
        assert_eq!(
            tz.day_containing(day.end() - 1).unwrap().date(),
            "2026-12-03"
        );
    }

    #[test]
    fn parse_local_reads_zone_less_input_in_the_zone() {
        let tz = warsaw();
        assert_eq!(tz.parse_local("2026-07-04T14:00"), Some(1_783_166_400));
        assert_eq!(tz.parse_local("2026-07-04 14:00:00"), Some(1_783_166_400));
        assert_eq!(
            tz.parse_local("2026-07-04"),
            Some(tz.day("2026-07-04").unwrap().start())
        );
        assert_eq!(tz.parse_local("nonsense"), None);
        // The skipped hour (02:30 on 2026-03-29) reads as the later instant, 03:30 CEST.
        assert_eq!(
            tz.parse_local("2026-03-29T02:30"),
            tz.parse_local("2026-03-29T03:30")
        );
        // The repeated hour (02:30 on 2026-10-25) reads as the earlier one (CEST).
        let first = tz.parse_local("2026-10-25T02:30").unwrap();
        assert_eq!(tz.abbreviation(first), "CEST");
    }

    #[test]
    fn read_local_keeps_a_skipped_time_apart_and_refuses_an_offset() {
        let tz = warsaw();
        // 02:30 on 2026-03-29 does not happen in Warsaw.
        let skipped = tz.read_local("2026-03-29T02:30");
        assert_eq!(
            skipped,
            Some(LocalTime::Skipped {
                later: tz.parse_local("2026-03-29T03:30").unwrap()
            })
        );
        // 02:30 on 2026-10-25 happens twice: the earlier (CEST) instant.
        let Some(LocalTime::At(first)) = tz.read_local("2026-10-25T02:30") else {
            panic!("a repeated time is an instant");
        };
        assert_eq!(tz.abbreviation(first), "CEST");
        assert_eq!(tz.format_input(first), "2026-10-25T02:30");
        // 1 hour later the clock reads 02:30 again, in CET.
        assert_eq!(tz.format_input(first + 3600), "2026-10-25T02:30");
        assert_eq!(tz.abbreviation(first + 3600), "CET");
        // A value with a zone is not zone-less: the caller reads it as it is.
        for text in [
            "2026-07-04T14:00Z",
            "2026-07-04T14:00+02:00",
            "2026-07-04T14:00:00-05:00",
            "1783166400",
            "2026-07-04T14:00:00.5",
            "2026-02-31",
            "2026-07-04T25:00",
            "",
        ] {
            assert_eq!(tz.read_local(text), None, "{text}");
            assert_eq!(tz.parse_local(text), None, "{text}");
        }
        assert_eq!(
            tz.read_local("2026-07-04t14:00:05"),
            Some(LocalTime::At(1_783_166_405))
        );
    }

    #[test]
    fn offset_table_lists_the_clock_changes() {
        let (first, changes) = warsaw().offset_table(1_767_225_600, 1_798_761_600); // all of 2026
        assert_eq!(first, 3600);
        let offsets: Vec<i32> = changes.iter().map(|c| c.1).collect();
        assert_eq!(offsets, vec![7200, 3600]);
        assert!(changes[0].0 < changes[1].0);
        let (utc_first, utc_changes) = TimeZone::utc().offset_table(0, 4_102_444_800);
        assert_eq!((utc_first, utc_changes.len()), (0, 0));
    }

    #[test]
    fn an_instant_prints_as_iso_with_its_offset() {
        // 2026-12-03 14:05:07 UTC, in winter (+01:00) and in summer (+02:00).
        assert_eq!(
            warsaw().format_iso(1_796_306_707),
            "2026-12-03T15:05:07+01:00"
        );
        assert_eq!(
            warsaw().format_iso(1_782_900_000),
            "2026-07-01T12:00:00+02:00"
        );
        assert_eq!(TimeZone::utc().format_iso(0), "1970-01-01T00:00:00+00:00");
    }

    #[test]
    fn a_bad_date_is_a_client_error() {
        assert!(warsaw().day("2026-02-31").is_err());
        assert!(warsaw().day("tomorrow").is_err());
    }
}
