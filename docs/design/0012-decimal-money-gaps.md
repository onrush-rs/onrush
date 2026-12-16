# ADR 0012 — Closing the gaps in `Decimal` (money) support

- Status: **accepted** (2026-12-09). The maintainer approved the direction: fix each finding of
  the POS dogfooding run "airtight". Section 6 lists the open questions and how this ADR decided
  them. "Implementation deviations" (the last section) records where the code differs.
- Snapshot: file and line references are for `main` at `cc074348` (release 0.29.0 plus the
  hook and hot-reload fixes).
- Source: `scratch-pos/NOTES.md`, steps 3 and 5 (five findings, listed in section 1).
- Related: ADR 0006 (writability classes), ADR 0004 (`ActionInput`).

## 0. Decision in one paragraph

Five changes, no storage change and no data migration.

1. **`Decimal` is an `ActionInput` type already** (since 0.28). The dogfood app read the types
   list of `AGENTS.md`, which forgot it. Fix the text, and add a test of the "tendered amount"
   shape on the three edges.
2. **`#[rush(readonly, datetime)]` and `#[rush(readonly, decimal)]` compile.** The refusal
   assumed that `datetime` and `decimal` cast client input. On a `readonly` column they only
   choose how the column reads and shows. The other refusals stay.
3. **SQLite compares, sorts and sums a `Decimal` exactly.** The raw-SQL renderer turns a decimal
   kept as `TEXT` into six integer "key chunks" with SQL string functions. Tuple comparison of
   the chunks is the numeric order, whatever the scale. `SUM` adds the chunks in SQL and
   finishes in Rust. The query builder runs such a query in two steps (keys by raw SQL, rows by
   key through Toasty). Every refusal of 0.28 goes away, on both backends the same answers.
4. **The client list takes operators**: `filter[f][gt|ge|lt|le|ne|in]` on number, decimal and
   date-time columns (and `ne`, `in` on all), typed, in the OpenAPI parameters and in the MCP
   tool schema. `filter[f]` also works on `datetime` and `#[rush(decimal)]` columns now.
5. **`#[rush(scale = N)]` fixes the places of a `Decimal` field.** A write with more places is a
   field error (`too_many_decimals`), never a rounding. A write with fewer places is padded
   (`2.2` is stored as `2.20`). The serialized value always has `N` places. Templates get two
   filters, `{{ x | decimal(2) }}` and `{{ x | money }}`, for values without a declared scale.

## 1. What exists

### 1.1 `Decimal` as an action input (finding 3.4)

`InputType for Decimal` is `crates/onrush-orm/src/input.rs:552`. The derive accepts it
(`crates/onrush-macros/src/action_input.rs:148`, "`String`, `i64`, `f64`, `bool`, `Decimal`, ...").
The tests are `tests/decimal_action.rs` and the PostgreSQL lane `postgres_decimal_action_inputs`.
The only gap is prose: the types list of `AGENTS.md` ("Struct arguments") and the chapter
summary in `docs/src/attribute-reference.md:76` name it, but `AGENTS.md` does not. A reader who
trusts `AGENTS.md` writes a `String` and parses it.

### 1.2 `readonly` with `datetime` or `decimal` (finding 3.12 and the NOTES line)

`crates/onrush-macros/src/lib.rs:657` (before this change) refused the pair:
"`#[rush(datetime)]`/`#[rush(decimal)]` (those cast client input)". That is true for a column
that a client writes. A `readonly` column has no client input. The two markers still matter:
they choose the `FieldType` of the column in the schema (`field_specs`, `queryable_field_specs`,
`lib.rs:1257`, `lib.rs:1305`), so a `paid_at` column renders as `<time>` and filters as a date.

### 1.3 SQLite stores a `Decimal` as `TEXT` (findings 5.6 and 3.7)

- Toasty 0.12 maps `Decimal` to `numeric` on PostgreSQL and to canonical text on SQLite
  (`"-12.50"`; the scale is kept).
- Every comparison, `IN`, `order_by` and aggregate on such a column is refused:
  `query.rs` (`numeric_on_sqlite`, `ensure_not_sqlite_numeric`, the generated
  `rush_check_filter`). A client `filter[price]` or `sort=price` is a 400 (`ListQuery::apply`).
