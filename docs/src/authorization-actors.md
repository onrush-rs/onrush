# Authorization & Actors

The authorization model of onrush comes from Ash.
An **actor** is the principal on whose behalf work happens.
The actor is a first-class value. You do not dig a user id out of the session at each call site.
So authorization has one shared vocabulary across every surface: the web, the JSON API, AI/MCP, live views and background jobs.

## The `Actor` enum

```rust
# use onrush::prelude::*;
pub enum Actor {
    Anonymous,                           // No authenticated principal — an anonymous visitor. The default.
    User { id: AnyId, claims: Claims },  // An authenticated user: primary key (i64 or Uuid), roles and typed claims.
    System,                              // A trusted internal caller (background jobs, seeds). Bypasses user checks.
}
# fn main() {}
```

`Actor` is `#[non_exhaustive]`. New variants (for example an API key principal) can be added without a break in existing `match` arms.

Key methods:

- `Actor::user(id)` builds a user actor from an `i64` or a `Uuid` (`Actor::user(7)`, `Actor::user(uuid)`). A bare literal works. A literal that does not fit in an `i32` needs a suffix (`Actor::user(5_000_000_000_i64)`).
- `actor.user_any_id()` → `Option<AnyId>`: the id, of any kind.
- `actor.user_id_as::<K>()` → `Option<K>` (`K` is `i64`, `Uuid` or an app id type): `None` for a user of the other kind.
- `actor.is_authenticated()` → `true` for `User` and `System`. It is `false` for `Anonymous`.
- `actor.is_system()` → `true` only for `System`.
- `actor.has_role("manager")` → `true` when the user holds the role. See [Roles](#roles-manager-cashier-and-so-on).
- `actor.claims_of(SHOP)` → `Vec<T>`: the values of a typed claim, such as the shops of a manager. See [Typed claims](#typed-claims-a-manager-of-some-shops).

`Actor` is `Copy`. Two user actors are equal when their ids are equal, whatever their roles.
In a pattern, write `Actor::User { id, .. }`.

### Resolving the actor from a request

`actor_from_session_unchecked` (in the prelude) turns the session of a request into an `Actor`.
A logged-in user id gives `Actor::User`. Otherwise it gives `Actor::Anonymous`.
A request never produces `Actor::System`. Set it explicitly in code.

`actor_from_session_unchecked` reads only the cookie. It does **not** consult an app-level session-revocation counter.
So a session that was created before a `revoke_sessions` call (a password change, for example) still resolves to that user afterward.
Use it only where no `AppState` is available to check against.

Where a handler has `State<AppState>` in scope (most handlers do), prefer the checked variant `actor_from_session_checked(&session, &state)`.
It is the same as `actor_from_session_unchecked` when the app has not opted into session revocation.
When the app has opted in, it rejects a revoked session as `Actor::Anonymous`.
See [`SessionAuthVerifier`](authentication.md#session-revocation-log-out-everywhere) in the Authentication chapter for the opt-in hook and how to install it.
This is the one-liner for ownership-scoped data access in an HTML handler:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Note {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[rush(actor)] author_id: Uuid,
# }
async fn index(state: State<AppState>, session: Session) -> Result<Response> {
    let notes = state.repo()
        .as_actor(actor_from_session_checked(&session, &state).await)
        .list::<Note>()
        .await?;          // only this user's rows, filtered in SQL
# let _ = &notes;
    // …
# Ok(Html("ok".to_string()).into_response())
}
# fn main() {}
```

Some routes must also accept a **bearer token** (a script or SPA client with no session cookie).
For these routes, resolve the actor with `actor_from_request(&headers, &session, &state)`.
It checks the `Authorization` header first.
It uses the session only when there is no token, with the same checked resolution as above.

See the `api_token` section of the [Authentication chapter](authentication.md).
The generated CRUD of `onrush-json` already does this.
So a `#[rush(actor)]`-owned resource works both ways with no change for each resource.
A hand-written handler that needs the same behavior uses this call in place of the other.

## `Repo::as_actor` — data-layer authorization

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[rush(actor)] author_id: i64,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let params = std::collections::BTreeMap::from([("title".to_string(), "Hi".to_string())]);
# let session_user_id = 7i64;
let actor_repo = repo.as_actor(Actor::user(session_user_id));
let post: Post = actor_repo.create::<Post>(&params).await?;
# assert_eq!(post.author_id, 7);
# Ok(())
# })
# }
```

`as_actor` returns an `ActorRepo`.
It has the same CRUD surface as `Repo`.
It enforces the owner rule and the `#[policy]` fns of the resource, and it filters reads to the own rows of the actor.
The authorization is in the **data layer**.
So the rule holds for every caller (controllers, live views, background jobs), not only for the HTTP edge.

Authorization is opt-in and **fail-closed**.
The plain `Repo` runs unchecked (the trusted path).
`as_actor` with any non-`System` actor **denies any resource that is not actor-aware**, with a `403` ("this resource is not available for actor-scoped access").
A resource becomes actor-aware in one of two ways:

- It declares `#[rush(actor)]`.
- It declares `#[policy]` fns (below).

### `ActorRepo` behavior on an actor-aware resource

| Method | `Actor::Anonymous` | `Actor::User { id, .. }` | `Actor::System` |
|---|---|---|---|
| `create` | **401** Unauthorized ("sign in") | owner stamped from the actor; `authorize(Create)` checked | calls plain `Repo::create` |
| `list` | **401** Unauthorized | owner-filtered via SQL (`WHERE owner = ?`) | calls plain `Repo::list` |
| `count` | **401** Unauthorized | owner-filtered via SQL | calls plain `Repo::count` |
| `fetch` | `Ok(None)` (hidden) | owner-gated; non-owned → `Ok(None)` | calls plain `Repo::fetch` |
| `fetch_or_404` | 404 | owner-gated; non-owned → 404 | calls plain `Repo::fetch_or_404` |
| `update` | 404 | owner-gated; non-owned → 404 (never 403) | calls plain `Repo::update` |
| `destroy` | `Ok(false)` | owner-gated; non-owned → `Ok(false)` | calls plain `Repo::destroy` |
| `query` | **401** Unauthorized | a `Query` seeded with `WHERE owner = ?` | the plain, unscoped `Repo::query` |
| `create_with` | **401** Unauthorized | owner stamped; a `put` naming another owner → **403** | calls plain `Repo::create_with` |
| `update_with` | 404 | like `update`; a `put` on the owner column → **403** (no reassigning) | calls plain `Repo::update_with` |
| `find_by` | `Ok(None)` | unique lookup; non-owned → `Ok(None)` | calls plain `Repo::find_by` |
| `restore` / `purge` | `Ok(false)` | finds the row among the trashed ones; non-owned or missing → `Ok(false)` | calls plain `Repo::restore` / `purge` |

Two conventions apply:

- **The collection and create paths (`create`/`list`/`count`) answer 401 to an anonymous caller.**
  There is no per-record existence to hide there. The honest answer is "you need to sign in", not 403 ("you may not").
- **Member actions hide a denial behind the "absent" signal of the method.**
  A record that does not exist and a record that the actor does not own give the same result.
  The result is `None`, 404 or `Ok(false)`.
  They never give a 403. A 403 would confirm that the record exists.
  Only an *ownership* denial is hidden this way.
  Other errors propagate.

One more rule applies to all methods.
A **non-actor-aware resource** under any non-`System` actor is a **403** on every method (the fail-closed gate above).
An actor-aware resource with *no owner column* and no `#[policy(read)]` also refuses `list` and `count` with 403. It does not leak every row.

### Parent-scoped children: `ActorRepo::under`

A resource with `#[rush(parent)] post_id` (see [Relationships](relationships.md#parent-scoped-resources-rushparent)) is reachable only **through a handle that is narrowed to its parent**.
`repo.as_actor(a).under::<Post>(post_id).await?` does these things:

- It reads the post under the own scope of the actor (hidden or missing = `404`).
- It returns an `ActorRepo` on which the children are filtered by the key in SQL.
- It matches the key on the locked row inside every write by key.
- It stamps the key on create. The key can never be reassigned.

The owner rule and `#[policy]` of the child apply on top.
A non-`System` `ActorRepo` call to such a resource **without** `under` is a loud `500` that names `under`. It is never an unscoped read.
This includes `conn.record` and `ctx.tx()` of an action.
`System` and the trusted `Repo` stay unrestricted.

### Foreign keys: the key must name a row the actor can read

A foreign key that a client sends is checked against the read scope of the target.
This holds for a `belongs_to` key, for a column argument of an action (`args(Order::CUSTOMER_ID)`), and for an action input field that says `#[rush(references = Customer)]`.
The derived `<select>` already offers only the rows that the actor can read. The write path now enforces the same rule, so a form, a JSON body or an MCP call that is edited by hand cannot name another row.

- The check runs in the transaction of the write, for `create`, `create_with`, `update`, `update_with`, `run`, `run_many` and collection actions. `run_many` checks the keys once for the whole call.
- "Can read" is the read scope of the target. An actor-aware target needs its `#[policy(read)]`, or its owner rule, to match the row. A target that is not actor-aware is trusted: the row only has to exist. A soft-deleted row never counts. A parent-scoped target also needs a parent that the actor can read.
- A key that fails is a `422` on the field: `is not a valid choice`. A row that does not exist, a deleted row and a hidden row give the same answer.
- A blank key and a `null` are no key. A nullable column takes them.
- Only **client input** is checked. A `put` is your server code, so it is trusted. `System`, the trusted `Repo` and `TxRepo` are not checked.
- A scoped `update_all` cannot check a key. It refuses a key that was cast from client input (`500`). Set the key with `put`, or write the rows one at a time.
- To turn the check off for one column, write `#[rush(references_unchecked)]` on the key column. A target that is not a `Resource` has no rule to check and is never checked.

```rust
# use onrush::prelude::*;
#[onrush::resource]
struct Customer {
    #[key] #[auto] id: Uuid,
    #[rush(required)] name: String,
    #[rush(actor)] owner_id: Uuid,
}

#[onrush::resource]
struct Order {
    #[key] #[auto] id: Uuid,
    #[rush(actor)] owner_id: Uuid,
    // A client can only name a customer that it owns (the owner rule of `Customer`).
    #[index] customer_id: Option<Uuid>,
    #[belongs_to(key = customer_id, references = id)] customer: BelongsTo<Option<Customer>>,
}
```

A resource that is not actor-aware is written trusted: its own rows have no owner rule and no read scope.
The keys that its caller sends are still checked as that caller.
The derived pages, JSON and MCP do this for you. They write such a resource through `repo.trusted_as(actor)`.
In your own controller, use the same handle after your own gate:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Customer { #[key] #[auto] id: Uuid, #[rush(required)] name: String, #[rush(actor)] owner_id: Uuid }
// Not actor-aware: an edge `Policy` or your own code is its gate.
#[onrush::resource]
struct Ticket {
    #[key] #[auto] id: Uuid,
    #[rush(required)] subject: String,
    #[index] customer_id: Option<Uuid>,
    #[belongs_to(key = customer_id, references = id)] customer: BelongsTo<Option<Customer>>,
}

async fn open_ticket(conn: &Conn) -> Result<Ticket> {
    // Your own gate comes first. The key must still name a customer that the caller can read.
    let actor = conn.actor().await;
    conn.repo().trusted_as(actor).create::<Ticket>(conn.input()).await
}
```

`trusted_as` has `create`, `create_with`, `update`, `update_with`, `run_with_args`, `run_collection_with_args` and `run_many_with_args`. `trusted_as(Actor::System)` checks nothing.

### Richer reads: `ActorRepo::query`

`as_actor(actor).query::<R>()?` returns an ordinary `Query` that already has the owner filter.
These features only see the own rows of the actor:

- pagination, extra filters, sorting, `with_trashed()`
- the aggregates (`sum`, `avg`, `min`, `max`, `group_count` and the grouped `group_sum`, `group_avg`, `group_min`, `group_max`)
- `delete_unless_last`
- the bulk writes (`update_all`, `destroy_all`, `purge_all`)

The guarantee covers the **own rows** of the queried model.
Related rows are not owner-scoped.
So the terminal **refuses** anything that would load an actor-aware related model, and does not scope it:

- `preload` of a relation whose target is actor-aware
- `preload` of a relation whose target *eagerly loads* an actor-aware model
- `preload` of a relation whose target is a plain non-`Resource` model (onrush cannot inspect it, so it fails closed)
- relation predicates (`any`/`none`) over an actor-aware child

An *eager* (non-`Deferred`) relation to an actor-aware model has the same effect.
This applies to a direct relation, a relation through other eagerly loaded models, and a relation through a plain non-`Resource` `toasty::Model` (fail closed).
It makes `query` fail with an error that names the field.
`list`, `fetch`, `fetch_or_404`, `find_by`, `update` and `update_with` fail in the same way.
The reason is that every query would load the rows of the other owner.
To fix it, make the field a `toasty::Deferred<…>` relation and load the related rows through `as_actor`.

Relations to models that are not actor-aware work as usual. `Actor::System` is exempt.

You cannot drop the seed by anything that you chain afterward.
Every builder method appends to the filter list, and every terminal AND-combines it.
`?` gives the same refusals as `list` (401 for anonymous, 403 for a resource that is not actor-aware or has no owner column).
Prefer it to `Repo::query` with `owner_filter_node` composed by hand.

## Actor-aware resources: `#[rush(actor)]`

Mark the owner column with `#[rush(actor)]` to opt in to data-layer authorization:

```rust
# use onrush::prelude::*;
#[onrush::resource]
struct Note {
    #[key] #[auto] id: Uuid,
    #[rush(required)] title: String,
    #[rush(actor)] author_id: Uuid,   // the owner column: Uuid (or i64)
}
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Note>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let params = std::collections::BTreeMap::from([("title".to_string(), "Hi".to_string())]);
# let me = repo.as_actor(Actor::user(Uuid::new_v4()));
# let note = me.create::<Note>(&params).await?;
# assert_eq!(note.title, "Hi");
# assert_eq!(repo.as_actor(Actor::Anonymous).list::<Note>().await.unwrap_err().status_code(), 401);
# Ok(())
# })
# }
```

The derive generates these items:

- The resource is actor-aware.
- `Resource::owner_field()` returns `Some("author_id")`.
- An owner rule enforces these rules:
  - `Create`: any authenticated actor. Anonymous gives **401** (unauthorized on purpose, not forbidden; see the table above).
  - `List`: row-level SQL scoping gates it (`WHERE author_id = ?`).
  - `Show`, `Update`, `Destroy`, `Custom(_)`: only the owner of the record (`actor.user_any_id() == Some(AnyId::from(record.author_id))`, so the kind must match too).
- `Resource::rush_owner_value(AnyId)` turns the id of the actor into the value of the owner column, after a kind check.
  The create stamp, the owner filter of `ActorRepo::query` and the `create_with` owner check all use it.
- `rush_list_scoped` and `rush_count_scoped` take the owner as an `AnyId` and push `WHERE author_id = ?` down to SQL.

The owner column is:

- **Excluded from mass-assignment.** Clients cannot set it.
- **Stamped by `ActorRepo::create`** from the id of the actor.
  `create_with` accepts a `put` of that same id, as a `Uuid` or as its text. It refuses any other id with a 403.
- **Kept in serialized output.** This differs from `#[rush(private)]`, because ownership is not a secret.
- **Excluded from `find_by`**, even when `#[unique]`. The lookup is unscoped.

The attribute has compile-time constraints.
Each violation is a compile error at the field.

- The column must be an `i64` or a `uuid::Uuid`. Aliases are fine. Relation fields are rejected.
- Keep a `Uuid` owner in its default storage. `#[column(type = text)]` on it is refused at connect on PostgreSQL. On SQLite, it makes the own rows of the owner invisible to typed queries.
- It cannot be the `#[key]` field.
- You cannot combine it with `#[rush(private)]`.
- A resource can declare at most one.

### The owner column's kind and the actor's must match

The id of an actor is an `i64` or a `Uuid`. An owner column is one or the other.
The two must agree.

`Actor::user(5)` against a `Uuid` owner column never matches anything. The cause can be the cookie of another app in development.
`Actor::user(uuid)` against an `i64` owner column never matches either.
onrush refuses these cases. It does not give an empty result without a warning:

- `create`, `create_with`, `list`, `count`, `query` and `owner_filter_node` return a **401**.
  The log names both kinds at debug level. The response does not.
  So nothing is created and nothing is read unscoped.
- Member actions compare unequal, so they answer as for a foreign record: `None`, 404 or `Ok(false)`.
  These are `fetch`, `update`, `destroy`, `restore`, `purge`, and `attachments::store_as_actor` / `purge_as_actor`.

`Actor::System` is unaffected and sees every row.

One guard applies on the trusted path.
Suppose you call plain `repo.create::<Note>(…)` on an actor-owned resource, and the changes do not have the owner.
This gives a clear `400` ("create it via `repo.as_actor(actor)`, or set `author_id` explicitly with `create_with`").
Without the guard, you would get an unclear NOT NULL failure.

### The 401 / 404 conventions at the JSON/MCP edges

The JSON API (session **or** bearer token, see above) and the MCP edge (session or an OAuth access token) resolve the actor.
For an actor-aware resource, they give these results:

- **Anonymous on create / list / count → `401 Unauthorized`.**
  These collection and create paths have no per-record existence to hide.
  The honest answer is "you need to sign in", not "forbidden".
- **A non-owner on a member action → the record is hidden as a `404`.**
  The non-owner can be anonymous or another authenticated user.
  `fetch` returns `None`, `update` returns `Error::NotFound`, and `destroy` returns `Ok(false)` (the JSON edge maps it to `404`).
  The result is never a `403`, because a `403` would confirm that the record exists.

So an unauthenticated caller must authenticate.
An authenticated caller cannot tell whether the record of someone else exists.

### Sign-in required

An owner resource with no `#[policy(read)]` answers `401` to an anonymous list. The owner rule needs a user.
A `#[policy(read)]` is different.
A policy such as `Filter::always()`, or `Filter::owned_by(actor).or(Post::PUBLISHED.eq(true))`, is a decision.
It gives an anonymous caller an empty or a public list with a `200`, not a login prompt.

To say "this resource needs a signed-in actor", add `#[rush(sign_in_required)]` to the struct.
It is a flag on the resource, so it holds for every edge, job and test. No policy can forget it.
On the derived pages it holds for every page: index, show, `new`, `edit`, the nested pages and the admin.

```rust
use onrush::prelude::*;

/// A support ticket.
#[onrush::resource]
#[rush(sign_in_required)]
struct Ticket {
    #[key] #[auto] id: Uuid,
    #[rush(required)] title: String,
    #[rush(actor)] owner_id: Uuid,
}

#[onrush::actions]
impl Ticket {
    /// Every signed-in user reads every ticket.
    #[policy(read)]
    fn visible(_actor: &Actor) -> Filter<Ticket> { Filter::always() }
}
```

An anonymous actor is then refused **before** any policy runs, on every path of the actor scope: `list`, `count`, `fetch`, `find_by`, `query` (and its aggregates), `create`, `update`, `destroy`, `restore`, `purge`, actions, `run_many` and collection actions, in a transaction too (`tx.as_actor(..)`, `ctx.tx()`).

| Edge | Anonymous caller |
|---|---|
| Rust (`ActorRepo`) | `Error::Unauthorized` (401). `may_create` is `false` |
| Derived HTML | `303` to the managed login page (`login_page`). Without one, `401`. An htmx request keeps the `401` |
| JSON | `401` with `{"code": "unauthorized"}` |
| MCP | The tool error `authentication required` |

- `System` and every signed-in user pass. A signed-in user is still judged by the policies.
- The flag needs an actor-aware resource (an `#[rush(actor)]` column or a `#[policy]`) or a `#[rush(parent)]` child. The edges serve any other resource through the trusted repo, so the flag would refuse nobody there. A derived, JSON, MCP or admin mount of such a resource panics at startup.
- A child under its parent (`under::<P>(id)`) is gated by its own flag, also when it is not actor-aware. A parent with the flag refuses an anonymous `under`, so no child of it is reachable.
- `ActorRepo::may` and `may_create` answer `false` for an anonymous actor.


## Declared policies: `#[policy]`

`#[rush(actor)]` gives a resource one rule: "the owner".
Sometimes the rule is something else.
For example, published rows are public, editors may edit, or a locked record is frozen.

Then declare the rule in the `#[onrush::actions]` block of the resource.
The data layer decides the policy, so one declaration holds for every edge and every job.
[Resources & the ORM](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#policies) has the doctested walkthrough. This section is the reference.

| Operation | Shape | Decided |
|---|---|---|
| `#[policy(read)]` | `fn(&Actor) -> Filter<Post>` (only) | in SQL. It is ANDed into every actor-scoped read: `list`, `count`, `fetch`, `find_by`, `query`, aggregates, `restore`/`purge`, the row that an update, destroy or action loads, `ctx.tx()` reads |
| `#[policy(update)]`, `#[policy(destroy)]`, `#[policy(action = publish)]` | `fn(&Actor) -> Filter<Post>`, `fn(&Actor, &Post) -> Access` or, on a `#[rush(parent)]` child, `fn(&Actor, &Comment, &Post) -> Access` ([the parent row](#a-policy-that-reads-the-parent)) | inside the transaction of the write, on the row that the engine already locked (the pre-image) |
| `#[policy(create)]` | the same shapes | against the **inserted** row, inside the transaction of the insert. A miss rolls it back |

- **Filter policies** are the default shape and the safe one.
  The same filter is the SQL scope and the write check.
  `Filter::always()` and `Filter::never()` are the explicit "everyone" and "nobody".
  `Filter::owned_by(actor)` is the owner rule as a filter (`System` → `always`, anonymous → `never`).
  So to compose with it, use one call: `Filter::owned_by(actor).or(Post::PUBLISHED.eq(true))`.
  `Filter::is_actor(actor)` is the rule for a user table: the key equals the actor's id. It needs no owner column.
  It treats `System` and anonymous like `owned_by`, and a user id of the other kind than the key gives `never`.
  An empty `any_of([])` is still an error.
- **`Access` policies** are for what SQL cannot say: `Access::allow()`, `Access::deny()` (403), `Access::deny_with("reason")` (403 with a reason) or `Access::deny_as_not_found()` (404).
  Two helpers cover the common tests. `Access::allow_if(bool)` is `allow()` or `deny()`. `Access::require(bool, "reason")` is `allow()` or `deny_with(reason)`. `Access::owner(actor, row.cashier_id)` allows when the actor is that user.
  It is the rule "the actor owns this row" for a column that is not the `#[rush(actor)]` column. `actor.is(id)` is the plain test behind it. It is `false` for an anonymous actor, for `System` and for an id of the other kind.
  To allow a manager or the owner, write `Access::allow_if(actor.has_role("manager") || actor.is(order.cashier_id))`. To add a reason, write `Access::require(actor.has_role("manager") || actor.is(order.cashier_id), "Only a manager may do this.")`. The reason is public: it is the text of the `403`.
  They see the loaded row, so they can never scope a list.
  A bulk write (`query().update_all`/`destroy_all`) over one is refused (403).
- **A declared policy replaces the default for its operation.**
  The default is the owner rule on an `#[rush(actor)]` resource.
  On a resource without an owner column, the default is *nobody*.
  There is one exception, for **reads** only. A child with `#[rush(parent)]` and no owner column, under a parent that has an owner column or a policy (or such a parent up the chain), reads as its parent does: it is as open as its readable parent. This stays true when the child declares a policy for another operation. A `#[policy(create)]` alone does not close the reads of the child. A write with no rule of its own stays refused (`403`, and the log names the missing `#[policy]`). A silent opening of a write is not a default. Under a parent chain with no owner column and no policy, no rule says who reads the child, so its reads stay closed.

  A read policy that forgets `owned_by` hides the own rows of an owner.
  A write policy that forgets it lets any reader write.
  Compose with the owner rule on purpose.
- **An action with no policy of its own takes the `update` policy.** An action is an update of the row.
  The JSON (`POST {base}/{id}/{action}`) and MCP (`{resource}_{action}`) edges run a typed action through this same rule, with the actor of the request.
  An action with a struct input (`#[derive(ActionInput)]`) is decided the same way. The input is cast after the rules let the actor in, and it is never part of a row or a change notice.
  A hidden row is `404`. A readable row that the policy refuses is `403`.
  An installed edge `Policy` is a gate first. It is asked for `Action::Custom(name)`.
- **`Actor::System` is not subject to policies** (jobs, seeds, the trusted path), as with the owner rule. A data rule that must bind it too is an [`#[invariant]`](#an-invariant-a-rule-that-binds-system-too).
- **The policy of a collection action is added to the create rule. It never replaces it.**
  A receiver-less `#[action]` creates one row through the create path.
  So the guards, per-field rules, validation hook, owner stamp and the `#[policy(create)]` of the resource all apply.

  `#[policy(action = draft)] fn(&Actor) -> Access` is the only shape, because there is no stored row to filter.
  The engine checks it first, before the body runs. It can only narrow.
  It cannot let an anonymous caller past the owner-stamp requirement (`401`) or past a create policy.

  A `#[policy(create)]` cannot be asked before there is a row.
  So it judges the inserted row after the body ran.
  A refusal rolls back what the body wrote in the transaction. It does not roll back effects outside the transaction.

  No row is authorized before a collection body runs.
  So `ctx.unscoped_tx()` there is trusted code with no row to anchor it.
  Read through `ctx.tx()`, which is scoped to the actor.

  A refusal is `403` (`404` for `Access::deny_as_not_found()`).
  The edge `Policy` is asked `Action::Custom(name)` with `id: None` (the same shape as a collection `create`).
  A policy that matched on `Custom(_)` and assumed an id must handle `None`.
  For a nested resource, `as_actor(a).under::<Post>(id).run_collection(..)` stamps the parent from the handle. A changeset that names another parent is `403`.
- **`run_many` runs one decision for each id, in one transaction.**
  `repo.as_actor(a).run_many(Post::ACTION_PUBLISH, &ids)` is the member engine in a loop over the distinct ids.
  Also available: `run_many_with_args`, `may_run_many`, and the same calls on an `under::<P>(id)` handle.
  Each id gets its own row lock and its own read scope.
  The `#[policy(action = ..)]` (else `update`) and the owner decision apply exactly as for a single `run`, against the row as stored.

  So these results apply to the **whole call**:
  - A hidden or missing id is `404`.
  - A readable id that the policy refuses is `403`.
  - A validation failure is `422` and names the id.

  The first failure rolls back everything, including the effects of earlier ids (inside the transaction).
  The engine processes rows in ascending id order, so overlapping calls lock in one order and cannot deadlock.
  Records come back in input order. Duplicates run once. An empty list is `Ok(vec![])`.
  More than `RUN_MANY_MAX` (100) ids is a `400` before any work.

  `run_many` has no collection form. It takes the `ActionRef` of a member action, so the handle of a collection action does not type-check.
  `may_run_many` is the cosmetic pre-check. It is `true` only if the same per-row rule allows every given record.

  On the edges, the bulk form is **opt-in for each action** (`#[action(many)]`). So an action is never bulk-reachable by accident.
  The edge `Policy` is asked `Action::Custom(name)` **once for each distinct id, with `Some(id)`**. It never gets `None`, which means a collection action.
  So a policy that you wrote for the single action covers the bulk form unchanged.
  A resource that is not actor-aware stays gated by it alone.
- **The check sees the stored row, not the written one.**

  A write policy decides on the row as it is *before* the write (the pre-image).
  The engine does not check it again against the row as written.

  An update or action can change a column that the policy reads.
  Then it can move the row out of the scope of the actor, or into the scope of another actor.
  For example, an `org_id` that the actor can write is an `org_id` that the actor can give to any org.
  Keep the columns that a policy reads `readonly` (or `#[rush(actor)]`).
  Or enforce the post-image in a validation hook or a typed action.
  A **create** policy is the exception: the engine checks it on the inserted row.
- **A policy can use a relation predicate** (`Post::MEMBERS.any(Member::USER_ID.eq(..))`).
  The policy is trusted code, so onrush does not refuse it like the predicate of a caller.
  The own read policy of the child does **not** filter the child rows that it tests.
  A predicate over the children decides which parents are visible. It never gives out the children.

### 403 or 404

A row that the actor cannot **read** is a `404` (`None`, `Ok(false)`) on every operation. Nothing about it leaks.
A row that the actor **can** read is a different case.
If a write policy refuses it, the result is a `403`.
The actor already knows that the row exists.
"You may not edit this" lets a client say so. It does not pretend that the row vanished.

The default owner rule is unchanged. A foreign row is not readable, so it is a `404`.
Where even the refusal must not confirm the row, an `Access` policy returns `Access::deny_as_not_found()`.
A refused `create` is a `403`.
An anonymous caller on a resource with an owner column is the `401` that it always was.

### Refusal reasons

`Access::deny()` is a bare `403`. The client learns that the write is refused, but not why.
`Access::deny_with(reason)` adds a message for the end user:

```rust
use onrush::prelude::*;

/// A support ticket.
#[onrush::resource]
struct Ticket {
    #[key] #[auto] id: Uuid,
    #[rush(required)] title: String,
    #[rush(readonly)] closed: bool,
    #[rush(actor)] owner_id: Uuid,
}

#[onrush::actions]
impl Ticket {
    #[policy(update)]
    fn open_only(actor: &Actor, ticket: &Ticket) -> Access {
        if actor.user_id_as::<Uuid>() != Some(ticket.owner_id) {
            Access::deny()
        } else if ticket.closed {
            Access::deny_with("A closed ticket cannot change.")
        } else {
            Access::allow()
        }
    }
}
```

The reason is **public**. Write it for the end user. Keep ids, columns and secrets out of it.
It still holds for a `403` only: a row that the actor cannot read stays a `404`, and a reason never confirms a hidden row.

| Edge | The reason is |
|---|---|
| Rust | The message of `Error::Forbidden`. `Error::refusal_reason()` reads it |
| Derived HTML | An error flash on a `303` back to the record page (or to the index for a create). It is not an error page |
| JSON | The `error` text of the `403` |
| MCP | The text of the tool error |

- To translate the reason, use `Access::deny_with_key(MessageKey::new("tickets-closed", "A closed ticket cannot change."))`. A derived page and the admin flash the translation in the language of the request, and fall back to the English text when the catalogue lacks the key. JSON and MCP print the English text, with the same `403` and the same `code`. `Error::forbidden_key(..)` is the same for an action. See [Your own messages](i18n.md#your-own-messages).
- A bare `Access::deny()` keeps the generic `not permitted` text, and on a derived page the `403` error page.
- A derived page flashes every other `403` text in the same way, for example "the owner of a record cannot be reassigned" or an `Error::forbidden("..")` from your action. That text was already public on the error page.
- This holds for the update form, the edit page, the destroy button, actions and collection actions of a derived page. A bulk action puts the reason in the message above the index.
- A filter policy (`fn(&Actor) -> Filter<_>`) cannot carry a reason. A filter says only "this row matches or not". Use the `Access` shape when the client needs to know why.
- `ActorRepo::may` stays a `bool`. A page that must say why a button is disabled does not get the reason from it. Show the text yourself, or let the refused write flash it.

**The edit page is checked up front.** `conn.record_updatable::<Post>()` is `conn.record` for a page that edits.
It gives the record when the actor may update it.
It gives a `404` when the row is hidden.
It gives a `403` when the row is readable but the update rule refuses it.
So the page does not render a form whose save would be refused.

It reads on a plain connection with no lock, so it is for UX only.
The `update` that the form posts to decides again inside its own transaction, and it stays the guard.
`ActorRepo::fetch_updatable` is the same check without a `Conn`.
The generated `edit` of an `{actor}` resource uses it.

Attachments follow the same rule.
`attachments::store_as_actor` on a resource with policies gives:

- a `404` for a row that the actor cannot read
- a `403` for a readable row that the update policy refuses

This includes an `Access` update policy. The engine evaluates it on the locked row, in the own transaction of the write.

On an owner-only (non-policy) resource, `attachments::purge_as_actor` answers `Ok(0)` for a row that is missing **and** for a row that the actor does not own.
`ActorRepo::destroy` answers `Ok(false)` for both in the same way.

### A policy that reads the parent

A rule often depends on the parent of a row.
"No payment on a paid order" is such a rule. The status of the order decides, not the payment.
A `#[policy]` on a `#[rush(parent)]` child may take the parent row as a third argument:

```rust
use onrush::prelude::*;

/// A sales order.
#[onrush::resource]
struct Order {
    #[key] #[auto] id: Uuid,
    #[rush(required)] label: String,
    #[rush(readonly)] status: String,
    #[rush(actor)] owner_id: i64,
    #[has_many] payments: HasMany<Payment>,
}

/// A payment on an order.
#[onrush::resource]
struct Payment {
    #[key] #[auto] id: Uuid,
    #[rush(required, min = 1)] amount: i64,
    #[rush(parent)] #[index] order_id: Uuid,
    #[belongs_to(key = order_id, references = id)] order: BelongsTo<Order>,
}

fn open(order: &Order) -> Access {
    Access::require(order.status == "open", "The order is not open.")
}

#[onrush::actions]
impl Payment {
    /// Anyone who reads the order reads its payments.
    #[policy(read)]
    fn visible(_actor: &Actor) -> Filter<Payment> {
        Filter::always()
    }

    #[policy(create)]
    fn add(_actor: &Actor, _payment: &Payment, order: &Order) -> Access {
        open(order)
    }

    #[policy(destroy)]
    fn remove(_actor: &Actor, _payment: &Payment, order: &Order) -> Access {
        open(order)
    }
}
```

The signature is `fn(actor: &Actor, record: &Child, parent: &Parent) -> Access`.
`Parent` is the model of the `#[rush(parent)]` column.
Another model, or a resource with no `#[rush(parent)]`, is a compile error.
The shape is available for `create`, `update`, `destroy` and `action = name`.
A `read` policy is SQL, so it cannot take the parent row.
A collection action keeps `fn(&Actor) -> Access`. The `create` rule judges its row.

The rule is one declaration for every path that writes a child.
That includes the nested derived pages, the nested JSON mount, the MCP tools with the parent id, the admin, `under::<Order>(id)` on an `ActorRepo`, `run_many`, and `ctx.tx().await.under::<Order>(id).await?.create_with(..)` in an action.
The refusal is a `403` with its reason, as for any `Access` policy.

- **The parent is locked in the transaction of the write.** The rule decides on the parent as it stays until the commit. Two requests cannot both pass: "mark the order paid" and "add a payment" are serialized. On PostgreSQL the parent row gets `SELECT … FOR UPDATE`. On SQLite the write lock of the transaction does the same.
- **The lock order is parent, then child.** A create locks the parent before the insert. A write of an existing child locks the parent before the child. An action on the parent already holds that lock, and it takes the child after it. So an action on the parent and a write of a child cannot wait for each other.
  A hard delete of the parent that does not lock it first (a trusted `Repo::destroy`, or a parent without policies) removes the children before the parent. If it runs at the same time as a write of a child, PostgreSQL can end one of them with a deadlock. That write gets a `503`, and the client can retry it.
- **The rule reads the parent as stored.** It does not apply the read scope of the actor to it. The actor reached the child through `under`, which already read the parent as the actor. The function may read any column of the parent, also a `private` one. Print no secret in the reason.
- `ActorRepo::may(action, &child)` runs the same function on the parent as it is now. It is UX only, like all of `may`.
- `ActorRepo::may_create` cannot ask the rule, because a create rule judges a row that does not exist yet. It reads `true`. The write decides.
- A bulk write (`query().update_all`, `destroy_all`) over such a child is refused (`403`), as for any `Access` policy.
- A policy cannot read another relation of the row. If a rule depends on a `belongs_to` target that is not the parent, read it in an action with `fetch_locked` (see [Transactions](transactions.md)).

### An invariant: a rule that binds `System` too

A `#[policy]` answers "who may". `Actor::System` skips it, and that is right for a job or a seed.
Some rules are not about who. "No payment on a paid order" must hold for a user, a webhook job and a seed alike.
Declare such a rule with `#[invariant]`:

```rust
use onrush::prelude::*;

/// A sales order.
#[onrush::resource]
struct Order {
    #[key] #[auto] id: Uuid,
    #[rush(required)] label: String,
    #[rush(readonly)] status: String,
    #[has_many] payments: HasMany<Payment>,
}

/// A payment on an order.
#[onrush::resource]
struct Payment {
    #[key] #[auto] id: Uuid,
    #[rush(required)] amount: i64,
    #[rush(parent)] #[index] order_id: Uuid,
    #[belongs_to(key = order_id, references = id)] order: BelongsTo<Order>,
}

#[onrush::actions]
impl Payment {
    /// The order must be open.
    #[invariant(create, update, destroy)]
    fn order_is_open(_payment: &Payment, order: &Order) -> Result<()> {
        if order.status == "open" {
            Ok(())
        } else {
            Err(Error::invalid("The order is not open."))
        }
    }

    /// A payment is money in.
    #[invariant(create, update)]
    fn positive(payment: &Payment) -> Result<()> {
        if payment.amount > 0 { Ok(()) } else { Err(Error::invalid("The amount must be positive.")) }
    }
}
```

The signature is `fn(row: &R) -> Result<()>`.
On a `#[rush(parent)]` child it may take the parent row: `fn(row: &R, parent: &Parent) -> Result<()>`.
`Parent` is the model of the `#[rush(parent)]` column. Another model is a compile error.
The attribute names the operations: `create`, `update`, `destroy`. It takes one or more.
A fn is an `#[action]`, a `#[policy]` or an `#[invariant]`.

- **It binds every writer.** `Actor::System`, a user, the trusted `Repo`, a `TxRepo`, a typed action, a job and a seed all meet it. The rule runs in the one write path of the data layer, so every edge meets it too: the derived pages, JSON, MCP and the admin.
- **It judges the row as the write leaves it.** For `create` and `update`, that is the row after the write. An action is an update. A restore of a soft-deleted row counts as an update. For `destroy` (also a soft delete and a purge), it is the stored row.
- **The refusal is yours.** Return `Error::invalid("..")` for a `422` with a `_base` error. Use `Error::invalid_key(..)` for a translatable reason. The derived pages show it in the form, JSON and MCP carry it. The write rolls back. Only the write rolls back (a savepoint): a transaction that catches the error goes on, and it commits no refused row. The `403` of a policy means "you may not". An invariant means "this must not happen".
- **Every rule must pass.** Several invariants add up. A policy replaces the default, but an invariant never replaces anything. A resource may have both.
- **The parent is locked first.** For a rule with a parent, the engine locks the parent row (`SELECT … FOR UPDATE` on PostgreSQL) before the write. A job that adds a payment and a request that closes the order are serialized, so the payment never lands on a closed order. The lock order is the same as for a parent-aware policy: the parent, then the child (see [A policy that reads the parent](#a-policy-that-reads-the-parent)). In your own transaction, lock the parent before the child (`fetch_locked`). The opposite order can deadlock with another write. On PostgreSQL that is a `503`.
- **A write needs a transaction.** The `Repo` verbs open one for a resource with an invariant. A raw write path without one is a `500` that names the resource.
- **It does not change `may` or `may_create`.** They ask the permission only. They stay `true` when only an invariant would refuse. The write decides.
- **A bulk write is refused.** `update_all`, `destroy_all`, `purge_all` and `delete_unless_last` over a resource with an invariant for that operation are a `500`. One statement cannot judge each row. Write the rows one by one.
- **A cascade is not judged.** The children that a destroy of the parent removes are not run through their rules. A write of an attachment column is not judged either.
- **A rule of this form does no I/O.** It is a plain `fn`, not `async`. It sees the row and the parent. A rule that must read other rows (a sum of payments) is an [aggregate invariant](#an-aggregate-invariant-a-rule-over-sibling-rows).

To repair data that a rule forbids, name the switch:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Note { #[key] #[auto] id: Uuid, #[rush(required)] body: String }
# async fn repair(repo: &Repo) -> Result<()> {
repo.without_invariants(async |tx| {
    tx.query::<Note>().destroy_all().await?;
    Ok(())
})
.await?;
# Ok(())
# }
```

`without_invariants` exists on `Repo` (it opens a transaction) and on `TxRepo`.
It switches the invariants off until the closure ends.
The field rules, the validate hook and the audit trail still apply.
Never call it with client input.

### An aggregate invariant: a rule over sibling rows

Some rules need rows that the write does not hold.
"The order total equals the sum of its lines."
"A payment never exceeds the order total."
"A cashier has at most three open orders."
Declare such a rule with `#[invariant(aggregate, ..)]`.
It is an `async fn` of the **subject** row (the `Order`).
It reads other rows through a read-only view of the transaction of the write:

```rust
use onrush::prelude::*;

/// A sales order.
#[onrush::resource]
struct Order {
    #[key] #[auto] id: Uuid,
    #[rush(readonly)] total: i64,
    #[rush(readonly)] status: String,
    #[rush(actor)] cashier_id: Uuid,
    #[has_many] lines: HasMany<Line>,
}

/// A line of an order.
#[onrush::resource]
struct Line {
    #[key] #[auto] id: Uuid,
    #[rush(required)] amount: i64,
    #[rush(parent)] #[index] order_id: Uuid,
    #[belongs_to(key = order_id, references = id)] order: BelongsTo<Order>,
}

#[onrush::actions]
impl Order {
    /// The total is what the lines add up to.
    #[invariant(aggregate, touched_by(Line))]
    async fn total_is_the_lines(order: &Order, ctx: &mut InvariantCtx<'_>) -> Result<()> {
        let lines = ctx.query::<Line>()
            .filter(Line::ORDER_ID.eq(order.id))
            .sum(Line::AMOUNT)
            .await?
            .unwrap_or(0);
        if lines == order.total { Ok(()) } else { Err(Error::invalid("The total is not the sum of the lines.")) }
    }

    /// A cashier has at most three open orders.
    #[invariant(aggregate, scope = cashier_id)]
    async fn three_open_at_most(order: &Order, ctx: &mut InvariantCtx<'_>) -> Result<()> {
        let open = ctx.query::<Order>()
            .filter(Order::CASHIER_ID.eq(order.cashier_id))
            .filter(Order::STATUS.eq("open"))
            .count()
            .await?;
        if open <= 3 { Ok(()) } else { Err(Error::invalid("A cashier has at most three open orders.")) }
    }
}
```

The signature is `async fn(row: &Subject, ctx: &mut InvariantCtx<'_>) -> Result<()>`.
`ctx.query::<R>()` has `filter`, `with_trashed`, `all`, `first`, `count`, `sum`, `min` and `max`.
It has no write verb.
It reads on the transaction of the write, so it sees the writes that the transaction made.

- **It runs once for each touched subject, at the end of the transaction.** The engine judges the state that the transaction leaves, not each write. So a transaction may add a line and then change the total. A subject is touched when the transaction creates or updates it (a restore counts), or creates, updates, destroys, purges or restores a row of a `touched_by` resource that names it as its `#[rush(parent)]`. A write that fails or changes no row touches nothing. The rule runs before the commit. A refusal rolls the whole transaction back.
- **It binds every writer.** It is the same write path as the plain `#[invariant]`: `System`, the trusted `Repo`, `TxRepo`, typed actions, jobs, seeds and every edge. A write that no transaction wraps opens one (the `Repo` verbs do).
- **Touch it to judge it.** A rule runs when a write touches its subject. A stored state that already breaks the rule stays until the next touch. `touched_by` lists the child resources whose writes matter. Name every resource that your rule reads: `touched_by(Line, Payment)` for a rule over both.
- **The subject is locked first.** Before a touching write, the engine locks the subject row (`SELECT … FOR UPDATE` on PostgreSQL). Two writers of one order run one after the other. The second one reads what the first one committed, then judges. So "the payments never exceed the total" holds in a race.
- **`scope = column`** serializes writers that touch different rows with the same value, such as the orders of one cashier. The engine takes a transaction-scoped advisory lock on the pair (rule, value) before the write. An update first locks the subject row, then the scope. It applies to the writes of the subject itself. SQLite needs no lock: its write lock already serializes writers.
- **Cost.** Each touched subject costs one read of the row and the queries of your rule, once for each transaction. A write of ten lines of one order judges the order once. An update or a destroy of a `touched_by` row also reads the stored row, to find its subject.
- **The refusal is yours.** Return `Error::invalid("..")` for a `422` with a `_base` error, as for a plain invariant.
- **A bulk write is refused,** as for a plain invariant: `update_all` of the subject, and `update_all`, `destroy_all`, `purge_all` and `delete_unless_last` of a `touched_by` resource. Write the rows one by one, or repair in `without_invariants`.
- **A cascade is not judged.** The lines that a destroy of the order removes touch no rule. A destroy of the subject runs no aggregate rule.
- **`without_invariants` switches it off,** like the plain rules. Writes made inside the closure touch nothing. A touch made before it stays.
- **Lock order.** The engine locks the subject, then the child, then the scope. In your own transaction, lock the subject before its children (`fetch_locked`). Two scopes in one transaction can deadlock with the opposite order of another transaction. On PostgreSQL that is a `503`.

`touched_by` names resources with a `#[rush(parent)]` on this subject.
Another resource is a compile error.
`scope` names a column of the subject, such as the `#[rush(actor)]` column.
An unknown column is a compile error.

### Precedence

For one operation on one resource, the first rule that applies decides:

1. a declared `#[policy]`
2. the derived owner default (`#[rush(actor)]`)

The edge `onrush::web::authz::Policy` is a different layer. It is the `Extension` that JSON and MCP take.

It is a coarse gate. When it is installed, it is checked **before** the data layer, never instead of it.
A resource that is actor-aware needs no edge `Policy`. This applies to `#[rush(actor)]` and to declared policies.
The data layer scopes and refuses on its own, so no policy is not a denial.
An installed edge `Policy` still runs first and can refuse the whole request.

### Scoped reads inside an action

The `ctx.tx().await` of an `async` action is the transaction that its write commits in.
It is scoped to `ctx.actor()` for reads.
`fetch`, `fetch_or_404`, `find_by`, `list`, `count` and `query` have the read scope of the resource, exactly like `as_actor`.
`query` is the whole query builder, aggregates and `paginate` included. Its bulk writes carry the write rule of the resource as a `WHERE`.
`ctx.unscoped_tx()` is the unscoped one (trusted code). The engine locks only the row of the action. Use `fetch_locked` on any other row that a decision reads (see [Transactions](transactions.md)). Its `query::<R>()` is a trusted filtered query on the same transaction.
`ctx.tx()` has one one-row write: `create_with` (see below).
`repo.transaction(async |tx| ..)` has the same two forms: `tx.query::<R>()` (trusted) and `tx.as_actor(actor)` (scoped).

A `#[rush(parent)]` child is reached with `under`, as on an `ActorRepo`.
The code names the parent, because the row of the action may not be that parent.
`under` reads the parent through the scope of the actor, so a hidden parent is a `404`.

```rust
use onrush::prelude::*;

/// A sales order.
#[onrush::resource]
struct Order {
    #[key] #[auto] id: Uuid,
    #[rush(required)] label: String,
    #[rush(readonly)] line_count: i64,
    #[rush(actor)] owner_id: i64,
    #[has_many] lines: HasMany<Line>,
}

/// A line of an order.
#[onrush::resource]
struct Line {
    #[key] #[auto] id: Uuid,
    #[rush(required)] sku: String,
    #[rush(parent)] #[index] order_id: Uuid,
    #[belongs_to(key = order_id, references = id)] order: BelongsTo<Order>,
}

#[onrush::actions]
impl Order {
    /// Count the lines of the order.
    #[action]
    async fn recount(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut lines = tx.under::<Order>(self.id).await?;
        let n = lines.query::<Line>()?.count().await?;
        Ok(Changeset::new().put(Order::LINE_COUNT, n as i64))
    }
}
```

### Add a child row in an action

`create_with` on a scoped handle creates a row as the actor, in the transaction of the action.
On the handle that `under` returns, it stamps the `#[rush(parent)]` key of the child from the parent.
A `put` of another parent is a `403`. A child with no `under` is a `500`.
The same rules run as for `repo.as_actor(actor).under::<Order>(id).await?.create_with(..)`:

- the create pre-check, the field rules and the `validate` hook;
- the owner stamp, when the child has an `actor` column;
- the check of a foreign key that comes from client input;
- the `#[policy(create)]` rule, which judges the inserted row;
- the audit row of an `audited` child, which names the actor.

A refusal rolls back the whole action.
Use the trusted `ctx.unscoped_tx()` for a write that must skip these rules, for example the stock of a product that the actor may not edit.

The scoped handle has no `update_with` and no `destroy`.
To change or delete children as the actor, use a bulk write on the scoped query, for example `lines.query::<OrderLine>()?.filter(OrderLine::ID.eq(id)).destroy_all()`.
The bulk write carries the write rule of the child as a `WHERE`, and an `Access` policy refuses it.

`ctx.parent_id::<P>()` is a different tool.
It names the parent that a *nested* run is narrowed to (a child action under `/orders/{order_id}/..`).
In an action on the order itself, the parent is `self`: write `under::<Order>(self.id)`.

The next action adds a line to an order and prices the order again.
The engine already locked the order row. The action locks the product next, always in that order, so two callers cannot deadlock.

```rust
use onrush::prelude::*;

/// A catalogue item.
#[onrush::resource]
struct Product {
    #[key] #[auto] id: Uuid,
    #[rush(required)] name: String,
    #[rush(min = 0)] price: i64,
}

#[onrush::actions]
impl Product {
    /// Every user reads the catalogue.
    #[policy(read)]
    fn visible(_actor: &Actor) -> Filter<Product> { Filter::always() }
}

/// A sales order.
#[onrush::resource]
struct Order {
    #[key] #[auto] id: Uuid,
    #[rush(required)] label: String,
    #[rush(readonly)] total: i64,
    #[rush(actor)] owner_id: i64,
    #[has_many] lines: HasMany<OrderLine>,
}

/// A line of an order.
#[onrush::resource]
struct OrderLine {
    #[key] #[auto] id: Uuid,
    #[rush(readonly)] product_id: Uuid,
    #[rush(readonly)] line_total: i64,
    #[rush(parent)] #[index] order_id: Uuid,
    #[belongs_to(key = order_id, references = id)] order: BelongsTo<Order>,
}

#[derive(ActionInput)]
struct AddLine {
    product_id: Uuid,
    #[rush(min = 1)] qty: i64,
}

#[onrush::actions]
impl Order {
    /// Add a line and price the order again.
    #[action]
    async fn add_line(&self, input: &AddLine, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        // Lock order: the order (the engine did), then the product.
        let product = tx
            .fetch_locked::<Product>(input.product_id)
            .await?
            .ok_or_else(|| Error::not_found("product"))?;
        let mut lines = tx.under::<Order>(self.id).await?;
        lines
            .create_with::<OrderLine>(
                Changeset::new()
                    .put(OrderLine::PRODUCT_ID, product.id)
                    .put(OrderLine::LINE_TOTAL, product.price * input.qty),
            )
            .await?;
        let total = lines.query::<OrderLine>()?.sum(OrderLine::LINE_TOTAL).await?;
        Ok(Changeset::new().put(Order::TOTAL, total.unwrap_or(0)))
    }
}
```

### What stays refused

On a scoped query, `preload` and relation predicates (`Post::COMMENTS.any(..)`) still refuse a target that is actor-aware.
This includes any resource with policies.
The own read policy of the related rows would not filter them.
Load them through `as_actor`.
`ActorRepo::repo()` and `repo.db()` remain the documented unscoped escape hatches.

## Roles: manager, cashier and so on

A role rule is a `#[policy]` like any other.
The actor carries the role names of the user, so a sync policy asks `actor.has_role("manager")`.
The data layer applies the rule for every edge, job and seed: derived pages, JSON, MCP, the admin, typed actions, `run_many` and `ActorRepo` in Rust.

Two steps give an actor its roles.

1. Store the roles on the user.
   Mark the column `#[rush(readonly)]`, so no form, JSON body or MCP argument can set it.
2. Register a **claims source** on the repo.
   It turns a user row into `Claims`. onrush reads it again for each request.
   In an app made by `rush new`, put it in `connect_repo` of `src/lib.rs`, at the `// rush:repo` anchor.
   `build_app`, the seed and the console share that one builder, so the roles resolve in all three (see the [CLI chapter](cli.md)).

```rust
use onrush::prelude::*;

/// A staff member. The `role` column holds role names that spaces separate.
#[onrush::resource]
struct Staff {
    #[key] #[auto] id: Uuid,
    #[rush(required)] name: String,
    // Server-only: no form or API call can set it.
    #[rush(readonly)] role: String,
}

/// A catalogue item.
#[onrush::resource]
struct Product {
    #[key] #[auto] id: Uuid,
    #[rush(required)] name: String,
}

#[onrush::actions]
impl Product {
    /// Every signed-in staff member reads the catalogue.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Product> {
        if actor.is_authenticated() { Filter::always() } else { Filter::never() }
    }

    /// Only a manager changes the catalogue.
    #[policy(create)]
    fn may_create(actor: &Actor, _new: &Product) -> Access {
        Access::from(actor.has_role("manager"))
    }

    #[policy(update)]
    fn may_update(actor: &Actor, _product: &Product) -> Access {
        Access::from(actor.has_role("manager"))
    }

    #[policy(destroy)]
    fn may_destroy(actor: &Actor, _product: &Product) -> Access {
        Access::from(actor.has_role("manager"))
    }
}

async fn boot() -> Result<Repo> {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Product>()
        // The roles of a user are the words of its `role` column.
        .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()))
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    Ok(repo)
}
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = boot().await?;
# let staff = |name: &str, role: &str| {
#     Changeset::new().put(Staff::NAME, name.to_string()).put(Staff::ROLE, role.to_string())
# };
# let boss = repo.create_with::<Staff>(staff("Ann", "manager")).await?;
# let till = repo.create_with::<Staff>(staff("Bob", "cashier")).await?;
# let params = std::collections::BTreeMap::from([("name".to_string(), "Tea".to_string())]);
# // `resolve_actor` reads the roles of the database.
# let boss = repo.resolve_actor(Actor::user(boss.id)).await?;
# let till = repo.resolve_actor(Actor::user(till.id)).await?;
# let tea = repo.as_actor(boss).create::<Product>(&params).await?;
# assert_eq!(repo.as_actor(till).create::<Product>(&params).await.unwrap_err().status_code(), 403);
# assert_eq!(repo.as_actor(till).list::<Product>().await?.len(), 1);
# assert_eq!(repo.as_actor(till).destroy::<Product>(tea.id).await.unwrap_err().status_code(), 403);
# assert!(repo.as_actor(boss).destroy::<Product>(tea.id).await?);
# Ok(())
# })
# }
```

The usual check is `has_role`.
`has_any_role(&["manager", "owner"])` asks for one of several roles.
A read policy can also use a role: a manager sees every order, a cashier sees the own orders.

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Order {
#     #[key] #[auto] id: Uuid,
#     #[rush(actor)] cashier_id: Uuid,
# }
#[onrush::actions]
impl Order {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Order> {
        if actor.has_role("manager") { Filter::always() } else { Filter::owned_by(actor) }
    }
}
# fn main() {}
```

The status codes are the ones of every policy.
A row that the actor cannot read is `404`.
A row that the actor can read, but the role rule refuses to change, is `403`.

### Where an actor gets its roles

onrush resolves the roles when it makes the actor, so a policy sees them with no extra code.

| Where the actor comes from | Roles and claims |
|---|---|
| a session (`conn.actor()`, `conn.as_actor()`, derived pages, JSON) | read for each request |
| a bearer token or an MCP OAuth token | read for each call. A token holds an identity, never a role. |
| the admin, while the operator acts as another user | the roles of the acting user, not of the operator |
| a live view (`socket.actor()`) | read again at most every five seconds |
| a channel connection (`onrush-channels`) | read again before a frame, at most every five seconds |
| your own code: `Actor::user(id)` | **not resolved**. Call `repo.resolve_actor(actor).await?`. |

The [typed claims](#typed-claims-a-manager-of-some-shops) follow the same rules.
A role that an operator removes in the database applies from the next request.
A request that is already running keeps the roles that it started with.

An actor that you build yourself has no roles yet.
A policy that asks `has_role` for it fails the whole operation with a `500` that names the fix.
It never allows by accident, and it never denies by accident.

When onrush cannot read the roles (a failed query), the actor holds no role and no claim.
When the process has too many role sets, a new set gives no role.
So write a rule that grants access for a role.
Do not write a rule that grants access when a role is absent, such as `!actor.has_role("banned")`.
In a test of one policy, set the roles by hand:

```rust
use onrush::prelude::*;

let manager = Actor::user(1).with_claims(Claims::roles(["manager"]));
assert!(manager.has_role("manager"));
assert!(!Actor::Anonymous.has_role("manager"));
```

`Actor::System` skips every policy, so a job or a seed needs no role.
`Anonymous` holds no role.

### Roles that are not a column

`claims_with` takes any async source: a membership table, an organization, a service.
It gets a repo and the user id.

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Membership {
    #[key] #[auto] id: Uuid,
    // Server-only, like the role column: no client can grant itself a role.
    #[index] #[rush(readonly)] user_id: Uuid,
    #[rush(readonly)] role: String,
}

async fn boot() -> Result<Repo> {
    Repo::builder()
        .register::<Membership>()
        .claims_with(|repo, user_id| async move {
            let Some(user_id) = user_id.as_uuid() else { return Ok(Claims::none()) };
            let rows = repo
                .query::<Membership>()
                .filter(Membership::USER_ID.eq(user_id))
                .all()
                .await?;
            Ok(Claims::roles(rows.into_iter().map(|row| row.role)))
        })
        .connect("sqlite::memory:")
        .await
}
# fn main() {}
```

A role is a coarse name such as `"manager"`.
Do not put an id or another per-user value in a role.
onrush keeps each distinct set of roles once for the life of the process, up to 4096 sets (`Claims::MAX_SETS`).
Past that limit, a new set gives no role, and onrush logs an error.

### Typed claims: a manager of some shops

A role says what a user is.
A **claim** says which values a user holds: the shops that a manager runs, a tenant, a region.
Do not encode such a value in a role (`shop:<id>`).

Declare each claim once, as a typed `const`.
A claim holds an `i64`, a `Uuid`, a `String` or a `bool`.
One key can hold many values.

The claims source writes the claims.
`Claims::with` adds one value.
`Claims::with_all` adds many.
`claims_from` and `claims_with` work as for roles.
A `claims_with` source can read any table, such as a join of managers and shops.

```rust
use onrush::prelude::*;

const SHOP: ClaimKey<Uuid> = ClaimKey::new("shop_id");

#[onrush::resource]
struct Shift {
    #[key] #[auto] id: Uuid,
    // Server-only: no client can move a row to another shop.
    #[rush(readonly)] shop_id: Uuid,
    #[rush(required)] note: String,
}

#[onrush::actions]
impl Shift {
    /// A manager reads the shifts of its shops. Nobody else reads any.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Shift> {
        Shift::SHOP_ID.is_in(actor.claims_of(SHOP))
    }

    /// A manager of the shop changes the shift.
    #[policy(update)]
    fn may_update(actor: &Actor, shift: &Shift) -> Access {
        Access::from(actor.has_role("manager") && actor.has_claim(SHOP, shift.shop_id))
    }
}

// In `connect_repo`: the shops of a manager come from a join table (`ManagerShop`).
# #[onrush::resource]
# struct ManagerShop {
#     #[key] #[auto] id: Uuid,
#     #[index] #[rush(readonly)] user_id: Uuid,
#     #[rush(readonly)] shop_id: Uuid,
# }
async fn boot() -> Result<Repo> {
    Repo::builder()
        .register::<Shift>()
        .register::<ManagerShop>()
        .claims_with(|repo, user_id| async move {
            let Some(user_id) = user_id.as_uuid() else { return Ok(Claims::none()) };
            let rows = repo
                .query::<ManagerShop>()
                .filter(ManagerShop::USER_ID.eq(user_id))
                .all()
                .await?;
            Ok(Claims::roles(["manager"]).with_all(SHOP, rows.into_iter().map(|row| row.shop_id)))
        })
        .connect("sqlite::memory:")
        .await
}
# fn main() {}
```

Read a claim in a sync `#[policy]` or a `read_if` rule:

| Call | Answer |
|---|---|
| `actor.claims_of(SHOP)` | every value, sorted: `Vec<Uuid>` |
| `actor.claim(SHOP)` | the one value, or `None` (`None` also when the user holds several values) |
| `actor.has_claim(SHOP, id)` | `true` when the user holds that value |

`Shift::SHOP_ID.is_in(actor.claims_of(SHOP))` is the filter of a user with many shops.
An empty list matches no row.
So a user with no claim reads nothing: the rule fails closed.

Claims reach every edge that resolves roles, from the same source and at the same time (see [Where an actor gets its roles](#where-an-actor-gets-its-roles)).
A claim that an operator changes in the database applies from the next request.
An actor that you build yourself has no claims yet.
A policy that reads a claim of it fails with the same `500` as a role.
Resolve it with `repo.resolve_actor(actor).await?`.
In a test of one policy, set the claims by hand:

```rust
use onrush::prelude::*;

const SHOP: ClaimKey<i64> = ClaimKey::new("shop_id");

let manager = Actor::user(1).with_claims(Claims::roles(["manager"]).with(SHOP, 3).with(SHOP, 5));
assert_eq!(manager.claims_of(SHOP), [3, 5]);
assert!(manager.has_claim(SHOP, 5));
assert!(Actor::Anonymous.claims_of(SHOP).is_empty());
```

Write a rule that grants access for a claim.
Do not write a rule that grants access when a claim is absent.
A failed read gives no claim, and the rule would then grant access.
Put a stable fact of the user in a claim.
Do not put a value that is new for each request (a time or a nonce) in a claim.

onrush keeps the claim sets apart from the roles, in a table of at most 65536 distinct sets (`Claims::MAX_CLAIM_SETS`).
When the table is full, a new set replaces a set that no request used recently.
So many users with their own claims never fill the table, and they never take the roles of another user.
Each request reads its claims again, so it gets its set back.
A rule that reads a set after its replacement gets no claim, and the operation fails with a `500`.
Only a request that runs while many thousand new sets arrive can see this.

## Field read rules

A policy decides which **rows** a viewer reads.
A field read rule decides which **columns** of a row a viewer reads.
Use it for a manager-only note, or for stock that the public catalogue must not show.

```rust
# use onrush::prelude::*;
fn managers(actor: &Actor) -> bool {
    actor.has_role("manager")
}

#[onrush::resource]
struct Product {
    #[key] #[auto] id: Uuid,
    #[rush(required)] name: String,
    #[rush(read_if = managers)] supplier_note: String,
}
# fn main() {
#     assert!(Product::resource_schema().read_restricted("supplier_note"));
#     assert!(!Product::resource_schema().can_read("supplier_note", &Actor::Anonymous));
#     assert!(Product::resource_schema().can_read("supplier_note", &Actor::System));
# }
```

`#[rush(read_if = path::fn)]` takes a function `fn(&Actor) -> bool`.
`true` means that the viewer reads the column.
The function reads the viewer only: `actor.has_role("manager")`, `actor.is_authenticated()`, `actor.is(id)`.
An actor that you build yourself has no roles (see [Where an actor gets its roles](#where-an-actor-gets-its-roles)).
A rule that asks for a role of such an actor cannot decide.
onrush then hides the column (fail closed) and logs an error, also for a rule such as `!actor.has_role("guest")`.

Every onrush edge applies the rule to each row that it serves.
A hidden column is **absent** from the row.
It is never `null`, so the viewer cannot tell an empty value from a hidden one.

| Where | What a viewer who may not read the column gets |
|---|---|
| Derived pages | No table column, no line on the show page, no form input |
| Admin | The same, as the **acting** actor (not the operator) |
| JSON rows and CSV | No key, no CSV column |
| MCP tool results | No key |
| `filter[..]` and `sort` | `400`, the text of an unknown field. The list of known fields leaves it out |
| Writes | The value is dropped, as a key outside `cast` is. The row keeps its stored value. This applies to params, a `cast` in a `Changeset` (also `ScopedTx::create_with` in an action), a bulk `update_all` and an action argument (`args(..)`). A `put` is server code and writes |
| Audit trail (`readable_by`) | The change keeps its field name and has `redacted` set, with no values |
| `/schema`, OpenAPI, MCP tool schemas | The same document for every viewer. It marks the column: `x-read-restricted` (an MCP description says it in words) |

Three rules keep the design simple.

- **The filter is an unknown field.** A viewer cannot probe a hidden value with `filter[supplier_note][contains]=x`. A refusal that said "forbidden" would tell the viewer that the column exists and that it matches.
- **A viewer who cannot read a column cannot write it.** A hidden column that stays writable would let a viewer overwrite a value that it cannot see. The write path drops the key before it casts it. A `required` column that a viewer cannot read has no value from that viewer, so give it a `default` or write it on the server.
- **`System` and the trusted `Repo` read every column.** `repo.fetch` returns the model with all its fields. The rule applies where onrush serializes a row for a viewer.

**Warning: the `Serialize` of the model does not know the viewer.**
`context! { order => order }` prints a `read_if` column to every viewer.
Put the row in the context with `conn.view(&order).await`.
It returns the row as JSON, without the columns that the viewer of the request may not read.
`conn.view_all(&rows).await` does the same for a list.
Off a request (a job, a mail), call `onrush::orm::project_for(&row, &actor)`.
Resolve a bare `Actor::user(id)` first (`repo.resolve_actor(actor).await?`): an actor with no resolved roles reads no column whose rule asks a role.
Use `onrush::orm::project(schema, value, &actor)` when you already have the JSON.
Use `ListQuery::parse_as::<R>(params, &actor, ..)` for the list keys of a hand-written endpoint.
onrush cannot detect the mistake: a manager may legitimately print the column, and onrush cannot tell a leak from that (ADR 0061).
Use `record_table_for` and `record_details_for` for the HTML helpers.
Use `conn.form_for_as` and `conn.form_for_record_as` for a form.
A live view that renders a model in its own template must project the row too.
So must an MCP tool that you write with `#[mcp_tool]`, and a value that you add in `extend_context`.
Without an actor, the HTML helpers and `conn.form_for` read as `Anonymous`.

Some things stay your responsibility:

- A `#[rush(label_with = ..)]` function can read every column of the row. Do not print a column with a read rule in it. `read_if` on a `#[rush(label)]` column is a compile error.
- A validation hook that adds an error to a hidden column shows that message to the viewer. Do not put the value in the message.

How the three controls differ:

| Attribute | Who loses the column | Where |
|---|---|---|
| `hide(index, show, form)` | everybody | derived HTML only (layout). JSON, MCP, CSV and `Serialize` keep it |
| `private` | everybody | every edge, and `Serialize`. The audit trail records no value |
| `read_if = path::fn` | the viewers that the function refuses | every edge. `Serialize` of the model keeps it |

## Other rules: org-based and so on

Write any other rule with `#[policy]`. A policy is either a filter or an `Access` check.
The data layer applies it for every edge, job and seed.

```rust

use onrush::prelude::*;

#[onrush::resource]
struct Document {
    #[key] #[auto] id: Uuid,
    #[rush(required)] title: String,
    #[rush(readonly)] public: bool,
    #[rush(actor)] owner_id: Uuid,
}

#[onrush::actions]
impl Document {
    /// The owner sees own documents. Everyone sees public ones.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Document> {
        Filter::owned_by(actor).or(Document::PUBLIC.eq(true))
    }

    /// Only the owner may change a document, and never a public one.
    #[policy(update)]
    fn editable(actor: &Actor, doc: &Document) -> Access {
        if !doc.public && actor.user_any_id() == Some(AnyId::from(doc.owner_id)) {
            Access::allow()
        } else {
            Access::deny()
        }
    }
}
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Document>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let params = std::collections::BTreeMap::from([("title".to_string(), "Hi".to_string())]);
# let owner = repo.as_actor(Actor::user(Uuid::new_v4()));
# let doc = owner.create::<Document>(&params).await?;
# assert_eq!(repo.as_actor(Actor::user(Uuid::new_v4())).list::<Document>().await?.len(), 0);
# assert!(owner.update::<Document>(doc.id, &params).await.is_ok());
# Ok(())
# })
# }
```

A resource with policies is actor-aware.
`as_actor` and `conn.record::<R>()` apply the policies.
A declared policy replaces the owner default for its operation.

## The web `Policy` — edge-level authorization

The JSON API and MCP extensions consult a `Policy` that is installed as an axum `Extension` *before* they touch the database.
If no policy is installed, the result is deny (403).
Use `AllowAll` for a public API, or implement your own:

```rust
# use onrush::prelude::*;
use onrush::json::JsonApi;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
# }
use onrush::prelude::*;               // Policy, AuthzContext, Action, async_trait, …
use onrush::web::axum::Extension;
use onrush::web::authz::shared;

struct LoggedIn;

#[async_trait]
impl Policy for LoggedIn {
    async fn authorize(
        &self,
        ctx: &AuthzContext<'_>,
        _resource: ResourceRef,
        _action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        if ctx.actor.is_authenticated() { Ok(()) }
        else { Err(Error::unauthorized("login required")) }
    }
}

let router = JsonApi::new()
    .resource::<Post>("/api/posts")
    .into_router()
    .layer(Extension(shared(LoggedIn)));
```

A policy that treats resources differently matches them by type:

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Post {
    #[key] #[auto] id: Uuid,
    #[rush(required)] title: String,
}

struct PostsOpenOthersClosed;

#[async_trait]
impl Policy for PostsOpenOthersClosed {
    async fn authorize(
        &self,
        ctx: &AuthzContext<'_>,
        resource: ResourceRef,
        action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        if resource.is::<Post>() && action == Action::List {
            return Ok(());
        }
        if ctx.actor.is_authenticated() { Ok(()) }
        else { Err(Error::unauthorized(format!("log in to use {}", resource.name()))) }
    }
}
# fn main() {}
```

`resource` is a `ResourceRef`. Ask `resource.is::<Post>()` to match a resource by type: a misspelled type is a compile error.
The match compares the Rust type, not the name. A `Post` struct in another module is a different resource.
`resource.name()` gives the name for logs. Do not decide by a string.
A hand-written MCP tool can guard a thing with no resource type: `ctx.authorize(ResourceRef::named("reports"), ..)`.
Match it with `resource.is_named("reports")`. A named reference never matches a resource type, also when the names are the same.
A policy that must let some resources through and refuse others lists the types it knows, and refuses the rest.

`id` is `Some(AnyId)` for a member action (show, update, destroy, a custom action on one record).
`id` is `None` for a collection action (list, create, and a typed collection action, which arrives as `Action::Custom(name)` with `id: None`).
`AnyId` is `Int(i64)` or `Uuid(Uuid)`, as the key of the resource requires.
`id == Some(AnyId::from(7))` compares. `id.and_then(|i| i.as_i64())` reads an `i64` back.
**A policy must not treat a uuid id as `None`.** That would turn a member action into a collection action.

`AuthzContext` has `scopes`, the OAuth scopes of the access token: `ctx.has_scope("orders:refund")`. They are empty without a scoped token.
`AuthzContext` has the `session` and the resolved `actor` (`Actor::User`, `Actor::Anonymous`, and so on). A user actor has its roles, so a `Policy` asks `ctx.actor.has_role("manager")` without a database read.
Prefer to match on `ctx.actor`. Do not dig the user id out of the session by hand.
`ctx.impersonator` is `None`, except on an admin route while the operator acts as another actor. There
it holds the real actor (see [Admin UI](./admin.md), "A policy for admins only").

**Actor-aware resources need no edge `Policy`** for their standard CRUD.
The own rules of the resource (a declared `#[policy]`, else the owner rule) and the read scope apply through `as_actor`.
When a `Policy` *is* installed, it is still consulted first.
It is a coarse gate in front of the data layer, never instead of it (see [Precedence](#precedence)).

Typed actions (`#[onrush::actions]`) on actor-aware resources run through `run_as` with the resolved actor.
On a resource that is not actor-aware, the edge `Policy` gates them as `Action::Custom("name")`.

### Which rule decides at each edge

Write a rule once, in `#[policy]`. The data layer then decides for every edge.
The edge `Policy` stays a coarse gate in front of it.

| Edge | Asks the edge `Policy` | Then the data layer |
|---|---|---|
| derived pages: list, show, create, edit, update, destroy | **no** | yes, if the resource is actor-aware |
| derived pages: typed actions, `many` and collection actions | yes, as `Custom(name)` | yes, if the resource is actor-aware |
| JSON and MCP | yes | yes, if the resource is actor-aware |
| the admin | yes | yes, if the resource is actor-aware |
| Rust: `repo.as_actor(actor)` | no | yes |

Derived CRUD pages do not ask the edge `Policy`, on purpose.
A rule in the edge `Policy` would not bind Rust code, jobs or another edge.
Put a role rule in a `#[policy]` instead.
A resource with a `#[policy]` is actor-aware, so its derived pages run through `as_actor`.
A resource with no `#[policy]` and no `#[rush(actor)]` is trusted on derived pages.
Close it with a `#[policy]`, even one that returns `Access::deny()` for an operation.

## `Actor::System` — the trusted internal caller

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[rush(actor)] author_id: i64,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let params = std::collections::BTreeMap::from([("title".to_string(), "Hi".to_string())]);
# repo.as_actor(Actor::user(1i64)).create::<Post>(&params).await?;
// A seed script or background job
let trusted = repo.as_actor(Actor::System);
let posts = trusted.list::<Post>().await?;  // bypasses all ownership checks
# Ok(())
# })
# }
```

`Actor::System` bypasses all policy and owner checks in `ActorRepo` and behaves exactly like the plain `Repo`.
Never produce it from external input. Set it deliberately in trusted code.

`System` skips **policies**. It does not skip **invariants**.
A rule such as "no payment on a paid order" is data integrity, not permission. Declare it with [`#[invariant]`](#an-invariant-a-rule-that-binds-system-too), and a job, a webhook and a seed meet it as a user does.
A job needs no cashier to act as to keep the rule.

The admin (`onrush-admin`) never uses `Actor::System`. It runs each read and write as the signed-in
actor, or as the Anonymous or user actor that the operator picks. Your owner rules and `#[policy]` rules
apply to that actor. See [Admin UI](./admin.md).
