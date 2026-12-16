# Transactions

Some changes must succeed or fail together. Examples: create a parent and its child, move money between two rows, delete a batch of rows.
For these changes, use a database transaction.
`repo.transaction` runs a closure inside a transaction.
It commits if the closure returns `Ok`.
It rolls back if the closure returns `Err`, panics, or is dropped before it finishes.

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[has_many] comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] body: String,
#     #[index] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().register::<Comment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# struct Params(std::collections::BTreeMap<String, String>);
# let params = Params(std::collections::BTreeMap::from([
#     ("title".to_string(), "Hi".to_string()),
#     ("body".to_string(), "First".to_string()),
# ]));
let (post, comment) = repo
    .transaction(async |tx| {
        let post: Post = tx.create(&params.0).await?;
        let comment: Comment = tx
            .create_with(Comment::changeset(&params.0).put(Comment::POST_ID, post.id))
            .await?;
        Ok((post, comment))
    })
    .await?;
# assert_eq!(comment.post_id, post.id);
# Ok(())
# })
# }
```

The closure receives a `TxRepo`. A `TxRepo` is a handle like `Repo`.
All its operations run on the connection of the transaction.
It has the full validated CRUD surface: `create`, `create_with`, `fetch`, `fetch_or_404`, `list`, `find_by`, `update`, `update_with`, `destroy`, `purge`, `restore`, `count`.
These rules work the same as on `Repo`:

- changeset validation
- `#[rush(private)]` mass-assignment stripping
- the owner-presence guard
- soft-delete semantics

A transaction does not remove the guarantees of the data layer.

Remember these points.

