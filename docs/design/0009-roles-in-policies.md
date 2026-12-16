# ADR 0009 — Roles in `#[policy]` (`Claims`, `Actor::has_role`, the claims source)

- Status: **accepted** (2026-12-09). The maintainer approved the direction. "Implementation
  deviations" (the last section) records where the code differs.
- Snapshot: file and line references are for `main` at `a9c99a94`.
- Origin: the POS dogfooding run (`scratch-pos/NOTES.md`, step 4, finding 2). A
  cashier-versus-manager rule had to be split over three places, and a Rust caller skipped it.
- Related: ADR 0003 (auth as actions), ADR 0006 (writability). This ADR changes `Actor`.

## 1. Context

### 1.1 What a `#[policy]` can see

- `Actor` (`crates/onrush-core/src/actor.rs:24`) was `Anonymous`, `User(AnyId)` or `System`. It
  held an id and nothing else. Its doc said: a policy that needs a role "loads the record from the
  repo on demand".
- A policy cannot load anything. Every shape is a sync fn:
  `fn(&Actor) -> Filter<R>`, `fn(&Actor, &R) -> Access`, and `fn(&Actor) -> Access` for a
  collection action (`crates/onrush-macros/src/actions.rs:314`, "cannot be `async`").
- The data layer calls them from about twenty places, most of them sync. Three examples:
  `ActorRepo::query` (`repo.rs:~1830`) builds the read scope without a database call,
  `read_filter_node` is sync, and `ScopedTx::scope` (`tx.rs:512`) is sync.

So a rule such as "a manager may refund" had no home in the data layer.

### 1.2 What the dogfooding app had to write

`scratch-pos/pos/src/authz.rs` splits one rule over three places:

1. `#[policy]` for the owner rules.
2. An edge `onrush_web::authz::Policy` with a database read of `User.role`, for `refund`.
3. An axum middleware (`staff_gate`) for the catalogue. An edge `Policy` does not gate derived
   CRUD (`crates/onrush-web/src/crud.rs:57`: "Typed actions add one rule"), so the middleware
   matched on the URL path.

Result: `repo.as_actor(cashier).run(Order::ACTION_REFUND, id)` from Rust succeeded. The promise
"one rule for every edge, job and seed" (AGENTS.md, first lines) was false for roles.
`docs/src/authorization-actors.md:451` has the heading "Other rules: role-based, org-based and
so on". Its example is an owner or public rule. It shows no role.

### 1.3 Who builds an `Actor`

Every edge makes its own actor, so a fix at one edge leaves the others open:

| Producer | Code |
|---|---|
| session | `actor_from_session_checked` (`onrush-web/src/authz.rs`) |
| bearer token | `actor_from_request` (same file) |
| MCP OAuth token | `make_ctx` (`onrush-mcp/src/transport/mod.rs:725`) |
| admin impersonation | `Guard::admit` (`onrush-admin/src/lib.rs`) |
| live socket | `onrush-live/src/socket.rs:276` |
| Rust code | `Actor::user(id)` in jobs, seeds, tests |

## 2. Goals and non-goals

Goals:

- G1. A role rule is written once, in `#[policy]`, and holds for HTML, JSON, MCP, admin, typed
  actions, `run_many`, collection actions, live views and Rust callers of `ActorRepo`.
- G2. The 404-versus-403 split stays: a row the actor cannot read is `404`; a readable row that a
  write rule refuses is `403`.
- G3. A role change takes effect for the next request. There is no cache that outlives it.
- G4. Safe by default. A policy never turns a missing role lookup into "allowed", and never into
  a silent "denied" that hides a wiring error.
- G5. Keep `Actor: Copy`. Most app code writes `repo.as_actor(me)` more than once.

Non-goals:

- A permission model (role to permission tables). A role is a name. An app derives permissions in
  its own policy code, or through `claims_with` (section 4.5).
- Changing the edge `Policy` trait.

## 3. Options

**A. Claims on the actor, resolved once per request, read by sync policies.**
`Actor::User` carries the role names. A claims source (app-registered, section 4.2) fills them
where the actor is made. A policy writes `actor.has_role("manager")`.

- (+) No signature changes: every existing policy shape and all twenty call sites keep working.
- (+) The sync read paths (`query`, `read_filter_node`, `ScopedTx`) work.
- (+) The edge `Policy` also sees the roles (`ctx.actor.has_role(..)`), with no database read.
- (-) A role is a snapshot for the life of the `Actor` value. A request is short. A long-lived
  actor (a job, a socket) keeps its roles until it is resolved again.
- (-) Every producer of an actor must resolve (section 1.3).

**B. Async policies with a read-only transaction.** `async fn(&Actor, &PolicyCtx) -> Filter<R>`.