- The reason is correct: text order puts `"10"` before `"2"`, and `"1.5"` differs from `"1.50"`.
- The aggregates (`aggregate.rs`) are raw SQL that onrush renders itself (Toasty 0.12 has only
  `COUNT`). Rows come from Toasty's typed builder (`rush_query`), which cannot take a raw
  expression.

### 1.4 The client list has equality only (finding 5.8)

`ListQuery::parse` (`query.rs:1765`) knows `filter[f]=v` and `filter[f][contains]=v` on text.
`cast_scalar` (`value.rs:310`) refuses `datetime` and `#[rush(decimal)]` columns. The OpenAPI
operation (`onrush-json/src/lib.rs:1430`) lists `page`, `per_page` and `sort` only. The MCP list
tool leaves those two column kinds out of its filter schema (`onrush-mcp/src/crud.rs:777`).

### 1.5 No scale and no money filter (findings 3.1 and 3.7)

A `Decimal` keeps the scale of its input (`2.2` stays `2.2`). `cast_numeric`
(`changeset.rs:468`) never rounds. Templates have no number filter. A money app normalises in a
hook and formats by hand.

## 2. Goals and non-goals

Goals.

- The same answer from SQLite and PostgreSQL for every query that names a `Decimal`.
- No new storage format, no migration, no change to the type of a column.
- A client can filter a list by a range, on both backends, and the schema says so.
- A money field with a fixed scale that holds on every write path (HTML, JSON, MCP, actions,
  server `put`, bulk `update_all`) and reads the same everywhere.

Non-goals.

- Currency types, rounding modes on write, locale formats. Rejecting extra places is the safe
  rule for money, so write never rounds.
- `#[unique]` on a `Decimal` stays refused on SQLite (see Q3).
- A change of Toasty. No fork, no patch.

## 3. Options for finding 5.6 (SQLite order and sum)

| Option | Result | Cost |
|---|---|---|
| A. Keep the refusal, advise `i64` cents | Honest, but a newcomer's first money field is broken on the dev database | None |
| B. Store a sortable text on SQLite (fixed width, sign-flipped) | `ORDER BY` and range work in Toasty; `SUM` still needs Rust | A custom storage type, a data migration, a different column on each backend, and Toasty must own the encoding |
| C. Aggregate and sort in Rust over fetched rows | Exact | A full scan into memory, a row limit, and a second filter evaluator for every `FilterNode` (`LIKE`, `IN`, relation predicates) |
| D. Exact SQL expressions over the stored text | Exact, no storage change, one filter evaluator (the SQL one), the work stays in the database | A longer SQL text; a two-step read for rows |

**Decision: D.** B changes the data and the migration story for a development-database problem.
C needs its own filter engine. D needs neither.

### 3.1 The key

A `Decimal` has at most 29 integer digits and at most 28 fraction digits. Pad the integer part to
30 digits and the fraction to 30 digits, cut each into 3 chunks of 10 digits, and multiply every
chunk by the sign. Six `i64` values result. Tuple order of the six values is the numeric order.
`1.5` and `1.50` give the same tuple, so equality is numeric too.

SQL (SQLite), for a column `c` (`ltrim`, `instr` and `substr` exist in every SQLite 3.x):

```text
B   = ltrim(c, '-')
INT = substr(B, 1, instr(B || '.', '.') - 1)
FRC = substr(B, instr(B || '.', '.') + 1)
k_i = (CASE WHEN substr(c,1,1)='-' THEN -1 ELSE 1 END)
      * CAST(substr(substr('000…0' || INT, -30), 1 + 10*i, 10) AS INTEGER)   -- i = 0..2
k_i = (sign) * CAST(substr(substr(FRC || '000…0', 1, 30), 1 + 10*(i-3), 10) AS INTEGER) -- i = 3..5
```

The bound value gets the same six integers from Rust, bound as parameters (never interpolated).

- `col <op> value` becomes `(k0,…,k5) <op> (?,…,?)` (SQLite row values).
- `IN` becomes an `OR` of equalities, `NOT IN` its negation. A `NULL` column has `NULL` keys and
  matches nothing, as everywhere else.
