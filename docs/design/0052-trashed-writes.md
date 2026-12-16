# ADR 0052: Writes of a soft-deleted row

Status: accepted (0.35).

## Context

The seventh dogfood run found that a soft-deleted row could not be written (R7-4). A refund had to put stock back on a product that the shop had delisted. `tx.update_with::<Product>(id, ..)` answered a bare `404`. Inside a typed action this read as "the order is not found". There was no `fetch_locked` or single-row write that takes `with_trashed`. The app restocked through a bulk `update_all` on `query().with_trashed()`. A bulk write does not lock the row and does not run the hook for each row.

R7-20 is a documentation gap of the same feature. Adding `soft_delete` turns the "still used by" `409` of `destroy` into a hide. Only `purge` keeps the `409`.

## Decisions

1. **A write of a trashed row is an explicit opt-in: `with_trashed()` on a handle.** Every default read and write still hides a trashed row. The new handles are small views on the handle that you already have:
   - `repo.with_trashed()` is `TrashedRepo`: `fetch`, `fetch_or_404`, `update_with` (trusted, one transaction).
   - `tx.with_trashed()` is `TrashedTx`: `fetch`, `fetch_or_404`, `fetch_locked`, `update_with` (trusted, on the open transaction).
   - `repo.as_actor(a).with_trashed()` is `TrashedActorRepo`: `fetch`, `fetch_or_404`, `update_with`.
   - `tx.as_actor(a).with_trashed()` and `ctx.tx().await.with_trashed()` are `ScopedTrashedTx`: `fetch`, `fetch_or_404`, `fetch_locked`, `update_with`.

   The names follow `query().with_trashed()`, which already opens the reads.
2. **The row stays trashed.** A write changes the columns that it names. It does not clear the marker. `restore` is the one way back. A write of a trashed row is not a restore.
3. **Everything that a write of a live row has still runs.** The field rules, the `#[rush(validate = ..)]` hook (on the merged view of the stored row), the readonly and private guards, the audit row, the change notice, the `updated_at` stamp, the references check and the lock of a hooked or audited row. One code path writes both. The trashed form only changes how the row is found. The merged view of the hook holds the marker (`cs.get(R::DELETED_AT)` is `Some`), so a hook can judge a hidden row in a different way. No write moves the marker: a hand-built `put` of the soft-delete column is the `500` of a managed column, on every handle.
4. **`fetch_locked` locks a trashed row.** `lock_row` already did, on PostgreSQL (`SELECT … FOR UPDATE` has no soft-delete filter). The scoped form carries the read scope and locks only a row that the actor may read.
5. **A scoped write of a trashed row is allowed, under the rules of a live row.** This is the rule of `restore` and `purge`, which already reach trashed rows as the actor:
   - the read scope (`#[policy(read)]`, else the owner rule) must show the row. Else it is the plain `404`;
   - the `update` rule (`#[policy(update)]`, else the owner rule) must allow it. Else it is `403`;
   - a child must belong to the parent of the handle (`under`);
   - `System`, and a child that is not actor-aware under its parent, write trusted.

   No new policy kind exists. A rule that must treat a trashed row differently reads the marker: a policy of the form `fn(&Actor, &Row) -> Access` sees it, because the row is loaded with the marker set.
6. **The error text stays plain.** A write of a trashed row through a default verb is the `404` `Product not found`, on every handle. An action body can pass a trusted write's error to a client that chose the id (an action argument), and the engine cannot tell a client id from a server id. So the text never says "deleted". When a trusted verb (`Repo`, `TxRepo`) finds the row soft-deleted, a `warn` log line (target `onrush::orm`) says so and names `with_trashed()`, for the developer only. The first design put the hint in the error text; validation showed that it was an existence oracle through actions, so it moved to the log.
7. **R7-20 is documentation.** `soft_delete` makes `destroy` an `UPDATE`, so it cannot meet a foreign key. That is by design: the row still holds its children, and a `restore` is safe. The chapters on soft deletes and on relationships now say so, and name the ways to keep the guard: `purge` (hard delete, keeps the `409`), an action that counts the children and refuses, or a resource with no `soft_delete`.

## Not done

- No `update` by params on the trashed handles. The one write form is `update_with`, which an action or a seed needs. A form of the derived pages never reaches a trashed row.
- `ScopedTx` still has no plain single-row write of a live row. `with_trashed().update_with` is the first one. It is not a bypass: it takes the same rules as `ActorRepo::update_with`. A live write of another row still goes through `unscoped_tx`, after the action has checked the row.
- No change to `destroy` on a parent with children (R7-20). A guard that is on by default for soft-delete resources would break every app that relies on the hide.
- No trashed form of `update_with_skipping_hook`.
- A hand-written `impl Resource` gets `rush_get_trashed` (default: `rush_get`) and `rush_update_trashed` (default: an internal error that names the derive). Only the derive writes a hidden row. The derive is the one supported way to declare a resource.