- (+) A policy can read anything: a membership table, a remote flag.
- (-) The read scope must then run inside `query()`, which is sync today. Making `query()`,
  `read_filter_node`, `ScopedTx::scope`, `may_create` and the `Query` terminals async changes
  every call site in every app. A `Query` that holds a deferred scope is a rewrite of
  `crates/onrush-orm/src/query.rs` (2 249 lines).
- (-) Every policy would pay a database round trip, also the ones that need none.

**C. Both.** Not now. A is the common case. B has a large cost and no demand yet. The
`claims_with` hook (section 4.5) covers the "roles from a join table" case that motivates B.

**D. A relation-free subquery** (`Filter::exists::<User>(..)`). Toasty 0.12 has no
cross-model `EXISTS` on an unrelated table. Out of scope.

## 4. Decision

Take **A**. The rest of this section is the design.

### 4.1 `Claims` and the new `Actor`

```rust
// onrush-core
#[derive(Clone, Copy, Default)]
pub struct Claims { /* interned role set, or unresolved */ }

impl Claims {
    pub const MAX_SETS: usize = 4096;
    pub const fn unresolved() -> Claims;
    pub fn none() -> Claims;                                   // resolved, no role
    pub fn roles<S: Into<String>>(r: impl IntoIterator<Item = S>) -> Claims;
    pub fn is_resolved(&self) -> bool;
    pub fn role_names(&self) -> impl Iterator<Item = &'static str>;
}

#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub enum Actor {
    #[default] Anonymous,
    User { id: AnyId, claims: Claims },
    System,
}
impl Actor {
    pub fn user(id: impl Into<AnyId>) -> Actor;                // claims unresolved
    pub fn with_claims(self, claims: Claims) -> Actor;
    pub fn claims(&self) -> Option<Claims>;
    pub fn claims_unresolved(&self) -> bool;
    pub fn has_role(&self, role: &str) -> bool;
    pub fn has_any_role(&self, roles: &[&str]) -> bool;
}
```

- `Claims` is `Copy`, so `Actor` stays `Copy` (G5). Each distinct role set is stored once for the
  life of the process. A set past `MAX_SETS` resolves to no role and logs an error (fail closed).
  A role is a coarse name, not a per-user value.
- `PartialEq` on `Actor` compares identity only. Two `User` actors with the same id are equal.
  Admin code and `actor_from_session_checked(..) == Actor::Anonymous` rely on this.
- `Actor::User(id)` as a pattern becomes `Actor::User { id, .. }`. This is the one source break
  outside `Copy`. Construction by `Actor::user(id)` is unchanged.
- `Anonymous` and `System` hold no role (`has_role` is `false`). `System` skips policies, so a
  policy never sees it. A job that needs a role-less system rule checks `actor.is_system()`.

### 4.2 The claims source

```rust
// onrush-orm, on RepoBuilder
pub fn claims_from<U: Resource>(self, read: fn(&U) -> Claims) -> Self;
pub fn claims_with<F, Fut>(self, resolve: F) -> Self
where F: Fn(Repo, AnyId) -> Fut + Send + Sync + 'static,
      Fut: Future<Output = Result<Claims>> + Send + 'static;

// on Repo
pub fn has_claims_source(&self) -> bool;
pub async fn claims_for(&self, id: impl Into<AnyId>) -> Result<Claims>;
pub async fn resolve_actor(&self, actor: Actor) -> Result<Actor>;
pub async fn resolve_actor_or_closed(&self, actor: Actor) -> Actor;
```

- `claims_from::<User>(|u| Claims::roles(u.role.split_whitespace()))` is the usual form. The
  source reads the user row by its key (`repo.fetch::<U>`), so a role change is seen at the next
  resolve (G3). A missing row, or an id of the other kind than the model key, gives no role.
- `resolve_actor` fills the claims of a `User` whose claims are unresolved. It leaves every other
  actor, and an actor that already has claims, unchanged. Without a source it returns the actor
  unchanged.
- `resolve_actor_or_closed` is for the edges, which cannot return an error. A failed read logs and
  gives the actor **no role**: a role rule then refuses it.
- The role column should be `#[rush(readonly)]`. Then no form, JSON body or MCP argument can set
  it, and a role is never self-assigned.

### 4.3 Where actors are resolved (section 1.3)

| Producer | Change |
|---|---|
| session | `actor_from_session_checked` resolves after the revocation check, so `conn.actor()`, `conn.as_actor()`, the JSON edge and `onrush-auth` get roles. |
| bearer token | `actor_from_request` resolves the token's user. |
| MCP token | `make_ctx` resolves the token's user. A token carries an identity, never a role. |
| admin | the **acting** actor is resolved, so an impersonated user holds its own roles, not those of the operator. |
| live socket | resolved where the socket takes its actor. |
| Rust code | `repo.resolve_actor(Actor::user(id)).await?`, or `Actor::user(id).with_claims(Claims::roles([..]))` in a test. |

