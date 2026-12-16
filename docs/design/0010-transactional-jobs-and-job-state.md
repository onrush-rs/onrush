# ADR 0010 — Transactional job enqueue, `after_commit`, and app state in jobs

- Status: **accepted** (2026-12-09). The maintainer approved the direction. The decisions in
  section 4 are the ones the code implements. "Implementation deviations" (the last section)
  records where the code differs.
- Snapshot: file and line references are for `main` at `a9c99a94` (release 0.29.0).
- Source: the dogfooding run of a POS app on 0.29.0 (`scratch-pos/NOTES.md`, step 5, findings 1
  and 2; items 2 and 9 of the final list).

## 0. Recommendation in one paragraph

Let a job row join the transaction of the write that causes it (the outbox pattern). The jobs
table lives in the app database, so one `INSERT` on the open transaction is enough. Add two
extension traits to `onrush-jobs`: `TxJobs` on `TxRepo` (`tx.enqueue(job)`) and `ActionJobs` on
`ActionContext` (`ctx.enqueue(job)`). Both have the four verbs of the free functions
(`enqueue`, `enqueue_in`, `enqueue_at`, `enqueue_unique`). Add `TxRepo::after_commit` and
`ActionContext::after_commit` in `onrush-orm` for side effects that are not database writes. A
callback runs after `COMMIT` and never on a rollback. For item 7, give `JobContext` the managed
values of the app (`ctx.get::<Mailer>()?`). `JobRunner` receives them from `Onrush::serve`
through a new defaulted method `Service::attach_state`, or from `JobRunner::state` in a test.
Remove the process-global default mailer (`set_default_mailer`, `default_mailer`,
`boot_default_mailer`, `manage_default_mailer`). `EmailJob` reads `ctx.get::<Mailer>()`.

## 1. What exists

### 1.1 Enqueue takes a `Repo`

- `enqueue`, `enqueue_in`, `enqueue_at` and `enqueue_unique` take `&Repo`
  (`crates/onrush-jobs/src/enqueue.rs:28`–`:75`). Each runs one raw `INSERT` through
  `db::query`, which takes its own pooled connection inside a `tokio::spawn` shield
  (`db.rs:84`).
- That row is **not** part of any transaction of the caller. Two failures follow:
  1. The caller enqueues, then its own write rolls back. The job runs for a write that never
     happened.
  2. The caller commits, then enqueues. A crash between the two loses the job.
- An `ActionContext` has no `Repo` (`onrush-orm/src/action.rs:531`). It has `unscoped_tx()`,
  which is the transaction of the action. So an action could not enqueue at all. The POS app
  wrote a polling outbox that scans every 15 s.

### 1.2 Jobs cannot reach app state

- `JobContext` holds `repo`, `job_id`, `attempt`, `max_attempts`, `queue`
  (`onrush-jobs/src/job.rs:178`). `JobRunner::new(repo)` takes a repo only (`runner.rs:147`).
- `Service::start` (`onrush-core/src/service.rs:40`) gets no state. `onrush-core` sits below
  `onrush-web`, so a service cannot name `AppState`.
- The workaround is a process-global: `set_default_mailer` (`onrush-mailer/src/jobs.rs:40`),
  a `OnceLock<Mailer>`. Its second call logs "called more than once" and keeps the first. In a
  test binary that boots two apps, the second app sends mail through the mailbox of the first.
- The recipe of `rush gen mailer` says "deliver anywhere you hold the state (a handler, a job):
  `state.get::<Mailer>()`". A job does not hold the state, so the sentence was false
  (`templates/mailer.rs.in:19`).

### 1.3 Pieces that already fit

- `TxRepo` buffers change notices and publishes them after `COMMIT` (`tx.rs:160`–`:185`). A
  savepoint has its own buffer. It merges into the parent on release and drops on rollback
  (`tx.rs:454`–`:482`). `after_commit` follows the same rules.
- `ActionContext::unscoped_tx()` is the one transaction of an action, of a `run_many` and of a
  collection action. A job written there commits with the action's update.
- The unique-key index of the jobs table is partial and enforced by the database
  (`schema.rs`). `enqueue_unique` needs the same check on a transaction.

## 2. Goals and non-goals

Goals.
- A job enqueued from an action or `repo.transaction` commits or rolls back with that write. No
  worker sees the row before the commit.
- The same holds for `run_many`, collection actions, an `edges(none)` action, and a savepoint.
- A job reads the values that the app manages, with no process-global.
- A test with two apps in one process cannot cross their state.

Non-goals.
- No new job table, no new column, no migration.
- No `#[action(after_commit = f)]` attribute. A body can call `ctx.after_commit(..)`.
- No async `after_commit` callbacks and no retry of a failed callback (section 4, D5).
- No wake-up signal to the runner. A worker polls (1 s by default). The row is visible after the
  commit and runs on the next poll.

