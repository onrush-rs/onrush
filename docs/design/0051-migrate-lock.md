# ADR 0051: The migration lock and the run-7 migration fixes

Status: accepted (0.35).

## Context

The seventh dogfood run showed that `migrations::migrate` takes no lock (R7-1). Two instances that boot together on a fresh PostgreSQL database failed on `CREATE TABLE schema_migrations` (`duplicate key … pg_type_typname_nsp_index`). Two replicas could also apply one pending file twice. The docs offered `migrate` in `build_app` as a deploy option. The run found four smaller faults in the same area: a NOT NULL owner column (R7-6), the `<value>` placeholder of the SQLite rebuild (R7-7), the `Internal(..)` text of a boot refusal (R7-10) and a repeated note of `db diff` (R7-19).

## Decisions

1. **One lock for every ledger writer.** `migrate`, `baseline`, `mark_applied`, `mark_applied_unchecked`, `mark_applied_catch_up` and `rollback` take the lock before they read the ledger, and keep it for the whole run. A second caller waits, then reads the ledger as the first one left it. It finds the files applied and returns with nothing to do. It does not fail.
   - PostgreSQL: a session advisory lock (`pg_advisory_lock`, a fixed key) on one dedicated connection. A dead process loses its session, so the lock cannot stay behind.
   - SQLite file: an exclusive `flock` (`std::fs::File::lock`) on `<database file>-rush-migrate.lock`. A lock on the whole run, not one `BEGIN IMMEDIATE`, because a `-- rush:no-transaction` file has no transaction, and each file opens its own. The name ends in `-…` so `*.db-*` ignores it, as it ignores `-wal` and `-shm`.
   - SQLite in memory: no lock. One process only.
   - The lock is released on every exit path. The command (lock, run, unlock) runs on a task of its own. The normal path and an error unlock with `release().await`. A panic reaches `Drop`, which unlocks on a spawned task, and the panic goes on in the caller. A caller that is cancelled (a timeout, or a future that is dropped) does not stop the run: the run goes on to its end (each file commits, or rolls back on an error), then frees the lock. If the run stopped in the middle of a file instead, the statement would go on after the lock was free, and its connection would go back to the pool with an open transaction that blocks the next run.
   - PostgreSQL needs a pool of two connections or more: the lock keeps one, the files run on another. A pool of one is refused up front, not left to the pool timeout.
   - The wait has no limit. A long migration holds the other replicas at boot. The docs say that `migrate` in `build_app` suits short migrations, and a release step suits long ones.
2. **A NOT NULL uuid column is added nullable.** `db diff` used to refuse it, and the hint offered `NOT NULL DEFAULT <nil uuid>`. A key to another table refuses the nil uuid, and the parent may be a table that the same plan creates (no row yet). Now the plan adds the column nullable, with its key (SQLite takes `REFERENCES` in `ADD COLUMN` for a nullable column), and the review lines give the three steps: write the owner, apply, run `db diff` again (it plans the `NOT NULL`). The catch-up of a baseline keeps its refusal, because it must match a file that says NOT NULL. Its advice names a row of the parent when the column has a key.
3. **A column that becomes NOT NULL takes the declared default.** The SQLite rebuild and the PostgreSQL plan write `UPDATE … SET col = <default> WHERE col IS NULL` before the copy or before `SET NOT NULL`, as `ADD COLUMN` and the catch-up already do. With no declared default the commented template stays. The down file needs no reverse for the backfill.
4. **`Error::refusal` and `Error::is_refusal`.** A refusal is an `Error::Internal` whose text is advice for the operator. The drift errors of the boot check use it. `Debug` prints the plain text, so `fn main() -> Result<()>` shows `Error: table … lacks column …`. A real internal error keeps `Internal(..)`. `cli_message` uses the same type. The status stays 500 and the text stays private.
5. **The other-dialect note of `db diff` prints only for a directory that lacks a migration of the same name.**

## Not done

- No lock timeout and no `try` form. A caller that must not wait can run `migrate` as a release step.
- PostgreSQL through a pooler in transaction mode (pgbouncer) does not keep a session lock. Use a direct connection for `migrate`.
