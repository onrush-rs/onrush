//! Numbers and dates for a locale: the code under the `decimal`, `money`, `local_time` and
//! `local_date` filters, and under the derived pages and the admin (ADR 0069).
//!
//! Every function takes the language tag of the request (`Some("pl")`). Without the `icu`
//! feature, and for `None`, an empty tag, a malformed tag and a locale with no data, they print
//! the English output that onrush has always printed. With the feature, a known locale
//! prints the separators, digits and date patterns of that locale.
//!
//! The functions never panic and never fail: a value that cannot be spelled falls back to the
//! English text.

use onrush_core::time::TimeZone;
use rust_decimal::{Decimal, RoundingStrategy};

/// `true` when the crate was built with the `icu` feature. Without it, every function here
/// prints the English output and ignores the tag. A caller that would otherwise change its
/// own output for a tag (a grouped number) checks it first.
pub const ENABLED: bool = cfg!(feature = "icu");

/// Whether the resolved locale formats an ungrouped decimal with ASCII
/// digits and a comma. Without ICU the form keeps its canonical dot.
pub fn uses_decimal_comma(tag: &str) -> bool {
    #[cfg(feature = "icu")]
    {
        crate::icu::formatters(tag).is_some_and(|f| f.decimal_comma)
    }
    #[cfg(not(feature = "icu"))]
    {
        let _ = tag;
        false
    }
}

/// `value` rounded to `places` places (half away from zero), in the locale `tag`. The text has
/// exactly `places` places, and `-` for a negative amount. `group` puts a separator between
/// each three digits of the whole part (`,` in English). A known locale groups as CLDR says: Polish uses a
/// no-break space and groups only from five digits.
///
/// Rounding is explicit: it is the `places` that the caller asks for. For no rounding, pass
/// the scale of the value (see [`places_of`]).
pub fn decimal(value: Decimal, places: u32, group: bool, tag: Option<&str>) -> String {
    let rounded = value.round_dp_with_strategy(places, RoundingStrategy::MidpointAwayFromZero);
    let mut text = format!("{:.*}", places as usize, rounded.abs());
    // A value that rounds to zero has no sign: `-0.001 | decimal(2)` is `0.00`.
    let negative = rounded.is_sign_negative() && !rounded.is_zero();
    #[cfg(feature = "icu")]
    if let Some(f) = tag.and_then(crate::icu::formatters) {
        let mut signed = text.clone();
        if negative {
            signed.insert(0, '-');
        }
        // A `Decimal` prints as digits, so the ICU parser takes every text. `None` is a bug
        // guard, not a path: it falls through to the English text.
        if let Ok(icu) = fixed_decimal::Decimal::try_from_str(&signed) {
            return if group {
                f.grouped(&icu)
            } else {
                f.number(&icu)
            };
        }
    }
    #[cfg(not(feature = "icu"))]
    let _ = tag;
    if group {
        let (whole, fraction) = match text.split_once('.') {
            Some((w, f)) => (w.to_string(), format!(".{f}")),
            None => (text.clone(), String::new()),
        };
        let mut grouped = String::with_capacity(whole.len() + whole.len() / 3);
        for (i, ch) in whole.chars().enumerate() {
            if i > 0 && (whole.len() - i) % 3 == 0 {
                grouped.push(',');
            }
            grouped.push(ch);
        }
        text = format!("{grouped}{fraction}");
    }
    if negative {
        text.insert(0, '-');
    }
    text
}

/// The number of places that `value` has: `19.90` has 2. A format with this many places
/// rounds nothing.
pub fn places_of(value: &Decimal) -> u32 {
    value.scale()
}

/// An instant as date and time in the zone, in the locale `tag`: `3 gru 2026, 15:05 CET`.
/// English (no locale) is `2026-12-03 15:05 CET`.
pub fn date_time(zone: &TimeZone, epoch: i64, tag: Option<&str>) -> String {
    #[cfg(feature = "icu")]
    if let Some(f) = tag.and_then(crate::icu::formatters)
        && let Some(local) = local(zone, epoch)
    {
        return format!("{} {}", f.date_time(local), zone.abbreviation(epoch));
    }
    #[cfg(not(feature = "icu"))]
    let _ = tag;
    zone.format(epoch)
}

/// The local date of an instant in the zone, in the locale `tag`: `3 gru 2026`. English (no
/// locale) is `2026-12-03`.
pub fn date(zone: &TimeZone, epoch: i64, tag: Option<&str>) -> String {
    #[cfg(feature = "icu")]
    if let Some(f) = tag.and_then(crate::icu::formatters)
        && let Some(local) = local(zone, epoch)
    {
        return f.date(local);
    }
    #[cfg(not(feature = "icu"))]
    let _ = tag;
    zone.format_date(epoch)
}

#[cfg(feature = "icu")]
fn local(zone: &TimeZone, epoch: i64) -> Option<jiff::civil::DateTime> {
    let ts = jiff::Timestamp::from_second(epoch).ok()?;
    Some(zone.local_datetime(ts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    #[test]
    fn fixed_places_pad_and_round_half_away_from_zero() {
        let f = |v: &str, places, group| decimal(d(v), places, group, None);
        assert_eq!(f("2.2", 2, false), "2.20");
        assert_eq!(f("7", 2, false), "7.00");
        assert_eq!(f("2.675", 2, false), "2.68");
        assert_eq!(f("-2.675", 2, false), "-2.68");
        assert_eq!(f("0.125", 2, false), "0.13");
        assert_eq!(f("2.5", 0, false), "3");
        assert_eq!(f("-0.001", 2, false), "0.00");
        assert_eq!(f("1234567.891", 2, true), "1,234,567.89");
        assert_eq!(f("-999.5", 0, true), "-1,000");
        assert_eq!(f("123", 0, true), "123");
    }

    #[test]
    fn english_is_unchanged_without_a_locale() {
        for tag in [None, Some(""), Some("!!")] {
            assert_eq!(decimal(d("1234567.891"), 2, true, tag), "1,234,567.89");
            assert_eq!(decimal(d("2.2"), 2, false, tag), "2.20");
        }
    }
}