**Errors propagate unchanged.** A validation failure in the closure rolls back the transaction.
The call site can still match the error.
Because of this, the [form re-render pattern](changesets-validation.md) works with transactions:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
# }
# onrush::routes! { resources "/posts" => derived Post; }
# async fn create(conn: Conn) -> Result<Response> {
let repo = conn.repo();
let params = conn.input();
match repo.transaction(async |tx| tx.create::<Post>(&params).await).await {
    Ok(post) => Ok(conn.flash(Flash::Success, "Created!").redirect(&path!("/posts/{id}", post.id))),
    Err(Error::Validation(errors)) => {
        // re-render the form
        let form = conn.form_for::<Post>("/posts").errors(&errors);
        Ok(conn.render_invalid("posts_form.html", context! { form => form }))
    }
    Err(other) => Err(other),
}
# }
# fn main() {}
```

**Nesting is a savepoint.** `tx.transaction(async |inner| { … })` in the closure creates a savepoint.
An inner `Err` rolls back only the writes of the inner scope.
The outer transaction decides its own result.
Use this to try an optional step and continue if it fails.

**Keep the closure short.** The transaction holds a pooled database connection for its whole life.
Do not `.await` unrelated work in the closure, for example an HTTP call, a mailer, or a channel receive.
Do that work before or after the transaction.
Keep the closure to the writes that must be atomic.

Make other database calls through the `tx` handle, not through the outer `repo`.
The outer `repo` uses a *second* connection, outside the transaction.
On a SQLite file, a write through the outer `repo` waits for the transaction that it runs in.
This is true for a `repo.transaction` and for an autocommit write, for example `repo.create` or `repo.update`.
It waits `RepoBuilder::write_wait` (15 s by default) and then fails with a `503`.
Use `tx.transaction` to nest.

**SQLite runs one write transaction at a time.** `repo.transaction` opens `BEGIN IMMEDIATE`.
This takes the write lock first, so a read-then-write never fails with "database is locked".
Read-write transactions and the other writes on one `Repo` wait in order of arrival.
A write that still waits after `write_wait` fails with a retryable `503`.
This sheds load under sustained write pressure.

**Pool limits.** `RepoBuilder::pool(PoolOptions { max_size, wait_timeout, create_timeout })` limits the connection pool.
`PoolOptions::from_env()` (or `from_env_map`) parses `DATABASE_POOL_SIZE` and `DATABASE_POOL_TIMEOUT`. The scaffold's `connect_repo` passes it to `RepoBuilder::pool`.
By default, a request waits at most 5 s (`DEFAULT_POOL_WAIT`) for a free connection.
If the pool is exhausted, the request fails with a `503`. Lost connections also fail with a `503`.
To change the limit, set `wait_timeout`.

`Some(Duration::ZERO)` or `DATABASE_POOL_TIMEOUT=0` waits without limit (0.17 and earlier always did).

`write_wait` and `wait_timeout` are separate:

- `write_wait` limits the queue for the SQLite write gate.
- `wait_timeout` limits the wait for a pooled connection.

**The SQLite write gate.** The SQLite driver waits for a held lock by blocking its thread.
So every write that onrush sends to a SQLite file queues on one async gate of the `Repo`, not only `repo.transaction`.
The gate covers the autocommit verbs (`create`, `update`, `destroy`, `purge`, `restore`), the bulk writes of the query builder, the job queue and the idempotency keys.
PostgreSQL has no gate.
Before a raw write on a SQLite file (`toasty::sql::statement(..)`), take the gate yourself and hold it for the statement:

```ignore
let _permit = repo.write_permit().await?;
let mut conn = repo.db().connection().await?;
toasty::sql::statement("DELETE FROM my_cache").exec(&mut conn).await?;
```

Do not ask for a permit while you hold one on the same repo.
An open `repo.transaction` holds it.
The wait ends with a `503` after `write_wait`.

toasty 0.12 limits the in-memory SQLite pool to one connection.
The driver reports `max_connections() == Some(1)` for `sqlite::memory:`.
toasty 0.8 did not report it, so the pool grew, and every extra connection was a separate, empty database.
A default in-memory repo, including `onrush_test::app_state()`, therefore has one connection.
The wait for it is the default 5 s.

Suppose you use the outer repo in `repo.transaction`, or take a second connection while you hold one.
The call no longer fails with "no such table". Instead, it waits and then answers a `503`. The message of the `503` points at the `TxRepo`.
A test repo can shorten the wait, for example with `PoolOptions { max_size: Some(1), wait_timeout: Some(..), .. }`.

## Lock before you decide

A decision that rests on stored state needs a lock.
Example: "sell one unit if the stock is at least one".
Two transactions can both read a stock of 1, and both sell it.
`tx.fetch_locked::<R>(id)` locks the row and then reads it.
A second transaction waits at its own `fetch_locked` until the first one ends, and then reads the new stock.
A row that is missing or soft-deleted is `None`. It is not an error, and nothing is locked.
To lock and write a soft-deleted row on purpose, use `tx.with_trashed().fetch_locked::<R>(id)` and `.update_with(..)` (see [Write a hidden row on purpose](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#write-a-hidden-row-on-purpose)).

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Product {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] name: String,
#     #[rush(readonly)] stock: i64,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Product>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let product = repo.create_with::<Product>(Changeset::new().put(Product::NAME, "Tea").put(Product::STOCK, 1)).await?;
let sold = repo
    .transaction(async |tx| {
        let Some(product) = tx.fetch_locked::<Product>(product.id).await? else {
            return Ok(false);
        };
        if product.stock < 1 {
            return Ok(false);
        }
        tx.update_with::<Product>(product.id, Changeset::new().put(Product::STOCK, product.stock - 1))
            .await?;
        Ok(true)
    })
    .await?;
# assert!(sold);
# Ok(())
# })
# }
```

Remember these points:

- **A typed action locks only its own row.** The engine locks the row that the action runs on.
  A decision on another row, such as the stock of a product in an order action, needs `fetch_locked` on that row.
  Use `ctx.unscoped_tx().await.fetch_locked::<Product>(id)`.
- **The scoped form hides.** `ctx.tx().await.fetch_locked::<R>(id)` locks only a row that the actor may read.
  A hidden row is `None` and stays unlocked, so an actor cannot stall a row that it cannot see.
- **SQLite hides a missing lock.** SQLite runs one write transaction at a time, so a read-then-write without a lock passes every SQLite test.
  Run a race test on PostgreSQL. Start two transactions, hold the first one open, and check that exactly one wins.
- Every writer that must wait for this one must take the same lock.
  `lock_row::<R>(id)` and `Query::lock_rows` lock without a read.
- **Lock several rows in one order.** Two transactions that lock rows A and B in opposite orders wait for each other.
  PostgreSQL ends one of them, and onrush answers `503` (safe to retry).
  To lock several rows, use one `tx.query::<R>().filter(R::ID.is_in(ids)).lock_rows()` call: it locks in key order.
  `run_many` runs its rows in key order for the same reason.
