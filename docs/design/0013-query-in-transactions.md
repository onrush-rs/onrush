# ADR 0013 — The query builder inside a transaction

- Status: **accepted** (2026-12-09). The maintainer approved the direction: the full query
  builder works on a transaction, trusted on `TxRepo` and scoped on `ScopedTx`.
  "Implementation deviations" (the last section) records where the code differs.
- Snapshot: file and line references are for `main` at `cc074348` (release 0.29.0 plus
  fixes).
- Related: PR #430 adds `TxRepo::executor()` and `after_commit`. This ADR builds on the same
  idea (a transaction is a first-class executor) and adds no field to `TxRepo`, so the two do
  not conflict.
- Origin: the POS dogfooding run (`NOTES.md`, step 3, finding 3). The `void` and `refund`
  actions had to list every order line and filter in memory.

## 1. Context

**What exists** (`crates/onrush-orm/src/`).
- `Query<'a, R>` (`query.rs`) holds a `&'a Repo`. Every terminal takes its own pooled
  connection: `all` and `count` call `repo.connection()`, the aggregates run through
  `aggregate::run`, and the bulk writes go through `write::bulk_update`, `bulk_delete` and
  `delete_unless_last`. Those take a `&Repo` and publish their notice at once.
- `TxRepo` (`tx.rs`) has `fetch`, `list`, `find_by`, `count`, `count_where` and the writes. It has
  **no** `query()`. `ScopedTx` (`ctx.tx()` in an action) has a small `TxQuery` with `filter`,
  `order_by`, `limit`, `offset`, `with_trashed`, `all`, `first` and `count`. It has no aggregates, no
  `paginate`, no `preload`, no bulk writes.
- `ScopedTx::scope` (`tx.rs:500`) refuses every `#[rush(parent)]` child. So an action on an
  `Order` cannot read its own `OrderLine` rows through the scoped transaction. Through the
  unscoped transaction, there is no filtered query. The POS app listed the whole table.
- `AGENTS.md` lists "`query()` and `as_actor`" as not available in a transaction.
- The owner, policy and parent rules of a read live in `ActorRepo` (`repo.rs`), tied to
  `&Repo`. `ScopedTx` re-implemented a part of them (`policy::read_scope`) and dropped the rest.
- The bulk executors (`aggregate.rs`: `execute_update_all`, `execute_delete_all`,
  `execute_delete_unless_last`, `execute_scalar`, `execute_group_count`) take a `&Repo`. A cascade and
  `delete_unless_last` open **their own** transaction on a pooled connection.

**What a transaction can already do.** `Transaction` implements toasty's `Executor`. The read
bridge (`R::rush_query`, `rush_query_count`) and the raw-SQL runner (`aggregate::run_on`) take
`&mut dyn Executor`, so both run on a transaction as they are. `Executor::transaction()` opens a
savepoint on a transaction. `Outbox::buffered` queues notices until the outermost commit.

## 2. Options

**A. Add `TxRepo::query()` as a second builder type** (a `TxQuery` with the same methods).
It duplicates about 30 methods and every future change to `Query`. The aggregates and bulk
writes would need a second copy of their glue. Rejected.

**B. Make `Query` generic over its target** (`Query<'a, R, X>`). A public type parameter leaks
into every signature that names `Query<'a, R>` (`ListQuery::apply`, the JSON and MCP edges).
Rejected.

**C. One `Query<'a, R>`, with an internal target** (chosen). `Query` holds a `Target<'a>`: the
pool (`&Repo`) or an open transaction (`&mut dyn TxAccess`, a small crate-private trait that
`TxRepo` implements). Every terminal asks the target for a connection and an outbox:

| Target | Connection | Outbox | Cascade, `delete_unless_last` |
|---|---|---|---|
| pool | its own pooled connection | publishes at once | a real transaction (`BEGIN IMMEDIATE` on SQLite) |
| transaction | the open transaction | buffers until the outermost commit | a savepoint |

