//! The `decimal` and `money` template filters (ADR 0012).
//!
//! `{{ price | decimal(2) }}` shows an exact decimal with a fixed number of places.
//! `{{ price | money }}` shows it as an amount: two places, a thousands separator and an
//! optional symbol (`{{ price | money("EUR ") }}`). Both read what a `Decimal` serializes to
//! (a string such as `"19.9"`) or a whole number, and print `""` for `none`. A float is an
//! error: it is already inexact, so no format can make it exact. Rounding is half away from
//! zero (`2.675` is `2.68`). To refuse extra places at write time instead, declare
//! `#[rush(scale = N)]` on the field.
//!
//! With the `icu` feature and a `locale` in the render context, both filters print the digits
//! and the separators of that locale (`12 345,50` in Polish). `money` puts the symbol that the
//! app gives before the amount, or after it with `after=true`: ICU4X knows no currency
//! symbols in its stable crates (ADR 0069). Without a locale the output is the English
//! output.

use crate::localize;
use minijinja::value::Kwargs;
use minijinja::value::Value;
use minijinja::{Error, ErrorKind, State};
use rust_decimal::Decimal;

/// Read a template value as a decimal. `None` for `none` and an undefined value.
fn read(value: &Value) -> Result<Option<Decimal>, Error> {
    if value.is_none() || value.is_undefined() {
        return Ok(None);
    }
    if let Some(text) = value.as_str() {
        let text = text.trim();
        return Decimal::from_str_exact(text).map(Some).map_err(|_| {
            Error::new(
                ErrorKind::InvalidOperation,
                format!("`{text}` is not a decimal number"),
            )
        });
    }
    // `as_i64` alone also takes `true` and a whole float (`2.0`): check the kind first.
    if value.is_integer()
        && let Some(n) = i128::try_from(value.clone())
            .ok()
            .and_then(|n| Decimal::try_from_i128_with_scale(n, 0).ok())
    {
        return Ok(Some(n));
    }
    Err(Error::new(
        ErrorKind::InvalidOperation,
        format!(
            "the decimal and money filters read a decimal string or a whole number, not {value}: \
             a float is already inexact, so pass the `Decimal` field itself"
        ),
    ))
}

