//! Locale-aware numbers and dates (feature `icu`, ADR 0069).
//!
//! ICU4X formats with compiled CLDR data. One formatter set exists for each locale. It is built
//! the first time that the locale is used, then kept for the life of the process, keyed by the
//! canonical tag (`pl_PL` and `pl-PL` are one entry). The cache keeps at most 64 locales. A
//! tag past that bound (a client that sends a new tag on each request) is built for that call
//! only, so memory stays bounded.
//!
//! A tag that does not parse, or a locale that has no data of its own, gives `None`. The
//! caller then prints the English output of the filters without the feature. No input can
//! panic or fail a render here.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use fixed_decimal::Decimal as IcuDecimal;
use icu_datetime::DateTimeFormatter;
use icu_datetime::fieldsets::YMD;
use icu_datetime::input::DateTime;
use icu_decimal::DecimalFormatter;
use icu_decimal::options::{DecimalFormatterOptions, GroupingStrategy};
use icu_locale::Locale;
use jiff_icu::ConvertFrom as _;

/// The formatters of one locale.
pub struct Formatters {
    /// The form parser accepts ASCII digits and either a dot or this locale's comma.
    pub(crate) decimal_comma: bool,
    /// Digits, the decimal separator, no grouping (`1234,50`).
    plain: DecimalFormatter,
    /// The same with the grouping of the locale (`12 345,50`; Polish groups from 5 digits).
    grouped: DecimalFormatter,
    /// `3 gru 2026, 15:05`.
    date_time: DateTimeFormatter<icu_datetime::fieldsets::YMDT>,
    /// `3 gru 2026`.
    date: DateTimeFormatter<YMD>,
}

/// The formatters of each locale, keyed by the canonical tag, with a bound.
struct Cache {
    map: RwLock<HashMap<String, Option<Arc<Formatters>>>>,
    cap: usize,
}

/// The most locales that the process cache holds. An app loads a few locales, so this is far
/// more than it needs. The bound protects the process when a tag comes from a client or from
/// data (a `?lang=` value that a template puts in `locale`): each new tag past the bound is
/// built for that call only and is not kept.
const CACHE_CAP: usize = 64;

static CACHE: LazyLock<Cache> = LazyLock::new(|| Cache::new(CACHE_CAP));

/// The formatters of the language tag `tag` (`pl`, `pl-PL`, `en_GB`). `None` for an empty or
/// malformed tag, and for a locale with no data of its own (it prints the English output).
pub fn formatters(tag: &str) -> Option<Arc<Formatters>> {
    CACHE.get(tag)
}

impl Cache {
    fn new(cap: usize) -> Self {
        Cache {
            map: RwLock::new(HashMap::new()),
            cap,
        }
    }

    fn get(&self, tag: &str) -> Option<Arc<Formatters>> {
        let tag = tag.trim();
        if tag.is_empty() || tag.len() > 64 {
            return None;
        }
        // The key is the canonical tag, so `pl_PL`, `PL-pl` and `pl-PL` are one entry. A tag
        // that does not parse is not kept.
        let locale: Locale = tag.replace('_', "-").parse().ok()?;
        let key = locale.to_string();
        // A poisoned lock only means that another thread panicked while it held the lock. The
        // map itself is still valid: keep using it.
        if let Some(hit) = self.map.read().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return hit.clone();
        }
        let built = build(&locale).map(Arc::new);
        let mut map = self.map.write().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = map.get(&key) {
            return hit.clone();
        }
        if map.len() < self.cap {
            map.insert(key, built.clone());
        }
        built
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.read().unwrap_or_else(|e| e.into_inner()).len()
    }
}

fn build(locale: &Locale) -> Option<Formatters> {
    if locale.id.language.is_unknown() {
        return None;
    }
    let options = |grouping| {
        let mut o = DecimalFormatterOptions::default();
        o.grouping_strategy = Some(grouping);
        o
    };
    let plain = DecimalFormatter::try_new(locale.into(), options(GroupingStrategy::Never)).ok()?;
    let formatters = Formatters {
        decimal_comma: IcuDecimal::try_from_str("1.5")
            .is_ok_and(|sample| plain.format(&sample).to_string() == "1,5"),
        plain,
        grouped: DecimalFormatter::try_new(locale.into(), options(GroupingStrategy::Auto)).ok()?,
        date_time: DateTimeFormatter::try_new(locale.into(), YMD::medium().with_time_hm()).ok()?,
        date: DateTimeFormatter::try_new(locale.into(), YMD::medium()).ok()?,
    };
    has_data(&formatters).then_some(formatters)
}

/// A date that every locale with data prints differently from the root locale.
fn sample_date() -> jiff::civil::DateTime {
    jiff::civil::date(2026, 12, 3).at(15, 5, 0, 0)
}