The public type is unchanged. `Repo::query`, `ActorRepo::query` and the new
`TxRepo::query` and `ScopedTx::query` all return `Query<'_, R>`.

## 3. Decision

### 3.1 Trusted: `TxRepo::query`

```rust
impl<'t> TxRepo<'t> {
    pub fn query<R: Resource>(&mut self) -> Query<'_, R>;
}
```

It is `Repo::query` on the transaction: the whole builder (`filter`, `order_by`, `limit`,
`offset`, `with_trashed`, `preload`, `all`, `first`, `count`, `paginate`, `sum`, `avg`, `min`,
`max`, `group_count`, `update_all`, `update_all_skipping_hook`, `destroy_all`, `purge_all`,
`delete_unless_last`). No actor scope applies. Soft-deleted rows are hidden by default, as
everywhere. The query sees the transaction's own uncommitted writes.

### 3.2 Scoped: `TxRepo::as_actor` and `ScopedTx`

```rust
impl<'t> TxRepo<'t> {
    pub fn as_actor(&mut self, actor: Actor) -> ScopedTx<'_, '_, 't>;
}
impl<'g, 'a, 't> ScopedTx<'g, 'a, 't> {
    pub fn actor(&self) -> Actor;
    pub async fn under<P: Resource>(&mut self, id: P::Id) -> Result<ScopedTx<'_, '_, 't>>;
    pub async fn fetch / fetch_or_404 / find_by / list / count (..);   // as before
    pub fn query<R: Resource>(&mut self) -> Result<Query<'_, R>>;      // now the full Query
}
```

`ScopedTx` is the one type for `tx.as_actor(actor)` and for `ctx.tx()`. It keeps its three
lifetimes: an action's context hands it a lock guard, and `as_actor` hands it a borrow.

**One rule, one code path.** The scope of a read (the read filter, the refusal of a model that
is not actor-aware, the parent-scope rule, the bulk write guards) moves out of `ActorRepo` into
`crate::scope`. `ActorRepo::query` and `ScopedTx::query` both call `scope::query`. A rule cannot
drift between the two.

**What `ScopedTx::query` carries** (all inherited from `scope::query`):
- the read scope (`#[policy(read)]`, else the owner rule) is a seed in `spec.filters` that no
  builder method drops, in every terminal;
- the bulk writes carry the write rule as a `WHERE`, and a per-record `Access` policy refuses
  them (`403`). `update_all` refuses to reassign the owner (`403`);
- a model that is not actor-aware is `403`, an anonymous actor is `401`, `System` is unscoped;
- `preload` and relation predicates over an actor-aware model are refused at the terminal;
- a parent-scoped child is refused (`500`) unless the handle is narrowed with `under`.

### 3.3 Parent-scoped children: `under`, never automatic narrowing

`tx.under::<Order>(order_id)` re-reads the parent **under the actor's scope**, up a
`#[rush(parent)]` chain, and returns a handle narrowed to it. A hidden or missing parent is
`404`. The handle borrows the parent handle, so the narrowing ends when it is dropped. In an
action on an `Order`:

```rust
let mut tx = ctx.tx().await;
let mut lines = tx.under::<Order>(self.id).await?;
let n = lines.query::<OrderLine>()?.count().await?;
```

**Why not narrow automatically** when the action's row is the parent? The action row can be a
child (an action on an `OrderLine` reaches its siblings through `self.order_id`), a cousin or
unrelated. A rule that depends on the type of the row is magic that fails closed in one shape and
open in another. An explicit `under` costs one indexed read, keeps the `404` semantics, and
reads the same in the tests. An action that holds the order trusted (it already passed the
action gate) can use `ctx.unscoped_tx().await.query::<OrderLine>().filter(..)`.

To read the parent through the transaction, `ParentLink` gets one more generated function,
`load_in_tx` (the `load_at` of the pool, on a transaction). The derive writes it.