- `ORDER BY col` becomes `ORDER BY k0, …, k5` with the same direction.
- `SUM` is `SUM(k0), …, SUM(k5), COUNT(col)`. Rust carries the chunks (floor division by 10^10),
  checks that the total fits a `Decimal`, and builds it. `AVG` divides by the count. `MIN` and
  `MAX` read the first text in key order. A total that a `Decimal` cannot hold is an error that
  says so, never a wrong value.

### 3.2 Rows: a two-step read

Toasty executes `rush_query(spec)`; it cannot take an expression. For a query that compares or
sorts a SQLite `Decimal`, `run_select` does this:

1. Raw SQL: `SELECT <key> FROM <t> WHERE <all filters> ORDER BY <keys> LIMIT … OFFSET …`. The
   renderer already knows every `FilterNode` (relation predicates, scopes, soft delete), so the
   owner scope and the policy filters apply in this step without a second evaluator.
2. Toasty: the rows by key (`id IN (…)`, chunks of 500), `preload` kept, then put back in the
   order of step 1.

A query without a `Decimal` comparison or sort takes the old path unchanged. `count` is one raw
`SELECT COUNT(*)`. The same two functions serve `Query`, the transaction readers
(`select_on`, `count_on`) and `paginate`. PostgreSQL never takes this path (a native `numeric`).

## 4. Decisions

- **D1. `Decimal` as an input needs no code.** Fix `AGENTS.md`, the generated `AGENTS.md.in`
  and the chapter text. Add a test of a tendered amount with a scale (see D5).
- **D2. `readonly` combines with `datetime` and `decimal`.** The refusal is removed. These stay
  errors, each with a reason: `readonly` with `private`, `actor`, `skip`, `parent`, an
  attachment, a timestamp, `soft_delete`, the key or a relation; any constraint
  (`min`, `max`, `one_of`, ...) or `textarea` on a `readonly` field ("validates nothing", because
  the field is not client input; Q2 explains why `scale` is not such a constraint).
- **D3. SQLite runs every `Decimal` query exactly** (section 3). The refusals and the 400s are
  removed. `#[unique]` on a `Decimal` stays refused at boot on SQLite (Q3).
- **D4. Operators on the client list.** `filter[f][ne]`, `[in]` (comma list, at most 100) on
  every column; `[gt]`, `[ge]`, `[lt]`, `[le]` on `Integer`, `Float`, `Numeric`, `Decimal`
  (minor units) and `DateTime` columns. Text, bool and uuid have no order for a client (a text
  order depends on the collation; a uuid order is not a user concept). The value is cast like a
  form value: a date-time takes `2026-07-04T12:00`, a date or epoch seconds; a minor-units
  column takes `12.34`; a `Decimal` takes exact text; NaN and infinity are a 400. A range is
  two parameters (`filter[price][ge]=5&filter[price][lt]=10`). The OpenAPI list operation gets
  one parameter per field and operator; the MCP list tool takes `{"price": {"gt": "5"}}`,
  `{"in": [..]}`.
- **D5. `#[rush(scale = N)]`** (0 to 28) on `Decimal` and `Option<Decimal>`, and on a
  `Decimal` field of an `ActionInput`.
  - **Write.** A new rule, `validate_decimal_scale`, runs in `rush_validate_fields`. That is
    the place where every write path already re-runs the field rules, also after the hook. A
    value with at most `N` significant places is padded to exactly `N`
    (`Value::Decimal(2.20)`). A value with more is the field error `too_many_decimals`
    (`has more than N decimal places`). A value that cannot be padded without leaving the
    96-bit range is `number_too_large`. The rule is idempotent.
  - **Which columns.** All writable decimals, `readonly` and `private` ones included: the
    point is that a server `put(Order::TOTAL, x)` is normalised too. `scale` is not a
    client-input constraint, so it is allowed where `min` is not.
  - **Read.** The derived `Serialize` pads a scaled field to `N` places
    (`ScaleDecimal::with_scale`). A stored value with more places (a row from before the
    declaration) is shown as stored: a read never rounds. This also hides the PostgreSQL
    driver quirk that reads `0.00` as `0`.
  - **Schema.** `Constraint::Scale(u8)`. JSON Schema and MCP: `pattern` with `{1,N}` and the
    words "exactly N decimal places". OpenAPI adds `x-scale`. The HTML form input gets the
    same pattern (`Field::places`). Bounds with more places than the scale are a compile error.
  - **No storage change.** A scaled column is the same column. A comparison is exact whatever
    the stored text.
