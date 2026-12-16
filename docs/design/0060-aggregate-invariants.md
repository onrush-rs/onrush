# ADR 0060: Aggregate invariants

Status: accepted (0.36).

## Context

The eighth dogfood run (R8-8) built a point-of-sale app on ADR 0053. Three rules of the data need other rows:

- "The order total equals the sum of its lines."
- "A payment never exceeds the open balance of the order."
- "A cashier has at most three open orders."

A 0053 invariant is a sync `fn(&Row)` or `fn(&Row, &Parent)`. It sees one row and its locked parent. A rule over siblings had to move into an action, and an action binds no job, no seed and no `System` write. The app computed the total in the action and checked it in a test.

## Decisions

1. **A new form, `#[invariant(aggregate, touched_by(A, B), scope = col)]`.** It is an `async fn(row: &Subject, ctx: &mut InvariantCtx<'_>) -> Result<()>` in `#[onrush::actions]` of the **subject** (the `Order`). We kept the attribute: an aggregate rule is the same idea, "what must be true", and it binds the same writers. We did not add `#[invariant(children = OrderLine)] fn(&Order, &[OrderLine])`. It loads every child on every touch, and the rule rarely needs the rows (a `sum` or a `count` is one query). The `ctx` form leaves the query to the rule.
2. **`InvariantCtx` is a read-only view of the transaction of the write.** `ctx.query::<R>()` returns `InvariantQuery<R>` with `filter`, `with_trashed`, `all`, `first`, `count`, `sum`, `min` and `max`. It has no write verb and no bulk verb. It reads on the same executor, so it sees the writes of the transaction. `ctx` is `&mut` because the executor is exclusive, as for `TxRepo::query`.
3. **The rule is judged at the end of the outermost transaction, before the commit, once for each touched subject.** We did not judge after each write of a child. The state in the middle of an action is often broken on purpose: `add_item` writes the line, then the engine writes the new total. A check per write would refuse the first step. The end state is the state that other transactions can see, so it is the one to judge. A refusal rolls the whole transaction back. A caller that catches an error in the middle and goes on still commits nothing that breaks the rule.
4. **A subject is touched by its own create and update, or by a create, update or destroy of a `touched_by` row.** The child must have a `#[rush(parent)]` column that names the subject (the same `__ChildOf` check as ADR 0046: a compile error otherwise). A restore of the subject is an update. A destroy of the subject touches nothing: there is no row to judge. A move of a child to another parent is not an onrush write (see ADR 0053), so the touch names the stored parent. A touch is recorded only after the write succeeds and passes the plain invariants: a refused write, or a destroy that removes no row, touches nothing. So a caller that catches the refusal and commits does not get a judgement of a subject that it did not change.
5. **Touches live in the notice buffer of the transaction.** A savepoint that rolls back drops its touches. A savepoint that releases hands them to the outer transaction. The set is deduplicated by (rule, subject key), so ten lines of one order judge the order once. The cost is one read of the subject row and the queries of the rule, for each touched subject. A write of a `touched_by` child that is an update or a member write also reads its stored row, to find the subject. A write of a subject without a `scope` reads nothing more: its key is the id of the write.
6. **The subject is locked before the touching write.** A write of a `touched_by` child locks the subject row (`FOR UPDATE` on PostgreSQL) before the insert, in the same places as ADR 0053 (`before_create`, `before_update`, `before_member`, `lock_parent_first`). The order is the subject, then the child, as everywhere. Two writers of one order then run one after the other. The second one waits for the commit of the first one, and its rule reads the committed work of the first one (the statements of a PostgreSQL transaction read at `READ COMMITTED`). Locking at the end instead would deadlock two inserts: each holds the share lock of the foreign key, and each waits for the exclusive lock of the other.
7. **`scope = column` serializes writers of different rows with one value.** "Three open orders per cashier" has no parent row to lock. The engine takes `pg_advisory_xact_lock(hashtextextended(key, 0))` before a create or update of the subject. The key joins the model, the rule and the value of the column (the stored value and the new one, in a fixed order). The lock lasts until the commit. An update or a restore of the subject locks its row (`FOR UPDATE`) **before** the scope lock. A typed action and a hooked update lock the row first too, and a write of a child locks the row only. So every single-subject writer takes the row, then the scope. When a plain update took the scope first, it deadlocked with an action on the same order (the race test `actions_and_updates_of_a_scoped_order_never_deadlock_postgres`). SQLite needs none: the transaction holds the write lock from its first statement. A transaction opened with a deferred SQLite mode is refused, as for `lock_row`. `scope` covers the writes of the subject itself. A rule that counts over rows of other subjects and is touched through a child is serialized by the row lock of its own subject only.
8. **A bulk write is refused,** as in 0053: `update_all` of the subject, and `update_all`, `destroy_all`, `purge_all` and `delete_unless_last` of a `touched_by` resource are a `500` that names `without_invariants`. We did not judge per touched parent. One statement does not report the parents it touched, and a read of them before the write is a race. `destroy_all` of the subject is not refused: there is nothing to judge.
9. **A cascade is not judged,** as in 0053. A destroy of the order removes its lines, and the order is gone.
10. **`without_invariants` skips the rule.** Writes in the closure lock nothing and touch nothing. A touch made earlier in the transaction stays and is judged. The switch ends with the closure.
11. **The registry is the `inventory`.** `#[onrush::actions]` submits one `AggregateRule` for each aggregate rule. The funnel finds the rules of a write by the `TypeId` of its resource. A `touched_by` child declares nothing itself, so it needs no change. A resource that a rule involves opens a transaction for its `Repo` verbs, like a resource with a plain invariant.
12. **The error is the one the rule returns,** as in 0053: `Error::invalid("..")` is the `_base` `422` on every edge.

## Not done

- **A rule that reads a subject through a `belongs_to` that is not the parent.** The same reasons as ADR 0046 and 0053.
- **A judgement of every row of a bulk write.** See decision 8.
- **A deferred check for a plain `#[invariant]`.** Those stay sync and judged at the write: they read the row and its locked parent, and the first refusal rolls back its savepoint.
- **A deadlock guard for two `scope` locks in opposite order.** The engine sorts the values of one write. Two transactions that lock two scopes in opposite orders can wait for each other. PostgreSQL ends one of them (a `503`).

## Consequences

- No breaking change. A resource that no aggregate rule involves pays one lookup in a map on each write.
- The race tests (`crates/onrush-orm/tests/aggregate_invariants.rs`) run on SQLite and PostgreSQL. On PostgreSQL, the payment race fails when the lock of the subject before the write is removed, and the cashier race fails when the advisory lock is removed. The SQLite tests fail when the judgement at the commit is removed.
