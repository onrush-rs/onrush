# ADR 0025 - Grouped aggregates and one text for a `Decimal` aggregate

- Status: **proposed** (2026-12-10).
- Evidence: `scratch-pos3/COMPARISON.md`, finding R3-B3 and missing feature 1.

## 1. Context

### 1.1 `sum` of a scaled `Decimal` differed by backend (R3-B3)

`sum` of a `#[rush(scale = 2)]` column gave `5` on SQLite and `5.00` on PostgreSQL.
SQLite keeps a `Decimal` as `TEXT`. onrush sums it in six integer chunks and rebuilds the number, so the scale is lost.
PostgreSQL keeps the scale of its `numeric` inputs. `AVG` on PostgreSQL also picks a scale of its own.
`MIN` and `MAX` return the stored text of the winning row.

### 1.2 Only `group_count` groups

A sales report needs the total per payment method. Today the app loads all rows and adds them in Rust, or writes raw SQL.

## 2. Decision

### 2.1 One text rule (`finish_decimal`)

Every `Decimal` aggregate result passes through one function on both backends:

1. Parse the database value and drop trailing zeros (`normalize`).
2. If the column declares `#[rush(scale = N)]`, pad to `N` places where that loses nothing (the rule of a column read, `fit_scale`). A value that needs more places keeps them.

So `2.50 + 2.50` is `5.00` on a scaled column, and `5` on a column with no scale. `2.5` and `2.50` both give `2.5` without a scale.
`avg` runs as `SUM` and `COUNT` on both backends and divides in Rust (`Decimal`, 28 digits). PostgreSQL no longer uses its own `AVG`.
Rejected: keep the stored scale of the winning row for `min` and `max`. A tie between `2.5` and `2.50` has no defined winner, so the text would differ by backend.

### 2.2 Grouped aggregates

`group_sum`, `group_avg`, `group_min` and `group_max` take `(key, value)` and return `Vec<(key, Option<value>)>`.
The shape mirrors `group_count`: key order ascending with the `NULL` group last, filters before grouping, soft-delete exclusion and the scope of `ActorRepo::query` and `tx.query()` (all inherited, because they share `Query::prepare`).
The value is `Option` because a group whose values are all `NULL` still appears, with `None` (SQL gives `NULL`).
All of it is one `GROUP BY` statement. SQLite `Decimal` text uses the chunk sums per group. Its `MIN` and `MAX` use `ROW_NUMBER() OVER (PARTITION BY key ORDER BY chunks)`.

### 2.3 Limits

- No `HAVING`. The caller filters the returned `Vec`, or uses raw SQL.
- One key column. A group by two columns is not offered.
- Float keys stay excluded (NaN and rounding).
- A private or `skip` `Decimal` column has no declared scale in the schema lists, so it gives the shortest form.

### 2.4 Extension point: the key is a `GroupKey<R>`

The key parameter of `group_count` and the four new methods is `impl GroupKey<R>`, not a `FieldRef`.
`GroupKey<R>` is a sealed trait with an associated `Key` type and a crate-private `GroupSpec` enum (`#[non_exhaustive]`, one variant today: `Column(name)`).
A `FieldRef` to a `GroupableField` implements it.
A later release can add a computed key, for example `DayOf(Payment::PAID_AT, tz)` that renders `date(paid_at, 'unixepoch', tz)` or `(to_timestamp(paid_at) AT TIME ZONE tz)::date`, as one more implementor and one more `GroupSpec` variant.
The render step then writes the key expression in `SELECT`, `GROUP BY` and `ORDER BY`. Callers that pass a column handle do not change.
Not implemented now.

The one source break: `group_count::<T, W>(..)` with explicit generic arguments. No known caller writes it.

## 3. Consequences

- The text of a `Decimal` aggregate changes where it differed (a Breaking entry and an upgrade section).
- `avg` on PostgreSQL no longer uses native `AVG`. It reads `SUM` and `COUNT`. The cost is the same.
- The grouped `Decimal` paths run on both backends in one shared test (`tests/common/agg_decimal_cases.rs`).
- An `avg` whose exact sum passes the 96-bit range of a `Decimal` is an error that names the value, on both backends. PostgreSQL native `AVG` used to answer it.
