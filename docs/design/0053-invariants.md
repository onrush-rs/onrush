# ADR 0053: Invariants bind every writer

Status: accepted (0.35).

## Context

The seventh dogfood run (R7-18) built a point-of-sale app. "No payment on a paid order" is a rule of the data, not of a person. A webhook job adds a payment when the card terminal confirms it. The job runs as `Actor::System`, and `System` skips every `#[policy]`, the parent-aware ones of ADR 0046 included. So the job had to act as the cashier of the order (`resolve_actor(Actor::user(order.cashier_id))`) only to keep the rule. The `validate` hook cannot read another row. A job with no cashier could not keep the rule at all.

A policy answers "who may". `System` skips it on purpose. An invariant answers "what must be true". It has no actor.

## Decisions

1. **A new attribute, `#[invariant(create, update, destroy)]`,** inside `#[onrush::actions]`, next to `#[policy]`. We did not add a flag to the parent-aware policy. A policy takes an actor and `Access`, and a flag would make `System` an exception to its own rule. An invariant takes no actor, so no actor can be exempt. The fn is `fn(&R) -> Result<()>`, or on a `#[rush(parent)]` child `fn(&R, &Parent) -> Result<()>`. A parent that is not the model of the `#[rush(parent)]` column is a compile error (the `__ChildOf` check of ADR 0046). The fn is sync and does no I/O.
2. **The operations are the three row writes.** An action is an update of the row, so it meets the `update` invariants. A restore counts as an update, a soft delete and a purge as `destroy`. We did not add `action = x`: a rule about one action is a policy.
3. **The error is the one the fn returns.** `Error::invalid("..")` is the `422` with a `_base` error on every edge, and `Error::invalid_key(..)` is its translatable form. We did not use `403`: the actor is not refused, the state is. Another `Error` passes through unchanged. A resource may have several invariants and all must pass. An invariant never replaces a policy or the owner default.
4. **The rule runs in the write funnel.** `write::{create, update, delete, purge, restore}` are the one place that every path ends in: `Repo`, `TxRepo`, `ActorRepo` (also `System`), `trusted_as`, typed actions, the derived pages, JSON, MCP and the admin. So no path is missed, and no edge needs code. `create` and `update` judge the row as the write left it (the row that the insert or update returns). `destroy` judges the stored row, read after its lock.
5. **The trusted `Repo` is bound too.** A plain repo write is `system` in the audit trail, and a job uses it as often as `ActorRepo(System)`. An invariant that the trusted `Repo` could skip would not hold for the case that started this ADR. The escape hatch is explicit: `Repo::without_invariants(async |tx| ..)` and `TxRepo::without_invariants(..)`. It is a closure, so the switch ends with it and cannot leak to the next write. It switches off nothing else. The field rules, the hook and the audit trail still apply. It is the way to repair data that a rule forbids.
6. **A write needs a transaction.** The lock and the check are one unit. The `Repo` verbs open one for a resource with an invariant, as they do for a hook. A write path that has none is a `500` that names the resource, never a silent pass.
7. **The parent is locked before the write, with the order of ADR 0046.** A create locks the parent row (`FOR UPDATE` on PostgreSQL) before the insert. A member write locks the parent, then the child, in `lock_for_hook` and `lock_for_action` (through `lock_parent_first`) and again in the funnel. The judged row and the parent are then stable until the commit. The parent row is read with its soft-deleted state ignored: a trashed order is still an order.
8. **`may` and `may_create` stay as they are.** They ask the permission. An invariant refuses at the write, with its reason. A UI that wants the hint reads the same state.
9. **A bulk write is refused,** like a bulk write over an `Access` policy: `update_all`, `destroy_all`, `purge_all` and `delete_unless_last` over a resource with an invariant for that operation are a `500` that names `without_invariants`. One statement has no row to judge, and a check per row would turn one statement into many. A pk-filtered write of an attachment column is not a bulk write and is not judged.
10. **A cascade is not judged.** The children that a destroy of the parent removes re-check nothing, as they check no policy. The destroy of the parent is judged by the parent's own invariants.

## Not done

- **An invariant on a `belongs_to` that is not the parent.** The same reasons as ADR 0046: the key, the lock order among several targets and the read scope need their own decisions. An app locks and reads the target in an action with `tx.fetch_locked`.
- **A rule over a set of rows** ("the payments add up to the total"). The fn sees one row and its parent. Use an action that locks the parent and reads the rest.
- **A check before the insert.** A create rule judges the row that the insert returns, so it needs the row (defaults, the key, the sequence number). Instead, a judged `create` or `update` runs in a **savepoint**. A refusal rolls the savepoint back, so a caller that catches the `Err` (`let _ = tx.create_with(..)`) and commits its transaction commits no row that breaks the rule. The create policy of a scoped transaction (`tx.as_actor(..).create_with`, `ctx.tx()`) had the same hole. It now runs in a savepoint too. The parent lock is taken before the savepoint, so it holds to the commit.
- **Two parents that a move names.** An update that moves a child locks the old parent, then the new one. Two moves in opposite directions could wait for each other. `#[rush(parent)]` keys are server-set and no onrush write moves a child, so only a repair can.

## Consequences

- No breaking change. A resource with no `#[invariant]` pays one `Option` test on each write.
- A write with an invariant costs one more read (the parent) and, on PostgreSQL, one lock statement. A destroy also reads and locks its own row. A judged `create` or `update` also costs a `SAVEPOINT` and its `RELEASE`.
- The race tests (`crates/onrush-orm/tests/invariants.rs`) run on SQLite and PostgreSQL. On PostgreSQL, the create race ("a job adds a payment while a request closes the order") fails when the lock before the insert is removed, the member race ("void a payment while the order closes") fails when the parent lock of a member write is removed, and the destroy race ("a job removes a payment while the order closes") fails when the parent lock of a destroy is removed. `a_caught_refusal_commits_no_broken_row` fails when the savepoint is removed.
