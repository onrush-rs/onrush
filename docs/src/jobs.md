# Background Jobs (onrush-jobs)

The `onrush-jobs` extension crate does background work in the style of Elixir's
[Oban](https://hexdocs.pm/oban):

- Jobs are **rows in the database you already have**. They use one `onrush_jobs` table. There is no Redis, no message broker, and nothing extra to deploy.
- Workers are tokio tasks inside your app process.
- A failed job retries with exponential backoff until it succeeds or is discarded. The error stays on the row.
- Recurring work runs on [interval or cron schedules](#periodic-jobs-intervals-and-cron). You need no external scheduler.

Jobs live in the database of the app. You can enqueue a job wherever you hold the
`Repo`: controllers, live views, and even other jobs. To enqueue a job together with a write, use
[the transaction of the write](#enqueue-with-a-write-the-outbox). Your test suite can
inspect and run the queue without any infrastructure.

## Add the dependency

onrush is not on crates.io yet. Depend on it from git. Pin it to the same release tag as the rest of your app (the pin of the scaffold):

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["jobs"] }
# Job payloads are serde types, so the app needs serde directly:
serde = { version = "1", features = ["derive"] }
```

To build for Postgres, enable the feature. It forwards to `onrush-orm/postgres`:

```toml
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["jobs", "postgres"] }
```

## Defining a job

A job is a plain serializable struct and an async
`perform`. The fields of the struct are the arguments. There is no derive macro and no registration ceremony:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct User {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] email: String,
# }
use onrush::jobs::{Job, JobContext};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct SendWelcomeEmail {
    user_id: Uuid,
}

impl Job for SendWelcomeEmail {
    const NAME: &'static str = "send_welcome_email";
    // Optional, with these defaults:
    // const QUEUE: &'static str = "default";
    // const MAX_ATTEMPTS: u32 = 5;

    async fn perform(self, ctx: &JobContext) -> onrush::Result<()> {
        // Args carry *ids*, not records — re-fetch fresh data through the repo.
        let user = ctx.repo().fetch_or_404::<User>(self.user_id).await?;
        // … compose and deliver the email …
        Ok(())
    }
}
```

Remember these three rules:

- **`NAME` is the wire format.** The framework stores it in the `name` column and uses it to find
  the handler later. Keep it unique and stable across deploys. Queued rows outlive
  code changes.
- **Args are plain data.** The framework serializes the struct to JSON at enqueue time and
  deserializes it in the worker. Use ids, strings, and numbers. Never use live handles or whole
  records, because they are stale when the job runs.
- **`perform` must be idempotent.** Delivery is *at least once*. When a worker
  crashes during `perform`, the job is attempted again, so a second run must be
  safe. (A returned `Err` *or a panic* counts as a failed attempt.)

The `JobContext` gives `perform` the `repo()` of the app and the metadata of its own row:
`job_id()`, `attempt()` (1-based), `max_attempts()`, and `queue()`. It also gives the
[values that the app manages](#app-state-in-a-job). `ctx.enqueued_at()?`
returns the original insertion time as a Jiff timestamp. That time stays
fixed across retries. A delayed job can run much later.

Use [`DeliveryJob`](reports.md#schedule-a-delivery) to register a periodic
delivery of a dataset or your own payload. The worker resolves the viewer again for each delivery attempt.
Use a single `Webhook::send` inside a job. The queue handles retries.
[Local events](live-views-pubsub.md#typed-application-events) are useful
for best-effort fan-out within one process.

### App state in a job

A job reaches what the app attached with `Onrush::manage`, the same values that a handler reads
with `state.get::<T>()`. Call `ctx.get::<T>()`. It returns a `Result`, so `?` works:

```rust,no_run
# // no_run: the snippet only shows the wiring.
use onrush::prelude::*;
use onrush::jobs::{Job, JobContext};
use serde::{Deserialize, Serialize};

/// A client of the payment provider. The app manages it once at boot.
struct Gateway;

impl Gateway {
    async fn refund(&self, _reference: &str) -> Result<()> { Ok(()) }
}

#[derive(Serialize, Deserialize)]
struct RefundPayment { reference: String }

impl Job for RefundPayment {
    const NAME: &'static str = "RefundPayment";

    async fn perform(self, ctx: &JobContext) -> Result<()> {
        ctx.get::<Gateway>()?.refund(&self.reference).await
    }
}

fn app(config: Config, repo: Repo) -> Onrush {
    Onrush::new(config, repo).manage(Gateway)
}
```

`Onrush::serve` gives the managed values to every runner that you registered with
`Onrush::service`. You need no more wiring. A type that the app did not manage is a `500` that
names the type, and the job retries. A runner that you start yourself, or drain in a test, gets
them from `JobRunner::state(app.state().handle())`. Without them, `ctx.get` fails and says so.

A worker that runs in another process builds its own app. That app must manage the same types.

### The time zone and the clock in a job

A job reads the zone and the clock of the app, so it needs no `ShopZone` newtype.
`ctx.time_zone()` is the `RUSH_TIME_ZONE` zone, the same as `state.time_zone()`.
`ctx.today()` is the local day that holds now, and `ctx.today().range()` is its epoch-second range.
`ctx.clock()` is the clock of the app, and `ctx.now()` is its time in Unix seconds.
These four calls have the same types as `conn`, `ctx` of an action, `socket` of a live view and `ctx` of an MCP tool (see [The time of the app](deployment-configuration.md#the-time-of-the-app-on-every-edge)).
The job schedule reads that clock too: `enqueue_in`, retry back-off and periodic ticks.
A test can set it (see [The clock of the app](testing.md#the-clock-of-the-app)).
A job that runs on a repo that did not come from a booted app sees `UTC` and the system clock.

## Enqueueing

```rust
# use onrush::prelude::*;
# use onrush::jobs::{Job, JobContext};
# use serde::{Deserialize, Serialize};
# struct Account { id: Uuid }
# #[derive(Default, Serialize, Deserialize)]
# struct SendWelcomeEmail { user_id: Uuid }
# impl Job for SendWelcomeEmail {
#     const NAME: &'static str = "SendWelcomeEmail";
#     async fn perform(self, _ctx: &JobContext) -> onrush::Result<()> { Ok(()) }
# }
# #[derive(Default, Serialize, Deserialize)]
# struct NightlyReport;
# impl Job for NightlyReport {
#     const NAME: &'static str = "NightlyReport";
#     async fn perform(self, _ctx: &JobContext) -> onrush::Result<()> { Ok(()) }
# }
# async fn demo(repo: Repo, user: Account, tomorrow_at_2am: onrush::jiff::Timestamp) -> Result<()> {
use std::time::Duration;

// Run as soon as a worker is free:
let id = onrush::jobs::enqueue(&repo, SendWelcomeEmail { user_id: user.id }).await?;

// Run after a delay, or at a specific instant:
onrush::jobs::enqueue_in(&repo, NightlyReport, Duration::from_secs(3600)).await?;
onrush::jobs::enqueue_at(&repo, NightlyReport, tomorrow_at_2am).await?;
# Ok(())
# }
# #[tokio::main(flavor = "current_thread")]
# async fn main() {
#     let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
#     onrush::jobs::sync_schema(&repo).await.unwrap();
#     demo(repo, Account { id: Uuid::nil() }, onrush::jiff::Timestamp::now()).await.unwrap();
# }
```

`tomorrow_at_2am` is a `jiff::Timestamp`. It is re-exported as `onrush::jiff`, so you need no second
dependency. For example, use
`onrush::jiff::Timestamp::now() + onrush::jiff::SignedDuration::from_hours(24)`. A past
instant means "now".

### Unique jobs

`enqueue_unique` skips the insert when a job with the same key is already *pending*
(available, scheduled, retryable, or running). When the keyed job completes or is
discarded, the key is free again:

```rust
# use onrush::prelude::*;
# use onrush::jobs::{Job, JobContext};
# use serde::{Deserialize, Serialize};
# #[derive(Default, Serialize, Deserialize)]
# struct SendDigest;
# impl Job for SendDigest {
#     const NAME: &'static str = "SendDigest";
#     async fn perform(self, _ctx: &JobContext) -> onrush::Result<()> { Ok(()) }
# }
# async fn demo(repo: Repo) -> Result<()> {
use onrush::jobs::UniqueEnqueue;

match onrush::jobs::enqueue_unique(&repo, "daily-digest:2026-06-10", SendDigest {}).await? {
    UniqueEnqueue::Inserted(id) => tracing::info!(%id, "digest queued"),
    UniqueEnqueue::Skipped(id) => tracing::debug!(%id, "digest already pending"),
}
# Ok(())
# }
# #[tokio::main(flavor = "current_thread")]
# async fn main() {
#     let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
#     onrush::jobs::sync_schema(&repo).await.unwrap();
#     demo(repo).await.unwrap();
# }
```

A **partial unique index** in the database enforces uniqueness. Two racing
`enqueue_unique` calls cannot both insert. The loser reports `Skipped` with the id of the
winner.

## Enqueue with a write (the outbox)

`enqueue(&repo, job)` writes the job row in its own statement. Two things can go wrong:

- You enqueue, and then your write rolls back. The job runs for a write that never happened.
- You write, and then you enqueue. A crash between the two loses the job.

The jobs table is in the database of the app. So the job row can join the transaction of your
write. It commits with the write, or it vanishes with the rollback. No worker sees the row
before the commit. Two traits give the verbs. `onrush::prelude` brings them in when the
`jobs` feature is on, so you need no import for them:

- `ActionJobs` gives `ctx.enqueue(job)` in a typed action.
- `TxJobs` gives `tx.enqueue(job)` in `repo.transaction`.

Both have the verbs `enqueue`, `enqueue_in`, `enqueue_at` and `enqueue_unique`.

```rust
use onrush::prelude::*;
use onrush::jobs::{Job, JobContext};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct SendReceipt { order_id: Uuid }

impl Job for SendReceipt {
    const NAME: &'static str = "SendReceipt";

    async fn perform(self, ctx: &JobContext) -> Result<()> {
        // Load the order with `ctx.repo()` and mail the receipt.
        let _ = (self.order_id, ctx.repo());
        Ok(())
    }
}

/// A customer order.
#[onrush::resource]
struct Order {
    #[key] #[auto] id: Uuid,
    #[rush(readonly)] paid: bool,
}

#[onrush::actions]
impl Order {
    /// Take the payment.
    #[action]
    async fn checkout(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        // The job commits with the update below. A refused changeset drops it.
        ctx.enqueue_unique(&format!("receipt:{}", self.id), SendReceipt { order_id: self.id })
            .await?;
        Ok(Changeset::new().put(Order::PAID, true))
    }
}

async fn mark_paid(repo: &Repo, id: Uuid) -> Result<()> {
    repo.transaction(async |tx| {
        tx.update_with::<Order>(id, Changeset::new().put(Order::PAID, true)).await?;
        tx.enqueue(SendReceipt { order_id: id }).await?;
        Ok(())
    })
    .await
}
```

The rules:

- **One transaction.** An action, a `run_many`, a collection action, and an action with
  `edges(none)` run in one transaction. A failed body, a refused changeset, or one bad id in a
  `run_many` leaves no job.
- **Savepoints.** A job that you enqueue in `tx.transaction(..)` belongs to that savepoint. A
  savepoint that rolls back drops its jobs.
- **Unique keys.** `enqueue_unique` sees the jobs of its own transaction. When another open
  transaction holds the same key, the call waits for it and then skips.
- **One lock.** `ctx.enqueue` needs the transaction of the action. While a guard from `ctx.tx()`
  or `ctx.unscoped_tx()` is alive, the call fails at once with an error that names the verb. The
  same task holds the guard, so a wait would never end. Drop the guard first (`drop(tx)`). Or call
  `tx.enqueue` on that guard. `ctx.after_commit` has no such limit: with a guard alive, the callback waits and
  joins the transaction when the body ends.
- **No actor.** The job runs later with no actor and no scope. Put into its args what it needs.
  Check the rest in `perform`.
- **Data rules still bind it.** A job writes as `System`, so no `#[policy]` judges it. An
  `#[invariant]` does. A webhook job that adds a payment to a paid order gets a `422`, and its
  transaction rolls back. The job needs no user to act as. Handle the `Err` in `perform`: a
  `422` will not pass on a retry. See [Authorization](authorization-actors.md#an-invariant-a-rule-that-binds-system-too).
- **Latency.** A worker finds the row on its next poll after the commit.
- **Mail.** `Mailer::deliver_later_tx(tx, email)` is the same for mail. See [Mailers](mailers.md).

### After the commit: `after_commit`

A side effect that is not a database write cannot join the transaction. Examples are a
pub/sub broadcast and a cache eviction. Register a callback. It runs once, after the commit, in
registration order:

```rust
use onrush::prelude::*;
# use onrush::jobs::{Job, JobContext};
# use serde::{Deserialize, Serialize};
# #[derive(Serialize, Deserialize)]
# struct SendReceipt { order_id: Uuid }
# impl Job for SendReceipt {
#     const NAME: &'static str = "SendReceipt";
#     async fn perform(self, _ctx: &JobContext) -> Result<()> { Ok(()) }
# }

async fn close_order(repo: &Repo, id: Uuid) -> Result<()> {
    repo.transaction(async |tx| {
        tx.enqueue(SendReceipt { order_id: id }).await?;
        tx.after_commit(move || tracing::info!(%id, "order closed"));
        Ok(())
    })
    .await
}
```

`ctx.after_commit(..)` does the same in an action. The callback never runs after a rollback, a
failed commit, or a rolled-back savepoint. A callback is **not durable**: a crash after the
commit loses it. Use a job for work that must happen. A callback is sync. To do async work,
call `tokio::spawn` in it. A callback that panics is logged. The commit stays.

## The runner, in `main.rs`

`rush gen job` keeps the list of jobs in one place. It writes `pub fn job_runner(app: &Onrush) -> JobRunner` in `src/lib.rs`, with one `register` line for each job. `main` calls it and hands the runner to `serve`. A test calls the same function, so the job list is not copied. The example below builds the runner in `main`, to show every setting in one block.

The runner is a set of tokio workers. They poll the table, claim jobs, and run
them. Register the runner with `Onrush::service`, and `serve` runs it. It starts after boot
(and after the listener is bound), and it receives the [managed values](#app-state-in-a-job) of
the app. It drains after the HTTP drain, so no request
handler is still running when the workers stop:

```rust,no_run
# // no_run: the snippet connects to a database and binds a port.
use onrush::prelude::*;
# use onrush::jobs::{Job, JobContext};
# use serde::{Deserialize, Serialize};
# #[derive(Default, Serialize, Deserialize)]
# struct SendWelcomeEmail { user_id: Uuid }
# impl Job for SendWelcomeEmail {
#     const NAME: &'static str = "SendWelcomeEmail";
#     async fn perform(self, _ctx: &JobContext) -> onrush::Result<()> { Ok(()) }
# }
# #[derive(Default, Serialize, Deserialize)]
# struct SendDigest;
# impl Job for SendDigest {
#     const NAME: &'static str = "SendDigest";
#     async fn perform(self, _ctx: &JobContext) -> onrush::Result<()> { Ok(()) }
# }
# fn build_router(state: &AppState) -> PolicyRouter { PolicyRouter::browser(Router::new(), state.clone()) }
use onrush::jobs::JobRunner;

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::from_env()?;
    let repo = Repo::builder().register_all().connect(&config.database_url).await?;
    repo.sync_schema().await?;              // the app's model tables
    onrush::jobs::sync_schema(&repo).await?; // the jobs table (idempotent)

    let runner = JobRunner::new(repo.clone())
        .register::<SendWelcomeEmail>()
        .register::<SendDigest>()
        .concurrency(4)                      // workers per queue (default 2)
        .queue_concurrency("mailers", 1);    // per-queue override

    let app = Onrush::new(config, repo);
    let router = build_router(app.state());
    // Starts the workers, serves, then drains them on SIGTERM/Ctrl-C.
    app.service(runner).serve(router).await
}
```

On shutdown, the runner stops with `shutdown_timeout` under the service deadline
(`Onrush::service_grace`, default 10 s). A job that still runs at the deadline is
aborted, and the reaper recovers its row (see below). To let a job finish, set the grace above the duration of your
slowest job. Nothing starts under `Environment::Test`
unless the test calls `Onrush::start_services()`. `final_router` never starts
services. Tests run jobs inline with `testing::drain`.

You can still drive the runner yourself. `JobRunner::start()` returns a
`JobRunnerHandle`. Keep it alive past `serve`, and call `shutdown().await` afterwards.

These are the other settings:

- `.poll_interval(Duration)` sets the idle claim cadence (default 1s with jitter).
- `.visibility_timeout(Duration)` sets when the reaper assumes that the worker of a `running`
  job crashed (default 5 minutes). Set it *above your slowest job*.

When you drop the `JobRunnerHandle`, it also signals shutdown. Workers finish their current
job and exit. Only `shutdown().await` *waits* for that drain.

`shutdown().await` waits as long as the slowest in-flight job takes. Under a
supervisor with a hard kill deadline, use `jobs.shutdown_timeout(Duration)`
instead. It signals, waits at most that long, and then aborts whatever is left. It
returns `false`, or `true` when everything drained in time. The row of an aborted job
stays `running`. The reaper recovers it after the visibility timeout, so the job
runs again.

The runner claims only **registered** job types. A job whose handler is not registered on
this runner stays `available` (visible in `stats`) for another runner. It does not
cause an error. Nothing else runs it, so register every job that your app enqueues.

## Periodic jobs (intervals and cron)

For recurring work, register a **schedule** with the job type. You need no external
scheduler process and no extra table. The maintenance loop of the runner enqueues one
ordinary job row for each due tick:

```rust
# use onrush::prelude::*;
# use onrush::jobs::{Job, JobContext};
# use serde::{Deserialize, Serialize};
use std::time::Duration;
# #[derive(Default, Serialize, Deserialize)]
# struct RefreshFeeds;
# impl Job for RefreshFeeds {
#     const NAME: &'static str = "RefreshFeeds";
#     async fn perform(self, _ctx: &JobContext) -> onrush::Result<()> { Ok(()) }
# }
# #[derive(Default, Serialize, Deserialize)]
# struct NightlyDigest;
# impl Job for NightlyDigest {
#     const NAME: &'static str = "NightlyDigest";
#     async fn perform(self, _ctx: &JobContext) -> onrush::Result<()> { Ok(()) }
# }
# async fn demo(repo: Repo, app: Onrush, router: PolicyRouter) -> Result<()> {
use onrush::jobs::{JobRunner, Schedule};

let runner = JobRunner::new(repo.clone())
    // Fixed-rate: every 15 minutes, aligned to the Unix epoch
    // (fires at :00, :15, :30, :45 of every hour).
    .register_periodic::<RefreshFeeds>(Schedule::every(Duration::from_secs(900)))
    // Cron, in the time zone of the app: nightly at 02:00 on the wall clock of the shop.
    // (`Schedule::cron_utc("0 2 * * *")` reads the same text in UTC.)
    .register_periodic::<NightlyDigest>(Schedule::cron("0 2 * * *"));

// `serve` starts the runner and drains it on shutdown. (Driving it yourself:
// `runner.start()?` returns a handle; call `shutdown().await` after `serve`.)
app.service(runner).serve(router).await
# }
```

`register_periodic::<J>` registers the handler too. Do not also call
`register::<J>()`. Use one schedule for each job type. The job must implement
`Default` (the struct that `rush gen job` writes does). Each tick enqueues `J::default()`, so periodic jobs have
**no arguments**. Derive state from the database inside `perform`, not from
args.

### Read a schedule in code

`Schedule::next_occurrence(after, &zone)` gives the next tick after an instant.
The instant is an `onrush::jiff::Timestamp`. The `onrush` crate re-exports `jiff`, so you need no second dependency.
The zone is `&state.time_zone()`, or `&TimeZone::utc()`.

```rust,ignore
// ignore: needs a running app for the zone.
use onrush::jiff::Timestamp;
let schedule = Schedule::cron("30 2 * * *");
let next = schedule.next_occurrence(Timestamp::now(), &state.time_zone());
```

### The cron subset

A schedule has five standard fields: `minute hour day-of-month month day-of-week`. Each field is a comma list of these forms:

| Form | Meaning |
|---|---|
| `*` | every value |
| `N` | one value |
| `a-b` | an inclusive range |
| `*/n` | every `n`-th value over the whole range |
| `a-b/n` | every `n`-th value over `a-b` |

Day-of-week runs 0–7. **Both 0 and 7 mean Sunday**. When both day-of-month
*and* day-of-week are restricted (neither field starts with `*`), a day
matches when **either** field matches. This is the standard Vixie-cron OR rule
(`0 12 13 * 5` = noon on the 13th *or* any Friday).

The parser **rejects** everything else with a precise parse error. It does not silently
misfire. The rejected forms are: names (`MON`, `JAN`), macros (`@daily`), `L`/`W`/`#` symbols, a
seconds field, `N/step` (a step needs `*` or a range), reversed ranges, and
day-of-month/month combinations that can never match (`0 0 30 2 *`).
`Schedule::cron` **panics at boot** with that error. Schedules are
configuration, and a misparsed schedule must fail loudly. For an expression that arrives at runtime and needs a
`Result`, use `Schedule::try_cron`.

### The zone of a cron expression

`Schedule::cron` reads the five fields in the **time zone of the app** (`RUSH_TIME_ZONE`, `Config::with_time_zone`).
`Schedule::cron("0 2 * * *")` fires at 02:00 on the wall clock of the shop, in winter and in summer.
The tick is the instant of that wall-clock time, so it is 01:00 UTC in Warsaw in winter and 00:00 UTC in summer.
`Schedule::cron_utc` reads the fields in UTC, whatever the zone is.
Use it for a job that must not move with the wall clock.
`Schedule::try_cron_utc` is its `Result` form.
When the zone is `UTC` (the default), both forms are the same.
`Schedule::every` has no zone: it is epoch-aligned.
`periodic_schedules()` shows the zone of each schedule in its `zone` field.

A change of the clock never fires a tick twice and never drops a day.
These rules hold in a zone that has a clock change:

| Case | Rule | Example (`Europe/Warsaw`) |
|---|---|---|
| A wall-clock time that exists once | It fires at its instant. | `0 2 * * *` fires at 02:00 on a normal day. |
| A time that is **skipped** (the clock goes forward) | It fires **once**, at the first instant after the gap. | On 2026-03-29, 02:00 does not exist. `0 2 * * *` and `30 2 * * *` both fire at 03:00 CEST (01:00 UTC). |
| A time that is **repeated** (the clock goes back) | It fires **once**, at its first instant. | On 2026-10-25, 02:30 happens twice. `30 2 * * *` fires at 02:30 CEST (00:30 UTC) and not at 02:30 CET. |

Several expressions that map to one instant give one tick.
Because the rule follows the wall clock, an hourly expression such as `0 * * * *` fires once in a repeated hour.
Use `Schedule::every` for a job that must run at a fixed rate in real time.

The tick key is the instant (`periodic:<job name>:<instant in UTC>`), so the guarantee of the next section holds in every zone.
A restart on the same database finds the row of the tick and does not fire it again.
If you change `RUSH_TIME_ZONE`, the next ticks follow the new zone.
The rows of the old ticks stay as they are.
The ticks of one job only move forward: the runner does not fire a tick that is earlier than a tick in the ledger of that job.
So a change of the zone, or of the expression, does not fire a second run on the day of the change.

### Firing: exactly once per tick, across N instances

Every runner instance computes the same tick timestamp. Schedules are
deterministic: the same zone gives the same instant. `Schedule::every` is epoch-aligned so that
instances agree without coordination. Each instance enqueues under the unique key
`periodic:<job name>:<tick timestamp>`. The insert is conditional on **no row
in any state** that carries that key. The same partial unique index that backs
`enqueue_unique` catches concurrent racers. N runners therefore produce exactly one
row for each tick. The job row of the tick (including `completed`) is the durable
record that "this tick already fired". When you delete old periodic rows, you re-arm their
ticks, so leave them in place.

After the enqueue, a tick is an ordinary job. It runs through the normal
lifecycle: retries with backoff, `MAX_ATTEMPTS`, and `discarded` with the error
recorded. It shows in `stats` like every other job.

### Catch-up and drift policy

Each maintenance pass (at the `poll_interval` cadence) enqueues at most **the
single most recent occurrence at or before now**:

- The runner logs a catch-up (`periodic job enqueued as catch-up`) at `info`: its tick was due
  before the runner started. A new schedule runs once at its first boot, even in `rush dev`. This
  is not a bug. The job runs because no later tick is in the ledger.
- A runner that was **down across several ticks** fires only the latest missed
  tick when it comes back. Older missed ticks never fire. (Corollary: a
  new schedule fires its most recent past occurrence once, on first
  boot.)
- A tick that is earlier than a tick that the job already has in the ledger never
  fires. A changed expression or zone fires its most recent past occurrence only when
  the old schedule did not run after it.
- `Schedule::every` is **fixed-rate**, not fixed-delay. Occurrences are exact
  multiples of the interval since the Unix epoch. A slow job or a late poll
  does not push later ticks back, and drift does not accumulate.
- If the schedule fires more often than the runner polls (an interval shorter than
  `poll_interval`), the runner skips the intermediate occurrences. Only the most
  recent one fires.

Periodic schedules fire from a **started** runner only. The inline
`testing::drain` harness ignores them. In tests, enqueue the job yourself, or
assert on `JobRunner::periodic_schedules()`. That method lists the schedules that a runner has registered. The runner does not need to start.
The free function `onrush::jobs::periodic_schedules()` lists the schedules of every running runner in the process.

## States and the lifecycle

Jobs move through the states of Oban (`onrush::jobs::JobState`):

| State | Meaning | Terminal? |
|---|---|---|
| `available` | Ready to be claimed by a worker. | no |
| `scheduled` | Waiting for its `scheduled_at` (`enqueue_in` / `enqueue_at`). | no |
| `running` | Claimed; executing (or its worker crashed — see the reaper). | no |
| `completed` | `perform` returned `Ok`. | yes |
| `retryable` | `perform` failed; waiting out its backoff. | no |
| `discarded` | Failed `MAX_ATTEMPTS` times (or permanently); error recorded. | yes |

```text
enqueue ──────────────► available ──► running ──► completed
enqueue_in/_at ► scheduled ──┘ ▲         │
                               │         ├──► retryable ─(backoff elapses)─┐
                               └─────────┴──► discarded                    │
                               └───────────────────────────────────────────┘
```

**Failing.** A `perform` fails when it returns the framework error, for example
`Err(Error::internal(format!("smtp: {e}")))`. `Error` is `onrush::prelude::Error`.
Foreign errors such as `std::io::Error` do not convert into it with `?`. Wrap them.
A panic inside `perform` also counts as a failure. The runner contains it for each execution.

**Retries.** A failed attempt parks the job as `retryable` with
`scheduled_at = now + backoff(attempt)`. The default backoff is exponential:
`2^attempt` seconds, capped at one hour, plus up to 25% jitter. Each job type
can override `fn backoff(attempt: u32) -> Duration`. Tests usually return
`Duration::ZERO`. After `MAX_ATTEMPTS` total attempts, the job is `discarded` and
the last error stays on the row.

**The reaper.** A worker that crashes during a job leaves the row `running` forever. The
maintenance loop of the runner therefore recovers any job that is stuck `running` past the visibility
timeout. The job goes back to `available` if it has attempts left (the lost claim already
used one). It goes to `discarded` with an explanatory error if it has none. Corollary: a job that
*legitimately* runs longer than the visibility timeout is attempted again in
parallel. This is another reason why `perform` must be idempotent.

**Timeouts.** A job can set a cap on its own run time with `const TIMEOUT: Option<Duration>`
(default `None`):

```rust
# use onrush::prelude::*;
use onrush::jobs::{Job, JobContext};
# use serde::{Deserialize, Serialize};
use std::time::Duration;
# #[derive(Serialize, Deserialize)]
# struct SyncCatalogue;
impl Job for SyncCatalogue {
    const NAME: &'static str = "sync_catalogue";
    const TIMEOUT: Option<Duration> = Some(Duration::from_secs(120));
    async fn perform(self, _ctx: &JobContext) -> onrush::Result<()> { Ok(()) }
    // …
}
```

When the timeout elapses, the runner aborts the `perform` task. It records `timed out after 120s`
as the error of the attempt. It then retries or discards the job like any other failure. The
abort lands at an `.await` point. Work between awaits is not interrupted, so a
half-finished `perform` is possible. Keep it idempotent. Blocking code (a synchronous
call, `spawn_blocking`) is never stopped. It keeps running after the timeout is
recorded and can overlap the next attempt of the job. `JobRunner::start()` refuses
a zero `TIMEOUT`. It also refuses a `TIMEOUT` that is not shorter than the `visibility_timeout`. In that case the reaper
would give the row to a second worker before the first worker stops.

A job without a `TIMEOUT` has a cap of 0.9 × the `visibility_timeout` of the runner (270 s at
the default 300 s). The runner aborts and retries the attempt before the reaper could run it
in parallel. The recorded error says `timed out after 270s (the default cap …)`. A job
that really runs longer has three choices:

- Set a `TIMEOUT` of its own (below the visibility timeout).
- Raise `.visibility_timeout(..)` on the runner.
- Opt out of the cap with `const UNCAPPED: bool = true;`.

An uncapped job that runs past the visibility
timeout logs a warning (repeated once for each visibility timeout). The warning says that the reaper may
start the job again. `testing::drain` runs jobs inline and applies no cap.

## Testing: `drain` and `assert_enqueued`

App tests do not need live workers that poll in the background. The
`onrush::jobs::testing` module runs the queue **inline**:

```rust
# use onrush::prelude::*;
# use onrush::jobs::{Job, JobContext};
# use serde::{Deserialize, Serialize};
# #[derive(Default, Serialize, Deserialize)]
# struct SendWelcomeEmail { user_id: Uuid }
# impl Job for SendWelcomeEmail {
#     const NAME: &'static str = "SendWelcomeEmail";
#     async fn perform(self, _ctx: &JobContext) -> onrush::Result<()> { Ok(()) }
# }
# struct Account { id: Uuid }
# async fn test_repo() -> Repo { Repo::builder().connect("sqlite::memory:").await.unwrap() }
# async fn signup(_repo: &Repo, _email: &str) -> Result<Account> { Ok(Account { id: Uuid::nil() }) }
use onrush::jobs::JobRunner;
use onrush::jobs::testing::{assert_enqueued, drain};

#[tokio::test]
async fn signup_sends_the_welcome_email() {
    let repo = test_repo().await; // sqlite::memory: is fine here
    onrush::jobs::sync_schema(&repo).await.unwrap();

    // 1. Exercise the code under test (a controller action, say).
    let user = signup(&repo, "ada@example.com").await.unwrap(); // the new uuid User

    // 2. Assert the job was enqueued — and inspect its args.
    let queued = assert_enqueued::<SendWelcomeEmail>(&repo).await;
    assert_eq!(queued[0].user_id, user.id);

    // 3. Run everything to completion, inline: no workers, no sleeps.
    //    Scheduled jobs and retry backoffs are ignored (they run *now*),
    //    and failing jobs are retried immediately until completed/discarded.
    let runner = JobRunner::new(repo.clone()).register::<SendWelcomeEmail>();
    // A job that calls `ctx.get::<T>()` needs the state of the app:
    // `.state(app.state().handle())`, with `app` from your `build_app`.
    // In an app that `rush gen job` wired, do not build a runner here. Call
    // `my_app::job_runner(&app)`: it is the runner that `main` serves, so the list of
    // jobs lives once.
    let report = drain(&repo, &runner).await.unwrap();
    assert_eq!(report.completed, 1);
    assert_eq!(report.discarded, 0);
}
```

`drain` takes an *unstarted* `JobRunner` only as the registry of the job types
to run. `testing::enqueued::<J>(&repo).await` is the sibling of
`assert_enqueued` that does not panic. It returns `Result<Vec<J>>`. Note the `Result`: use `?` or unwrap
before you count. The `drain` report counts **jobs**, not attempts.

## Observability

Every execution runs inside a tracing span, `job{job.id, job.name, job.queue,
job.attempt}`. The runner logs the outcome (`completed` / `retryable` / `discarded`) with
`duration_ms` and the error. `RUST_LOG=onrush_jobs=info` therefore gives a usable audit
trail at no cost.

For a snapshot of queue health, `stats` counts rows by state:

```rust
# use onrush::prelude::*;
# use onrush::jobs::{Job, JobContext};
# use serde::{Deserialize, Serialize};
# async fn demo(repo: Repo) -> Result<()> {
let stats = onrush::jobs::stats(&repo).await?;
tracing::info!(pending = stats.pending(), discarded = stats.discarded, "queue health");
# Ok(())
# }
# #[tokio::main(flavor = "current_thread")]
# async fn main() {
#     let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
#     onrush::jobs::sync_schema(&repo).await.unwrap();
#     demo(repo).await.unwrap();
# }
```

`Stats` has a field for each state, plus `total()` and `pending()`
(available + scheduled + retryable). Four more reads complete the health
view:

- `stats_by_queue` gives the same counts for each queue.
- `recent_discarded(&repo, limit)` gives the newest discarded jobs with their recorded
  errors.
- `recent_active(&repo, limit)` gives every non-terminal job (available,
  scheduled, retryable, running), newest first.
- `periodic_schedules()` gives the schedules that are registered on running runners, with the next occurrence of each. `JobRunner::periodic_schedules()` gives the schedules of one runner that has not started.

The opt-in `jobs_stats` MCP tool of [`onrush-introspect`](introspection-observability.md)
serves exactly these reads to an agent.

## Operator actions: cancel, retry, prune

Three functions cover the case where you look at a stuck or failed job and need to *do*
something. None of them runs automatically. A human, or a periodic job that you write, calls them:

```rust
# use onrush::prelude::*;
# use onrush::jobs::{Job, JobContext};
# use serde::{Deserialize, Serialize};
# async fn demo(repo: Repo, job_id: i64) -> Result<()> {
// Discard a job regardless of its current non-terminal state (available,
// scheduled, retryable, or mid-flight running). `false` if it doesn't exist
// or is already terminal — cancelling is a no-op there, not an error.
onrush::jobs::cancel(&repo, job_id, "cancelled: superseded by a newer run").await?;

// Force a `retryable`/`discarded` job back to `available` immediately —
// skips a retryable job's backoff, and gives a discarded job (attempts
// exhausted) a fresh attempt budget (`attempt` resets to 0).
onrush::jobs::retry(&repo, job_id).await?;

// Delete every completed/discarded job that finished more than `older_than`
// ago — the retention policy the table otherwise lacks entirely (nothing
// else in this crate ever deletes a row, so an app that never prunes grows
// the table forever). Returns the row count removed.
let removed = onrush::jobs::prune(&repo, std::time::Duration::from_secs(7 * 86_400)).await?;
# Ok(())
# }
```

The framework does not wire `prune` automatically, because the right retention window is
specific to each app. To run it on a schedule, call it from a periodic job of your own:

```rust
# use onrush::prelude::*;
use onrush::jobs::{Job, JobContext};
use serde::{Deserialize, Serialize};
# use onrush::jobs::Schedule;
#[derive(Default, Serialize, Deserialize)]
struct PruneOldJobs;
impl Job for PruneOldJobs {
    const NAME: &'static str = "prune_old_jobs";
    async fn perform(self, ctx: &JobContext) -> onrush::core::Result<()> {
        onrush::jobs::prune(ctx.repo(), std::time::Duration::from_secs(30 * 86_400)).await?;
        Ok(())
    }
}
// In the runner: .register_periodic::<PruneOldJobs>(Schedule::cron("0 3 * * *"))
// — nightly at 03:00, deleting completed/discarded jobs older than 30 days.
```

## The `/dev/jobs` dashboard

The `dashboard` cargo feature enables the dashboard. It is **on by default**. A worker binary that only sends and
never serves HTTP can opt out with `default-features = false`. This drops the whole web stack from the tree.
`stats`/`cancel`/`retry`/`prune` stay available in both cases. The dashboard is an operator console over the functions above.
It matches `/dev/mailbox` in shape and dev-gating.

```rust
# use onrush::prelude::*;
# use onrush::jobs::{Job, JobContext};
# use serde::{Deserialize, Serialize};
# fn demo(mut router: PolicyRouter) {
// Mount it next to the introspection MCP server and /dev/mailbox — outside
// the browser pipeline (the pages carry no session, so the action POSTs are
// CSRF-exempt by construction).
router = router.merge(PolicyRouter::independently_authenticated(
    onrush::jobs::dashboard::routes("/dev/jobs"),
));
# }
```

It shows these items:

- Global and per-queue [`Stats`].
- The most recent discarded jobs, each with a Retry button.
- The most recent outstanding jobs, each with a Cancel button.
- A prune form.

The dashboard is **dev-gated**. Outside development, every route is
a plain `404`. The dashboard does not reveal that it exists. `/dev/mailbox` takes the same posture.

## The schema, and how it coexists with migrations

`onrush::jobs::sync_schema(&repo)` creates the table and its indexes with
`CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS`. It is idempotent and safe on
every boot, on both SQLite and Postgres. Call it right after `repo.sync_schema()`.

It deliberately does **not** declare a model. It is a table of the extension: the `jobs` crate
registers it with onrush (`onrush::orm::FrameworkTable`).
The migration differ (`db diff`) therefore makes no `ALTER` and no commented-out
destructive drop suggestion for it. It treats the `schema_migrations` ledger in the same way.

An app that uses [migrations](migrations.md) gets the table from them.
`rush db baseline` writes it into the baseline file.
For an app that adopted migrations before, `rush db diff` writes one file that creates it
(`CREATE TABLE IF NOT EXISTS`, so the file also runs on a database that has the table).
Then a database that is built from the files has the table with no boot call, and
`rush db copy` needs no `--skip onrush_jobs`.
`repo.sync_schema()` creates the table too, when the database lacks it.
Keep the `onrush::jobs::sync_schema` call: it also upgrades a jobs table of an older release.
In a migrated app, it is harmless.

The framework stores timestamps as fixed-width RFC 3339 UTC strings. They are identical on both
backends, so the dev SQLite file and production Postgres have the same data shape.

## How claiming works (and the SQLite story)

A claim is one atomic statement: `UPDATE … SET state = 'running',
attempt = attempt + 1 … RETURNING …`.

- **Postgres**: the query selects the candidate row with `FOR UPDATE SKIP LOCKED`. This is the
  standard queue pattern. Parallel workers each take a *different* row
  and do not block on the same one.
- **SQLite**: a single `UPDATE … RETURNING` is already atomic under the
  one-writer-at-a-time model of SQLite. Two runners on the same file can therefore never
  double-claim. The runner retries transient `database is locked` contention internally
  with a short jittered backoff. `Repo::builder().connect` switches every file-backed
  SQLite database to WAL journaling, so readers do not block the writer.
- **The write gate (SQLite)**: the SQLite driver waits for a held lock by blocking its
  thread. So `Repo::transaction` queues its writers on one async gate. Every write of the
  job queue (enqueue, claim, complete, retry, reschedule, the periodic catch-up, the
  reaper, prune) takes the same gate through `Repo::write_permit()`. A job that opens a
  `repo.transaction` therefore never stalls the workers on the busy timeout. A write that
  waits longer than `RepoBuilder::write_wait` fails with a `503`. The outcome of a job that
  ran (complete, retry, discard) waits again, up to 8 times. So a long transaction of the
  app does not make the runner run a finished job a second time. Take the permit yourself
  before a raw write on a SQLite file. PostgreSQL has no gate.

## Limitations (v1, honestly)

- **Polling, not pub/sub.** Workers poll the table at `poll_interval` (default 1s). A job
  that you enqueue in a transaction is visible after the commit, and runs on the next poll.
  The median latency for an immediate job is half the poll interval. Lower the interval
  for latency. Raise it for a quiet idle database. There is no `LISTEN/NOTIFY` wiring
  yet.
- **Cron resolution is the minute. Tick resolution is the poll.** There is no
  seconds field. A tick fires within about one `poll_interval` (plus
  jitter) of its scheduled instant. Use cron for "nightly at 02:00", not for
  sub-second precision.
- **At-least-once delivery.** Crash recovery (the reaper) and lost bookkeeping
  writes can both run a job again. An idempotent `perform` is not optional.
- **SQLite is single-writer.** It is fine for a dev box and modest production write
  loads. A busy queue with many workers is better on Postgres.
- **The runner refuses `sqlite::memory:`.** Toasty pools in-memory connections, and
  each *new* pooled connection is a separate, empty database. Concurrent workers
  would see missing tables. Use a file-backed database (`sqlite:dev.db`) for the
  runner. In-memory works fine for tests through `testing::drain`, which runs inline.
- **One table, no per-queue pause/resume, no global rate limiting.** Queues are
  concurrency partitions and nothing more (yet).

### Claim fencing

Each claim increments a persisted `lease` generation. Complete, retry, and discard
update only the currently running generation. The runner ignores outcomes from reaped or cancelled
workers. A manual operator retry can reset the attempt budget but never
resets the lease. Job side effects still require idempotency. Fencing controls job
bookkeeping. It does not prevent an obsolete handler from completing its external
work. Shutdown drains in-flight handlers under the same fence.

Keep lease generations intact. If a jobs table lacks a `lease` column, drain the
workers and run `onrush::jobs::sync_schema` before starting workers that use leases.

### Dashboard checks

The development dashboard also verifies Host and Origin. HTML form mutations need a
same-origin `Origin` header. The dashboard rejects missing or foreign provenance before it changes jobs.
This gate is built into the dashboard, even when you mount it outside the browser pipeline.