- **The read after the lock sees the latest commit.** This holds for the default isolation level of PostgreSQL (`READ COMMITTED`).
  Under `REPEATABLE READ` or `SERIALIZABLE`, a row that changed after your transaction began fails the lock with a `503`. Retry the whole transaction.
- **The scoped form checks the scope twice.** The lock query has the read scope in its `WHERE`, and the read after the lock checks it again.
  A row that leaves the scope while you wait is `None`.

## Aggregate invariants judge the end of the transaction

An [aggregate invariant](authorization-actors.md#an-aggregate-invariant-a-rule-over-sibling-rows) reads sibling rows, such as the lines of an order.
The engine does not judge it at each write.
It judges each touched subject once, after your closure returns `Ok` and before the commit.
So you may write a line and then change the total in one transaction.
If the end state breaks the rule, the commit does not happen.
The transaction rolls back, and the call returns the error of the rule (a `422` for `Error::invalid`).
A savepoint (`tx.transaction`) judges nothing.
Its touches join the outer transaction when it releases, and a rolled back savepoint drops them.

## Repairs: `without_invariants`

An `#[invariant]` binds every write, also one on `tx`.
To write a state that a rule forbids, for a repair or a seed of old data, run the writes in a closure:

```rust
use onrush::prelude::*;
# #[onrush::resource]
# struct Note { #[key] #[auto] id: Uuid, #[rush(required)] body: String }
# async fn repair(repo: &Repo, tx_id: Uuid) -> Result<()> {
repo.transaction(async |tx| {
    tx.without_invariants(async |tx| {
        tx.destroy::<Note>(tx_id).await?;
        Ok(())
    })
    .await
})
.await?;
# Ok(())
# }
```

The switch ends when the closure returns. It switches off the invariants only.
`Repo::without_invariants` opens the transaction for you.
See [Authorization](authorization-actors.md#an-invariant-a-rule-that-binds-system-too).

## Queries and actors in a transaction

The query builder and the actor scope both run on the transaction:

- **`tx.query::<R>()`** is the trusted query of `repo.query::<R>()`: filters, order, aggregates, `paginate` and the bulk writes.
  It sees the uncommitted writes of the transaction.
- **`tx.as_actor(actor)`** gives a scoped handle with the rules of `repo.as_actor(actor)`.
  Its `fetch`, `list`, `count`, `find_by`, `fetch_locked` and `query` carry the read scope of the resource.
  Reach a `#[rush(parent)]` child with `.under::<P>(id)`.
  In a typed action, `ctx.tx().await` is this handle.
- **`repo.as_actor(actor).transaction(...)`** gives the closure a `ScopedTx` directly.
  Its `create_with` stamps the owner. Its `update_with` checks the update policy on the locked row.
  Use `update_with_version` to [reject a stale edit](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#optimistic-locking).
  A soft-deleted row requires an explicit `with_trashed()`.

You can start the transaction on a handle returned by `under::<P>(id)`.
The transaction checks access to the parent and its ancestors again before running the closure.
A hidden or missing parent gives a 404. The child queries and writes keep the parent key.
Use `transaction_with(options, ...)` to choose transaction options.

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Memo {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[rush(actor)] owner_id: i64,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Memo>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# struct Params(std::collections::BTreeMap<String, String>);
# let params = Params(std::collections::BTreeMap::from([("title".to_string(), "Hi".to_string())]));
# let actor = Actor::user(7i64);
let memo = repo.as_actor(actor).transaction(async |tx| {
    let memo = tx.create_with(Memo::changeset(&params.0)).await?;
    tx.update_with(memo.id, Changeset::new().put(Memo::TITLE, "Hello")).await
}).await?;
# assert_eq!(memo.owner_id, 7);
# assert_eq!(memo.title, "Hello");
# assert_eq!(repo.count::<Memo>().await?, 1);
# Ok(())
# })
# }
```

For raw SQL or the typed query API of Toasty in a transaction, use the escape hatch `repo.db()`.
Clone the `Db`, call `.transaction()` on the clone, and use the Toasty builders directly.
That transaction bypasses the SQLite write queue and the `BEGIN IMMEDIATE` default above.
For a read-then-write, use `.transaction_builder().mode(TransactionMode::Immediate)`.