`actor_from_session_unchecked` has no state, so it stays unresolved (as documented).

### 4.4 Unresolved claims fail loud, not quiet

`has_role` on an unresolved `User` returns `false` **and** records the read in a thread-local
flag. The data layer runs every policy through `track_unresolved_reads`. When the flag is set, the
whole operation fails with a `500`:

> a `#[policy]` asked for the role of an actor whose claims are unresolved, so it cannot decide.
> Resolve them first: `repo.resolve_actor(actor).await?` (an actor from `conn.actor()` is already
> resolved). Resolution needs a claims source: `Repo::builder().claims_from::<User>(|user| ..)`

So `repo.as_actor(Actor::user(id)).run(Order::ACTION_REFUND, id)` cannot succeed by accident and
cannot deny by accident. It tells the developer what to do (G4). A policy that never reads a role
is not affected, so every existing app keeps working.

### 4.5 Roles that do not live on the user row

`claims_with(|repo, id| async move { .. })` takes any async source: a membership table, an
organization, a remote service. It gets a `Repo` (trusted) and the user id. This is the cover for
option B's use case, without async policies. The source runs once for each resolve.

### 4.6 The edge `Policy` and derived CRUD (decided)

The question: should derived CRUD consult the edge `Policy`? **No.** The rule:

| Edge | Decided by |
|---|---|
| derived HTML CRUD, actor-aware resource | the data layer (`#[policy]`, owner rule) |
| derived HTML actions | the edge `Policy` first (when installed), then the data layer |
| JSON, MCP | the edge `Policy` first (when installed), then the data layer |
| admin | the edge `Policy`, then the data layer |
| Rust (`ActorRepo`) | the data layer |

Reasons:

- The data layer is the only place that every edge shares. A rule in the edge `Policy` is skipped
  by Rust callers, by jobs and by the other edges. That is the bug of section 1.2.
- A resource with a `#[policy]` is actor-aware (`resource.rs`, `rush_actor_aware`), so derived
  CRUD already runs through `as_actor` for it. The role rule now fits there.
- Asking the edge `Policy` for CRUD too would give two answers for one operation.

The edge `Policy` remains a coarse, optional gate (a kill switch, a rate limit, an IP rule) and the
only gate of a resource that is **not** actor-aware on JSON, MCP and admin. A policy that does
consult roles reads them from the context (`ctx.actor.has_role("manager")`), with no database
call. A resource that is not actor-aware stays trusted on derived HTML pages. Declare a
`#[policy]` (even `Access::deny()` for an operation) to close it.

### 4.7 Example

```rust
#[onrush::actions]
impl Order {
    /// Only a manager may refund.
    #[policy(action = refund)]
    fn refund_rule(actor: &Actor, _order: &Order) -> Access {
        Access::from(actor.has_role("manager"))
    }

    /// A cashier sees own orders. A manager sees all.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Order> {
        if actor.has_role("manager") { Filter::always() } else { Filter::owned_by(actor) }
    }
}
// Repo::builder().register_all().claims_from::<User>(|u| Claims::roles(u.role.split_whitespace()))
```

## 5. Error messages

| Case | Status | Message |
|---|---|---|
| role read on unresolved claims | 500 | section 4.4 |
| `claims_for` with no source | 500 | `no claims source: register one with Repo::builder().claims_from::<User>(\|user\| ..) (or claims_with) to give actors roles` |
| source read fails at an edge | logged | `could not resolve the claims of an actor; it holds no role`; a role rule refuses |
| role set past `MAX_SETS` | logged | `too many distinct role sets in this process; the actor holds no role` |
| role rule refuses a readable row | 403 | `not permitted` (unchanged) |
| role rule on a row the actor cannot read | 404 | unchanged |

## 6. Edge cases

- **Revocation.** The claims are read when the actor is resolved: once per request. A `log_out`
  or a session revocation still ends the session first (the verifier runs before the claims read).
  A role removed in the database applies from the next request. A request already in flight keeps
  the roles it started with. The race is one request wide.
- **Long-lived actors.** A job or a socket that holds an actor keeps its roles. Resolve again to
  refresh. The live socket re-resolves when its connection re-checks the session.
