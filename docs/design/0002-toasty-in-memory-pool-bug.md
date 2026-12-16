# 0002 — Toasty in-memory SQLite pool bug (issue draft)

- Status: **draft** — for maintainer review before filing upstream against
  [tokio-rs/toasty](https://github.com/tokio-rs/toasty).
- Affects: toasty 0.7.0 / toasty-core 0.7.0 / toasty-driver-sqlite 0.7.0
  (verified against the crates.io sources; deadpool 0.13.0, rusqlite 0.39.0).
- Discovered while building `onrush-jobs` (the background-jobs crate), whose
  `JobRunner` refuses to start on `sqlite::memory:` because of this bug.

## Summary

Toasty's URL-based driver wrapper (`toasty::db::Connect`, used by
`Db::builder().connect(url)`) implements the `Driver` trait but does not forward
`max_connections()` to the inner driver, so the SQLite driver's "in-memory means
at most 1 connection" cap (`Some(1)`) is silently replaced by the trait default
(`None`) and the pool opens up to `cpu_core_count * 2` connections. Each new
pooled connection for `sqlite::memory:` calls `rusqlite::Connection::open_in_memory()`,
which by SQLite semantics creates a **separate, private, empty database** — so the
moment any concurrency forces a second pooled connection, that connection sees a
database with no tables. In 0.7.0 the observed symptom is a *panic* inside the
driver's connection task (`no such table: …` hits an `.unwrap()`), which kills the
issuing tokio task with a follow-up `RecvError` panic; the same code against
`sqlite:file.db`, or with the pool capped to one connection, works perfectly.

## Impact

- **Who hits it:** anyone who opens an in-memory database through the URL path —
  `Db::builder().connect("sqlite::memory:")` — and then runs *any* concurrent
  workload (two simultaneous queries are enough). That is the default shape of a
  test suite or a dev setup with a background worker. The documented workaround
  path (`Db::builder().build(toasty_driver_sqlite::Sqlite::in_memory())`) is
  *not* affected, because the driver's cap is only lost through the `Connect`
  wrapper.
- **What it looks like:** the first connection (the one that ran `push_schema()`)
  keeps working; every operation that lands on a newly created pooled connection
  panics its tokio task with
  `no such table: todos` → `called 'Result::unwrap()' on an 'Err' value: RecvError(())`.
  The process as a whole does not exit non-zero — subsequent sequential queries
  on the surviving connection still return `Ok` (observed below). So in a
  fire-and-forget worker setup (tasks that nobody `.await`s), workers die from
  panics while the app keeps running and the main flow keeps succeeding — easy
  to misread as flaky tests or vanishing workers.