/// `false` for a language that the compiled data does not hold: ICU4X would answer it with
/// the root locale (`2026 M12 3`), which is no better than English.
///
/// The test is the date of the locale. The compiled data stores a locale only where it differs
/// from its parent, so a probe of one data key is not enough: the decimal symbols of `ja`,
/// `zh`, `ko` and `th` are the root symbols. Their dates are not. Every locale with data has
/// month names or a date pattern of its own, and the root date is `2026 M12 3`.
fn has_data(formatters: &Formatters) -> bool {
    static ROOT: LazyLock<Option<String>> = LazyLock::new(|| {
        DateTimeFormatter::try_new((&Locale::UNKNOWN).into(), YMD::medium())
            .ok()
            .map(|f| f.format(&DateTime::convert_from(sample_date())).to_string())
    });
    match ROOT.as_deref() {
        Some(root) => formatters.date(sample_date()) != root,
        None => false,
    }
}

impl Formatters {
    /// `value` in the locale, with no grouping.
    pub fn number(&self, value: &IcuDecimal) -> String {
        self.plain.format(value).to_string()
    }

    /// `value` in the locale, grouped as the locale does (`12 345,50`).
    pub fn grouped(&self, value: &IcuDecimal) -> String {
        self.grouped.format(value).to_string()
    }

    /// The civil time `dt` as date and time of day, in the pattern of the locale.
    pub fn date_time(&self, dt: jiff::civil::DateTime) -> String {
        self.date_time
            .format(&DateTime::convert_from(dt))
            .to_string()
    }

