# ADR 0037 - `rush db copy`: move a database between backends

- Status: **accepted** (2026-12-11), as part of the fourth dogfood run fixes.
- Evidence: `scratch-pos4/COMPARISON.md` (R4-14), `NOTES.md` S6, and the hand script `pos/tools/sqlite_to_pg.py`.

## 1. Context

The fourth run moved the data of an app from SQLite to PostgreSQL with a Python script that wrote `INSERT` statements. It hit two traps. `rush_sequences` was not copied, so the order numbers restarted at 1 and met the unique key. `onrush_audit.id` is an identity column: the rows came in with explicit ids, the sequence stayed at 1, and the next audited write failed with `Key (id)=(1) already exists`. The script also had to know the uuid and boolean storage of each backend.

## 2. Decisions

### 2.1 One library function, one CLI command

`onrush_orm::copy::copy_database(&source, &target, CopyOptions)` does the work. `rush db copy --from <url> --to <url>` calls it through the app binary (`maybe_run_cli`), as `db diff` does: the models exist only there. The command reads no `DATABASE_URL`. A test or an app calls the function with two `Repo`s.

Rejected: a standalone CLI that reads the catalog and copies by column type. It would copy tables that no model declares, and it could not tell a uuid from a `BLOB` on SQLite or a decimal from `TEXT`. The models know.

### 2.2 What is copied

Every registered model table. This includes `onrush_audit` and `rush_sequences`, because a registered model brings them. `onrush_jobs` is copied when the source has it: it holds work that has not run. The target must have the table, or the user skips it. A job in state `running` stays as it is. The reaper of the target gives it back after the visibility timeout, and it runs again (at least once).

Not copied: `schema_migrations` (the ledger describes the database that holds it), `onrush_idempotency_keys` (24-hour keys; the outcome of a request in flight cannot move), sessions (a signed cookie, no table), and tables that no model declares. `--table <name>` adds one by name, typed from the catalog (integer, boolean, real, text, blob, uuid, numeric). It is read by its primary key when that key has one column, else by `OFFSET`. The report lists what the source had and the copy left out.

### 2.3 Kinds, not column types

Each column has a logical kind: bool, integer, float, text, bytes, uuid, decimal. The kind comes from the model (a uuid field is a `BLOB` on SQLite and a `uuid` on PostgreSQL; a `Decimal` is `TEXT` or `numeric`). A value is read in a form that the driver decodes on its backend (PostgreSQL gets `::bigint`, `::float8`, `::text` casts) and written with a cast that types the placeholder (`$1::uuid`, `$2::text::numeric`). A decimal is copied as text, so `19.90` stays `19.90`. A `NULL` is bound with its storage type, because Toasty cannot infer one.

### 2.4 One transaction on the target, a snapshot on the source

The source is read in one read transaction (`REPEATABLE READ READ ONLY` on PostgreSQL), so the tables agree with each other. The target gets all tables in one transaction. A failure, a broken foreign key or a count that differs rolls back and leaves the target as it was. Rejected: one transaction for each table. A failure part-way would leave a target with some tables, and the next run would refuse it as non-empty.

A table is read in windows of `batch_rows` (default 1000) by key (`WHERE key > last ORDER BY key LIMIT n`), never whole. A table with no single key column reads by `OFFSET` over all columns.

### 2.5 Order and foreign keys

Tables go in foreign-key order (a parent first), from the declared `belongs_to` keys. On a SQLite target the keys are off for the connection, and `PRAGMA foreign_key_check` runs before the commit, so a self-reference or a cycle works there. PostgreSQL checks a key at the end of each statement, and each window is one `INSERT` (up to 20 000 values). A self-reference or a cycle therefore goes in key order: a tree whose parents are older copies, and a row that references a row of a later window fails with a hint and rolls back. Rejected: a refusal of every self-referencing table up front (it blocks the common tree that copies), `SET session_replication_role = replica` (needs a superuser) and deferred constraints (onrush creates none).

### 2.6 Counters

After the data, on PostgreSQL, each integer column that has a sequence or identity (`pg_get_serial_sequence`) is set to its largest value with `setval(seq, max, true)`, or `setval(seq, 1, false)` for an empty table. SQLite numbers from the largest `rowid` by itself. `rush_sequences` needs no step: it is a table of counters, and the rows are copied.

### 2.7 A target that has rows

The default refuses and names the tables with their row counts. `--truncate` deletes the rows of the copied tables first, in the same transaction, in reverse foreign-key order. The report names each emptied table. `--truncate` with a source that has no rows is refused: that is the shape of a swapped `--from` and `--to`, and it would empty the full database. Rejected: merging into a target that has rows. Ids would clash, and the result would depend on which side wins.

### 2.8 Checks

Both repos run `check_schema`. Their registered models must give the same tables, columns and kinds. The two connections must reach two databases. The check asks the connections, not the URLs: on SQLite the file of `pragma_database_list` (after symbolic links), on PostgreSQL an advisory lock with a random key that the target takes and the source then cannot take (an advisory lock belongs to one database). No message prints a URL. After each table, the rows read, the source snapshot count and the target count must be equal.

## 3. Limits

- The copy does not stream between two live databases: stop the app that writes to the source. A row written after the snapshot is not copied.
- The target of a copy that fails after `setval` keeps the moved sequence (a sequence is not transactional). It is harmless: the next key is higher.
- A column type outside the kinds (a `timestamp`, a `json`) is refused with the column name. Resources use `i64` for dates.
