# Datasets and reports

A `Dataset` is a small table with named, typed columns. The app decides
what each row means. Use the same result for a page, a CSV download, JSON,
a read-only MCP tool or a [dashboard panel](#add-an-operator-view).

## Select resource fields

For stored data, pass the caller's `ActorRepo` and choose the fields in code.

```rust
use onrush::{data::Dataset, prelude::*};
# #[onrush::resource]
# struct Draft { #[rush(actor)] author_id: i64, title: String, ready: bool }
async fn drafts(db: ActorRepo<'_>) -> Result<Dataset> {
    Dataset::select::<Draft>(&db, "My drafts", &[
        Draft::TITLE.name(), Draft::READY.name(),
    ]).await
}

async fn index(conn: Conn) -> Result<Response> {
    drafts(conn.as_actor().await).await?.respond(&conn)
}
```

`select` checks every requested field, even when the table is empty.
A private, unknown or unreadable field fails the whole request. Normal row
policies, parent scope and soft deletes apply. Use `under` first for a scoped
child. Set any extra permission for exporting data on the route or tool.
For an agent, use `#[mcp_tool(read_only, read)]` and return
`drafts(ctx.repo().as_actor(ctx.actor())).await`.

The [publishing example](https://github.com/onrush-rs/onrush/blob/main/examples/blog/examples/publishing.rs)
also sends the same rows to a synthetic inbox. Run it from the checkout
with `cargo run --locked -p blog --example publishing`.

## Share a filtered query

Use `Selection` when a page, MCP tool and job need the same rules. The
definition holds no viewer or results. Give it a fresh scoped handle each time.

```rust
use onrush::{data::Selection, prelude::*};
# #[onrush::resource]
# struct Manuscript { #[rush(actor)] author_id: i64, title: String, ready: bool }
fn pending() -> Selection<'static, Manuscript> {
    Selection::new("Pending", [Manuscript::TITLE.name()])
        .filter(Manuscript::READY.eq(false))
        .order_by(Manuscript::TITLE, SortDir::Asc)
}

async fn index(conn: Conn) -> Result<Response> {
    pending().page(&conn.as_actor().await, conn.input()).await?.respond(&conn)
}
```

Try `?filter[title][contains]=spring&sort=-title&page=2&per_page=10`.
The database applies the app filters and the viewer’s filters together.
Caller filters and sorts can use only the selected columns. An app predicate
can use another readable field such as `ready`. Private fields, denied
fields and relation predicates are refused. Sort defaults to the app order.
The primary key breaks ties.

`page` uses the [list query syntax](json-api.md) and returns 50 rows by
default, up to 1,000 per page. HTML keeps the filters in its navigation.
CSV downloads that page. JSON includes `meta` with the scoped count,
position and previous and next flags. Use `pending().load(&db).await?`
for the whole bounded result in a job. A read-only MCP tool can use
`pending().page(&ctx.repo().as_actor(ctx.actor()), &params).await`
with a map of approved tool arguments. A downloaded page and later pages
can differ if the underlying rows change.

## Build a table from measurements

For computed data, declare the schema and push one row at a time.

```rust
use onrush::{data::{Dataset, Kind}, prelude::*};
# fn main() -> Result<()> {
let mut probes = Dataset::new("Service checks", [
    ("host", Kind::Text), ("reachable", Kind::Bool), ("latency_ms", Kind::Float),
])?;
probes.push(["api-1".into(), true.into(), 12.5.into()])?;
probes.push(["api-2".into(), false.into(), None::<f64>.into()])?;
assert!(probes.rows()[1][2].is_null());
# Ok(())
# }
```

`new` accepts any nonempty list of columns. Names must be nonblank and
unique ignoring ASCII case. `push` checks the width and types before adding
a row. Each column accepts null. Use `Text`, `Bool`, `Int` (i64), `Float`
(finite f64), `Uuid` or `Decimal`. Resource timestamps use epoch seconds and
integer amounts keep their original units.

**Hand-built rows are trusted.** Onrush cannot tell which fields a computed
value came from. Check access before computing it. Never pass a raw model or
share a cached result across viewers. Both constructors enforce a maximum
of 1,000 rows. Use a [streaming CSV export](json-api.md#csv-export) for a large list.

## Serve the same answer

| Request | Result |
|---|---|
| `/drafts` | HTML table, optional summary and download links |
| `/drafts?format=csv` | Spreadsheet-safe headers and data rows |
| `/drafts?format=json` | Title, optional summary, ordered columns and rows |

`respond` sets `Cache-Control: private, no-store`. For a custom page, pass
`data.table()` to the template and print `{{ table }}`. JSON and MCP carry
each column as `{"name":"ready","kind":"bool"}`. Each row is an array in
column order. UUIDs and exact decimals use strings. Use JSON to distinguish
null from empty text. CSV protects formula-like text. A summary is display
text supplied by the app and stays out of CSV and SQL.

## Group, count and sum

The [purchasing example](https://github.com/onrush-rs/onrush/blob/main/examples/blog/examples/purchasing.rs)
computes line amounts on the server and checks two buyers through HTTP and MCP.
Its `by_supplier` function builds a dataset from a grouped query.

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Purchase { #[rush(actor)] buyer_id: i64, supplier: String, month: String, amount_cents: i64 }
# async fn groups(db: ActorRepo<'_>, month: String) -> Result<()> {
let groups = db.report(Purchase::SUPPLIER)?
    .filter(Purchase::MONTH.eq(month))?
    .order_by_total(SortDir::Desc)
    .sum(Purchase::AMOUNT_CENTS)
    .await?;
# let _ = groups;
# Ok(())
# }
```

The query checks the key, direct filters and amount against the viewer's
field rules. A local day can also be the key. One statement counts rows
and sums an integer or exact decimal. A null value contributes to the count.
An all-null group has a null sum. Ties keep key order and null totals come
last. More than 1,000 groups fails the query.

## Query a dataset with DuckDB

Choose how to include DuckDB. Both builds run the same queries in the app.
SQLite or PostgreSQL still stores the resources and applies the viewer's
policies. Neither build needs a DuckDB server.

| Onrush feature | Build and deployment |
|---|---|
| `duckdb` | Cargo compiles DuckDB from source. Install a C++ compiler on the build machine. The binary includes the engine. |
| `duckdb-linked` | Cargo links to a precompiled DuckDB library. Install the matching library on the build machine and in the runtime image. |

Choose only `duckdb-linked` for a fast build. Cargo combines features, so
enabling both, including through `--all-features`, compiles the bundled engine.
The Onrush checkout uses [DuckDB 1.5.6](https://github.com/duckdb/duckdb/releases/tag/v1.5.6).
Use the **libduckdb** archive for your platform. The command-line executable
alone is insufficient. Here is the Linux x86-64 setup used for this example.

```sh
mkdir -p target/duckdb
curl -fsSL --proto '=https' -o target/duckdb/duckdb.zip \
  https://github.com/duckdb/duckdb/releases/download/v1.5.6/libduckdb-linux-amd64.zip
echo 'b845005f5132a7d8180057c35e14a7626632258782f871a90861b19c1c03841b  target/duckdb/duckdb.zip' | sha256sum -c - &&
  unzip -o target/duckdb/duckdb.zip libduckdb.so -d target/duckdb
export DUCKDB_LIB_DIR="$PWD/target/duckdb"
export LD_LIBRARY_PATH="$DUCKDB_LIB_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
cargo run --locked -p blog --example purchasing --features duckdb-linked
```

`DUCKDB_LIB_DIR` tells the Rust build where to find the library.
`LD_LIBRARY_PATH` tells the Linux loader where to find it at runtime.
Keep the directory private to the build. See the [Rust binding's build
instructions](https://github.com/duckdb/duckdb-rs#notes-on-building-duckdb-and-libduckdb-sys)
for other platforms. Here is the query that both builds run.

```rust
# #[cfg(feature = "duckdb-linked")]
# async fn rank(data: &onrush::data::Dataset) -> onrush::Result<()> {
let ranked = onrush::analytics::query(data, "
    SELECT Supplier, rank() OVER (ORDER BY Cents DESC) AS position,
           sum(Cents) OVER (ORDER BY Cents DESC, Supplier) AS running_cents
    FROM dataset ORDER BY position, Supplier
").await?;
# let _ = ranked;
# Ok(())
# }
```

Run `cargo run --locked -p blog --example purchasing --features duckdb`.
The running totals on standard error are 1,000 and 1,750 cents. Standard
output still contains just the CSV.

Each call creates an in-memory table `dataset`. Column names follow the
input. Use SQL double quotes around names with spaces. Types are `VARCHAR`,
`BOOLEAN`, `BIGINT`, `DOUBLE`, `UUID` and `DECIMAL(38, scale)`. Each decimal
column uses its own largest input scale. Values that cannot fit together
fail the query. The output is another `Dataset` with text columns to preserve
every digit. Nulls stay null. Choose explicit aliases and an outer ordering.

Pass **fixed SQL from app code**. Put user filters in the scoped query.
Expose a named calculation to MCP. Never run SQL from the caller.
File access and extension loading are off. Each engine runs on a blocking
worker with one DuckDB thread and a 128 MB buffer budget. At most two run
at once per process. Inputs and results are each limited to 1,000 rows.
These bounds do not limit all intermediate work. Test expensive queries.

## Schedule a delivery

Enable `jobs`. For JSON delivery also enable `alert-webhook`. This job sends
month-to-date spending at 08:00 in the app's time zone. The app supplies
the recipient account and an approved endpoint at boot. The worker checks
access before rebuilding the report on each attempt.

```rust
# #[cfg(all(feature = "jobs",feature = "alert-webhook"))]
# mod daily {
use onrush::{
    Webhook, jobs::{self, JobContext, JobRunner, Schedule}, prelude::*,
    data::Dataset, scheduled::{Delivery, DeliveryJob, Scheduled}, time::LocalDay,
};
# #[onrush::resource(id = i64)]
# struct Buyer { #[rush(readonly)] reports_enabled: bool }
# async fn by_supplier(_: ActorRepo<'_>, _: String) -> Result<Dataset> { unreachable!() }

struct Recipient(i64);
struct SpendHook(Webhook);
struct DailySpend;

impl Scheduled for DailySpend {
    type Output = Dataset;
    const NAME: &'static str = "daily_spend";

    async fn viewer(ctx: &JobContext) -> Result<Actor> {
        let id = ctx.get::<Recipient>()?.0;
        let buyer = ctx.repo().fetch_or_404::<Buyer>(id).await?;
        if !buyer.reports_enabled {
            return Err(Error::forbidden("report delivery disabled"));
        }
        Ok(Actor::user(id))
    }

    async fn build(db: ActorRepo<'_>, day: LocalDay) -> Result<Dataset> {
        let month = day.date().parse::<BusinessDate>()?.month();
        by_supplier(db, month.to_string()).await
    }

    async fn deliver(ctx: &JobContext, delivery: Delivery<Dataset>) -> Result<()> {
        ctx.get::<SpendHook>()?.0.send(&delivery).await
    }
}

# async fn install(app: Onrush, repo: Repo, buyer_id: i64, url: &str, token: onrush::Secret) -> Result<Onrush> {
jobs::sync_schema(&repo).await?;
let runner = JobRunner::new(repo)
    .register_periodic::<DeliveryJob<DailySpend>>(Schedule::cron("0 8 * * *"));
let app = app.manage(Recipient(buyer_id))
    .manage(SpendHook(Webhook::new(url, Some(token))?))
    .service(runner);
# Ok(app)
# }
# }
```

Use the app's existing runner if it already has one. The job stores empty
arguments. Anonymous and system actors are refused. The local day comes
from the queue insertion time, so a retry after midnight keeps its month.
The data can change between attempts. Deduplicate deliveries by `job_id`
within the source queue. The JSON body contains `job_id`, `name`, `day`
and `payload`. The receiver gets the whole dataset, so use a separate
destination from service alerts. HTTPS is required except for numeric
loopback tests. Redirects fail. A failed delivery returns to the
[queue's retry policy](jobs.md). For another destination, implement
`deliver` with your own callback, for example using `delivery.payload.csv()`.
`Output` can also be a string or an app struct. A custom callback can take
any `Send` output. The webhook needs a serializable one. For work without
a viewer or delivery step, use a regular [job](jobs.md).

## Add an operator view

For a signed-in user's own dashboard, start with
`Dashboard::for_viewer(&conn, "My drafts").await?`. Build each dataset
with `dashboard.db()`, then call `dashboard.panel(data).render()`.
This view never includes service status. For a custom layout, print
`data.details()` as a collapsible panel, or `data.table()` for the table alone.

To include service health, install [alerts](introspection-observability.md#notify-people-and-agents)
and a claims source, then mount this handler on a browser GET route.

```rust
use onrush::{operations::Dashboard, prelude::*};
# async fn by_supplier(_: ActorRepo<'_>, _: String) -> Result<onrush::data::Dataset> { unreachable!() }
async fn operations(conn: Conn) -> Result<Response> {
    let dashboard = Dashboard::for_role(&conn, "operator").await?;
    let month = conn.today().date().parse::<BusinessDate>()?.month();
    let spend = by_supplier(dashboard.db(), month.to_string()).await?;
    Ok(dashboard.panel(spend).render())
}
```

The operator role grants access to the service's readings and alert history.
The report still covers only this operator's purchases. Chain `.panel(...)`
to add another dataset. Set `data.summary` for an optional line of text. Refresh to see a new snapshot. The page sets
`Cache-Control: private, no-store`. No route is installed by default.

## Analyze the export with DuckDB

Run this from the Onrush checkout. It writes only the synthetic report to
standard output. The example uses SQLite in memory.

```sh
cargo run --locked -p blog --example purchasing > spend.csv
```

Open DuckDB in that directory and run the query below. Any tool that can
read CSV can use this file. DuckDB runs separately from the app.

```sql
SELECT sum(Lines) AS lines, sum(Cents) AS total_cents
FROM read_csv('spend.csv');
```

Expect three lines and 1,750 cents. North accounts for 1,000 cents and
South for 750. The other buyer and April are outside the report.

To compare suppliers, run the [DuckDB query](https://github.com/onrush-rs/onrush/blob/main/examples/blog/examples/supplier_share.sql)
from the same directory as the export.

```sh
duckdb < examples/blog/examples/supplier_share.sql
```

North accounts for 57.14% of spending and South for 42.86%. The query
keeps cents as integers and rounds only the displayed percentages.
A zero total gives a null share.
Treat a downloaded file as a copy of the buyer's data. Removing access
in the app cannot recall an exported file.
