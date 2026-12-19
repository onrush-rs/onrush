# Choosing indexes

Start with a query you run often. Suppose a team looks up reports by venue and
day, and a separate queue lists reports by status. Generate the two indexes
with the resource.

```sh
rush gen resource DailyReport venue:string day:int 'status:string{index}' --index venue,day
```

For an existing resource, edit the model directly. Put `#[index]` on one
field or `#[index(venue, day)]` on the struct. Use the generated column name
such as `venue_id` for a `venue:references` field.

```rust
use onrush::prelude::*;

#[onrush::resource]
#[index(venue, day)]
pub struct DailyReport {
    #[key] #[auto] pub id: Uuid,
    #[rush(required)] pub venue: String,
    #[rush(required)] pub day: i64,
    #[index]
    #[rush(required)] pub status: String,
}
# fn main() {}
```

The pair also supports a lookup on `venue` alone. A lookup on `day` alone
may need a different index. Repeat `--index` for more column lists. The
generator rejects unknown columns, repeated columns and redundant ordinary
prefixes. It skips the automatic reference index when a declared index
already starts with that key. Adding `{index}` alone keeps the usual field
validation. Use `#[unique]` or `#[unique(venue, day)]` when the database
must reject duplicates. A plain index allows duplicates.

## Check the plan

Use synthetic rows in development. Run the page a few times, then ask the
[dev agent](dev-agent.md) or an [introspection MCP client](introspection-observability.md)
to call `index_advice`. You can also inspect `repo.index_advice()` in Rust.

- `suggestions` lists equality lookups that took at least 10 ms on three or
  more successful reads. The third slow read logs a hint. For one column,
  place the suggested `#[index]` above the named field. For a pair or more,
  put the attribute above the struct. Field order follows the model. Choose
  the leading column based on the other lookups you need.
- `overlaps` lists ordinary indexes that share all their leading columns
  with another declared index. Review usage before removing one. A shorter
  index may be cheaper to read. Unique constraints and primary keys are
  never candidates for removal.

The advisor uses declared indexes. Check any extra indexes created by hand.
It counts pool selects and counts in development requests or an explicit
`diagnose_reads` scope. It considers one to four fields joined by equality
and AND. It skips complex filters, exact `Decimal` comparisons, raw SQL and
transaction reads. Each repo tracks up to 128 distinct slow lookups until
restart. It retains names, counts and timings. It discards parameter values.

Call `explain_query` with a single SELECT. Use made-up values because plans
can echo them.

```json
{"query":"SELECT id FROM daily_reports WHERE venue = 'demo' AND day = 12"}
```

The tool uses `EXPLAIN QUERY PLAN` on SQLite and `EXPLAIN` on PostgreSQL.
It never requests `ANALYZE`. In Rust, the same helper is
`onrush::introspect::explain_query(&state, sql).await?`. Both tools require
development mode. Compare SQLite `SCAN` with `SEARCH … USING INDEX`, or
PostgreSQL `Seq Scan` with `Index Scan` or `Bitmap Index Scan`. A small table
or a status shared by most rows may be faster to scan. Check the real
workload before paying for more storage and slower writes.

## Apply a reviewed change

A new table receives its declared indexes when it is created. For an existing
table using [managed migrations](migrations.md), generate the change.

```sh
rush db diff add_report_indexes
```

Review the SQL for the intended table and column order. Run `rush db migrate`
and repeat the plan check. If the app still uses `sync_schema`, follow the
[baseline steps](migrations.md) first. Startup checks that declared indexes
exist. The advisor never changes the database.