- **D6. Template filters** `decimal(places=2)` and `money(symbol="")` in the stdlib of
  `onrush-view`. They read what a `Decimal` serializes to (a string) or a whole number, print
  nothing for `none`, and refuse a float. They round half away from zero. `money` also groups
  thousands with `,`. They are for values that have no declared scale (a computed sum).

## 5. Exact API

```rust
// onrush-orm
pub enum Constraint { /* … */ Scale(u8) }                       // non_exhaustive: no break
impl RawChangeset { pub fn validate_decimal_scale(self, field: impl AsRef<str>, places: u32) -> Self }
pub fn fit_scale(value: Decimal, places: u32) -> Option<Decimal>
pub fn filter_operators(ty: FieldType) -> &'static [&'static str]
pub const MAX_FILTER_IN: usize = 100;
#[doc(hidden)] pub trait ScaleDecimal { fn with_scale(&self, places: u32) -> Self }
// Resource (doc(hidden)): rush_check_filter is replaced by
fn rush_decimal_filter(node: &FilterNode) -> bool
// onrush-view
impl Field { pub fn places(self, places: u8) -> Self }          // exact_decimal input pattern
```

```rust
#[onrush::resource]
struct Line {
    #[key] #[auto] id: Uuid,
    #[rush(required, scale = 2, min = 0.01, max = "999.99")] price: Decimal,
    #[rush(readonly, scale = 2)] total: Decimal,       // a server `put` is padded and checked
    #[rush(readonly, datetime)] paid_at: Option<i64>,  // epoch seconds, shows as <time>
}
```

```jinja
{{ line.price | money("EUR ") }}   {# EUR 1,234.50 #}
{{ sum | decimal(2) }}             {# 1234.50 #}
```

`GET /api/lines?filter[price][ge]=5&filter[price][lt]=10&filter[paid_at][ge]=2026-07-01&sort=-price`

## 6. Open questions, decided

- **Q1. Round on write instead of rejecting?** No. Rounding a client amount hides a mistake
  (`1.005`), and money code wants the error. A caller who wants rounding rounds in a hook or
  before `put`.
- **Q2. Is `scale` a "dead constraint" on a `readonly` field?** No. The dead-constraint rule
  exists because client input never reaches a `readonly` field, so a validation would check
  nothing. Field rules do run again on a server `put`, and `scale` changes that value. So
  `scale` is allowed on `readonly` and `private` fields. `min`, `max` and `one_of` stay refused
  there. This also answers the second half of finding 3.12 only in part: the rule stays for
  `one_of`, because moving that rule is a separate decision.
- **Q3. Allow `#[unique]` on a scaled `Decimal` on SQLite?** Not now. A scaled column would store
  one text per value, but the boot check cannot know that a row written by another tool did
  not store `1.5`. The refusal stays and its text now points at `#[rush(scale)]` plus a
  check in a hook.
- **Q4. A row limit for the SQLite aggregates?** Not needed. `SUM`, `AVG`, `MIN`, `MAX` and
  `COUNT` run in the database and return one row. The two-step read fetches keys with the
  query's own `LIMIT`; an unbounded `.all()` loads all rows as it does for any column.
- **Q5. Which operators on text?** `ne` and `in` and `contains`. No `gt` on text: the order is
  the collation of the database, which differs between SQLite and PostgreSQL.
- **Q6. Is the money filter a breaking change?** No. New names in the template stdlib. An app
  that registered its own `decimal` or `money` filter keeps working, because `template_env`
  hooks run after the stdlib and replace it.

## 7. Error messages users will see