- **Correction to our own earlier claim:** the `onrush-jobs` workstream described
  this as "concurrent workloads *silently* see missing tables/rows instead of
  erroring". That is not what 0.7.0 does: the failure is loud (task-killing
  panics), not a silent empty result set. The "silent" part is only true one
  level up — the panics occur on spawned connection/worker tasks, so whether
  anyone *observes* them depends on whether those tasks are joined. The
  underlying data model ("each new pooled connection is a separate empty
  database") was confirmed exactly as claimed.

## Minimal reproduction

Standalone project, dependencies are toasty 0.7 and tokio only. Verified with
`rustc 1.95.0` on macOS (10 logical cores, so the default pool max is 20).

`Cargo.toml`:

```toml
[package]
name = "toasty-mem-repro"
version = "0.1.0"
edition = "2024"

[dependencies]
toasty = { version = "0.7.0", features = ["sqlite"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

`src/main.rs`:

```rust
#[derive(Debug, toasty::Model)]
struct Todo {
    #[key]
    #[auto]
    id: u64,
    title: String,
}

#[tokio::main]
async fn main() {
    // mode: "mem" (default), "file", or "mem1" (in-memory, pool capped to 1)
    let mode = std::env::args().nth(1).unwrap_or_else(|| "mem".into());

    let mut builder = toasty::Db::builder();
    builder.models(toasty::models!(Todo));
    let mut db = match mode.as_str() {
        "mem" => builder.connect("sqlite::memory:").await.unwrap(),
        "mem1" => builder
            .max_pool_size(1)
            .connect("sqlite::memory:")
            .await
            .unwrap(),
        "file" => {
            let _ = std::fs::remove_file("/tmp/toasty-mem-repro.db");
            builder.connect("sqlite:/tmp/toasty-mem-repro.db").await.unwrap()
        }
        other => panic!("unknown mode {other}"),
    };

    db.push_schema().await.unwrap();
    toasty::create!(Todo { title: "seeded" })
        .exec(&mut db)
        .await
        .unwrap();

    // 8 concurrent reads force the pool to open more connections.
    let tasks: Vec<_> = (0..8)
        .map(|i| {
            let mut db = db.clone();
            tokio::spawn(async move {
                let res = toasty::query!(Todo).exec(&mut db).await;
                match res {
                    Ok(rows) => println!("task {i}: Ok, {} row(s)", rows.len()),
                    Err(e) => println!("task {i}: Err: {e}"),
                }
            })
        })
        .collect();
    for (i, t) in tasks.into_iter().enumerate() {
        if let Err(e) = t.await {
            println!("task {i}: panicked: {e}");
        }
    }

    // The same connection pool, used sequentially afterwards.
    let res = toasty::query!(Todo).exec(&mut db).await;
    match res {
        Ok(rows) => println!("after:  Ok, {} row(s)", rows.len()),
        Err(e) => println!("after:  Err: {e}"),
    }
}
```

### Observed output — `cargo run -- mem` (the bug)

Verbatim (stdout + stderr interleaved; thread/task ids vary per run; registry
path shortened to `<registry>` for width, otherwise untouched):

```text
task 0: Ok, 1 row(s)

thread 'tokio-rt-worker' (8411493) panicked at <registry>/toasty-driver-sqlite-0.7.0/src/lib.rs:183:64:
called `Result::unwrap()` on an `Err` value: SqliteFailure(Error { code: Unknown, extended_code: 1 }, Some("no such table: todos"))
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

thread 'tokio-rt-worker' (8411500) panicked at <registry>/toasty-driver-sqlite-0.7.0/src/lib.rs:183:64:
called `Result::unwrap()` on an `Err` value: SqliteFailure(Error { code: Unknown, extended_code: 1 }, Some("no such table: todos"))

thread 'tokio-rt-worker' (8411500) panicked at <registry>/toasty-0.7.0/src/db/connection.rs:57:18:
called `Result::unwrap()` on an `Err` value: RecvError(())

thread 'tokio-rt-worker' (8411493) panicked at <registry>/toasty-0.7.0/src/db/connection.rs:57:18:
called `Result::unwrap()` on an `Err` value: RecvError(())

[… the same pair of panics repeats for each of the remaining 5 failing tasks —
 7 × `no such table: todos` at toasty-driver-sqlite-0.7.0/src/lib.rs:183:64 and
 7 × `RecvError(())` at toasty-0.7.0/src/db/connection.rs:57:18 in total …]

task 1: panicked: task 14 panicked with message "called `Result::unwrap()` on an `Err` value: RecvError(())"
task 2: panicked: task 15 panicked with message "called `Result::unwrap()` on an `Err` value: RecvError(())"
task 3: panicked: task 16 panicked with message "called `Result::unwrap()` on an `Err` value: RecvError(())"
task 4: panicked: task 17 panicked with message "called `Result::unwrap()` on an `Err` value: RecvError(())"
task 5: panicked: task 18 panicked with message "called `Result::unwrap()` on an `Err` value: RecvError(())"
task 6: panicked: task 19 panicked with message "called `Result::unwrap()` on an `Err` value: RecvError(())"
task 7: panicked: task 20 panicked with message "called `Result::unwrap()` on an `Err` value: RecvError(())"
after:  Ok, 1 row(s)
[exit status: 0]
```

Exactly one task (the one that got the original connection holding the schema
and the seeded row) succeeds; the other seven force fresh pooled connections,
each a brand-new empty database, and die. Note `after: Ok, 1 row(s)` and exit
status 0: once the storm is over, the surviving connection keeps serving — the
process never *fails*, it just sheds tasks.

### Control 1 — `cargo run -- file` (file-backed, same code)

```text
task 0: Ok, 1 row(s)
task 1: Ok, 1 row(s)
task 2: Ok, 1 row(s)
task 4: Ok, 1 row(s)
task 5: Ok, 1 row(s)
task 6: Ok, 1 row(s)
task 7: Ok, 1 row(s)
task 3: Ok, 1 row(s)
after:  Ok, 1 row(s)
[exit status: 0]
```

### Control 2 — `cargo run -- mem1` (in-memory, `max_pool_size(1)`)

```text
task 0: Ok, 1 row(s)
task 1: Ok, 1 row(s)
task 2: Ok, 1 row(s)
task 3: Ok, 1 row(s)
task 4: Ok, 1 row(s)
task 5: Ok, 1 row(s)
task 6: Ok, 1 row(s)
task 7: Ok, 1 row(s)
after:  Ok, 1 row(s)
[exit status: 0]
```

### Control 3 — direct driver, no URL wrapper

Verified separately (requires adding `toasty-driver-sqlite = "0.7.0"` as a
dependency): replacing the `connect("sqlite::memory:")` call with

```rust
builder.build(toasty_driver_sqlite::Sqlite::in_memory()).await.unwrap()
```

and running the *same* concurrent workload prints `Ok, 1 row(s)` for all 8 tasks
and `after`. Identical driver, identical workload — the only difference is that
the driver is not hidden behind the `Connect` wrapper, so its
`max_connections() == Some(1)` cap reaches the pool.

## Root cause

The chain, in the published 0.7.0 sources (paths relative to
`~/.cargo/registry/src/index.crates.io-*/`):

**1. The URL path wraps the driver in `Connect`.**
`toasty-0.7.0/src/db/builder.rs:233`:

```rust
pub async fn connect(&mut self, url: &str) -> Result<Db> {
    let con = Connect::new(url).await?;
    self.build(con).await
}
```

**2. `Connect`'s `Driver` impl forwards five methods — but not
`max_connections`.** `toasty-0.7.0/src/db/connect.rs:122-142`:

```rust
impl Driver for Connect {
    fn url(&self) -> Cow<'_, str> {
        self.driver.url()
    }

    fn capability(&self) -> &'static Capability {
        self.driver.capability()
    }

    async fn connect(&self) -> Result<Box<dyn Connection>> {
        self.driver.connect().await
    }

    fn generate_migration(&self, schema_diff: &diff::Schema<'_>) -> Migration {
        self.driver.generate_migration(schema_diff)
    }

    async fn reset_db(&self) -> Result<()> {
        self.driver.reset_db().await
    }
}
```

**3. So the trait's default kicks in and reports "no cap".**
`toasty-core-0.7.0/src/driver.rs:108-112`:

```rust
/// Returns the maximum number of simultaneous database connections supported. For example,
/// this is `Some(1)` for the in-memory SQLite driver which cannot be pooled.
fn max_connections(&self) -> Option<usize> {
    None
}
```

**4. …even though the inner SQLite driver knows better.**
`toasty-driver-sqlite-0.7.0/src/lib.rs:120-122`:

```rust
fn max_connections(&self) -> Option<usize> {
    matches!(self, Self::InMemory).then_some(1)
}
```

(`sqlite::memory:` does map to `InMemory`: `Sqlite::new` checks
`if url.path() == ":memory:"` at `toasty-driver-sqlite-0.7.0/src/lib.rs:81-82`.)

**5. The pool caps its size by asking the driver it was given — which is the
`Connect` wrapper.** `toasty-0.7.0/src/db/pool.rs:80-93`:

```rust
let driver_cap = driver.max_connections();

