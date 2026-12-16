# ADR 0030 - The app time zone, local days and a day grouping key

- Status: **proposed** (2026-12-10).
- Evidence: `scratch-pos3/COMPARISON.md`, section E, missing feature 2.

## 1. Context

A shop has a local day. onrush stored every date-time as UTC epoch seconds and showed it as UTC.
"Today" was UTC midnight, so a Warsaw shop closed its day at 01:00 or 02:00. A report "sales for each day" had to load the rows and bucket them in Rust.

## 2. Decision

### 2.1 One zone for the app

`Config::time_zone` is a `TimeZone` (`onrush_core::time`, re-exported as `onrush::time`).
`RUSH_TIME_ZONE` sets it (an IANA name, default `UTC`). `Config::with_time_zone(name)` sets it in code.
An unknown name is an error at boot, and the message names the variable.
`AppState::time_zone()`, `AppState::today()` and `Conn::time_zone()` read it.

The type wraps `jiff::tz::TimeZone`. The workspace already used `jiff`, so this adds one crate (`jiff-tzdb`, the bundled database).
The database is bundled (`tzdb-bundle-always`), not read from the host. A container with no `/usr/share/zoneinfo` gives the same answer as a laptop.
Rejected: `chrono-tz`. The workspace dropped `chrono` (RUSTSEC-2026-0543).

Storage does not change. The zone changes how onrush **shows** an instant and how a **day** is cut.

### 2.2 Display

The derived pages, the admin (it shares the engine) and the `local_time` and `local_date` template filters print `YYYY-MM-DD HH:MM ABBR` in the app zone.
`<time datetime>` keeps the UTC instant, so a script or a feed reader reads the same value in every zone.
The abbreviation follows the instant (`CET` in winter, `CEST` in summer).
`page_template` and `fragment` put `rush_time_zone` in the context. The filters read it. A template that a job or a mailer renders has no zone: the filters take it as an argument (`{{ ts | local_time("Europe/Warsaw") }}`).
`UTC` prints as before (`2026-12-03 14:05 UTC`), so an app that does not set a zone sees no change.

`crud::record_table` and `crud::record_details` keep printing UTC. New `record_table_in` and `record_details_in` take the zone.

### 2.3 Local days

`TimeZone::day("2026-03-29")`, `TimeZone::today()` and `TimeZone::day_containing(epoch)` return a `LocalDay`.
`LocalDay::range()` is the half-open range `start..end` of epoch seconds. `next()` and `previous()` step by calendar days.
The start of a day is the first instant of that date (a gap that skips midnight moves the start to the transition). So a day is 23 or 25 hours long on a clock change, and two adjacent days share one boundary.
A filter reads `col.ge(range.start)` and `col.lt(range.end)`.

`TimeZone::parse_local` reads a zone-less `YYYY-MM-DD[THH:MM[:SS]]` as local time. A skipped time takes the later instant. A repeated time takes the earlier one. `TimeZone::read_local` returns `LocalTime::Skipped` for a skipped time instead. A value with an offset or a `Z` is not zone-less: both return `None`.

### 2.4 HTML forms

A `datetime-local` input has no zone. The HTML edge shows and reads it in the app zone, so the page and its form agree:

- `form_for`, `form_for_record` and the derived and admin forms fill the input with `TimeZone::format_input` (seconds only when the local second is not `0`, with `step="1"`).
- The derived `create`, `update` and action engines convert each zone-less `#[rush(datetime)]` value (columns and action inputs) to epoch seconds in the app zone before the changeset casts it. The re-rendered form keeps the text that the user typed.
- A local time that a clock change skips is a field error (`skipped_local_time`). A local time that happens twice is the earlier instant. An edit form that the user saves unchanged keeps the stored instant: the update compares each input with the stored value as the form showed it. Without that rule, saving the second `02:30` of the autumn change would move it one hour back.
- A plain number, a value with an offset or a `Z`, and junk pass to the changeset unchanged.
- A hand-written controller calls `conn.local_input::<R>()` (create) or `conn.local_input_for(&record)` (update). `conn.input()` stays raw, so the changeset reads a zone-less value as UTC. This is the one trap: a controller that renders `form_for` and passes `conn.input()` stores a time that is off by the offset of the zone.
- The changeset does not know the zone. JSON and MCP are machine edges: a zone-less value is UTC there, and the output is epoch seconds (MCP: a UTC string). A client that means a local time sends an offset.

Rejected: a zone in `Repo` or in the changeset. Every edge would then read local time, and a JSON client would get a result that depends on the server configuration.

### 2.5 A day grouping key

`FieldRef::local_day(&tz)` is a `GroupKey` (ADR 0025) for an `i64` or `Option<i64>` column. The key is the text `YYYY-MM-DD`. Keys sort as dates, with the `NULL` group last.
The bucket is one `GROUP BY` statement on both backends:

- PostgreSQL: `to_char(to_timestamp(col) AT TIME ZONE 'Europe/Warsaw', 'YYYY-MM-DD')`. The zone name is checked for the characters of an IANA name before it enters the statement text. It cannot be a bind parameter, because `GROUP BY` and `SELECT` must hold the same expression.
- SQLite: it has no tz database. The statement holds the offset changes of the zone as a balanced `CASE` tree (a binary search), and reads `date(col + offset, 'unixepoch')`. The table covers 1970 to 2100 (about 260 changes for a zone with daylight saving time, so about 9 comparisons for each row; none for `UTC`). A flat `CASE` was 6 times slower on 200 000 rows. An instant outside that range takes the nearest known offset, so it can differ from PostgreSQL.

A test asserts that both backends give the same buckets, on the 23 and 25 hour days, and that each bucket equals the `LocalDay::range` filter of its date. A second test puts rows one second before, at and after each clock change of 2025 and 2026 in six zones (a change at local midnight, a 30-minute change, a 45-minute offset, a southern zone) and compares each bucket with `TimeZone::day_containing`.
The `tzdata` of the PostgreSQL server and the one that onrush bundles can differ for a zone that changed its rules lately. Keep both current.

## 3. Not done

- **A zone for each user.** It would add a `TimeZone` to the request: a column on the user, read by the session middleware next to the app zone and put in the context as `rush_time_zone` (the filters already read it). `Conn::time_zone()` would answer the zone of the viewer, and the app zone would stay the default and the zone of a day boundary for shared reports. No API in this ADR needs a change for it.
- **Mailer, job, live view and introspect pages**, and `render_template` and `layout_template`, have no zone in their context: the filters print UTC there unless the template names a zone.
- A day key for a column that is not epoch seconds, and a week or month key.

## 4. Consequences

- A new public field, `Config::time_zone`. A `Config { .. }` literal needs it (a Breaking line and an upgrade section).
- `jiff` gains `tz-fat` and `tzdb-bundle-always`: about 450 KiB of data in the binary.
- `GroupSpec` has a second variant, so the ADR 0025 extension point is used as planned. No call that passes a column changes.