### 3.4 Locks: `Query::lock_rows`

```rust
impl<'a, R: Resource> Query<'a, R> {
    pub async fn lock_rows(self) -> Result<u64>;
}
```

It locks every matching row for the rest of the transaction and returns the count. PostgreSQL
runs `SELECT <key> ... ORDER BY <key> FOR UPDATE` (the key order is the same for every caller, so
overlapping sets do not deadlock). SQLite has no row locks: the transaction already holds the
write lock, so the call counts, and a deferred transaction is refused (the rule of `lock_row`).
On the pool it is an error (`needs a transaction`): a lock that ends with its statement is a trap.
`order_by`, `limit`, `offset` and `preload` are refused. The read scope and the soft-delete default
apply, so a scoped query locks only rows its actor may read.

A `.for_update()` modifier on the read terminals is **not** added: toasty's typed statement has no
lock clause, and a raw read cannot decode a model. `lock_rows` then a normal read is the same
guarantee, in two statements. This is `lock_row` for a set.

### 3.5 Notices

A bulk write on a transaction writes its notice to the transaction's buffer (`Outbox::buffered`).
It leaves after the outermost commit and never on a rollback. A savepoint that rolls back drops its
own notices. Nothing new is needed: the bulk functions already take an `Outbox`, and now the
caller passes one.

### 3.6 `ScopedTx` has no per-row writes

`ActorRepo::update`, `destroy`, `create_with` and `run` open their own locked transaction and
decide on the locked row. Re-implementing them on an outer transaction duplicates the most
delicate code of the crate. A scoped write on a transaction goes through the scoped `Query`
(`update_all`, `destroy_all`, which carry the write rule as a `WHERE`), or through
`ActionContext::unscoped_tx` after a scoped read. This stays as the documented limit. It is not
needed for the motivating cases.

## 4. Exact API changes

| Item | Change |
|---|---|
| `TxRepo::query::<R>()` | new |
| `TxRepo::as_actor(actor)` | new |
| `ScopedTx::{actor, under}` | new |
| `Query::lock_rows` | new |
| `ScopedTx::query` | returns `Result<Query<'_, R>>` (was `Result<TxQuery<..>>`) |
| `TxQuery` | **removed** (breaking) |
| `ParentLink::load_in_tx`, `TxTarget`, `load_parent_in_tx_at` | new, doc-hidden, written by the derive |
| non-actor-aware child under its parent, in `ctx.tx()` | now readable, as on `ActorRepo` (was `403`) |
| `ScopedTx` on a `#[rush(parent)]` child | still `500`, the message names `under` |

**Error messages.**
- Direct access to a child: ``"`OrderLine` is parent-scoped (`#[rush(parent)] order_id`): an actor
  reaches it through its parent, `repo.as_actor(actor).under::<Order>(id).await?` (in a
  transaction: `tx.as_actor(actor).under::<Order>(id).await?`, or
  `ctx.tx().await.under::<Order>(id).await?` in an action; ...), never directly"``.
- `lock_rows` on the pool: ``"lock_rows needs a transaction: a row lock ends with its statement on
  the pool. Call it on `tx.query::<R>()` inside `repo.transaction`"``.

## 5. Migration and breaking impact

- `TxQuery` is removed. Code that named it writes `Query` (its methods are a superset). Code that
  only chained methods needs no change.
- A non-actor-aware child under `under` is now readable in `ctx.tx()`. Before, the whole scoped
  transaction refused non-actor-aware models. The same refusal still holds for a model that is not a
  child.
- `ParentLink` has a new field. Only the derive builds one.
- The workaround of the POS app (list every row, filter in memory) is replaced by one query.

## 6. Lock and concurrency semantics

