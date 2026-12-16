# ADR 0024 — A blocked delete is a 409, and SQLite gets its keys through migrations

- Status: **proposed** (2026-12-10).
- Source: the third POS dogfooding run (`scratch-pos3/COMPARISON.md`, section D:
  R3-B2, R3-B4, R3-5, R3-6; `NOTES.md` S2, S3, S6).
- Related: ADR 0021 (foreign keys), ADR 0008 (baseline), `docs/src/migrations.md`.

## 1. Decisions in one paragraph

1. A delete that other rows still block is a `409 Conflict`. Its public message names the blocker
   and counts it: `Product is still used by 3 order lines`. onrush counts in the same transaction,
   before the delete. The database stays the guard. A violation that the count missed is a generic
   `409` in delete context. A dangling key on insert or update stays a `400`.
2. `rush db diff` on SQLite gives a new nullable key column its key in `ADD COLUMN … REFERENCES`.
   Any other missing key on an existing table is a table rebuild in a file that runs outside the
   per-file transaction.
3. A migration file that starts with `-- rush:no-transaction` runs outside that transaction, for
   `migrate` and for `rollback`.
4. `rush db mark-applied` checks the tables and columns of the file. `--force` skips the check.
   `--catch-up` keeps its limit (see 5).

## 2. The blocked delete (R3-B2)

A required `belongs_to` is `ON DELETE NO ACTION`. When the parent declares no `has_many`, onrush
does not delete the children, so the database refuses the delete. Before 0.31 this was a `400` with
the text `the request violates a data-relationship constraint`. An app cannot show that to a user,
and a `400` says that the client did something wrong.

- **Which tables block.** A table blocks when it has a required `belongs_to` that points at the
  model and the model declares no `has_many` or `has_one` for it. A nullable key detaches. A
  declared relation cascades. Both are the rules of ADR 0021. The list comes from the compiled
  schema, so a non-resource Toasty model counts too.
- **The count.** One bounded `SELECT` for each blocking table (`LIMIT 1001`), rendered by the
  cascade code (`aggregate.rs`). It runs on the executor of the delete, so it sees the same rows.
  On PostgreSQL inside a transaction it runs under a savepoint, as the cascade reads do, so a
  failed read cannot abort the transaction. A model that nothing requires pays no statement.
- **Where.** `write::delete`, `write::purge` (single rows) and `execute_delete_all` (bulk, both
  with and without relations of its own). `delete_unless_last` has no pre-check: it meets the
  generic `409`. A soft `destroy` is an `UPDATE` and never blocks.
- **The fallback.** `fk_delete_conflict` turns the generic foreign-key `400` of a delete path into
  `409 these rows are still used by other records`. A row that appeared after the count reaches
  it. The raw driver text never reaches a client.
- **Edges.** The derived HTML destroy redirects to the record with an error flash. JSON and MCP
  get the `409` and the tool error from the error they already render. A typed action does not
  delete rows, so `run_many` has no such case.
- **Soft-deleted children count.** They hold the key. The message does not say so.
- **No count across a read rule.** The count reads every row, under no actor scope. When the
  blocking model has a read rule (`#[rush(actor)]`, a `#[policy]`, a gated parent: the
  `rush_data_layer_gates_reads` test of the edges), or is not a resource, the message names the
  model with no number (`Product is still used by notes`). Otherwise one tenant could learn how
  many rows of another tenant name a shared row. The refusal itself still says that at least one
  such row exists; that is the database's answer and cannot be hidden without the delete
  succeeding. The derive passes the test to the cascade code in `RegisteredMeta::gates_reads`.

## 3. SQLite keys through migrations (R3-5, R3-B4)

SQLite cannot add a constraint to a table. Two cases are open to a plan.

- **`ADD COLUMN`.** SQLite accepts `ADD COLUMN c <type> REFERENCES p (id) ON DELETE SET NULL` when
  the column is nullable and has no default. The plan uses it for a new nullable single-column key.
  The catalog probe (`pragma_foreign_key_list`) finds the key, so the boot check and the next diff
  call it up to date. The down file stays `DROP COLUMN`, which SQLite 3.35+ runs for a column with
  an inline key.
- **A rebuild.** For every other missing key, `TableChanges::rebuild` holds the steps of the SQLite
  documentation: create `<t>__rush_new` with every key (the `CREATE TABLE` that `sync_schema`
  writes), copy the rows, drop the old table, rename, create the indexes. The wrapper of the whole
  plan adds `PRAGMA foreign_keys = OFF; BEGIN; … PRAGMA foreign_key_check; COMMIT; PRAGMA
  foreign_keys = ON;`. The down file rebuilds the old table from its own `CREATE TABLE`
  (`sqlite_master`). A table with a live column that no model declares is not rebuilt (the copy
  would drop the column), and a review note says so. A table with a trigger is not rebuilt either:
  `DROP TABLE` drops the trigger, and the file runner splits a trigger body at its `;`. The rename
  runs under `PRAGMA legacy_alter_table = ON`, because SQLite checks every view after the drop and a
  view that reads the table would fail the rename. Indexes that no model declares are created again
  from `sqlite_master`, and an `AUTOINCREMENT` counter is copied, so the id of a deleted row is not
  used again. A `CHECK`, `DEFAULT` or `COLLATE` that only the old table has is lost: the new table
  is the one of the models. A catch-up never rebuilds.

## 4. The no-transaction marker

`run_file_txn` reads the first line. With `-- rush:no-transaction` it runs no `BEGIN` and no
`COMMIT`, and it records the ledger row after the last statement. It also:

- runs a `PRAGMA foreign_key_check` statement of the file as a query, and fails the file when it
  returns rows. A plain statement would drop them. This holds for every file that has the
  statement; the runner adds no check of its own;
- on failure, rolls back a transaction that the file left open and, on SQLite, sets
  `PRAGMA foreign_keys = ON` again. After success it sets it too. A pooled connection never keeps
  the keys off.

The failure mode is part of the contract: the statements outside the file's own transaction stay
done, and no version is recorded. The error and the chapter say what to do. The generated rebuild
keeps every risky step inside its own `BEGIN … COMMIT`, so a violation rolls back.

PostgreSQL honours the marker too (for `CREATE INDEX CONCURRENTLY`).

## 5. `mark-applied` (R3-6)

`mark_applied` reads the up file with a small SQL reader (`CREATE TABLE`, `ADD COLUMN`,
`DROP COLUMN`, `DROP TABLE`, `RENAME`), and requires each table and column that it leaves to exist.
The probe needs no model (`pragma_table_info`, `information_schema.columns`). It checks names
only. `mark_applied_unchecked` is the `--force` path.

`--catch-up` keeps its refusal. The catch-up plans the gap from the models. A migration file is
text, and onrush has no schema of it. To plan "the gap to this file" onrush would need a full
parser and a type mapping for column definitions, which it does not have. A catch-up to the
current models would also add what a later migration adds. The docs say so, and the error points to
`mark-applied` with the shape check.

## 6. Consequences

- `repo.destroy` of a blocked row is a `409`, not a `400`: a visible change (Breaking in the
  changelog).
- `mark-applied` refuses a database that does not match the file. `--force` restores the old
  behaviour.
- `TableChanges` has a new public field (`rebuild`): a struct literal must add `rebuild: None`
  (Breaking). `MigrationPlan::runs_outside_transaction` and the constant `NO_TRANSACTION_MARKER`
  are new.