```text
price: has more than 2 decimal places                       (too_many_decimals, 422)
filter[price][gt] is not a valid decimal number (got "x")   (400)
filter[name][gt] needs a number, decimal or date-time field, but `name` is not one   (400)
filter[price][in] takes at most 100 values, got 150         (400)
filter[price][like] is not a supported operator (supported: `ne`, `in`, and on number, decimal and date-time fields `gt`, `ge`, `lt`, `le`, and on text fields `contains`)
#[rush(scale = N)] fixes the decimal places of a `Decimal` field: declare the field as `Decimal` or `Option<Decimal>`. For an `i64` of minor units (cents), `#[rush(decimal)]` already means two places
`min = 0.001` has more decimal places than `scale = 2`: no value of this field can equal it
the sum of this `Decimal` column is outside the range of a `Decimal` (at most 28 digits, about 7.9e28)
```

## 8. Migration impact

Breaking changes (pre-1.0, no shims):

- **A SQLite `Decimal` query no longer fails; it answers.** An app that matched the old error
  text (`is not supported on SQLite`) must drop that match. `#[derive(Resource)]` output
  changes: `rush_check_filter` (doc-hidden) is now `rush_decimal_filter`. Only a hand-written
  `impl Resource` that overrode the hidden method is affected.
- **A client `filter[f]=...` on a `datetime` or `#[rush(decimal)]` column was a 400 and now
  filters.** The MCP list tool schema lists those fields now.
- **`Constraint` has a new variant.** It is `non_exhaustive`: a `match` already has a `_` arm.
- **A scaled field serializes padded.** Only a field that declares `scale` changes.

No data migration. No `rush db diff` change: the column type is the same. `rush db schema` shows
`scale=N` in the constraint list.

## 9. Test plan

- Unit: key order and scale-independence, chunk carry, range overflow (`decimal_text`); the
  `decimal` and `money` filters; `fit_scale`.
- SQLite and PostgreSQL, same cases (`common/decimal_cases.rs`): `exercise_queries` and
  `exercise_query_edges` compare 14 values (negatives, mixed scales, `±7.9e28`, `±1e-28`) with a
  Rust oracle, for `eq`, `ne`, `gt`, `ge`, `lt`, `le`, `IN`, `NOT IN`, `OR`/`AND`, both sort
  directions, `limit`/`offset`, `paginate`, `first`, `count`, `sum`, `avg`, `min`, `max`, a
  client list, a bulk update and a bulk destroy.
- Scale (`common/decimal_scale_cases.rs`, both backends): create, update, `put` on readonly and
  private columns, `update_all`, an action input, legacy rows, schema output.
- Client list: operators, errors and ranges on `Integer`, `Float`, `Numeric`, `Decimal`,
  `DateTime` in `onrush-json` and `onrush-mcp`, plus the OpenAPI and MCP schema snapshots.
- Macro: trybuild cases for `scale` on a non-decimal, a bound with too many places, and a pass
  case for `readonly` with `datetime` and `decimal`.
- Verify by removal: the SQLite key rendering, the scale rule and the operator parsing each
  revert and their tests fail.

## 10. Implementation deviations

- **The MCP filter schema has a value hint.** A `datetime`, `#[rush(decimal)]` or `Decimal`
  filter value carries a `description` that shows its format (`"2026-07-04T12:00:00Z"`,
  `"19.99"`). Section 5 did not list it.
- **`filter_operators` and `MAX_FILTER_IN` are public** (`onrush::orm`). The JSON API and the
  MCP list tool read them to build their schemas, so the parser and the two schemas cannot
  drift.
- **MCP flattens `{"in": [..]}` to the comma list** that `ListQuery::parse` reads, so both edges
  share one parser. A string item that contains a comma is a tool error, because the parser
  would split it in two. The JSON API has the same limit: an `in` value cannot contain a comma.
- **`fold_spec` and `fold_filters` lost the type parameter `R`.** They only checked the SQLite
  refusal per model. With the refusal gone, they need no model.
- **Step 2 of the two-step read checks the scope again.** It loads the rows by key with every
  top-level filter that does not compare a `Decimal` (owner, policy, soft delete, parent). A
  row that leaves the scope between the two steps is dropped. Section 3.2 had only the key
  list in step 2.
- **A SQLite `SUM` or `AVG` refuses a stored text that is not a plain decimal** (`1e5`, `+5`,
  ` 5`, written by another tool). The key would read such a text as a wrong number. Rows that
  Toasty writes are always plain. `MIN` and `MAX` return the stored text, so Rust parses it
  and refuses it there. A comparison or a sort does not check: it can place such a row
  wrongly (open item, low risk: only another tool writes such text).
- **The template filters take only a string or an integer.** `true` and a whole float (`2.0`)
  are render errors, like `1.5`. `money` reads major units: a `#[rush(decimal)]` column holds
  minor units, so the docs point at `format_decimal` for it.
