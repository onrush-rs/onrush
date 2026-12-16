# ADR 0019 — Locked reads, and the papercuts of the POS run

- Status: **accepted** (2026-12-09). The maintainer approved the direction: fix each finding of
  the POS dogfooding run "airtight". "Implementation deviations" (the last section) records where
  the code differs.
- Snapshot: file references are for `main` at `13b3f1de` (release 0.29.0 plus #429 to #437).
- Source: `scratch-pos2/NOTES.md` (step 6, "Oversell race"; the N13 notes) and `COMPARISON.md`
  (N2, N13, 4.8, 3.12).
- Related: ADR 0006 (writability classes), ADR 0013 (queries in a transaction), ADR 0012
  (`scale`).

## 0. Decision in one paragraph

`TxRepo::fetch_locked::<R>(id)` locks the row, then reads it. `ScopedTx::fetch_locked::<R>(id)`
does the same for an actor: it locks only a row that the actor may read, so a hidden row is
`None` and nothing is locked. A missing row is `None` in both, never an error. The docs say
plainly that the engine locks only the row of the action, that a decision on another row needs
`fetch_locked`, and that a missing lock passes every SQLite test. Six papercuts get a fix each
(section 3), and one is a decision to keep the code as it is (`scale` and `NUMERIC`).

## 1. What exists

### 1.1 The oversell trap (N2)

`ActionContext::unscoped_tx` hands out a `TxRepo`. A typed action on `Order` runs on the locked
row of the order. Code in the action that reads *another* row, such as a product's stock, and
then writes, sees an unlocked row on PostgreSQL. Two tills sell the last unit.
SQLite hides this: `BEGIN IMMEDIATE` serializes every write transaction, so each SQLite test
passes without the lock.

`TxRepo::lock_row` (`crates/onrush-orm/src/tx.rs`) exists. Its rustdoc says "A missing row locks
nothing". The code agrees: `LockSpec::lock_row` (`aggregate.rs`) runs `SELECT … FOR UPDATE` on
PostgreSQL, which matches no row for a missing id, and returns `Ok`. On SQLite it only checks
the mode. So the POS code that matched a `404` after `lock_row` matched an error that never
occurs (the `404` came from nowhere). The docs and the code agree; the docs now also say it is
`Ok`, and a test pins it.

The pattern that every caller wrote by hand was `lock_row`, then `fetch`. The pair is easy to
get wrong (a `fetch` first, or no lock at all) and there was no scoped form at all.

### 1.2 Papercuts (N13, 4.8, 3.12)

- `unscoped_tx()` returned `MutexGuard<&mut TxRepo>`. A function that takes `&mut TxRepo` needed
  `&mut **guard` where no deref coercion applies (a generic argument, a struct field). At a
  plain `&mut TxRepo` parameter, coercion already passed `&mut guard`. The type was also
  `tokio::sync::MutexGuard`, a tokio type in the public signature that a helper had to name.
- `#[onrush::resource(validate = f)]` said "unknown argument". The right spelling is
  `#[rush(validate = f)]` on the struct.
- `#[derive(InputEnum)]` had `InputEnum::wire_name` (a trait method, so an import) and no
  `as_str()`, no `Display`.
- `scale = 2` is plain `NUMERIC` in the PostgreSQL DDL.
- `find_by` took a field `impl AsRef<str>` and a value `&str`. `put` takes a typed handle and a
  typed value. A `Uuid` key needed `&id.to_string()`, and a handle of another model compiled.
- A `readonly` field with `one_of` was a compile error ("validates nothing"). A server-set
  status could not state its allowed values.
- The MCP `serverInfo.version` reports the onrush version. `Mcp::version` exists
  (`crates/onrush-mcp/src/builder.rs`), but nothing calls it: not the scaffold of `rush gen mcp`,
  not the docs.

## 2. Locked reads

### 2.1 Options

1. Only document `lock_row` then `fetch`. Rejected: that is the trap.
2. `lock_row` returns the row. Rejected: it changes a verb that Rust code uses to lock only, and
   a missing row would need an `Option` there.
3. A new verb `fetch_locked` on both transactions. **Chosen.**

### 2.2 The scoped form

A scoped `fetch_locked` has two designs:

- (a) Lock first with the trusted `lock_row`, then read under the scope. A hidden row is
  locked. The actor can then stall every writer of a row it cannot see, and the wait time shows
  that the row exists.
- (b) Lock through the scoped query: `query::<R>()?.filter(key).lock_rows()`. The read scope is
  the `WHERE` of the `FOR UPDATE`. **Chosen.** A hidden row matches nothing, so nothing is
  locked and nothing leaks. PostgreSQL re-checks the `WHERE` after it waits for a competing
  writer, so a row that moves out of the scope while this call waits is not returned. Then the
  call reads the row with the scoped `fetch`.

In PostgreSQL terms, option (a) is a side effect (a row lock) on a row the caller cannot read.
Option (b) has none. A resource that is not actor-aware is `403`, as every scoped read is.

The scope can hold a relation predicate (`Post::COMMENTS.any(..)`, rendered as a correlated
`EXISTS`) and the parent filter of `under` (an `IN` chain up the parent chain). PostgreSQL refuses
`FOR UPDATE` with `DISTINCT`, `GROUP BY`, `HAVING`, aggregates, `UNION` and on the nullable side
of an outer join. The lock query is `SELECT <key> FROM <table> WHERE … ORDER BY <key> FOR UPDATE`:
one table, and every predicate is a subquery in the `WHERE`. So none of the refused constructs
can appear, and a test pins each scope shape on PostgreSQL.

PostgreSQL re-checks the `WHERE` of the locked row after a wait, but a subquery in it reads the
snapshot of the statement. So the call reads the row again with the scoped `fetch` (a new
statement, a new snapshot under `READ COMMITTED`). That read is the authority: a row that left the
scope while the call waited is `None`.

### 2.2a Lock order and isolation

Two transactions that lock rows A and B in opposite orders deadlock on PostgreSQL. PostgreSQL ends
one with `deadlock detected` (40P01). Under `REPEATABLE READ` and `SERIALIZABLE`, a lock on a row
that changed after the snapshot fails with `could not serialize access` (40001). Both were a `500`
(`map_toasty_err`). The transaction rolled back, and a retry can succeed, so both are now a
`503`, as SQLite contention already was. The docs say: lock several rows with one
`lock_rows` call (key order), and `run_many` already processes its rows in key order.

### 2.3 API

```rust,ignore
impl TxRepo<'_> {
    pub async fn fetch_locked<R: Resource>(&mut self, id: R::Id) -> Result<Option<R>>;
}
impl ScopedTx<'_, '_, '_> {
    pub async fn fetch_locked<R: Resource>(&mut self, id: R::Id) -> Result<Option<R>>;
}
```

`TxRepo::fetch_locked` is `lock_row` then `fetch`. A soft-deleted row is locked and reads as
`None`. A deferred SQLite transaction is refused, as `lock_row` refuses it.

### 2.4 Docs

The typed-actions material (`ctx.unscoped_tx`, `ctx.tx`), `transactions.md`, the ORM chapter and
`AGENTS.md` say: the engine locks only the row of the action; a decision on another row needs
`fetch_locked`; SQLite serializes write transactions, so run a race test on PostgreSQL.

## 3. Papercuts

| # | Decision |
|---|---|
| a | The macro error for `validate`, `describe` and `operations` names `#[rush(validate = ..)]` on the struct. |
| b | `unscoped_tx()` returns `UnscopedTx`, a newtype guard with `Deref` and `DerefMut` to `TxRepo`. `&mut *tx` is a `&mut TxRepo` (one `*`, also outside a coercion site), and a helper can name the type without tokio. Verify-by-removal showed that a plain `&mut TxRepo` parameter compiled with the old guard too (deref coercion), so the gain is the name and the single `*`, not the call site. The guard still holds the mutex, so the `after_commit` note (drop it before `ctx.after_commit`) stays. **Breaking** only for code that names the old guard type. |
| c | `#[derive(InputEnum)]` adds the inherent `as_str()` and `Display`. Both give the wire name. **Breaking** for an enum with its own `as_str` or `Display`. |
| d | `rush gen mcp` and the docs call `.version(env!("CARGO_PKG_VERSION"))`. The default stays the onrush version. See 3.4. |
| e | Keep `NUMERIC`. See 3.1. |
| f | `find_by` is typed: a `FieldRef<R, T, W>` and an `impl Into<T::Key>`. `find_by_column` keeps the run-time name. **Breaking.** See 3.2. |
| g | `readonly` fields take the value rules. See 3.3. |

### 3.1 `scale` and `NUMERIC`

`NUMERIC(p, s)` needs a precision `p`. onrush declares only the scale, and `Decimal` has up to 28
places, so any `p` is a guess. The database would also round a raw insert with too many places
where onrush refuses it, and a change of the DDL would make `rush db diff` emit an
`ALTER COLUMN … TYPE` (a table rewrite) for each existing money column. onrush holds the scale on
every write path (`validate_decimal_scale`, including a server `put`), and it pads on read. The
code stays. The ORM chapter says why, and tells a reader how to add a `CHECK` by hand in a
migration if the database must also refuse.

### 3.2 `find_by`

Options:

1. Keep `&str`. Rejected: the POS run wrote `&id.to_string()` at each call, and the call took a
   handle of any model.
2. `value: impl ToString` (the first version of this branch). Rejected in review: it is no safer
   than `&str` and hides the conversion. Any `Display` type compiles, so an integer for a text
   column, or a domain type whose `Display` is not its stored text, is a lookup that matches
   nothing, with no error. A handle of another model still compiled.
3. A typed `find_by(field: FieldRef<R, T, W>, value: impl Into<T::Key>)` and a run-time
   `find_by_column::<R>(&str, &str)`. **Chosen.**

The handle fixes the model (`R` comes from it, so the call needs no turbofish) and the column
type. `FindKey` gains `type Key` (the type itself, the inner type of an `Option`: a lookup never
searches for `NULL`) and `find_key_text`, the text that `parse_find_key` reads back. The typed call
converts the value to that text and runs the same unique lookup as before, so the SQL and the
binding are unchanged on both backends.

`find_by_column` is for a name known only at run time: `AuthUser::IDENTITY_FIELD` is a `&str` in
generic code. It takes text, parsed as the column type. Text that cannot be that type (`"x"` for
an `i64` or a `Uuid` column) matches nothing, as before; it never panics. A `Decimal` column cannot
be `#[unique]` (compile error), so neither form reaches one. A `bool` or `f64` unique column takes
`true` or `1.5`; `f64` `Display` reads back to the same value.

This is the naming of the rest of the API: a handle is the default, a run-time name is the
explicit exception (`RawChangeset`). It breaks every call that used a turbofish, and every call
with a string field name. Both are mechanical edits.

### 3.3 Rules on `readonly`

Every write path already re-checks the field rules on the values it writes (`Validation lives on
the resource`). A server `put` of a `readonly` field was held to `scale` only. Now the value
rules that the derive generates (`one_of`, `email`, `url`, `min_length`, `max_length`, `min`,
`max`) run on the `readonly` fields in `rush_validate_fields`.
`required` and `textarea` stay errors: they describe client input. `private`, `actor`, `skip`,
`parent`, `attachment`, timestamps and `soft_delete` keep the "validates nothing" error. A rule
on a `readonly` field is not in `/schema`, because no client sends the field.

The rules judge a value that a write puts, as they do on a writable field. Two results follow,
and tests pin both:

- A create that does not put the field stores `Default::default()` unchecked (`0` for a
  `min = 1` field). A writable field has `required` for this; a `readonly` field cannot, because
  no client sends it. Put the field on every create, or declare a column default
  (`#[rush(default = ..)]`, ADR 0018). The derive checks the default against the rules at compile
  time (`readonly_default_not_one_of`), so a readonly field with `one_of` and a `default` starts
  with a valid value (`a_readonly_default_is_a_valid_start_value`).
- A stored row that breaks a rule added later does not block an update that leaves the field
  alone. Only a `put` of the field is judged. (A hook that `put`s the merged value on every update
  re-writes the field, so that update fails, as AGENTS.md says for hook rules.)

### 3.4 `serverInfo.version`

`Mcp::new(name)` cannot read the version of the app: `env!("CARGO_PKG_VERSION")` in onrush is
the onrush version. A macro could read the caller's version, but `Mcp::new` is a function, and a
second constructor for one string is not worth it. So the default stays the onrush version, the
rustdoc says so, and every place that writes a server for an app passes the app's version:
`rush gen mcp`, the MCP chapter and the blog example.

## 4. Errors

- `#[onrush::resource(validate = f)]`: "`validate` is a `#[rush(..)]` option, not an argument of
  `#[onrush::resource]`: write `#[rush(validate = ..)]` on the struct, below `#[onrush::resource]`".
- `required` on `readonly`: "`readonly` removes the field from the client-writable surface, so a
  client never sends it: `required` and `textarea` describe client input".
- A deferred SQLite transaction: "`Product` is locked by `lock_row` or `fetch_locked`, which must
  read the stored row and write it in one serialized step; this transaction was opened with a
  deferred SQLite mode … Open it with TransactionMode::Immediate". (Before, `lock_row` said "is the
  target of a typed action".)
- A wait on the lock of the action's transaction logs a warning that names the call
  (`ctx.tx()`, `ctx.unscoped_tx()`, `ctx.after_commit`).

## 5. Migration and breaking impact

- `unscoped_tx()` guard type changes: code that wrote the guard type by name changes it to
  `UnscopedTx`. Code that called methods on it is unchanged.
- `InputEnum` derive: an enum with its own `as_str` or `Display` removes it.
- `find_by`: **breaking**. `find_by::<R>(R::F, v)` becomes `find_by(R::F, v)`, and a string field
  name becomes `find_by_column::<R>("f", v)`. A value of the wrong type no longer compiles.
- A `readonly` field that has a rule now enforces it: a `put` that breaks it was never possible
  to declare before, so no existing code changes.

## 6. Test plan

- ORM cases on SQLite and PostgreSQL: `fetch_locked` reads, a missing row is `None`, `lock_row` on
  a missing row is `Ok`, the scoped form hides a row and refuses a plain resource.
- PostgreSQL: two concurrent sales of the last unit, trusted and scoped; exactly one wins.
- Removal: replace the lock by a plain read; the PostgreSQL race test fails.
- ORM cases on SQLite and PostgreSQL: the scoped form with a relation-predicate policy, under a
  parent, up a parent chain, and on a soft-deleted row.
- PostgreSQL: a scoped `fetch_locked` that waits for a writer that soft-deletes the row reads
  `None`; two opposite lock orders end one transaction with a `503`, and one `lock_rows` call does
  not deadlock; a `REPEATABLE READ` lock on a changed row is a `503`.
- SQLite: a deferred transaction refuses `fetch_locked` (both forms) and `lock_row`, and names
  the call.
- `find_by`: typed lookups on `String`, `i64`, `Uuid` and `Option<String>` columns; the run-time
  form with unparsable text; a UI test that an integer for a text column does not compile. (A
  `Uuid` for a text column compiles: the `uuid` crate has `From<Uuid> for String`, and the
  lookup compares the hyphenated text, which is what a text column of uuids holds.)
- `readonly_rules.rs`: `update_all`, a transaction, a hook, an action changeset and
  `Changeset::unchanged()`; the type default on create; a stored row that breaks a new rule.
- MCP: `serverInfo.version` follows `Mcp::version`.
- `readonly_rules.rs`; UI tests (`readonly_required`, `readonly_private_one_of`, the `validate`
  argument, `pass/readonly_rules`). Removal: restore the old `readonly` rule; the pass test fails.

## 7. Implementation deviations

- The POS code's `404` match after `lock_row` was dead code: `lock_row` never gave `404` for a
  missing row (section 1.1). The docs now say it is `Ok`, and `case_fetch_locked_reads_and_hides`
  pins it on SQLite and PostgreSQL.
- `readonly` fields take all value rules, including `min` and `max`, not only the text rules.
  The old UI test `readonly_datetime_min` is gone. `readonly_required` replaces it.
- `transactions.md` gets a "Lock before you decide" section with a compiled example. Its stale
  "Current limits" section (it said that `tx.query` and `tx.as_actor` do not exist) is now
  "Queries and actors in a transaction".
- The review pass replaced `find_by(impl AsRef<str>, impl ToString)` by the typed form and
  `find_by_column` (3.2), mapped a PostgreSQL deadlock and serialization failure to `503` (2.2a),
  gave `lock_row` its own deferred-mode message, added the lock-wait warning, and did item d
  (3.4).