## 3. Options

**A. A free function `jobs::enqueue_in_tx(&mut TxRepo, job)`.** Smallest. It reads poorly in an
action (`ctx.unscoped_tx().await`) and the name `enqueue_in` is taken by "delay".

**B. Extension traits on `TxRepo` and `ActionContext`.** `tx.enqueue(job)` and
`ctx.enqueue(job)`. `onrush-orm` cannot depend on `onrush-jobs` (the dependency runs the other
way), so the verbs must live in `onrush-jobs` as traits. The cost is one `use`.

**C. `#[action(after_commit = fn)]` only.** Gives exactly-once only if the callback itself writes
a job in a new transaction. A crash between commit and callback loses the job. It is the polling
outbox in a different shape.

**D. A callback only (`ctx.after_commit(|| enqueue(..))`).** Same flaw as C. Rejected.

Decision: B for the job rows (they are database writes and must be atomic), plus a sync
`after_commit` for effects that are not (section 4, D4).

For item 7 the options were: (1) a `JobRunner::new(repo, state)` constructor; (2) a
`Service::attach_state` hook that `serve` calls; (3) keep the process-global. Option 3 is the
bug. Option 1 needs the state at the line where the runner is built, and `main` builds the
runner from `app.repo()` before `serve` (the scaffold does this). Option 2 needs no change in
app code. It is the decision, with an explicit `JobRunner::state(handle)` for a test that
drains.

## 4. Decisions

**D1. The job row is one `INSERT` on the executor of the transaction.** `TxRepo::executor()`
returns `&mut dyn toasty::Executor` for an extension that owns a table. The jobs crate writes
through it. No spawn shield and no busy retry on this path: the transaction already holds the
write lock (SQLite `BEGIN IMMEDIATE`) and its connection cannot move. A missing table gives the
same error as `enqueue` ("call `onrush_jobs::sync_schema`").

**D2. Two traits, same four verbs.** `TxJobs` for `TxRepo` (`&mut self`) and `ActionJobs` for
`ActionContext` (`&self`). Both return `Result<JobId>` (`Result<UniqueEnqueue>` for the unique
verb). The traits are not in the prelude, like all extension types. A transaction owner imports
`onrush::jobs::TxJobs`.

**D3. `enqueue_unique` on a transaction inserts in a savepoint.** PostgreSQL aborts a
transaction after a failed statement. The unique violation is the expected race loser, so the
insert runs in a savepoint (`tx.transaction`). On a violation it rolls back to the savepoint,
checks for the pending key, and returns `Skipped(id)`. The outer transaction stays usable. The
check sees the uncommitted jobs of the same transaction. On PostgreSQL a racing transaction that
holds the same key makes the insert wait for it, then violate, then skip. On SQLite writers
queue, so the loser sees the committed key.

