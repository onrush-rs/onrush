# Introspection & Observability

[`Mcp::resource`](ai-mcp.md) exposes your *data* as MCP tools. **`onrush-introspect`** exposes
the *application itself*. It is a framework-introspection MCP
server in the style of [Tidewave](https://tidewave.ai). An AI agent (or you, from an MCP client like Claude Code) can ask the running app what
it looks like and what it is doing. When you boot any onrush app, observability also turns on at no cost:
`/health`, `/metrics`, an `x-request-id` for each response, and an in-memory log buffer.

## Scaffolded by default

A `rush new` app ships the whole agent loop out of the box:

- The `introspect` feature is on. `src/lib.rs` mounts `onrush::introspect` **in development only**
  (outside the browser pipeline, because MCP clients carry no CSRF token):

  ```rust
  # use onrush::prelude::*;
  # fn wire(in_dev: bool, mut router: PolicyRouter) -> PolicyRouter {
  if in_dev {
      router = router.merge(PolicyRouter::independently_authenticated(
          onrush::introspect::IntrospectServer::new().routes("/_introspect/mcp")));
  }
  # router
  # }
  ```

- A project-scoped **`.mcp.json`** points MCP clients at the dev endpoint:

  ```json
  {
    "mcpServers": {
      "onrush-introspect": {
        "type": "http",
        "url": "http://localhost:4321/_introspect/mcp"
      }
    }
  }
  ```

While `cargo run` is active, an agent that opens the project can immediately list resources and
routes, read recent logs, and run read-only SQL. You wire nothing. The rest of this chapter is
the reference (and the manual setup for apps that predate the scaffold).

The same tools also back **[the in-page dev agent](dev-agent.md)**. This is a chat panel that the framework injects into
every development page. It has an element picker, so you can ask about (and change) what you see
without a trip out of the browser. The tools are the same, but the surface is different. This chapter is for the agent in
your editor. The dev agent is the one in the page. It serves the tools over its own
short-lived MCP endpoint, not through the mount above, so the two are independent. It
needs no API key, because it drives the `claude` CLI that you are already signed in to.

## Resource discovery (no extension required)

Every `#[derive(Resource)]` model registers itself at process startup. The complete registry is
available at runtime. It is the basis for every discovery-driven feature below:

```rust
# use onrush::prelude::*;
// List every resource registered in this binary, sorted by name:
for schema in onrush::orm::schemas() {
    println!("{}: {} fields, {} actions",
        schema.name, schema.fields.len(), schema.actions.len());
}
```

## The `onrush-introspect` MCP server

To mount it by hand (the scaffold does this for you):

```rust
# use onrush::prelude::*;
use onrush::introspect::IntrospectServer;

let router = Router::new()
    // … your routes …
    .merge(IntrospectServer::new().routes("/_introspect/mcp")) // dev-gated by default
    .observability();                                          // GET /health + /metrics
```

It is a single `POST` endpoint that speaks MCP over JSON-RPC (protocol `2026-07-28`, stateless; see
[MCP servers](mcp.md) for `_meta`/`server/discover`). It exposes **eight tools** (nine with the
opt-in `introspect-jobs` feature):

| Tool | What it returns |
|---|---|
| `list_resources` | Every registered resource with its fields and actions |
| `describe_resource` | Full schema for one resource (fields, constraints, relationships, identities, actions, private columns) |
| `list_routes` | The HTTP routes onrush generated (controllers, JSON API, MCP, observability) |
| `list_tables` | Database tables and views — backend-aware: `sqlite_master` on SQLite, `information_schema` on PostgreSQL |
| `index_advice` | Review repeated slow equality lookups and overlapping declared indexes in development |
| `explain_query` | Estimate a single SELECT plan in development. See [Choosing indexes](indexes.md) |
| `execute_sql` | Run a **read-only** query against the app's own DB connection |
| `get_logs` | Recent in-memory log events (filterable by level) |
| `get_metrics` | Request metrics, Prometheus text, configured alerts and optional [historical samples](#keep-history-across-restarts) |
| `app_info` | Framework version, environment, uptime, resource/route counts |
| `jobs_stats` | *(`introspect-jobs` feature only)* [onrush-jobs](jobs.md) queue health: counts by state and per queue, the most recent discarded jobs with their errors, and the periodic schedules registered on running runners |

### `jobs_stats` (opt-in)

An app that uses [`onrush-jobs`](jobs.md) can give the agent the queue-health view.
Enable the `introspect-jobs` cargo feature. It is off by default, so `onrush-introspect`
does not pull in the jobs crate for apps without background work:

```toml
onrush = { version = "=0.64.0", features = ["introspect", "introspect-jobs"] }
```

One call returns these items:

- The counts by state (`onrush::jobs::stats`) with `total` and
  `pending`.
- The breakdown for each queue.
- The most recent discarded jobs with their
  recorded errors (`discarded_limit`, default 20, cap 100).
- The periodic
  schedules that are registered on `JobRunner`s that currently run in the process, each
  with its next occurrence.

Questions such as *"why is the mailers queue backed up?"* or *"what
jobs failed overnight, and with what errors?"* then need one tool call.

### `execute_sql` result shape

Name your columns to get labeled rows. With an **explicit projection**
(`SELECT id, title FROM posts`, aliases included), each row comes back as a
`{column: value}` object, plus a `columns` array:

```json
{ "row_count": 2, "truncated": false, "columns": ["id", "title"],
  "rows": [{ "id": 1, "title": "Hello" }, { "id": 2, "title": "Second" }] }
```

With `SELECT *` (or anything whose projection cannot be recovered from the query text),
rows stay **positional arrays** in the order of the selected columns. The payload carries a `note`
that tells you to name columns explicitly to get labels. Prefer explicit projections.

**Binary values and uuid keys.** A `BLOB` is shown as `<binary N bytes>`, on purpose: digests, nonces and keys must not leak into the context of an agent. The exception is a uuid. On SQLite, a `Uuid` key or column is a 16-byte `BLOB` (PostgreSQL has a native `uuid`, which is shown as text). `<binary 16 bytes>` is useless to find the row. The tool therefore renders a 16-byte value in a column that is a **`Uuid` field of a registered model** as `x'<32 hex digits>'`. This is a literal that you can paste into a SQLite `WHERE` (`SELECT title FROM posts WHERE id = x'01…'`). The column must be a plain reference in a single `SELECT` (`id`, `p.id`, `id AS post`, or `SELECT *` over one table). The tool never guesses at expressions, subqueries, and compound selects. They stay `<binary N bytes>`, like every blob that is not a uuid model field.

### Machine-readable dumps without a server

The two tools that read the app have **offline CLI counterparts**. They give the same data and need no running
server and no MCP client. [`rush routes [--json]`](cli.md) prints what
`list_routes` returns (the route registry, filled while the router is built).
[`rush schema [--json]`](cli.md) prints the `describe_resource` shape of every resource (fields, constraints, relationships, identities, actions,
private columns) straight from the resource inventory of the binary. Both delegate to
`cargo run --quiet -- routes|schema` through the `maybe_run_cli` hooks of the scaffold. They
also work as `cargo run -- routes --json` in scripts and CI.

### Two safety rails

1. **Dev-gated.** Introspection can read your whole database, so `tools/call` refuses to run
   outside `RUSH_ENV=development`. To expose it elsewhere, you must opt in *and* protect the
   endpoint yourself (auth or private network):

   ```rust
   # use onrush::introspect::IntrospectServer;
   # let _ =
   IntrospectServer::new().allow_in_production().routes("/_introspect/mcp")
   # ;
   ```

2. **Read-only SQL.** `execute_sql` runs every statement inside a transaction that always
   rolls back.
   - Where the backend has such a mode, the transaction opens `READ ONLY`. This is the case for PostgreSQL. The server
     itself then rejects writes, including writes that look like a `SELECT`, such as
     `SELECT … INTO` or `SELECT setval(…)`.
   - On SQLite, the rollback protects transactional writes. The tool refuses PRAGMAs, because
     connection settings can escape a rollback.
   - In front of that is a best-effort syntactic guard. It accepts only a
     single `SELECT`/`WITH`/`EXPLAIN`. It rejects obvious writes outright (`INSERT`,
     `UPDATE`, `DELETE`, DDL, `SELECT … INTO`, multiple statements, every `PRAGMA`, …).

   Neither rail limits *reads*: the tool can read your whole database.

## Connect from an MCP client (Claude Code)

The committed `.mcp.json` of a scaffolded app (above) makes this automatic for the whole team.
You can also register an endpoint by hand. The root `.mcp.json` of this repo does that for the
blog example, under two labels:

- **`rush-introspect`** → `/_introspect/mcp`. This is the introspection server that this chapter describes.
- **`rush-ai`** → `/mcp`. This is the own server of the blog: one custom `#[mcp_tool]` plus the CRUD and the typed actions of `Post`,
  built directly on [`onrush-mcp`](mcp.md).

Those labels are `.mcp.json` keys, not crate names. `rush-ai` is older than the switch of the blog to
[`onrush-mcp`](mcp.md) (the same core that `Mcp::resource` builds on). It names the endpoint,
not what serves it.

```bash
claude mcp add --transport http rush-introspect http://localhost:4321/_introspect/mcp
claude mcp add --transport http rush-ai         http://localhost:4321/mcp
```

…or extend a `.mcp.json` with both servers (the root `.mcp.json` of this repo ships exactly that):

```json
{
  "mcpServers": {
    "rush-introspect": { "type": "http", "url": "http://localhost:4321/_introspect/mcp" },
    "rush-ai":         { "type": "http", "url": "http://localhost:4321/mcp" }
  }
}
```

Neither form of that config says anything about the handshake. `.mcp.json` and `claude mcp add`
name only a transport and a URL, so nothing in them needs an update for the protocol change
below. The HTTP transport is still the right one. The endpoint is a single request/response
`POST` with no SSE stream and no session id to manage, so you need no `mcp-remote` bridge.

**Check the connection.** `onrush-introspect` is dual-era, like every onrush MCP server (see
[MCP servers](mcp.md#older-clients-still-work-onrush-is-dual-era)):

- A modern client speaks revision `2026-07-28` statelessly, with no `initialize` handshake.
- A legacy client (Claude Code, at the time of writing) sends `initialize` with revision `2025-11-25`.
  The server accepts it and opens a session.

Run `claude mcp list` or `claude mcp get rush-introspect` to see the registration. Run `/mcp` inside
Claude Code to confirm the connection and list the tools. To test the endpoint without a client, send a
modern request directly:

```bash
curl -sS http://localhost:4321/_introspect/mcp -X POST -H 'content-type: application/json' \
  -H 'mcp-method: tools/list' -H 'mcp-protocol-version: 2026-07-28' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list",
       "params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28",
                           "io.modelcontextprotocol/clientCapabilities":{}}}}'
```

For an instance that is protected by auth (for example in production), pass a header:

```bash
claude mcp add --transport http onrush-introspect https://your-host/_introspect/mcp \
  --header "Authorization: Bearer $TOKEN"
```

When a client that speaks 2026-07-28 is attached, ask it things like *"what resources does
this app define?"*, *"list the routes"*, *"show recent ERROR logs"*, or *"count published posts"*.
It then calls these tools.

## Observability endpoints (on by default)

`.observability()` mounts two endpoints. (`Onrush::serve` wires the per-request middleware
app-wide, so you get these even when you do not call it explicitly, through the metrics registry.)

- `GET /health` is the public liveness check. It returns only `{"status":"ok"}`.
- `GET /metrics` is the Prometheus exposition. It is restricted to allowed development Hosts.
  Production requires `.manage(onrush::web::observe::AllowMetricsInProduction)` and
  operator authentication, or a private listener around the opted-in route.

Every response also carries an `x-request-id`. The framework times each request into the metrics
registry and logs it as one structured `tracing` line (`method`, `path`, `status`,
`latency_ms`, request id). It keeps the recent log lines in an in-memory ring buffer that
the `get_logs` tool of `onrush-introspect` reads. Control verbosity with `RUST_LOG`.

There is one exception to the per-request line. `/health` and `/metrics` log their access line at
`debug`, not `info`. A load balancer or Prometheus scraper hits them every few
seconds, and at `info` that probe traffic would hide real requests. The framework still
logs them. `RUST_LOG=onrush_web=debug` shows them.

The `method` label of `http_requests_total` is bounded to the standard HTTP methods
(`GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `HEAD`, `OPTIONS`, `CONNECT`, `TRACE`).
HTTP allows an arbitrary extension token, and a scanner or attacker that sends
random ones is common background noise. Such a token folds into a shared `OTHER` label. It does not
create its own permanent registry entry. This keeps the size of the metrics registry
bounded, whatever garbage a client sends.

`http_request_duration_seconds` carries a `route` label. You can then tell a slow
`/api/reports` from a fast `/health` in the same histogram. The label is
the **matched route pattern** of axum (`/posts/{id}`), never the raw request URL. A raw
path is attacker-influenced and unbounded. Otherwise `/posts/<id-1>`, `/posts/<id-2>`, …, or the
random 404 probes of a scanner would each create a new permanent label. The matched
pattern comes from the route table of the app, a fixed set that is decided at boot. A
request that matches no route (a 404 from the fallback handler) is recorded under one
shared `route="(unmatched)"` bucket. The framework does not drop it and does not key it by its raw path.

### Structured (JSON) logs

Set `RUSH_LOG_FORMAT=json` for logs with one JSON object on each line. A log
aggregator (Loki, CloudWatch, Datadog, …) wants this shape. The default is the human-friendly text
format that `cargo run` prints:

```sh
RUSH_LOG_FORMAT=json cargo run
```

```json
{"timestamp":"2026-07-11T06:17:10.282844Z","level":"INFO","fields":{"message":"request","method":"GET","path":"/posts","status":200,"latency_ms":3,"request_id":"…"},"target":"onrush::web::observe"}
```

(`target`, the emitting module, appears only in development. The terser
line format of production omits it. This matches the dev/production split of the text format.)

Text stays the default in every environment, including production. JSON is opt-in,
so a developer who reproduces a production bug locally with `cargo run` still gets a
readable terminal. Set the env var in your deployment config to turn it on where a
log aggregator consumes the output.

### OpenTelemetry (opt-in)

The baseline has few dependencies (Prometheus scrape and `tracing` logs). For OTLP span export
and W3C distributed-trace propagation, enable the `otel` feature on the umbrella crate:

```toml
onrush = { version = "=0.64.0", features = ["otel"] }
```

Then set `OTEL_EXPORTER_OTLP_ENDPOINT` (and optionally `OTEL_SERVICE_NAME`). `tracing` spans
export over OTLP, and the request middleware joins any inbound `traceparent` trace. With the
feature off (the default), the build includes none of the OpenTelemetry crates.

## Notify people and agents

Install `Alerts` in `build_app` before cloning the state. The monitor starts
when the server starts. Sampling and notification run outside request handlers.
With these example limits, three consecutive samples above a limit open an
alert. Three healthy samples close it. A brief spike sends nothing.

```rust
use onrush::alerts::{Alerts, Metric};
# use onrush::prelude::*;
# fn monitor(app: Onrush) -> Result<Onrush> {
let rules = Alerts::new("purchasing")
    .above(Metric::CpuPercent, 90.0)
    .above(Metric::ResidentMib, 512.0)
    .above(Metric::GrowthMibPerMinute, 20.0)
    .above(Metric::ErrorPercent, 5.0)
    .above(Metric::MeanLatencyMs, 500.0)
    .below(Metric::Gauge("stock_units"), 10.0);
let app = app.alerts(rules)?;
# Ok(app)
# }
```

Choose limits from normal traffic and the machine's budget. Use a distinct
service name for each instance when you want to tell them apart.

| Signal | Measurement |
|---|---|
| CPU | Process CPU time over elapsed time. One busy core is 100%. Two can reach 200%. |
| Resident memory | Process RSS in MiB. This includes shared pages. |
| Memory growth | Change in RSS per minute since the previous sample. Investigate sustained growth alongside traffic and caches before concluding there is a leak. |
| HTTP errors | Percentage of completed requests with status 500–599 in this app. |
| Mean latency | Average milliseconds to produce a response, excluding streaming the body. |
| Gauge | Last finite number the app recorded for this name during the interval. |

CPU and memory use Linux `/proc/self/stat`. Boot refuses those rules when
the process counters are unavailable. HTTP and custom rules work without
them. The default interval is ten seconds. Use `.interval(duration)`,
`.consecutive(n)` and `.min_requests(n)` to tune the monitor. HTTP rules
skip intervals with fewer than ten requests by default. A missing reading
breaks the streak and leaves an active alert open. Equality is healthy.

### Detect changes from a baseline

Use a rolling limit when normal latency varies between installations.

```rust
use onrush::alerts::{Alerts, Boundary, Metric};
let rules = Alerts::new("purchasing")
    .anomaly(Metric::MeanLatencyMs, Boundary::Above, 30, 75.0)
    .anomaly(Metric::Gauge("orders_per_hour"), Boundary::Below, 12, 4.0);
```

The first rule learns from 30 valid intervals. Then it compares the next
sample with the preceding median plus the larger of 75 ms and three
robust standard deviations (3 × 1.4826 × median absolute deviation).
For a median of 120 ms and a steady workload, a reading above 195 ms
starts a streak. A `Below` rule subtracts the margin. Choose a window
of 5 to 120 valid samples and a positive minimum change.

The usual consecutive and traffic settings still apply. Missing values
leave gaps. Outliers and samples during an incident do not move the
baseline. A permanent step change needs investigation. By default the
baseline and last 32 samples per rule reset on restart. While learning,
the status shows `baseline.remaining` and
omits the threshold from JSON and Prometheus.

Mount an [operator view](reports.md#add-an-operator-view) for active
incidents, recent changes, trends and app-defined datasets. Build each panel with the
operator’s scoped handle from `dashboard.db()`.

### Keep history across restarts

Enable `alert-history`. Give each instance its own SQLite file in a private,
persistent directory outside the web root. Create the directory first.
The example keeps seven days. It works with either application database.

```rust
# #[cfg(feature = "alert-history")]
# fn monitor(app: onrush::prelude::Onrush) -> onrush::Result<onrush::prelude::Onrush> {
use onrush::alerts::{Alerts, Boundary, Metric};
use std::time::Duration;

let rules = Alerts::new("store")
    .anomaly(Metric::MeanLatencyMs, Boundary::Above, 30, 75.0)
    .persist("data/store-metrics.sqlite", Duration::from_secs(7 * 86400));
let app = app.alerts(rules)?;
# Ok(app)
# }
```

The monitor opens the file when services start. A second writer, another
service's file or an unrelated database stops startup. Use a whole number
of seconds covering at least one sampling interval. Choose enough time for
the learning window and quiet periods. At ten-second intervals each metric
adds 8,640 rows a day, including gaps. Expired rows are removed at startup
and on each successful write. SQLite can reuse the freed space.

After a restart the monitor restores retained observations, open incidents
and recent transitions for unchanged rules. It rebuilds the baseline only
from accepted samples. Old values never count as fresh. A pending streak
starts over. If the training data expired during an open incident, the
stored limit still applies until recovery. Changing the boundary, limit,
window, interval, request minimum or consecutive count starts fresh for
the affected rules. Stored measurements remain queryable until expiry.

Read the most recent points for a configured name in an authorized handler.

```rust
# #[cfg(feature = "alert-history")]
# async fn points(status: &onrush::alerts::AlertStatus, since: u64) -> onrush::Result<()> {
let points = status.history("mean_latency_ms", since, 100).await?;
# let _ = points;
# Ok(())
# }
```

With `introspect` and `alert-history`, the development MCP tool `get_metrics`
accepts `{"metric":"mean_latency_ms","since":0,"limit":100}`. The response
adds `history.samples` in chronological order. `since` is an inclusive Unix
second. The limit is 1 to 1,000. Each point gives the time, value, limit,
active start time and any transition ID. A null value means no measurement.
Omit the arguments for the usual snapshot.

A separate worker writes one transaction per interval. Its queue holds
eight intervals. A full queue or a failed write leaves a gap. Check
`alerts.persistence` in MCP or scrape `onrush_alert_history_write_failures_total`
and `onrush_alert_history_timestamp_seconds`. The dashboard warns about
missed writes. Hard stops can lose queued samples. Restoring an incident
does not resend a webhook.

### Record a business signal

Give each metric one rule, up to 64 per app. For a business signal, sample
from a scheduled job using an authorized account. Record only the aggregate
intended for the recipients. Choose a fixed gauge name without customer data.

```rust
# use onrush::prelude::*;
# fn stock(state: &onrush::web::AppState, available: i64) -> Result<()> {
if let Some(alerts) = state.get::<onrush::alerts::AlertStatus>() {
    alerts.record("stock_units", available as f64)?;
}
# Ok(())
# }
```

### Deliver an alert

Every transition writes a log message. To notify a human or agent outside
the app, enable `alert-webhook` on `onrush`. Add the following before
`app.alerts(rules)?`. The environment variable names here belong to the app.

```rust
# #[cfg(feature = "alert-webhook")]
# fn destination(rules: onrush::alerts::Alerts) -> onrush::Result<onrush::alerts::Alerts> {
let url = std::env::var("ALERT_URL").map_err(onrush::Error::internal)?;
let token = std::env::var("ALERT_TOKEN").map_err(onrush::Error::internal)?;
let rules = rules.webhook(&url, Some(onrush::Secret::new(token)))?;
# Ok(rules)
# }
```

Use a trusted HTTPS receiver. For local tests, HTTP accepts the literal
loopback addresses `127.0.0.1` and `[::1]`. Redirects are disabled.
Forward `message` to a person. An agent can use `metric`, `boundary`,
`threshold`, `value` and `firing`. A recovery carries the original
`started_at` time. Deduplicate deliveries by `id` and acknowledge with a
2xx response. For email or a durable queue, set `.notify(|event| async move
{ ... })` instead. The last configured destination wins.

A single worker takes up to three attempts per event with a five-second
timeout each. Its queue holds 32 events. An exhausted retry or full queue
increments `onrush_alert_delivery_failures_total`. Delivery is best effort.
Use the same [notification retry policy](live-views-pubsub.md#typed-application-events)
for app events with `onrush::Notifier`.
Restarts discard pending notifications. Without history, they also clear alert state. Keep an external
health check to catch crashes, outages and a blocked runtime.

### Check the current state

The development MCP tool `get_metrics` includes `alerts` with the latest
readings, active times, failure count and last 32 transitions. Polling shows
state. Use the webhook for a push notification. In an authorized operator
handler read `state.get::<onrush::alerts::AlertStatus>()` and call `snapshot()`.
The public `/health` response stays unchanged. The existing `/metrics` access
rules apply to `onrush_alert_active`, `onrush_alert_value`,
`onrush_alert_threshold` and `onrush_alert_sample_timestamp_seconds` too.

## A complete observability stack (starter)

The pieces above (`/metrics`, structured logs, request ids) are the *producer* side.
This section wires up a *consumer* stack. Prometheus scrapes `/metrics`, Grafana
shows it, and Loki collects the JSON logs. You then have something to look at, not only an endpoint. It is a starting point for a local or staging setup. It is not a
production deployment guide (no auth, no TLS, no persistent volumes). Copy it into
your own ops tooling and harden it from there.

### 1. Turn on structured logs

```sh
RUSH_LOG_FORMAT=json cargo run 2>> app.log
```

(The redirect of stderr to a file gives the log collector below something to tail. In a
real deployment, the log driver of your container runtime does this for you. Examples are the `json-file` driver of Docker
and the pod logs of Kubernetes. This redirect is a local-dev
stand-in. Do not use it in production.)

### 2. `prometheus.yml` — scrape `/metrics`

```yaml
global:
  scrape_interval: 15s

scrape_configs:
  - job_name: "onrush"
    static_configs:
      - targets: ["host.docker.internal:4321"]
```

### 3. `promtail.yml` — ship the JSON log lines to Loki

(Promtail is past its end-of-life date. Its successor from Grafana is
[Alloy](https://grafana.com/docs/alloy/latest/). The final Promtail image still
works for exactly this job, and its config is much smaller. This
starter therefore stays on Promtail. Switch to Alloy when you productionize.)

```yaml
server:
  http_listen_port: 9080
positions:
  filename: /tmp/positions.yaml
clients:
  - url: http://loki:3100/loki/api/v1/push
scrape_configs:
  - job_name: onrush
    static_configs:
      - targets: [localhost]
        labels:
          job: onrush
          __path__: /var/log/onrush/*.log
```

### 4. `docker-compose.yml` — Prometheus + Grafana + Loki + Promtail

```yaml
services:
  prometheus:
    image: prom/prometheus:latest
    volumes:
      - ./prometheus.yml:/etc/prometheus/prometheus.yml:ro
    ports:
      - "9090:9090"
    # `host.docker.internal` needs this on Linux (Docker Desktop on Mac/Windows
    # already resolves it) — omit on those platforms.
    extra_hosts:
      - "host.docker.internal:host-gateway"

  grafana:
    image: grafana/grafana:latest
    depends_on: [prometheus, loki]
    ports:
      - "3000:3000"
    environment:
      # Anonymous admin access — fine for a local/throwaway stack, not for
      # anything reachable outside your machine.
      - GF_AUTH_ANONYMOUS_ENABLED=true
      - GF_AUTH_ANONYMOUS_ORG_ROLE=Admin

  loki:
    image: grafana/loki:latest
    ports:
      - "3100:3100"

  promtail:
    image: grafana/promtail:latest
    volumes:
      - ./promtail.yml:/etc/promtail/config.yml:ro
      - ./app.log:/var/log/onrush/app.log:ro
    command: -config.file=/etc/promtail/config.yml
```

Run `docker compose up`. Then open Grafana at `http://localhost:3000`. Add Prometheus
(`http://prometheus:9090`) and Loki (`http://loki:3100`) as data sources (**Connections
→ Data sources → Add**). Then go to **Dashboards → Import** and paste the JSON below. This
starter skips the provisioning-as-code files of Grafana (datasource and dashboard YAML under
`/etc/grafana/provisioning`) to keep the file count down. Add them when this
moves from a local experiment to something that colleagues also run.

### 5. A starter Grafana dashboard

The dashboard has four panels: request rate by status, error rate, p95 latency by route, and uptime.
Go to **Dashboards → Import** and paste this JSON:

```json
{
  "title": "onrush",
  "schemaVersion": 39,
  "panels": [
    {
      "title": "Request rate by status",
      "type": "timeseries",
      "gridPos": { "h": 8, "w": 12, "x": 0, "y": 0 },
      "targets": [
        {
          "expr": "sum(rate(http_requests_total[5m])) by (status)",
          "legendFormat": "{{status}}"
        }
      ]
    },
    {
      "title": "Error rate (5xx)",
      "type": "timeseries",
      "gridPos": { "h": 8, "w": 12, "x": 12, "y": 0 },
      "targets": [
        {
          "expr": "sum(rate(http_requests_total{status=~\"5..\"}[5m])) / sum(rate(http_requests_total[5m]))",
          "legendFormat": "error ratio"
        }
      ]
    },
    {
      "title": "p95 latency by route",
      "type": "timeseries",
      "gridPos": { "h": 8, "w": 12, "x": 0, "y": 8 },
      "targets": [
        {
          "expr": "histogram_quantile(0.95, sum(rate(http_request_duration_seconds_bucket[5m])) by (le, route))",
          "legendFormat": "{{route}}"
        }
      ]
    },
    {
      "title": "Uptime",
      "type": "stat",
      "gridPos": { "h": 8, "w": 12, "x": 12, "y": 8 },
      "targets": [{ "expr": "rush_uptime_seconds" }]
    }
  ]
}
```

### 6. Alerting rules — `alerts.yml`

Prometheus evaluates these rules. (Alertmanager only routes the alerts that Prometheus
fires.) Add `rule_files: ["alerts.yml"]` to `prometheus.yml`. Mount the file
next to it in the compose service (`- ./alerts.yml:/etc/prometheus/alerts.yml:ro`).
Adjust the thresholds to your own service:

```yaml
groups:
  - name: onrush
    rules:
      - alert: OnrushHighErrorRate
        expr: sum(rate(http_requests_total{status=~"5.."}[5m])) / sum(rate(http_requests_total[5m])) > 0.05
        for: 5m
        labels:
          severity: warning
        annotations:
          summary: "onrush error rate above 5% for 5 minutes"

      - alert: OnrushHighLatencyP99
        expr: histogram_quantile(0.99, sum(rate(http_request_duration_seconds_bucket[5m])) by (le)) > 1
        for: 5m
        labels:
          severity: warning
        annotations:
          summary: "onrush p99 latency above 1s for 5 minutes"

      - alert: OnrushDown
        expr: up{job="onrush"} == 0
        for: 1m
        labels:
          severity: critical
        annotations:
          summary: "onrush target is down"
```

## Schema introspection over plain HTTP

If you need only the resource contract (not the full MCP surface), the JSON API extension
serves it without any MCP client:

- `GET /api/posts/schema` returns the `ResourceSchema` of a single resource.
- `GET /api/_schema` returns the schema of every registered resource (when `json_schema_index` is mounted).

These endpoints describe the public contract, not data. The authorization
policy does **not** gate them.

## Available today

- **`onrush-introspect`** is the eight-tool framework-introspection MCP server described above
  (plus `jobs_stats` behind the opt-in `introspect-jobs` feature). Every `rush new` app mounts it (in dev).
- **`/health` and `/metrics`**, a per-request `x-request-id`, structured request logs
  (text by default, `RUSH_LOG_FORMAT=json` for a log aggregator), a per-route latency
  histogram (bounded by the route table of the app, not the raw URL), and an in-memory
  log buffer.
- **A Prometheus + Grafana + Loki starter** ([above](#a-complete-observability-stack-starter)):
  compose file, scrape config, a starter dashboard, and alerting rules.
- **`ResourceSchema`** is the stable runtime API (`onrush::orm::schemas()`,
  `R::resource_schema()`) behind all of it.
- **OpenTelemetry** export behind the opt-in `otel` feature.

Client-supplied correlation IDs are limited to ASCII letters, digits, dots, hyphens
and underscores. The framework replaces malformed IDs with a generated one. The `get_logs`
response marks its contents as untrusted application data.
