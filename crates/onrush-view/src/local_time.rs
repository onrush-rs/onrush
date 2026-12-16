//! The `local_time` and `local_date` template filters.
//!
//! `{{ sale.paid_at | local_time }}` shows an epoch-second column in the zone of the app:
//! `2026-12-03 15:05 CET`. `{{ sale.paid_at | local_date }}` shows its local date,
//! `2026-12-03`. Both print `""` for `none`. The zone is, in this order:
//!
//! 1. the argument: `{{ ts | local_time("America/New_York") }}`;
//! 2. the `rush_time_zone` value that `page_template` and `fragment` put in the context (the
//!    `RUSH_TIME_ZONE` of the app);
//! 3. `UTC`.
//!
//! `render_template`, `layout_template` and a template that a job or a mailer renders have no
//! `rush_time_zone`: they print UTC, so pass the zone as the argument there. A live view's
//! `render_template` adds it (the app zone of the socket).
//! An unknown zone name is a render error.
//!
//! With the `icu` feature and a `locale` in the render context, both filters print the date
//! pattern and the month names of that locale (`3 gru 2026, 15:05 CET`), in the same zone.

use minijinja::value::Value;
use minijinja::{Error, ErrorKind, State};
use onrush_core::time::TimeZone;

/// The instant of a template value: whole epoch seconds as a number or as digits.
fn instant(value: &Value) -> Result<Option<i64>, Error> {
    if value.is_none() || value.is_undefined() {
        return Ok(None);
    }
    if let Some(text) = value.as_str() {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        return text
            .parse::<i64>()
            .map(Some)
            .map_err(|_| not_an_instant(value));
    }
    if value.is_integer()
        && let Some(n) = i64::try_from(value.clone()).ok()
    {
        return Ok(Some(n));
    }
    Err(not_an_instant(value))
}

fn not_an_instant(value: &Value) -> Error {
    Error::new(
        ErrorKind::InvalidOperation,
        format!(
            "the local_time and local_date filters read epoch seconds (a whole number), not {value}"
        ),
    )
}

fn zone(state: &State, explicit: Option<String>) -> Result<TimeZone, Error> {
    let name = explicit.or_else(|| {
        state
            .lookup("rush_time_zone")
            .and_then(|v| v.as_str().map(str::to_string))
    });
    match name {
        Some(name) => TimeZone::parse(&name)
            .map_err(|e| Error::new(ErrorKind::InvalidOperation, e.to_string())),
        None => Ok(TimeZone::utc()),
    }
}

/// `{{ ts | local_time }}`.
pub(crate) fn local_time_filter(
    state: &State,
    value: Value,
    zone_name: Option<String>,
) -> Result<String, Error> {
    Ok(match instant(&value)? {
        Some(epoch) => crate::localize::date_time(
            &zone(state, zone_name)?,
            epoch,
            crate::money::locale_of(state).as_deref(),
        ),
        None => String::new(),
    })
}

/// `{{ ts | local_date }}`.
pub(crate) fn local_date_filter(
    state: &State,
    value: Value,
    zone_name: Option<String>,
) -> Result<String, Error> {
    Ok(match instant(&value)? {
        Some(epoch) => crate::localize::date(
            &zone(state, zone_name)?,
            epoch,
            crate::money::locale_of(state).as_deref(),
        ),
        None => String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use minijinja::{Environment, context};

    fn render(src: &str, ctx: Value) -> Result<String, Error> {
        let mut env = Environment::new();
        env.add_filter("local_time", local_time_filter);
        env.add_filter("local_date", local_date_filter);
        env.render_str(src, ctx)
    }

    // 2026-07-04 22:30:00 UTC.
    const T: i64 = 1_783_204_200;

    #[test]
    fn the_context_zone_is_the_default_and_the_argument_wins() {
        let ctx = context! { t => T, rush_time_zone => "Europe/Warsaw" };
        assert_eq!(
            render("{{ t | local_time }}", ctx.clone()).unwrap(),
            "2026-07-05 00:30 CEST"
        );
        assert_eq!(
            render("{{ t | local_date }}", ctx.clone()).unwrap(),
            "2026-07-05"
        );
        assert_eq!(
            render(r#"{{ t | local_time("America/New_York") }}"#, ctx).unwrap(),
            "2026-07-04 18:30 EDT"
        );
    }

    #[test]
    fn no_zone_means_utc_and_none_prints_nothing() {
        assert_eq!(
            render("{{ t | local_time }}", context! { t => T }).unwrap(),
            "2026-07-04 22:30 UTC"
        );
        assert_eq!(
            render("{{ t | local_time }}", context! { t => () }).unwrap(),
            ""
        );
        assert_eq!(
            render("{{ t | local_date }}", context! { t => "1783204200" }).unwrap(),
            "2026-07-04"
        );
    }

    #[test]
    fn junk_is_a_render_error() {
        assert!(render("{{ t | local_time }}", context! { t => "soon" }).is_err());
        assert!(render("{{ t | local_time }}", context! { t => 1.5 }).is_err());
        assert!(render(r#"{{ t | local_time("Mars/Base") }}"#, context! { t => T }).is_err());
    }

    #[cfg(feature = "icu")]
    #[test]
    fn icu_filters_follow_the_locale_in_the_zone_of_the_app() {
        let ctx =
            |locale: &str| context! { t => T, rush_time_zone => "Europe/Warsaw", locale => locale };
        assert_eq!(
            render("{{ t | local_time }}", ctx("pl")).unwrap(),
            "5 lip 2026, 00:30 CEST"
        );
        assert_eq!(
            render("{{ t | local_date }}", ctx("pl")).unwrap(),
            "5 lip 2026"
        );
        assert_eq!(
            render("{{ t | local_time }}", ctx("en-US")).unwrap(),
            "Jul 5, 2026, 12:30\u{202f}AM CEST"
        );
        // An explicit zone argument still wins over the zone of the app.
        assert_eq!(
            render(r#"{{ t | local_date("America/New_York") }}"#, ctx("de")).unwrap(),
            "04.07.2026"
        );
        // An unknown locale and no locale keep the English output.
        assert_eq!(
            render("{{ t | local_time }}", ctx("xx")).unwrap(),
            "2026-07-05 00:30 CEST"
        );
        assert_eq!(
            render(
                "{{ t | local_time }}",
                context! { t => T, rush_time_zone => "Europe/Warsaw" }
            )
            .unwrap(),
            "2026-07-05 00:30 CEST"
        );
    }
}