    /// The civil date of `dt`, in the pattern of the locale.
    pub fn date(&self, dt: jiff::civil::DateTime) -> String {
        self.date.format(&DateTime::convert_from(dt)).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::localize::{date, date_time, decimal};
    use onrush_core::time::TimeZone;

    fn d(s: &str) -> rust_decimal::Decimal {
        s.parse().unwrap()
    }

    const NBSP: char = '\u{a0}';
    const NNBSP: char = '\u{202f}';

    #[test]
    fn numbers_follow_the_locale() {
        let f = |v: &str, tag, group| decimal(d(v), 2, group, Some(tag));
        assert_eq!(f("12345.5", "pl", true), format!("12{NBSP}345,50"));
        // Polish groups from five digits (CLDR "minimum grouping digits"): 1234 stays whole.
        assert_eq!(f("1234.5", "pl", true), "1234,50");
        assert_eq!(f("12345.5", "pl", false), "12345,50");
        assert_eq!(f("1234.5", "de", true), "1.234,50");
        assert_eq!(f("1234.5", "en-US", true), "1,234.50");
        assert_eq!(f("1234.5", "en-GB", true), "1,234.50");
        assert_eq!(f("1234.5", "fr", true), format!("1{NNBSP}234,50"));
        assert_eq!(
            f("1234567.5", "pl", true),
            format!("1{NBSP}234{NBSP}567,50")
        );
        assert_eq!(f("1234.5", "pl-PL", true), f("1234.5", "pl", true));
        assert_eq!(f("1234.5", "en_GB", true), "1,234.50");
    }

    #[test]
    fn scale_is_padded_and_never_silently_rounded() {
        assert_eq!(decimal(d("2.2"), 2, false, Some("pl")), "2,20");
        assert_eq!(decimal(d("2"), 2, false, Some("de")), "2,00");
        // The filter rounds only to the places that the caller asks for.
        assert_eq!(decimal(d("2.675"), 3, false, Some("pl")), "2,675");
        assert_eq!(decimal(d("2.675"), 2, false, Some("pl")), "2,68");
        assert_eq!(
            decimal(d("0.1234567890123456789012345678"), 28, false, Some("pl")),
            "0,1234567890123456789012345678"
        );
    }

    #[test]
    fn large_negative_and_tiny_values_are_exact() {
        let max = "79228162514264337593543950335";
        assert_eq!(
            decimal(d(max), 0, true, Some("de")),
            "79.228.162.514.264.337.593.543.950.335"
        );
        assert_eq!(
            decimal(
                d("-7922816251426433759354395033.5"),
                1,
                false,
                Some("en-US")
            ),
            "-7922816251426433759354395033.5"
        );
        // A value that rounds to zero has no sign, as in English.
        assert_eq!(decimal(d("-0.001"), 2, false, Some("pl")), "0,00");
        let neg = decimal(d("-12345.5"), 2, true, Some("pl"));
        assert!(neg.ends_with(&format!("12{NBSP}345,50")), "{neg}");
        assert!(neg.starts_with('-') || neg.starts_with('\u{2212}'), "{neg}");
    }

    /// A `#[rush(decimal)]` column holds minor units in an `i64`: both ends stay exact.
    #[test]
    fn minor_units_at_the_i64_bounds_are_exact() {
        let f = |c: i64| decimal(rust_decimal::Decimal::new(c, 2), 2, true, Some("de"));
        assert_eq!(f(i64::MAX), "92.233.720.368.547.758,07");
        assert_eq!(f(i64::MIN), "-92.233.720.368.547.758,08");
        assert_eq!(f(-1), "-0,01");
        assert_eq!(decimal(d("-0.00"), 2, true, Some("de")), "0,00");
    }

    #[test]
    fn dates_follow_the_locale_in_the_app_zone() {
        let warsaw = TimeZone::parse("Europe/Warsaw").unwrap();
        // 2026-12-03 14:05:07 UTC is 15:05 in Warsaw.
        let t = 1_796_306_707;
        assert_eq!(date_time(&warsaw, t, Some("pl")), "3 gru 2026, 15:05 CET");
        assert_eq!(date(&warsaw, t, Some("pl")), "3 gru 2026");
        assert_eq!(date_time(&warsaw, t, Some("de")), "03.12.2026, 15:05 CET");
        assert_eq!(
            date_time(&warsaw, t, Some("en-GB")),
            "3 Dec 2026, 15:05 CET"
        );
        assert_eq!(date(&warsaw, t, Some("en-US")), "Dec 3, 2026");
        assert!(date_time(&warsaw, t, Some("fr")).starts_with("3 déc. 2026, 15:05"));
        // A locale whose numbers are the root numbers still has dates of its own.
        assert_eq!(date(&warsaw, t, Some("ja")), "2026/12/03");
        assert_eq!(date(&warsaw, t, Some("zh")), "2026年12月3日");
        assert_ne!(date(&warsaw, t, Some("ko")), "2026-12-03");
        assert_eq!(decimal(d("1234.5"), 2, true, Some("ja")), "1,234.50");
        // The calendar follows the locale: Thai prints the Buddhist year (2026 + 543).
        assert!(date(&warsaw, t, Some("th")).contains("2569"));
        // The date follows the zone, not UTC: 23:30 UTC is already the next day in Warsaw.
        assert_eq!(date(&warsaw, 1_796_340_600, Some("pl")), "4 gru 2026");
    }

    #[test]
    fn an_unknown_or_malformed_locale_prints_english() {
        let warsaw = TimeZone::parse("Europe/Warsaw").unwrap();
        for tag in ["xx", "zz-ZZ", "!!", "", "  ", "und", "pl pl"] {
            assert_eq!(
                decimal(d("1234.5"), 2, true, Some(tag)),
                "1,234.50",
                "{tag}"
            );
            assert_eq!(
                date(&warsaw, 1_796_306_707, Some(tag)),
                "2026-12-03",
                "{tag}"
            );
            assert_eq!(
                date_time(&warsaw, 1_796_306_707, Some(tag)),
                "2026-12-03 15:05 CET",
                "{tag}"
            );
        }
    }

    #[test]
    fn formatters_are_built_once_for_each_locale() {
        let a = formatters("pl").unwrap();
        let b = formatters("pl").unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert!(formatters("xx").is_none());
        assert!(formatters("xx").is_none());
    }

    /// A client can send any tag. The cache keys on the canonical tag and holds at most
    /// `CACHE_CAP` of them, so a stream of new tags cannot grow the memory of the process.
    #[test]
    fn the_cache_is_canonical_and_bounded() {
        let cache = Cache::new(8);
        let a = cache.get("pl-PL").unwrap();
        assert!(Arc::ptr_eq(&a, &cache.get("pl_PL").unwrap()));
        assert!(Arc::ptr_eq(&a, &cache.get("PL-pl").unwrap()));
        assert_eq!(cache.len(), 1);
        for i in 0..40 {
            // Valid tags with data, and valid tags without data: each is new.
            assert!(cache.get(&format!("pl-x-t{i:05}")).is_some());
            assert!(cache.get(&format!("qq-x-t{i:05}")).is_none());
            assert!(cache.len() <= 8, "{}", cache.len());
        }
        // Past the bound a new tag still formats: it is built for the call only.
        let late = cache.get("de-x-late0000").unwrap();
        assert_eq!(
            late.grouped(&IcuDecimal::try_from_str("1234.5").unwrap()),
            "1.234,5"
        );
        // A tag that was kept before the bound is still shared.
        assert!(Arc::ptr_eq(&a, &cache.get("pl-PL").unwrap()));
        // A malformed or oversized tag is never kept.
        assert!(cache.get(&"a".repeat(65)).is_none());
        assert!(cache.get("!!").is_none());
        assert_eq!(cache.len(), 8);
    }

    #[test]
    fn formatters_are_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<Formatters>();
        let shared = formatters("de").unwrap();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let f = Arc::clone(&shared);
                std::thread::spawn(move || f.grouped(&IcuDecimal::try_from_str("1234.5").unwrap()))
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), "1.234,5");
        }
    }
}