- A bulk write on a transaction takes the locks of its statement. On PostgreSQL a cascade or
  `delete_unless_last` inside a transaction is a **savepoint**: an error in it undoes its own
  statements and the outer transaction decides what happens next. The temporary table of a cascade
  is created and dropped inside the savepoint.
- SQLite has one writer. The transaction already holds the write lock (`BEGIN IMMEDIATE`), so
  a query cannot block on another writer, and `lock_rows` is a count.
- `bounded_returning` (the probe that decides whether the notice can name the rows) propagates its
  error inside a transaction. A failed statement would have aborted a PostgreSQL transaction
  anyway, and silently continuing would hide it.

## 7. Test plan

`tests/common/tx_query_cases.rs`, run on SQLite (`tx_query.rs`) and PostgreSQL (`postgres.rs`):
- trusted: filter, order, window, `first`, `count`, aggregates, `group_count`, `paginate`, constant-false
  filter, `preload`, relation predicate; the transaction's own writes and soft delete;
- bulk writes commit and roll back with the transaction; a cascade is a savepoint; a failed inner
  savepoint undoes only itself; `delete_unless_last`; the guards of a bulk write;
- notices: none before the commit, none on a rollback, the right ones after;
- `lock_rows`: count, pool refusal, window refusal, deferred refusal (SQLite), a second
  transaction waits (PostgreSQL);
- hook refusal of `update_all` and the skipping variant;
- scoped: parity with `repo.as_actor`, hidden rows, filters cannot widen, `403`/`401`, bulk guards,
  owner reassignment, declared policies, `Access` refusal;
- parent: direct refusal, `under` of a hidden or missing parent (`404`), narrowed reads and bulk
  writes, move refusal, a chain two levels deep;
- actions: `ctx.unscoped_tx().query`, `ctx.tx().under(..).query`, a failure rolls the bulk write back.

Verification by removal: revert the transaction target of the bulk writes (run them on a pooled
connection), and revert the parent narrowing; the new tests must fail.

## 8. Implementation deviations

- **The connection is a small `Conn` type, not a trait object.** `aggregate::Conn` is either a
  pooled connection or the open transaction as `&mut dyn Executor`. Its `begin()` is the one place
  that decides "real transaction (`BEGIN IMMEDIATE` on SQLite)" or "savepoint". The bulk executors
  take a `&mut Conn` and an `Outbox` instead of a `&Repo`. `write::bulk_update`, `bulk_delete` and
  `delete_unless_last` take both.
- **`TxAccess` is crate-private, and the loader gets an opaque `TxTarget`.** `ParentLink::load_in_tx`
  is a public fn-pointer field, so its argument type must be public. `TxTarget` wraps the private
  `Target` and has no public constructor or method.
- **`TxRepo` gets no new field.** It implements `TxAccess` through its existing fields and the
  `RowLocker` (which already holds the backend and the "writer serialized" flag), so PR #430
  (`backend`, `after_commit` on `TxRepo`) merges without a conflict in the struct.
- **`ScopedTx::fetch` is a scoped query by key.** It was `select_on` with the read scope. It is the
  same SQL, but it now also goes through the child-scope rule, so a narrowed handle matches the
  parent key.
- **`under` returns a borrowing handle.** `under(&mut self) -> ScopedTx<'_, '_, 't>`, so the parent
  handle stays usable after the narrowed one is dropped. The tests pin that the parent handle is
  refused again for the child.
- **A failed probe propagates inside a transaction.** `bounded_returning` swallowed the error on the
  pool (the notice goes out coarse). On a transaction it returns the error, because PostgreSQL has
  aborted the transaction by then.
- **Prose of the refusal message.** The message of `child_guard` now also names the transaction
  forms. Tests that matched only `under::<..>` still pass.
- **PostgreSQL lane.** `tx_query_cases::exercise` runs on one database, then
  `case_lock_rows_blocks_a_second_transaction` (multi-threaded: two connections, the second
  `lock_rows` waits at least 400 ms for the first transaction).
