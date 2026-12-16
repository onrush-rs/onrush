# ADR 0046: A policy of a child sees the locked parent row

Status: accepted (0.34).

## Context

The sixth dogfood run (R6-4) built a point-of-sale app. A `Payment` is a `#[rush(parent)]` child of an `Order`. The rule "no payment on a paid or void order" depends on the **status of the order**. The `#[policy(create)]` of `Payment` saw only the actor and the new row. The `validate` hook has no database. So the app could not state the rule once. It could not enforce the rule on the nested derived form or on the nested JSON mount.

A rule that reads the parent has a second problem: a race. "Mark paid" and "add payment" can run at the same time. Each one is correct for the order that it read. Together they put a payment on a paid order.

## Decisions

1. **A third parameter.** `#[policy(create | update | destroy | action = x)]` on a `#[rush(parent)]` child may be `fn(actor: &Actor, record: &Payment, parent: &Order) -> Access`. The parent is the model of the `#[rush(parent)]` column. We chose a plain argument over a `Parent<Order>` wrapper or a context object: the type already names the parent, it reads as the other two arguments, and it has no new type to import. A filter shape (`fn(&Actor) -> Filter<_>`) has no parent form. A read policy cannot take the parent: a read is SQL, and a function of a row cannot scope a list. A collection action stays `fn(&Actor) -> Access`; the create rule judges its row.
2. **One mistake is a compile error.** The derive writes `impl __ChildOf<Order> for Payment` for the parent of the column. `#[onrush::actions]` asserts it for the third parameter. A parameter that is not the parent, or a policy on a resource with no parent, does not compile.
3. **The rule runs in the data layer.** `decide` and `check_created` load the parent row (the key comes from the row that the rule judges) on the executor of the write, and call the function. So the rule holds for every path that writes a child: `ActorRepo::under(..)` and its `run_many`, `ScopedTx::create_with` (`ctx.tx().under::<Order>(id)`), typed actions, and the derived, JSON, MCP and admin edges, which use these calls. `ActorRepo::may` runs the same function on the parent as it is now (UX, no lock).
4. **The parent is locked before the child, always.** PostgreSQL gives a row lock to a transaction that inserts a child (a share lock on the parent through the foreign key). A lock that is taken after the insert lets two creates wait for each other. A lock that is taken after the lock of the child lets a write of the child and an action on the parent wait for each other, because the action already holds the parent and then writes the child. So:
   - a create locks the parent row (`FOR UPDATE`) **before** the insert (`lock_parent_for_create`);
   - a member write (`update`, `destroy`, `restore`, `purge`, a typed action, `run_many`) locks the parent **before** the lock of the child (`lock_parent_first`, in `lock_for_action`). It reads the parent key of the child without a lock first. The key never changes: no write moves a child.
   - The lock is taken only for a resource that declares a parent-aware rule. An action on the parent that already holds the lock locks it again, which is free.
5. **A writer that does not lock the parent is still serialized.** A plain `UPDATE` of the parent takes a weaker lock than `FOR UPDATE`, and the two conflict. So "mark paid" as a plain update, as an action or as a hook-less `update_with` waits for a payment that holds the parent, and the payment waits for it. The race test closes the order in both ways.
6. **Bulk writes refuse.** `query().update_all` and `destroy_all` over a child with a parent-aware rule are `403`, as for an `Access` rule. There is no parent row for each matched child.
7. **`may_create` stays optimistic.** A create rule judges the inserted row, so it cannot be asked before there is one. `may_create` is `true` for a resource with a create policy, as before. The write decides, with the reason. We did not add a probe row.

## Not done: any `belongs_to`

The same need exists for a `belongs_to` target that is not the parent, for example "no order line of a deleted product". We did not generalize. A parent is the one relation that the framework already reads under the scope of the actor and locks in a fixed order. Another target needs a declaration of which key, a lock order among several targets, and a decision about the read scope of that target. An app that needs it reads the row in an action with `tx.fetch_locked::<T>(id)` (scoped: `ctx.tx().await.fetch_locked`).

## Consequences

- No breaking change. A policy with two parameters is unchanged.
- A write with a parent-aware rule costs one more read (the parent) and, on PostgreSQL, one more lock statement. A member write also reads its own parent key first.
- The race tests (`crates/onrush-orm/tests/parent_policy.rs`) run on SQLite and PostgreSQL. On PostgreSQL, the create race fails when the lock before the insert is removed (in `ActorRepo::create`, in the create path of a collection action, or in `ScopedTx::create_with`). The member race ("void a payment" against "close the order") fails when `lock_parent_first` is removed. The deadlock test fails when the parent is locked after the child.
- A hard delete of the parent that does not lock the parent first (a trusted `Repo::destroy`, or the delete of a parent without policies) removes the children before the parent. When it runs at the same time as a write of a child, the two lock in opposite orders. PostgreSQL ends one of them with a deadlock, a `503` that the client can retry. No row is lost or written twice. An actor delete of a parent with policies locks the parent first and does not meet this. The same is true before this change for an action on the parent that writes its children.
- `lock_parent_first` locks the parent that the child names before the engine checks that the child is under the parent of the handle. A request for the child of another parent locks that parent until it ends with its `404`.