- **Deleted user.** The source finds no row, so the actor holds no role.
- **`System`.** Skips policies. `Anonymous`: no role, never an error (nothing to resolve).
- **Equality.** Identity only (section 4.1).
- **MCP OAuth.** The token's subject is the user id. Roles come from the database at each call.
- **Tests.** `TestClient::log_in(id)` goes through the session, so the actor is resolved from the
  database. Set the role column on the user row. In a unit test of a policy, build the actor with
  `Actor::user(1).with_claims(Claims::roles(["manager"]))`.
- **Seeds and jobs.** Use `Actor::System`, or `repo.resolve_actor(..)` to act as a real user.

## 7. Migration and breaking impact

- **Breaking.** `Actor::User(id)` as a pattern is now `Actor::User { id, .. }`. Admin and MCP code
  in the tree changed. Apps that only call `Actor::user(id)` and `user_any_id()` do not change.
- **Breaking (behaviour).** `Actor` equality ignores claims. No app can observe a change.
- **Added.** `Claims`, `Actor::{with_claims, claims, claims_unresolved, has_role, has_any_role}`,
  `RepoBuilder::{claims_from, claims_with}`, `Repo::{has_claims_source, claims_for, resolve_actor,
  resolve_actor_or_closed}`.
- An app with no claims source and no role policy changes in no way.

## 8. Test plan

- `onrush-core`: `Claims` and `Actor` unit tests (roles, equality, the unresolved probe, nesting,
  the interner cap).
- `onrush-orm` `tests/common/role_cases.rs`, run on SQLite and PostgreSQL. One resource with role
  policies of each shape: read filter, create, update, destroy, an action, a collection action,
  `run_many`. Assertions:
  - a manager passes and a cashier gets `403` (readable row) on update, destroy, action;
  - a read policy on the role scopes list, count, fetch and query;
  - a role change in the database applies to the next resolve;
  - an unresolved actor gets the `500` of section 4.4 on each path, never a silent pass or deny;
  - `System` skips, `Anonymous` is refused, a deleted user holds no role;
  - `claims_with` from a join table.
- `onrush-web`/`onrush-test`: derived HTML pages (a cashier gets `403`, a manager passes), a
  logged-in session with a role, an action route, `run_many`, and revocation of a role.
- `onrush-json` and `onrush-mcp`: the same rule on JSON CRUD and an MCP tool (a built-in OAuth
  token's user).
- `onrush-admin`: an impersonated cashier does not inherit the manager role of the operator.
- Doctests: the `authorization-actors.md` chapter has a compiled role example.
- Verification by removal: remove the resolve call in `actor_from_session_checked`, and the
  `guarded` check in `policy.rs`; the new tests fail.

## 9. Open questions (decided)

1. **Async policies (option B).** Not now. `claims_with` covers the join-table case. Revisit when
   an app needs a per-row async decision.
2. **A `#[rush(role)]` column attribute.** Not now. `claims_from` takes a closure and has no new
   derive surface. The usual column is `#[rush(readonly)] role: String`.
3. **`System` holds every role.** No. A rule that must admit `System` says so
   (`actor.is_system() || ..`), though a policy never runs for `System`.
4. **Role in the session cookie.** No. A cookie cannot be revoked.

## 10. Implementation deviations

- **`Actor` stays `Copy`.** A claims set is interned (leaked, deduplicated, at most `MAX_SETS` = 4096 distinct sets), so `Claims` is `Copy`. A non-`Copy` `Actor` caused many call-site changes. A role set is small and repeats, so the leak is bounded.
- **The unresolved-read guard is a thread-local probe.** `track_unresolved_reads` wraps each policy call in `onrush-orm`. An unresolved read of a role sets a flag, and the wrapper returns a 500. This covers sync policies only, as designed.
- **Live sockets cache claims for five seconds.** `Socket::refresh_claims` runs before `mount`, each event and each info message. A demotion applies within five seconds, not at once.
- **The admin resolves the acting actor.** It resolves through `resolve_actor_or_closed`, so an impersonated user holds its own roles. Tested in `onrush-admin/tests/admin_roles.rs`.
- **`TestClient` roles.** `app_state().claims_from::<U>(read)` was added to `onrush-test`, so tests give a logged-in actor its roles.
- **Edge `Policy` and derived CRUD.** Decided as in section 4: derived CRUD never asks the edge `Policy`. The data-layer rule decides. The edge `Policy` stays a coarse gate for JSON and MCP.
- **Channel connections refresh their claims.** `onrush-channels` resolves the actor at the upgrade, like the live socket. It reads the roles again before a frame when they are older than five seconds. Before this change, a demoted user kept the roles of the upgrade for the life of the connection.
- **Fail closed applies to a positive rule only.** A failed read, or a set past `MAX_SETS`, gives no role. A rule that grants access when a role is absent (`!actor.has_role("banned")`) then grants it. The chapter tells apps to write positive rules.
