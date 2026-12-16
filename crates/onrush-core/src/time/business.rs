//! Civil dates and reporting months. A storage key sorts chronologically and
//! remains the same in every time zone.
use std::fmt;
use std::str::FromStr;

use jiff::civil::Date;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{Error, Result};

/// A calendar date in years 0001–9999, independent of a UTC offset or time of day.
/// Text, HTML date inputs and JSON use `YYYY-MM-DD`. Use [`key`](Self::key)
/// for a sortable `i64` resource column.
///
/// ```
/// use onrush_core::time::BusinessDate;
/// let day: BusinessDate = "2024-02-29".parse()?;
/// assert_eq!(day.key(), 20240229);
/// assert_eq!(day.month().first_day().key(), 20240201);
/// let civil: jiff::civil::Date = day.into();
/// assert_eq!(BusinessDate::try_from(civil)?, day);
/// # Ok::<(), onrush_core::Error>(())
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct BusinessDate(Date);

impl BusinessDate {
    /// Read a stored `YYYYMMDD` integer, checking the calendar as well as the range.
    pub fn from_key(key: i64) -> Result<Self> {
        if !(10101..=99991231).contains(&key) {
            return Err(invalid_date());
        }
        Date::new(
            (key / 10000) as i16,
            (key / 100 % 100) as i8,
            (key % 100) as i8,
        )
        .map(Self)
        .map_err(|_| invalid_date())
    }

    /// The sortable `YYYYMMDD` integer for this date.
    pub fn key(self) -> i64 {
        i64::from(self.0.year()) * 10000 + i64::from(self.0.month()) * 100 + i64::from(self.0.day())
    }

    /// The reporting month containing this date.
    pub fn month(self) -> BusinessMonth {
        BusinessMonth(self.0.first_of_month())
    }
}

fn invalid_date() -> Error {
    Error::invalid_builtin("form_date", "Enter a valid date in YYYY-MM-DD format.")
}

/// Jiff also represents year zero and negative years. Business dates start at year 1.
impl TryFrom<Date> for BusinessDate {
    type Error = Error;

    fn try_from(date: Date) -> Result<Self> {
        if date.year() < 1 {
            return Err(invalid_date());
        }
        Ok(Self(date))
    }
}

impl From<BusinessDate> for Date {
    fn from(day: BusinessDate) -> Self {
        day.0
    }
}

impl FromStr for BusinessDate {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        if text.len() != 10 {
            return Err(invalid_date());
        }
        let date: Date = text.parse().map_err(|_| invalid_date())?;
        if date.to_string() != text {
            return Err(invalid_date());
        }
        date.try_into()
    }
}

impl fmt::Display for BusinessDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// A calendar month in `YYYY-MM` form, as submitted by an HTML month input.
/// Its first and last days are both included when filtering by date key.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct BusinessMonth(Date);

impl BusinessMonth {
    /// First date in this month.
    pub fn first_day(self) -> BusinessDate {
        BusinessDate(self.0)
    }

    /// Last date in this month, including February 29 in a leap year.
    pub fn last_day(self) -> BusinessDate {
        BusinessDate(self.0.last_of_month())
    }
}

impl FromStr for BusinessMonth {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let invalid =
            || Error::invalid_builtin("form_month", "Enter a valid month in YYYY-MM format.");
        if text.len() != 7 {
            return Err(invalid());
        }
        format!("{text}-01")
            .parse::<BusinessDate>()
            .map(BusinessDate::month)
            .map_err(|_| invalid())
    }
}

impl fmt::Display for BusinessMonth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}", self.0.year(), self.0.month())
    }
}

macro_rules! serialize_as_text {
    ($ty:ty) => {
        impl Serialize for $ty {
            fn serialize<S: Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                String::deserialize(deserializer)?
                    .parse()
                    .map_err(serde::de::Error::custom)
            }
        }
    };
}

serialize_as_text!(BusinessDate);
serialize_as_text!(BusinessMonth);

impl super::LocalDay {
    /// The civil date of this local day, for a date-keyed resource.
    pub fn business_date(&self) -> Result<BusinessDate> {
        self.date.try_into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::TimeZone;

    #[test]
    fn jiff_dates_respect_the_business_calendar() {
        use jiff::civil::date;
        for civil in [date(1, 1, 1), date(2024, 2, 29), date(9999, 12, 31)] {
            let day = BusinessDate::try_from(civil).unwrap();
            assert_eq!(Date::from(day), civil);
            assert_eq!(Date::from(day.month().last_day()), civil.last_of_month());
        }
        for civil in [date(0, 1, 1), date(-1, 12, 31)] {
            assert!(BusinessDate::try_from(civil).is_err());
        }
    }

    #[test]
    fn date_keys_and_wire_text_round_trip() {
        for (text, key) in [
            ("0001-01-01", 10101),
            ("2024-02-29", 20240229),
            ("9999-12-31", 99991231),
        ] {
            let day = BusinessDate::from_key(key).unwrap();
            assert_eq!(day.key(), key);
            assert_eq!(day.to_string(), text);
            let value = serde_json::json!(day);
            assert_eq!(value, text);
            assert_eq!(serde_json::from_value::<BusinessDate>(value).unwrap(), day);
        }
        for key in [0, -1, 20230229, 20241232, 20241301, i64::MAX] {
            assert!(BusinessDate::from_key(key).is_err());
        }
        for text in [
            "2025-02-29",
            "2024-2-29",
            "0000-01-01",
            "2024-02-29T00:00Z",
            "20240229",
        ] {
            assert!(text.parse::<BusinessDate>().is_err());
        }
    }

    #[test]
    fn month_bounds_and_local_day_use_the_civil_calendar() {
        for (text, last) in [
            ("2024-02", 20240229),
            ("2025-02", 20250228),
            ("2026-12", 20261231),
        ] {
            let month: BusinessMonth = text.parse().unwrap();
            assert_eq!(month.first_day().key(), last / 100 * 100 + 1);
            assert_eq!(month.last_day().key(), last);
            assert_eq!(serde_json::json!(month), text);
        }
        for text in ["2024-2", "2025-13", "2025-01-01", ""] {
            assert!(text.parse::<BusinessMonth>().is_err());
        }
        let day = TimeZone::parse("Europe/Warsaw")
            .unwrap()
            .day("2026-03-29")
            .unwrap();
        assert_eq!(day.hours(), 23.0);
        assert_eq!(day.business_date().unwrap().key(), 20260329);
    }
}
