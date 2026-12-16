# ADR 0039 - Policy defaults, required creates, one repo builder, `Access::owner`, scoped blocker counts

- Status: **accepted** (2026-12-10), as part of the fourth dogfood run fixes.
- Evidence: `scratch-pos4/COMPARISON.md`, section F, findings R4-8, R4-9, R4-11, R4-17 and R4-18.

## 1. Context

The fourth app (a point of sale) met five traps. Each one was silent.

- R4-9. A `#[policy(create)]` on a nested child made checkout fail with `403 not permitted`. The child had no owner column and no read policy. A child with no policy reads as its parent does. A child with any policy was "actor-aware" and then had no read rule at all: nobody.
- R4-8. `create_with` stored `""` for a missing `required` text column. The `required` rule runs in the derived `changeset(params)` only, so a hand-built changeset skipped it. With `one_of`, the stored value broke the rule that every other path enforces.
- R4-11. The scaffold built a `Repo::builder()` chain three times (`build_app`, the seed, the console). `claims_from` was in one of them.
- R4-17. A refused delete dropped the count of a blocking model that has a read rule, even for a manager who reads every row.
- R4-18. Each app wrote its own `fn cashier_id_is(&self, actor)`.

## 2. Decisions

### 2.1 A write policy does not close reads

For a parent-scoped resource with no owner column, under a parent chain with an actor-aware link, the read default is the parent gate, whether or not the resource declares policies. A `#[policy(create)]` alone no longer closes the reads.

A chain with no actor-aware link keeps its reads closed. There, no rule in the data layer says who reads the parent. A declared policy makes the child actor-aware, and the JSON and MCP edges then serve it with no edge `Policy`. An open read default would serve every row to an anonymous caller.

The write defaults stay closed. A write with no rule on such a resource is a `403` and the log names the missing `#[policy]`. Rejected: open writes too. "Declaring one policy never changes another default" would then be literally true, but it would open `PUT` and `DELETE` on the JSON and MCP edges of every existing child that has a `#[policy(create)]` and relies on the implicit refusal. A silent widening of a write is worse than a refusal with a log line. A read that fails closed with no cause on screen is the trap. A write that fails closed with a log line is the safe side.

Rejected: a boot error for "policies but no `#[policy(read)]`". It also fires for the resources that nobody reads on purpose, and every fixture that models one.

### 2.2 A create checks `required`

Every create path (`finish_create`) checks each `#[rush(required)]` column after the `default = ..` fill. Absent, `null` and blank text are the field error `can't be blank`. The derive emits the list as `Resource::rush_required`. This is a breaking change for a `create_with` that left a required column out and got `""`.

### 2.3 One repo builder in the scaffold

`src/lib.rs` has `pub async fn connect_repo(database_url)`. `build_app`, `src/bin/seed.rs` and `src/bin/console.rs` call it. The anchor `// rush:repo` sits in the chain, for a repo choice such as `claims_from`. `rush gen auth` does not write a role column, so it adds no `claims_from`. The comment of the generated invite resource points at the anchor.

### 2.4 `Access::owner`, `Access::allow_if` and `Actor::is`

- `Actor::is(id: impl Into<AnyId>) -> bool`: the actor is that user. An id of the other kind, an anonymous actor and `System` give `false`.
- `Access::allow_if(bool)` and `Access::owner(actor, owner_id)`.

`From<bool> for Access` already existed. `allow_if` names the intent where a bare `.into()` hides it. `owner` takes the column value, so it fits a plain `cashier_id`, which is not the `#[rush(actor)]` column.

### 2.5 The blocker count under the read scope of the caller

A refused delete counts the rows of a read-gated blocking model when the caller's read rule is `Filter::always()` for the caller, for the model and for its parent chain (`Resource::rush_reads_all`). Else it names the table only.

Rejected: "at least N visible". A visible count still tells the caller that hidden rows exist, and with two requests (one as a manager, one as the caller) it tells how many. All or nothing leaks nothing.

Rejected: a scoped `COUNT` with the caller's filter. It must carry the parent gate of a nested blocker, and the filter of a parent can itself be a parent-scoped read. The rule above needs no extra statement and reads the same filters that the data layer applies.

The count needs a user on the transaction of the delete: `as_actor`, an action, a derived page of an actor-aware resource, or `transaction_as(user, ..)` (also `trusted_as(user)` when it opens one). This is safe: the message goes to that user, who reads every blocking row. A delete with no user (`Repo`, `System`) and every bulk delete keep the table-only message.

## 3. Consequences

- Breaking: a `create_with` that left out a required column fails (upgrading-0.32, section 1).
- Behaviour: the reads of a child with a write policy open (section 2). An app that relied on the closed read adds `#[policy(read)] fn(&Actor) -> Filter<T> { Filter::never() }`.
- Additive: `Access::owner`, `Access::allow_if`, `Actor::is`, `connect_repo` in the scaffold.