let effective_max = match driver_cap {
    Some(cap) if cap < config.max_size => {
        tracing::warn!(
            requested = config.max_size,
            cap,
            "driver caps max pool size below the requested value; using driver cap"
        );
        cap
    }
    _ => config.max_size,
};
```

With `driver_cap == None`, `effective_max` is the deadpool default
(`cpu_core_count * 2`; `deadpool-0.13.0/src/managed/config.rs:51-55`) — 20 on
the 10-core test machine.

**6. Every new pooled connection is a fresh `driver.connect()`.**
`toasty-0.7.0/src/db/pool.rs:186-196` (`impl deadpool::managed::Manager`):

```rust
async fn create(&self) -> Result<Self::Type, Self::Error> {
    tracing::debug!("creating new pooled connection");
    let connection = self.driver.connect().await.inspect_err(|e| {
        tracing::error!(error = %e, "failed to create database connection");
    })?;
    ...
```

**7. And for in-memory SQLite, every `connect()` is a brand-new private
database.** `toasty-driver-sqlite-0.7.0/src/lib.rs:113-116` and `:161-163`:

```rust
let connection = match self {
    Sqlite::File(path) => Connection::open(path)?,
    Sqlite::InMemory => Connection::in_memory(),
};
```

```rust
pub fn in_memory() -> Self {
    let connection = RusqliteConnection::open_in_memory().unwrap();
```

SQLite defines `:memory:` as a private database per connection ("every
:memory: database is distinct from every other" — sqlite.org/inmemorydb.html),
so connection #2 has no `todos` table and no rows. `push_schema()` only ran on
connection #1.

**8. Why it panics instead of returning `Err`.** The driver unwraps statement
preparation — `toasty-driver-sqlite-0.7.0/src/lib.rs:183`:

```rust
let mut stmt = self.connection.prepare_cached(sql_str).unwrap();
```

`no such table: todos` therefore panics the dedicated connection task (each
pooled connection is owned by a spawned task; see
`toasty-0.7.0/src/db/connection_task.rs`). The caller awaiting the oneshot
response then unwraps the resulting `RecvError` —
`toasty-0.7.0/src/db/connection.rs:57`:

```rust
rx.await.unwrap()
```

— which is the second panic in the output, the one that actually kills the
user's task. This is why the failure mode is "panic", not "Err" and not
"silently empty results".

## Suggested fixes upstream

1. **Forward the cap through `Connect`** (the minimal, surgical fix) — add to
   `impl Driver for Connect` in `toasty-0.7.0/src/db/connect.rs`:

   ```rust
   fn max_connections(&self) -> Option<usize> {
       self.driver.max_connections()
   }
   ```

   Control 3 above demonstrates that the existing cap mechanism already does the
   right thing once it can see the inner driver: the pool clamps to 1 and the
   identical workload succeeds. (`Builder::max_pool_size`'s doc comment already
   promises this behavior for in-memory SQLite — "an in-memory SQLite database
   forces a single connection", `toasty-0.7.0/src/db/builder.rs:93-95` — the
   URL path just doesn't deliver it.)

2. **Harden the trait against the next wrapper** — a defaulted
   `max_connections()` makes every `Driver`-wrapping type (the codebase's own
   `Connect`, test mocks, user middleware) silently lossy. Making it a required
   method, or routing the pool's query through something wrappers cannot
   accidentally drop, would prevent a recurrence. (Design suggestion, not
   load-bearing for the fix.)

3. **Return `Err` instead of panicking in the SQLite driver** — independent of
   the pool bug, `prepare_cached(...).unwrap()` at
   `toasty-driver-sqlite-0.7.0/src/lib.rs:183` (and the `.query(...).unwrap()`
   a few lines below) turn *any* SQL error into a connection-task panic plus a
   `RecvError` panic in the caller. Propagating these as
   `Error::driver_operation_failed` (as the surrounding code already does for
   `execute`) would have made this bug a catchable error instead of a
   task-killer.

4. **A shared-cache in-memory URI is possible but not currently expressible,
   and probably not the right default.** rusqlite's default `OpenFlags` include
   `SQLITE_OPEN_URI` (`rusqlite-0.39.0/src/lib.rs:1243-1250`), and
   `Connection::open` uses those defaults (`rusqlite-0.39.0/src/lib.rs:428-431`),
   so a `file::memory:?cache=shared` URI *would* be honored if it reached
   rusqlite intact. It cannot today: `Sqlite::new` keeps only `url.path()`
   (`toasty-driver-sqlite-0.7.0/src/lib.rs:81-87`), dropping the query string,
   so `cache=shared` is lost before it reaches the driver. Whether a
   shared-cache in-memory database behaves well under Toasty's pool is an
   **untested hypothesis** (we did not run it), and SQLite's own documentation
   discourages shared-cache mode generally — given that the single-connection
   cap is already implemented and merely needs forwarding, fix (1) looks
   strictly simpler and safer.

## How onrush works around it today

onrush's `Repo::connect` goes through the affected URL path
(`crates/onrush-orm/src/repo.rs:157-163` calls `Db::builder().connect(url)`),
so the bug is live for any onrush app on `sqlite::memory:`. Two mitigations are
in place:

1. **`JobRunner::start()` refuses to boot on in-memory SQLite** —
   `crates/onrush-jobs/src/runner.rs:202-209`:

   ```rust
   if self.repo.db().driver().url() == "sqlite::memory:" {
       return Err(Error::internal(
           "JobRunner cannot run on `sqlite::memory:` — each new pooled in-memory \
            connection is a separate empty database, so concurrent workers would see \
            missing tables; use a file-backed database (`sqlite:dev.db`) or postgres, \
            and in tests run jobs inline with `onrush_jobs::testing::drain`",
       ));
   }
   ```

   with the rationale documented on the method (`runner.rs:185-193`):

   ```text
   /// # Why not `sqlite::memory:`?
   ///
   /// Toasty pools in-memory SQLite connections, and every **new** pooled
   /// connection opens a separate, empty database — so the moment concurrent
   /// workers force a second connection, they see a database without the app's
   /// tables. A background runner is concurrent by nature, so it refuses to
   /// start rather than corrupt the run. Use a file-backed database
   /// (`sqlite:dev.db`) or Postgres; in tests, run jobs inline with
   /// [`testing::drain`](crate::testing::drain), which works fine in memory.
   ```

2. **The jobs schema sync skips the WAL pragma for in-memory databases**
   (`crates/onrush-jobs/src/schema.rs:116-117`), a smaller cousin of the same
   special-casing.

Once the upstream fix lands (a pool capped at 1 connection for
`sqlite::memory:`), the guard could be relaxed — though a single-connection
runner plus app would serialize all database access, so file-backed SQLite or
Postgres would remain the recommendation for actually *running* workers.

## Ready-to-paste GitHub issue draft

````markdown
# `Db::builder().connect("sqlite::memory:")` opens a multi-connection pool; every new pooled connection is a separate empty database

**Version:** toasty 0.7.0 (toasty-core 0.7.0, toasty-driver-sqlite 0.7.0)

## What happens

Opening an in-memory SQLite database through the URL path and running any
concurrent workload panics the connection tasks with `no such table`:

```rust
let mut db = toasty::Db::builder()
    .models(toasty::models!(Todo))
    .connect("sqlite::memory:")   // URL path — affected
    .await?;
db.push_schema().await?;
// seed one row, then run 8 concurrent `toasty::query!(Todo).exec(...)` tasks
```

One task succeeds (it gets the connection that ran `push_schema`); the other
seven force fresh pooled connections — each a brand-new, empty in-memory
database — and die with:

```text
thread 'tokio-rt-worker' panicked at toasty-driver-sqlite-0.7.0/src/lib.rs:183:64:
called `Result::unwrap()` on an `Err` value: SqliteFailure(Error { code: Unknown,
extended_code: 1 }, Some("no such table: todos"))

thread 'tokio-rt-worker' panicked at toasty-0.7.0/src/db/connection.rs:57:18:
called `Result::unwrap()` on an `Err` value: RecvError(())
```

The process itself keeps running (exit status 0) and later sequential queries
on the surviving connection succeed — so in detached-task setups this looks
like flaky tests or silently vanishing workers rather than a database bug.

The same program works against `sqlite:file.db`, with
`.max_pool_size(1).connect("sqlite::memory:")`, and with
`.build(toasty_driver_sqlite::Sqlite::in_memory())` (no URL wrapper).

## Root cause

`Sqlite::max_connections()` correctly returns `Some(1)` for `InMemory`
(toasty-driver-sqlite/src/lib.rs:120-122), and `Pool::new` correctly clamps
the pool to a driver cap (toasty/src/db/pool.rs:80-93). But
`Db::builder().connect(url)` wraps the driver in `Connect`
(toasty/src/db/builder.rs:233), and `impl Driver for Connect`
(toasty/src/db/connect.rs:122-142) forwards `url`, `capability`, `connect`,
`generate_migration`, and `reset_db` — **but not `max_connections`** — so the
trait default `None` (toasty-core/src/driver.rs:110-112) reaches the pool and
it sizes itself to `cpu_core_count * 2`. Each `Manager::create` then calls
`driver.connect()` (toasty/src/db/pool.rs:186-190), which for `InMemory` is
`rusqlite::Connection::open_in_memory()` — a separate private database per
SQLite `:memory:` semantics.

## Suggested fix

Forward the cap in `impl Driver for Connect`:

```rust
fn max_connections(&self) -> Option<usize> {
    self.driver.max_connections()
}
```

Verified that the equivalent (capping the pool to 1) fixes the repro.
Possibly also worth considering:

- making `max_connections` a required trait method so future `Driver`
  wrappers can't silently drop it;
- returning `Err` instead of `.unwrap()`ing `prepare_cached` in the SQLite
  driver (toasty-driver-sqlite/src/lib.rs:183), so a missing table is a
  catchable error rather than a connection-task panic followed by a
  `RecvError` panic in the caller.

Happy to send a PR for the one-line forward if that's the preferred shape.
````
