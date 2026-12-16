# ADR 0045: Child rows as the actor in an action, and a guard that cannot hang

Status: accepted (0.33).

## Context

The fifth dogfood run found two problems in typed actions.

- **R5-13.** To add an `OrderLine` in an action on `Order`, the app had to use `ctx.unscoped_tx()`. That handle is trusted: it skips the create policy, the reference check and the owner stamp. `ctx.tx()` had no one-row write.
- **R5-5.** `ctx.enqueue(..)` while a guard of `ctx.unscoped_tx()` was alive hung for 30 s and gave a 503. The action keeps its transaction behind one async mutex. A guard holds it. `ctx.enqueue` locks it again on the same task, so the wait never ends.

## Decisions

1. **`ScopedTx::create_with`.** It mirrors `ActorRepo::create_with` on the transaction: it uses `prepare_create` (parent stamp, pre-check, rules, hook, owner stamp), `check_refs`, the insert (with sequence and audit) and `check_created`. We reused the shared functions, so the two paths cannot drift. On a handle from `under` the parent key is stamped. We did not add `ctx.children::<R>()`: `under` already names the parent, and the action may run on a different row than the parent. It drops the `cast` input of a column that the actor may not read (`#[rush(read_if = ..)]`, ADR 0042), as `ActorRepo::create_with` does. A `put` stays.
2. **It is the only one-row write on `ScopedTx`.** Update and destroy of other rows stay on the trusted handle. A create is the case that actions need: a new row has no stored state to lock or to hide.
3. **`ctx.enqueue` fails fast, it does not reuse the guard.** The guard holds `&mut TxRepo`. A second user of the same transaction cannot exist at the same time, and the job row needs an executor. We did not defer the insert to the end of the body: `enqueue` returns the `JobId` that the insert makes, and `enqueue_unique` must query before it can answer. We chose a named error (`ActionContext::checked_unscoped_tx`) over a hang. It is a bug in the action, found at the first test run.
4. **The context counts the guards of the body.** `ctx.tx()` and `ctx.unscoped_tx()` count their guard while it lives. `ctx.enqueue` fails only while that count is above zero. A short hold of the context itself (two `ctx.enqueue` calls in sibling futures of `join!`) is not a guard of the body: the second call waits for the first and does not fail.
5. **`ctx.after_commit` works with a live guard.** A callback needs no executor. While the body holds a guard, the context keeps the callback and the engine hands it to the transaction when the body ends (`ActionContext::finish`). The order among callbacks that arrive in one body is not part of the contract when a guard is alive.
6. **`ctx.tx()` and `ctx.unscoped_tx()` still wait for a held guard.** They return a guard, not a `Result`, so a change would break every action. A panic would also break a correct body that uses two guards in sibling futures. When the body holds a guard, they log an error that names the cause before the wait starts.

## Consequences

- No breaking change. An action that hung now returns an error.
- A test of an action that enqueues with a guard fails in the first run, on SQLite and PostgreSQL.
- `ScopedTx::create_with` names its actor in the audit row, also in a plain `repo.transaction`, whose own writer is `System`. A `System` handle keeps the writer of the transaction.
