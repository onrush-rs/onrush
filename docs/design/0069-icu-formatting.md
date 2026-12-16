# ADR 0069: Locale-aware numbers, money and dates (ICU4X)

Status: accepted (0.40).

## Context

Run 11 built a Polish app. Fluent translated its text, but every number and date still printed the English way: `1,234.50` and `2026-12-03 15:05 CET`. The filters `decimal`, `money`, `local_time` and `local_date`, and the derived pages and the admin, ignored the locale of the request.

## Decisions

1. **ICU4X, behind the opt-in feature `i18n-icu`.** The facade feature forwards to `onrush-view/icu` and `onrush-web/icu`. We depend on `icu_decimal`, `icu_datetime`, `icu_locale`, `icu_provider` (feature `sync`), `fixed_decimal` and `jiff-icu`, not on the `icu` umbrella. All are optional. Without the feature, `cargo tree -p onrush` has none of them and the output is byte for byte what it was.
2. **One module, two layers.** `onrush_view::localize` is always compiled. It has `decimal`, `date_time`, `date` and the `ENABLED` const. They take `Option<&str>`, the language tag. Without the feature they ignore it. `onrush_view::icu` (feature only) owns the formatters. The filters, the derived pages and the admin call the same functions, so they cannot drift.
3. **Which locale.** The filters read the `locale` value of the render context, the one that `t()` and live views read. The derived pages read the locale of the request, but only when a resolver chose it (`ErrorLocale::is_resolved`). The default locale of an app with no resolver is a plain `en` and it is not a choice, so those pages keep the English output. A resolver that answers `en` is a choice: with the feature the page prints `Dec 3, 2026`.
4. **Exact numbers.** A `Decimal` is rounded to the `places` that the caller asks for (half away from zero, as before), written as text with that many places, and parsed by `fixed_decimal`. No `f64` is involved. A test goes through the 28-digit maximum. Padding (`2.2` is `2,20` in Polish) comes from the text. A value that rounds to zero has no sign, as before.
5. **Grouping.** `decimal` never groups, as before. `money` and the derived pages group as CLDR says. `GroupingStrategy::Always` is the same as `Auto` for `DecimalFormatter`, so Polish prints `1234,50` and `12 345,50` (minimum grouping digits 2). We keep that: it is the locale's rule.
6. **Money: the number is local, the symbol is the app's.** ICU4X has currency formatting only in `icu_experimental`, which is outside the semver promise of ICU4X. We do not depend on it. Also onrush does not know the currency of an amount: a column is a number. So `money` formats the number with the locale and prints the symbol that the template gives. The symbol goes before the amount (as before) or, with `after=true`, after it with a no-break space. The side is a choice of the app, because CLDR's currency patterns are the data that we do not have. The alternative was to keep `money` neutral: it would then ignore the separators, which is the main point.
7. **Dates.** `local_time` and `local_date` take the civil date and time of the instant in the app zone from jiff (`TimeZone::local_datetime`), convert it with `jiff-icu`, and format it with `YMD::medium()` (with `hm` for a time). The zone abbreviation is the one that the filter always printed (`CET`). ICU zone names need extra zone data and a map from IANA names, and they print `GMT+1` for some locales, so we do not use them. The calendar follows the locale (a Thai locale prints the Buddhist year).
8. **Unknown locales fall back to English, never fail.** A tag that does not parse, an empty tag, `und` and a language that the compiled data lacks give `None`, and the caller prints the English output. ICU4X would print the root locale (`2026 M12 3`). The test is the date: a locale is known when its medium date differs from the root date. A probe of one data key is not enough, because the compiled data stores a locale only where it differs from its parent: the decimal symbols of `ja`, `zh`, `ko` and `th` are the root symbols, but their dates are their own.
9. **Cache.** One `Formatters` per locale, built on the first use and kept in a process-wide map behind an `RwLock`. The key is the canonical tag, so `pl_PL`, `PL-pl` and `pl-PL` are one entry. A tag that does not parse, or that is longer than 64 bytes, is not kept. A known locale with no data is kept as `None`. The map holds at most 64 locales. A tag can come from a client (a template that puts `?lang=` in `locale`), so past the bound a new tag is built for that call only and is not kept: memory stays bounded, and such a call pays the build cost. The formatters are `Send + Sync` because `icu_provider` has its `sync` feature on. A render of a cached locale never builds a formatter.
10. **Data.** We use the compiled (baked) data of the ICU4X crates, all locales. See the measurements.
11. **Not in this change.** Locale-aware input (a form that reads `12 345,50`) is a follow-up. The `datetime` attribute of `<time>`, CSV and JSON stay ISO 8601 and `1234.50`: they are for programs.

## Measurements

Release build of `examples/blog` (`lto = "thin"`, `codegen-units = 1`), 4 shared CPUs, `-j 2`.

| Build | Binary (unstripped) | Wall time |
|---|---|---|
| without `icu`, cold (all dependencies) | 30,393,248 bytes | 246 s |
| without `icu`, after a change to `onrush-view` (the same downstream rebuild) | same | 155 s |
| with `icu` (adds the ICU4X crates and the same downstream rebuild) | 31,698,504 bytes | 215 s |

The feature adds **1.30 MB (+4.3%)** to the binary and about **60 s** of one-time compile time on this machine (215 s against 155 s for the same downstream rebuild). The size is below our 5 MB limit. The compile time is above our 30 s limit, but it is paid once per dependency cache, not on each build: the ICU4X data crates are dependencies that Cargo keeps. We therefore ship the simple path (all baked data) and record the cheaper path under Consequences. The measure is the whole blog, with thin LTO, so unused locale data of the field sets that we do not call is already dropped by the linker.

## Consequences

- An app that turns the feature on pays the binary size above. It cannot trim the data per locale with the tools that ICU4X ships today without a custom data crate (`icu4x-datagen` and a build step in the app). We did not ask apps for that.
- A cheaper path, if the size matters: generate a data blob for the locales of the app with `icu4x-datagen`, turn off `compiled_data` of the three ICU crates, and load the blob once at boot (`BlobDataProvider`). It needs one new `Onrush` builder call and a docs chapter. We left it for a request.
- The locale of the page is the tag that the resolver returns. A resolver that returns `pl-PL` and one that returns `pl` print the same.