/// The language tag of the render: the `locale` value of the context (the one that `t()`
/// reads). `None` when it is absent or empty.
pub(crate) fn locale_of(state: &State) -> Option<String> {
    state
        .lookup("locale")
        .and_then(|v| v.as_str().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
}

/// `{{ x | decimal(places) }}`.
pub(crate) fn decimal_filter(
    state: &State,
    value: Value,
    places: Option<u32>,
) -> Result<String, Error> {
    let places = places.unwrap_or(2);
    if places > 28 {
        return Err(Error::new(
            ErrorKind::InvalidOperation,
            "decimal(places) takes 0 to 28 places",
        ));
    }
    let tag = locale_of(state);
    Ok(read(&value)?.map_or_else(String::new, |d| {
        localize::decimal(d, places, false, tag.as_deref())
    }))
}

/// `{{ x | money(symbol, after=false) }}`: two places, grouped, the symbol after the sign
/// (or after the amount, separated by a no-break space, with `after=true`).
pub(crate) fn money_filter(
    state: &State,
    value: Value,
    symbol: Option<String>,
    kwargs: Kwargs,
) -> Result<String, Error> {
    let after: bool = kwargs.get::<Option<bool>>("after")?.unwrap_or(false);
    kwargs.assert_all_used()?;
    let Some(d) = read(&value)? else {
        return Ok(String::new());
    };
    let tag = locale_of(state);
    let body = localize::decimal(d, 2, true, tag.as_deref());
    let symbol = symbol.unwrap_or_default();
    if after {
        return Ok(if symbol.is_empty() {
            body
        } else {
            format!("{body}\u{a0}{symbol}")
        });
    }
    // The sign is `-`, or the minus sign of the locale, after the direction marks that some
    // locales put first (`\u{200e}-` in `he` and `ar`): all stay in front of the symbol.
    let marks = body
        .find(|c| !matches!(c, '\u{200e}' | '\u{200f}' | '\u{61c}'))
        .unwrap_or(body.len());
    let sign_len = body[marks..]
        .chars()
        .next()
        .filter(|c| matches!(c, '-' | '\u{2212}'))
        .map_or(0, |c| marks + c.len_utf8());
    let (sign, rest) = body.split_at(sign_len);
    Ok(format!("{sign}{symbol}{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use minijinja::{Environment, context};

    fn render(src: &str, ctx: Value) -> Result<String, Error> {
        let mut env = Environment::new();
        env.add_filter("decimal", decimal_filter);
        env.add_filter("money", money_filter);
        env.render_str(src, ctx)
    }

    fn ok(src: &str, v: Value) -> String {
        render(src, context! { v => v }).unwrap()
    }

    #[test]
    fn filters_read_strings_ints_and_none() {
        assert_eq!(ok("{{ v | decimal(2) }}", Value::from("19.9")), "19.90");
        assert_eq!(ok("{{ v | decimal }}", Value::from(5)), "5.00");
        assert_eq!(ok("{{ v | decimal(2) }}", Value::from(())), "");
        assert_eq!(
            ok(r#"{{ v | money("EUR ") }}"#, Value::from("-1234.5")),
            "-EUR 1,234.50"
        );
        assert_eq!(ok("{{ v | money }}", Value::from("0")), "0.00");
        let err = |src: &str, v: Value| render(src, context! { v => v }).is_err();
        assert!(err("{{ v | decimal(2) }}", Value::from(1.5)));
        // A whole float and a bool are not whole numbers either.
        assert!(err("{{ v | decimal(2) }}", Value::from(2.0)));
        assert!(err("{{ v | money }}", Value::from(true)));
        assert!(err("{{ v | decimal(2) }}", Value::from("abc")));
        assert!(err("{{ v | decimal(29) }}", Value::from("1")));
    }

    #[test]
    fn money_puts_the_symbol_after_the_amount_on_request() {
        assert_eq!(
            ok(
                r#"{{ v | money("zł", after=true) }}"#,
                Value::from("-1234.5")
            ),
            "-1,234.50\u{a0}zł"
        );
        assert_eq!(ok("{{ v | money(after=true) }}", Value::from("1")), "1.00");
        assert!(render(r#"{{ 1 | money("x", nope=1) }}"#, context! {}).is_err());
    }

    #[test]
    fn a_locale_in_the_context_changes_nothing_without_the_icu_feature() {
        // With the feature, `icu_tests` below pins the Polish output instead.
        if cfg!(not(feature = "icu")) {
            assert_eq!(
                render(
                    "{{ v | money }}",
                    context! { v => "1234.5", locale => "pl" }
                )
                .unwrap(),
                "1,234.50"
            );
        }
    }

    #[cfg(feature = "icu")]
    #[test]
    fn icu_filters_follow_the_locale_of_the_context() {
        let pl = |src: &str, v: &str| render(src, context! { v => v, locale => "pl" }).unwrap();
        assert_eq!(pl("{{ v | decimal(2) }}", "2.2"), "2,20");
        assert_eq!(pl("{{ v | money }}", "12345.5"), "12\u{a0}345,50");
        assert_eq!(
            pl(r#"{{ v | money("zł", after=true) }}"#, "12345.5"),
            "12\u{a0}345,50\u{a0}zł"
        );
        // The symbol still goes before the amount by default, behind the sign.
        let neg = pl(r#"{{ v | money("zł ") }}"#, "-12345.5");
        assert!(neg.contains("zł 12\u{a0}345,50"), "{neg}");
        // Hebrew puts a direction mark before the sign: the symbol still follows the sign.
        let he = render(
            r#"{{ v | money("ILS ") }}"#,
            context! { v => "-1234.5", locale => "he" },
        )
        .unwrap();
        assert_eq!(he, "\u{200e}-ILS 1,234.50");
        let de = render(
            "{{ v | money }}",
            context! { v => "1234567.891", locale => "de-DE" },
        )
        .unwrap();
        assert_eq!(de, "1.234.567,89");
    }

    #[cfg(feature = "icu")]
    #[test]
    fn icu_filters_keep_english_without_a_usable_locale() {
        for locale in [
            Value::UNDEFINED,
            Value::from(()),
            Value::from(""),
            Value::from("xx"),
            Value::from("!!"),
        ] {
            assert_eq!(
                render(
                    "{{ v | money }}|{{ v | decimal(1) }}",
                    context! { v => "1234.55", locale => locale }
                )
                .unwrap(),
                "1,234.55|1234.6",
            );
        }
        assert_eq!(
            render("{{ v | money }}", context! { v => "1234.55" }).unwrap(),
            "1,234.55"
        );
    }
}