**D4. `after_commit` is sync, in registration order, after the notices.**
`TxRepo::after_commit(impl FnOnce() + Send + 'static)` and
`ActionContext::after_commit` (async only because it locks the action's transaction).
- A rollback, a failed commit, a panic or a dropped future runs none.
- A savepoint that releases hands its callbacks to the parent. A savepoint that rolls back drops
  them. A released savepoint inside a transaction that then rolls back runs none.
- A panic in a callback is caught and logged. The commit stands and the next callback runs.
- `run_many` is one transaction, so one failing id drops every callback.

**D5. The callback is at-most-once and not durable.** A process crash after `COMMIT` and before
the callback loses it. That is right for a broadcast or a cache eviction, and wrong for work
that must happen. The docs say so, and point to `tx.enqueue` for the second kind. An async
callback would need a runtime handle and an error policy. A callback that needs async work calls
`tokio::spawn`.

**D6. `JobContext` exposes the managed values.** `ctx.get::<T>() -> Result<&T>` and
`ctx.state() -> Result<&StateHandle>`. The errors name the fix: a runner without state says to
use `Onrush::service(runner)` or `JobRunner::state`; an unmanaged type names the type and
`Onrush::manage`.

**D7. `StateHandle` lives in `onrush-core`.** A trait `StateLookup` (`fn lookup(&self, TypeId)
-> Option<&(dyn Any + Send + Sync)>`) and a cloneable `StateHandle(Arc<dyn StateLookup>)` with
`get::<T>()` and `require::<T>()`. `AppState` implements `StateLookup` and gets
`AppState::handle()`. The jobs crate stays free of `onrush-web` (the `dashboard` feature is
optional).

**D8. `Service::attach_state(&mut self, StateHandle)` has a default empty body.** `Onrush::serve`
calls it on every service, in registration order, before `start`. `JobRunner` keeps the handle
unless the caller already set one with `JobRunner::state` (the explicit call wins).
`ClusterService` forwards the call. Other services ignore it. This is not a breaking change to
`Service`.

**D9. `drain` takes the state through the runner.** The brief proposed `drain(repo, runner,
state)`. The runner already carries what a live runner carries, so a test and production run
the same code: `JobRunner::new(repo).state(app.state().handle())`. `drain` and `start` keep
their signatures.

**D10. The process-global mailer goes.** `set_default_mailer`, `default_mailer`,
`boot_default_mailer` and `manage_default_mailer` are removed. `EmailJob::perform` calls
`ctx.get::<Mailer>()?`. The app manages the `Mailer` once (`.manage(mailer)`), which handlers
already need. Add `Mailer::deliver_later_tx(&self, tx, email)`, the mail form of D2.

## 5. Exact API

```rust
// onrush-core
pub trait StateLookup: Send + Sync + 'static {
    fn lookup(&self, id: TypeId) -> Option<&(dyn Any + Send + Sync)>;
}
pub struct StateHandle(/* Arc<dyn StateLookup> */);   // Clone
impl StateHandle {
    pub fn new(state: impl StateLookup) -> Self;
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T>;
    pub fn require<T: Send + Sync + 'static>(&self) -> Result<&T>;
}
trait Service { fn attach_state(&mut self, _state: StateHandle) {} /* ... */ }

// onrush-web
impl StateLookup for AppState {}
impl AppState { pub fn handle(&self) -> StateHandle; }

// onrush-orm
impl TxRepo<'_> {
    pub fn after_commit(&mut self, callback: impl FnOnce() + Send + 'static);
    pub fn sql_backend(&self) -> Result<SqlBackend, String>;
    pub fn executor(&mut self) -> &mut dyn toasty::Executor;
}
impl ActionContext<'_, '_> {
    pub async fn after_commit(&self, callback: impl FnOnce() + Send + 'static);
}

// onrush-jobs
pub trait TxJobs {        // for TxRepo<'_>
    fn enqueue<J: Job>(&mut self, job: J) -> impl Future<Output = Result<JobId>> + Send;
    fn enqueue_in<J: Job>(&mut self, job: J, delay: Duration) -> impl Future<..> + Send;
    fn enqueue_at<J: Job>(&mut self, job: J, at: Timestamp) -> impl Future<..> + Send;
    fn enqueue_unique<J: Job>(&mut self, key: &str, job: J)
        -> impl Future<Output = Result<UniqueEnqueue>> + Send;
}
pub trait ActionJobs { /* the same four verbs on `&self`, for ActionContext<'_, '_> */ }
impl JobContext {
    pub fn get<T: Send + Sync + 'static>(&self) -> Result<&T>;
    pub fn state(&self) -> Result<&StateHandle>;
}
impl JobRunner { pub fn state(self, state: StateHandle) -> Self; }

// onrush-mailer (feature `jobs`)
impl Mailer {
    pub async fn deliver_later_tx(&self, tx: &mut TxRepo<'_>, email: Email) -> Result<JobId>;
}
// removed: set_default_mailer, default_mailer, boot_default_mailer, manage_default_mailer
```

Use:

```rust
use onrush::jobs::ActionJobs;

#[action]
async fn checkout(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
    ctx.enqueue(SendReceipt { order_id: self.id }).await?;   // commits with the update
    Ok(Changeset::new().put(Order::PAID, true))
}
```

## 6. Error messages

- No runner state: ``this job runner has no app state: register it with `Onrush::service(runner)`,
  or call `JobRunner::state(app.state().handle())` (a test with `drain` does)``.
- Unmanaged type: ``the app state has no managed `my_app::Gateway`: attach it with
  `Onrush::manage` at boot``.
- Missing jobs table (any path): ``the `onrush_jobs` table is missing; call
  `onrush_jobs::sync_schema(&repo)` once at boot, after connecting``.
- No `Mailer`: the second message above, for `onrush_mailer::Mailer`. The job retries, then is
  discarded with that text on its row.

## 7. Interactions

- **Notices.** The change notices of the write and the `after_commit` callbacks flush together,
  notices first.
- **`run_many`, collection and `edges(none)` actions.** All use the one engine transaction, so
  the traits work in each. Tests cover all three.
- **Policies and scope.** `ctx.enqueue` writes the jobs table, not a resource. No actor scope
  applies. The job runs with no actor. The docs tell the author to put what the job needs into
  its args, and to re-check the rest.
- **Hooks.** The `validate` hook does not see the job row.
- **Uniqueness keys.** A key frees when its job completes or is discarded (unchanged).
- **Split deployments.** A worker process builds its own app. It manages its own `Mailer`.
- **SQLite memory.** The runner refuses `sqlite::memory:` (unchanged). `tx.enqueue` works on it,
  as does `drain`.

## 8. Migration impact

Breaking, listed in `docs/src/upgrading-0.30.md`:
1. `set_default_mailer`, `default_mailer`, `boot_default_mailer` and `manage_default_mailer` are
   removed. Fix: `.manage(mailer)` on the app, and register `EmailJob` on a runner that you hand
   to `Onrush::service` (or give `JobRunner::state` in a test).
2. `onrush_orm::TxRepo` gains required private fields only. No source change.
3. `Service` gains a defaulted method. A type that implements `Service` needs no change.

Added, not breaking: the traits `TxJobs` and `ActionJobs`, `after_commit`, `JobContext::{get,
state}`, `JobRunner::state`, `StateHandle`, `StateLookup`, `AppState::handle`,
`Mailer::deliver_later_tx`, `TxRepo::{executor, sql_backend}`.

## 9. Test plan

`onrush-orm` (`after_commit_cases.rs`, SQLite and PostgreSQL): order and timing; rollback; a
savepoint that releases or rolls back; a panicking callback; an action callback; a failed body,
a refused changeset and a failed `run_many` run none.

`onrush-jobs` (`in_tx_cases.rs`, SQLite and PostgreSQL): commit; invisible to a second
connection before commit; rollback; savepoints; delayed jobs; unique keys in a transaction
(duplicate, committed key, rolled-back key, a transaction still usable after a duplicate); two
racing transactions with one key; an action; a failed body, a refused changeset and a missing id
leave no job; `run_many` is all or nothing; a collection action; a keyed action twice; an
`edges(none)` action; the missing-table error.
`state.rs`: `drain` with state; no state; unmanaged type; explicit state wins; `serve` hands the
state to the runner.

`onrush-mailer`: a worker delivers through its own state; two apps do not share a mailer;
`deliver_later_tx` follows the transaction; a served runner delivers through the managed
`Mailer`; no managed `Mailer` is a clear, discarded failure.

Verify by removal: restore the pre-change code of `TxRepo::transaction`'s callback merge and of
the unique savepoint, and watch the named cases fail.

## 10. Open questions, decided

- **A wake-up after commit.** Not now. The poll interval is 1 s. A wake would need a channel
  from the transaction to the runner, and a multi-process deployment needs a database
  notification anyway.
- **Should `after_commit` be async?** No (D5).
- **`JobContext::app_state()` returning the whole `AppState`?** No. A job that needs pub/sub
  manages a handle for it. The narrow handle keeps `onrush-jobs` free of the web layer.
- **`drain` signature.** Unchanged (D9).

## 11. Implementation deviations

- **`Prepared` row.** A `Job` is `Send` but not `Sync`. A future that holds `&J` across an `await`
  is not `Send`, and the trait futures must be. The enqueue code builds the binds (`Prepared`)
  before its first `await` and drops the job. The free `enqueue` functions use the same type.
- **`drain` keeps its signature (D9).** The state comes from the runner. The generated job test
  calls `.state(app.state().handle())`.
- **`ClusterService` forwards `attach_state`** to the service that it wraps, so a closure service
  inside it still receives the state.
- **`rush gen job` prints a second example** (the transactional enqueue), and the job template
  carries a comment that shows `ctx.get`. The conflict check of `rush gen mailer` no longer
  looks for `manage_default_mailer(`.
- **The SQLite race case does not need the savepoint.** SQLite queues writers, so the loser of
  the race sees the committed key. Only the PostgreSQL lane fails without the savepoint
  (`current transaction is aborted`), as section 4 D3 predicts.
- **Verification by removal.** Each change was reverted from a backup, the named tests failed,
  and the code was restored:
  1. The savepoint around the unique insert (PostgreSQL lane): `case_a_racing_unique_key_inserts_once`
     failed with "current transaction is aborted".
  2. The merge of a released savepoint's callbacks into the parent (`tx.rs`): the savepoint case
     failed.
  3. Running callbacks on a rollback: `case_a_rollback_runs_none` and
     `case_a_failed_action_runs_no_callback` failed.
  4. `JobRunner::attach_state` as a no-op: `serve_hands_the_managed_state_to_the_runner` failed.
- **Validation follow-ups.**
  1. On SQLite the write permit of `Repo::transaction` is released before the `after_commit`
     callbacks run. A slow callback no longer holds up the next writer. The change notices still
     publish under the permit, so their order across transactions is unchanged.
  2. A new case, `case_callbacks_run_after_the_notices`, records the notices and the callbacks
     in one log. It fails when the callbacks run before `COMMIT`. No earlier case caught that.
  3. The failing `run_many` cases now use a missing id that sorts last
     (`Uuid::from_u128(u128::MAX)`). The old id sorted first, so the run failed before any
     job or callback was registered, and the cases proved nothing.
  4. The CI PostgreSQL job runs `postgres_in_tx`. It did not run in CI before.
