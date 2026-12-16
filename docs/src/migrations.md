# Migrations

The data layer of onrush follows the philosophy of Ash: **the models are the single source of truth**.
Migrations come *from* the models, so you never describe the schema twice.
There are two modes. Both start from the same `#[derive(Resource)]` declarations:

| Mode | Command | When |
|---|---|---|
| Dev sync | `repo.sync_schema()` | Development; deleting the `*.db` file is fine |
| Managed migrations | `rush db diff` → review → `rush db migrate` | Databases with data you care about |

You can adopt managed migrations at any point. See [Adopting migrations](#adopting-migrations).
The two modes never share one database: `sync_schema` refuses a database that migrations manage.

In both modes, `serve()` runs the [schema self-check](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#schema-sync-and-the-self-check) pre-flight at boot.
Drift fails with a named error, so the safety net holds in each mode.

## Rehearse SQLite migrations

From your app, run `rush db rehearse backup.db --to trial.db` with a
backup of a managed database. The command copies the backup to a temporary
directory, checks migration checksums, runs pending files, then checks
SQLite integrity and foreign keys. It only writes the new output file after
those checks pass. Omit `--to trial.db` to discard the trial. It does not need
`DATABASE_URL`. Use trusted migration files, since this runs their SQL.

Check app-specific results such as balances against the trial. For an older
`sync_schema` backup, first [adopt migrations](#adopting-migrations) on a
restored copy. Point the rehearsal at that copy.

## Dev mode: `sync_schema`

This is the default of the scaffold.
`repo.sync_schema()` creates tables for registered models and checks the result.
It creates missing tables one by one.
So if you add a second resource to a database that already has tables, it works on the next boot.

But it only **creates**. It does not alter an existing table.
After you change the model of an existing table (a new column, a new `#[unique]` index), delete the database file.
The next boot creates it again.
When the data becomes important, [adopt managed migrations](#adopting-migrations).

## Adopting migrations

Adopt migrations when a database holds data that you want to keep.
You can do it at any time. The app can have a dev database, test databases and a production database already.

The first migration is the **baseline**: a `CREATE TABLE` for every model.
A later `rush db diff` writes only the changes since then.

```sh
rush db baseline
```

The command does three things:

1. It writes `migrations/<ts>_baseline.sql` and its `.down.sql` file. The statements are the ones that `sync_schema` runs.
2. It looks at your database:
   - **No model table exists** (a new or test database): the baseline stays pending. `rush db migrate` applies it.
   - **The tables exist and match the models** (`sync_schema` made them): the command records the baseline in `schema_migrations` and does **not** run it. Your rows stay.
   - **The tables exist but a model gained a field since**: the command refuses and writes nothing. Run it again with `--catch-up`. It adds the missing columns and indexes in one transaction with the ledger row. Your rows stay.
3. It edits `prepare_schema` in `src/lib.rs`, so the app applies migrations from now on.

`prepare_schema` is the one place where the app picks its schema mode.
`build_app` calls it. So do the tests and `src/bin/seed.rs`.
After the baseline, it looks like this:

```rust
use onrush::prelude::*;
use onrush::orm::migrations;

pub async fn prepare_schema(repo: &Repo) -> onrush::Result<()> {
    migrations::migrate(repo, &migrations::migrations_dir_for(repo))
        .await
        .map(|_| ())
}
```

`migrations_dir_for` picks the directory of the database in use: see [One directory for each database dialect](#one-directory-for-each-database-dialect).

An app from before 0.30 has no `prepare_schema`.
For such an app, `rush db baseline` prints the same edit. Make it by hand in `build_app` and in `src/bin/seed.rs`.

### What each database does

| Database | What happens |
|---|---|
| New or in-memory (tests) | `migrate` runs the baseline, then every later file. The test database has the full schema. |
| Dev, made by `sync_schema` | `db baseline` records the baseline. `db migrate` later applies only new files. |
| Production, made by `sync_schema` | Commit the files. Run `rush db mark-applied <baseline version> --catch-up` against production. Then run `rush db migrate`. [The first deploy](#the-first-deploy) has the steps. |
| Production, new | `db migrate` on deploy. |

Run `rush db baseline` once. Commit the files.
A teammate whose dev database `sync_schema` made runs `rush db mark-applied <baseline version>`, or deletes the dev database.
Everyone else runs `rush db migrate`.

### The guards

Each guard turns a confusing database error into a message with the fix.

- `sync_schema` refuses a database where `schema_migrations` records a version. It names `rush db baseline`.
- `migrate` refuses a file that creates a table that exists already, when the ledger is empty. A `CREATE TABLE IF NOT EXISTS` (a table of an extension) does not count. It names the command of [the first deploy](#the-first-deploy): `rush db mark-applied <version> --catch-up`. Nothing is applied.
- `db diff` refuses when migrations are pending. A diff against a database that lacks them would repeat their changes.
- `db diff` refuses on a `sync_schema` database that has no migration yet. It would write ALTER statements with no `CREATE TABLE` behind them. Run `rush db baseline` first.
- `rush gen resource` and `rush gen auth` in a migrations app print the `rush db diff` step. Without it, the tests fail with `no such table`.

### Marking a version applied

```sh
rush db mark-applied 20261209113826_baseline
```

This records a version in `schema_migrations` without running it.
Use it when the database already matches the file.
The command refuses an unknown version and a version that is already recorded.

The command also checks the shape of the database first.
It reads the `CREATE TABLE` and `ALTER TABLE` statements of the file: `ADD COLUMN`, `ADD CONSTRAINT … FOREIGN KEY`, `DROP COLUMN`, `DROP CONSTRAINT`, `ALTER COLUMN … SET NOT NULL`, `ALTER COLUMN … DROP NOT NULL` and `RENAME`.
It applies `DROP TABLE` and the other statements in order.
Then it checks what is left:

- Every table and column must exist in the database.
- A column that the file creates, adds or alters must have the NULL-ability that the file gives it. A primary key column is not checked.
- Every foreign key that the file creates must exist, with the same columns and parent table, and with the same `ON DELETE` action. A key with no `ON DELETE` in the file means `NO ACTION`.

If something does not match, the command records nothing and names each mismatch:

```text
the database does not match `20261209113826_baseline`: table `orders` is missing;
column `products.price` is NOT NULL in the file but allows NULL in the database;
foreign key `items.order_id` has ON DELETE SET NULL in the database but ON DELETE NO ACTION in the file. …
```

The check does not look at types, indexes, defaults, `CHECK` constraints or rows.
Without this check, the ledger says that the file ran, but the database does not have its changes. For a NULL-ability change, the next boot then fails.
A file that is older than the database can fail the check: a later file can change a column that the old file creates (for example, make it `NOT NULL`).
If you know that the database is right, skip the check with `--force`:

```sh
rush db mark-applied 20261209113826_baseline --force
```

A database that `sync_schema` made with older models does not match the baseline.
For this database, add `--catch-up`. See [the first deploy](#the-first-deploy).

### The first deploy

Production often predates migrations.
`sync_schema` made its tables, with the models of that day.
You then developed for some time, and you have a baseline and later files.
Do these steps against production:

```sh
rush db mark-applied 20261209113826_baseline --catch-up   # the baseline file
rush db migrate                                           # every later file
```

The first command compares the database with the **baseline file**, not with the current models.
It adds each table, column and index that the file creates and the database lacks.
Then it records the baseline. This is one transaction. Your rows stay.
A column that is `NOT NULL` with no declared default gets a zero value, and the command prints a note for it.
The second command applies the later files, in order. They add what the models gained since the baseline.
The result is the same schema that a new database gets from `migrate`.

The command compiles the app, because it needs the models for the defaults of new columns. So it takes `--features`.
It refuses in these cases. Each message names the next step, and nothing changes:

- The ledger records a version already. Run `rush db migrate`.
- A column that exists has another NULL-ability in the database, or a foreign key differs. Make the database match by hand, then run the same command again.
- The file gives a new column a foreign key that cannot be added to an existing table. SQLite has no `ALTER` for it. Add the column and its key by hand, then run the same command again.
- The file has a `NOT NULL` uuid column that the database lacks, in a table that exists. onrush makes uuids when it inserts a row, so there is no value for the old rows. The message gives an `ALTER TABLE … DEFAULT <uuid>` statement. Run it with the uuid of the owner of the old rows, then run the same command again. When the column has a foreign key, the owner must be the id of a row that exists in the parent table: the key refuses the nil uuid.
- You named a later file. Use the oldest file, the baseline. The message names its command.

If a later file fails, because the database already has its changes, record that file with `rush db mark-applied <version>`.

If a catch-up fails (for example, a new `#[unique]` column gets the same backfill value in every row), the transaction rolls back.
`rush db baseline --catch-up` then also removes the files that it wrote, so you can run it again.

When the file is a baseline of the current models, `--catch-up` plans the gap from the models, as `baseline --catch-up` does.

### Tables of the extensions

The `jobs` feature keeps its queue in the table `onrush_jobs`.
The [idempotent writes](json-api.md) of the JSON and MCP edges keep their keys in `onrush_idempotency_keys`.
No model declares these tables, but they belong to the schema.
Every app has `onrush_idempotency_keys`, also an app that does not turn on idempotent writes: the table belongs to the web layer, which every app links.
The cost is one empty table.
`onrush_jobs` is there only when the `jobs` feature is on.

`rush db baseline` writes these tables into the baseline file, and `rush db diff` writes a migration for one that no file creates.
A migrated app then has them from its files, and a new database needs no boot call.
`rush db copy` finds the table on the target, so it needs no `--skip onrush_jobs`.
`repo.sync_schema()` creates them too, so a database that `sync_schema` made matches the baseline.

An app that adopted migrations with an older release has the tables in its database (or not), but not in its files.
Run `rush db diff add_extension_tables` once, and then `rush db migrate`.
The file uses `CREATE TABLE IF NOT EXISTS`, so it runs on a database that has the table too.
A baseline on a database that only lacks such a table does not need `--catch-up`: the statement is safe, and no row can be lost.

An app without migrations changes nothing.
Keep the boot calls `onrush::jobs::sync_schema` and `onrush::json::idempotency_sync_schema`: the jobs call also upgrades an older jobs table.
In a migrated app, the calls are harmless.

### Refusals

Every `rush db …` refusal prints one line, `error: <the reason and the next step>`.
The label `internal error` appears only for a bug of onrush: report it.

A refusal at boot reads the same way. When the database does not match the models (a missing table, column or index, a NULL-ability drift), the scaffolded `main` prints ``error: table `posts` lacks column `subtitle` — …``, the plain advice, and exits with code `1` (see [Boot refusals](deployment-configuration.md#boot-refusals)). It does not print `Internal(..)`. A real internal error keeps that label. In code, `Error::refusal(msg)` builds such an error and `Error::is_refusal()` tells it apart.

## Managed mode: diff → review → migrate

### 1. Derive a migration

```sh
rush db diff add_subtitle
```

This command compares every registered model with the live database catalog (the same probe that `check_schema` uses).
It writes `migrations/<UTC yyyymmddHHMMSS>_add_subtitle.sql`.
It also writes a paired `…_add_subtitle.down.sql` rollback payload (see [Rolling back](#rolling-back)).
The differ handles these cases:

- **Missing tables** become the exact `CREATE TABLE` (+ index) statements that the schema push of Toasty would have run.
- **Missing columns** become `ALTER TABLE … ADD COLUMN`.
  - A field with `#[rush(default = ..)]` gets that value as its `DEFAULT`, in the literals of the dialect (`1`/`TRUE`, `'draft'`, `'19.90'`/`19.90`). The statement fills the rows that exist with the declared value. A non-`Option` column also gets `NOT NULL`. See [Column defaults](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#column-defaults).
  - A non-`Option` field with no declared default gets `NOT NULL DEFAULT <type-appropriate constant>` (`''`, `0`, `0.0`, `FALSE`/`0`).
    The statement then succeeds on a table that has rows, and it fills them with that zero.
    A zero can hide rows: a `false` flag can filter a list. So `db diff` writes a `-- review: backfill:` line for each such column in the file, and prints it.
    `baseline --catch-up` and `mark-applied --catch-up` print the same lines, because they run the statements and write no review file.
  - An `Option<T>` field with no default is added as nullable.
  - A nullable `Option<Uuid>` is added as `BLOB` (SQLite) or `UUID` (PostgreSQL).
  - A non-`Option` `Uuid` field has no value for the rows that exist.
    onrush makes uuids when it inserts a row. The database has no default to fill the rows with, and the nil uuid is wrong when the column has a foreign key: the key refuses it.
    So `db diff` adds the column as **nullable** (with its key, when the model has one), and writes the steps that finish the job as `-- review:` lines:
    1. Write the owner into the rows that exist, in a migration of your own (`rush gen migration backfill_owner_id`). The file has a commented `-- UPDATE … SET "owner_id" = '<uuid of the owner>' WHERE "owner_id" IS NULL;` as a template. When the column has a key, the owner is a row of the parent table that exists. A new parent table has no row yet: create one first (the seed, or the console).
    2. Apply the files with `rush db migrate`.
    3. Run `rush db diff` again. It plans `SET NOT NULL` (PostgreSQL) or the table rebuild (SQLite), see [Nullability drift](#nullability-drift). The key is not planned again.
    Until step 3 is applied, the model says NOT NULL and the database says nullable. The boot check names this as nullability drift, and the app does not boot. So do the three steps on your development database first, and deploy the three files together. `migrate` applies them in order.
    The id of a row differs between databases. A backfill file that every database runs can select the owner, for example `SET "owner_id" = (SELECT "id" FROM "users" WHERE "email" = 'admin@example.com')`.
    A table with no rows needs no backfill: run steps 2 and 3 at once.
- **Missing indexes on existing tables** become `CREATE [UNIQUE] INDEX`.
  The differ finds a `#[unique]` index (or any secondary index) that the model gained after its table was created.
  It compares against the live catalog.
  A live index satisfies a declared index when it covers the same columns.
  A unique live index satisfies a declared non-unique index. The reverse is not true.
- **A column whose NULL-ability changed** becomes `ALTER COLUMN … SET/DROP NOT NULL` (PostgreSQL) or a table rebuild (SQLite). See [Nullability drift](#nullability-drift).
- **A key whose `ON DELETE` action changed** becomes a drop and an add of the constraint (PostgreSQL) or a table rebuild (SQLite). See [A key whose `ON DELETE` action changed](#a-key-whose-on-delete-action-changed).
- **Columns in the database that no model declares** become **commented-out** `-- ALTER TABLE … DROP COLUMN …` statements with `-- review:` notes.
  The differ never writes executable destructive SQL.

If nothing differs, it prints `schema is up to date` and writes no file.

### 2. Review the file

This is the purpose of the design: you read the generated SQL, as plain text, before it changes data.
Pay special attention to the `-- review:` blocks.
**The differ cannot detect renames.** A renamed column looks like "add `tagline`" and a commented "drop `subtitle`".
If it was a rename, delete both and write the `ALTER TABLE … RENAME COLUMN …` by hand.
If the column is really not in use, uncomment the drop on purpose.

### 3. Apply

A new resource adds a table, so it needs a migration too. After `rush gen resource` (or `gen auth` or `gen job`) in an app with migrations, run `rush db diff add_<name>`, review the file, then run `rush db migrate`. The generator prints these steps. If the table is missing, the boot error names these commands. `rush db diff` refuses while migrations are pending: run `rush db migrate` first, then `rush db diff` again.

```sh
rush db migrate
rush db status                     # list versions: applied / pending
```

`migrate` applies the pending `migrations/*.sql` files in lexicographic (= chronological) order.
It never applies `*.down.sql` files, because they are rollback payloads, not migrations.

For each file, it removes the `--` comments, splits the statements on `;`, and runs all statements and the version record **in one transaction**.
If a file fails, the transaction rolls back the whole file.
The error names the file and the statement, and the version is not recorded.
`migrate` skips versions that are already applied.
So you can run `migrate` many times, or on every deploy. When no version is pending, it does nothing, at very low cost.

### Applied files do not change

`migrate` records the SHA-256 checksum of each file that it applies. `mark-applied` and `baseline` record it too. The checksum reads `\r\n` as `\n`, so a checkout with other line endings gives the same value.

Before `migrate` applies anything, it compares each applied file with its recorded checksum. When a file changed, `migrate` refuses and applies nothing. The refusal is one `error:` line. It names each changed file. The same check runs when `build_app` calls `migrate` at boot, so the boot fails with the same advice. `rush db status` marks such a file with `(modified since it was applied)`.

An applied file is history. The database ran the old text. To change the schema again, write a new migration (`rush db diff`). To undo an edit that you did not mean, revert the file (for example with `git checkout`).

An edit can be on purpose. You can fix a comment. You can also run the changed statement by hand. Then record the new text:

```sh
rush db rehash 20260610120000_add_subtitle
```

`rehash` replaces the checksum of one applied version with the checksum of its file as it is now. It does not run the file. It refuses a version that the ledger does not record.

A ledger from 0.36 or older has no `checksum` column. The first `migrate` adds the column in place, inside the migration lock. It then records the checksum of each applied file **as the file is now**, and prints a note for each one. No user action is needed. An edit that you made before this run cannot be seen: no checksum of the old text exists. `status` is read-only. It does not change the ledger, and it never marks a row without a checksum as modified.

### Several instances at once

`migrate` takes a lock for its whole run, so several instances can call it at the same time. This is the case when every replica runs `migrate` in `build_app` at boot. The lock covers `migrate`, `baseline`, `mark-applied` and `rollback`: every command that writes the ledger.

- **PostgreSQL**: a session advisory lock on one connection. A process that dies loses its session, so the lock cannot stay behind. The lock keeps that connection for the whole run, and the run uses a second one. So the pool needs at least two connections: with `DATABASE_POOL_SIZE=1` the command refuses and says so. This holds for `rush db migrate` and for `<app> db migrate`: both read the variable. A pooler in transaction mode (PgBouncer) does not keep a session lock: point `DATABASE_URL` at the database for the migration.
- **SQLite file**: an exclusive lock on the file `<database file>-rush-migrate.lock`, next to the database. The operating system drops it when the process ends. Do not delete the file while a process runs. A scaffolded app ignores it already (`*.db-*`, as for `-wal` and `-shm`).
- **SQLite in memory**: no lock. Only one process can reach such a database.

A second instance waits until the first one ends. Then it reads the ledger, sees the files as applied, and returns with nothing to do. It does not fail. A file runs once, also a file that starts with `-- rush:no-transaction`.

A call that is cancelled (a timeout around it, or a future that is dropped) does not stop a run that has begun. The run goes on to its end on a task of its own, then frees the lock. A process that ends stops the run: the database rolls back the open transaction of the file, and the file stays pending.

The lock waits without a limit. A long migration holds every other instance at boot, and the platform may kill them on a health-check timeout. So keep `migrate` in `build_app` for short migrations. For a long one, run `rush db migrate` as a release step, before the new code starts (see [Production guidance](#production-guidance)).

### A file that runs outside the transaction

Some changes cannot run in a transaction.
SQLite ignores `PRAGMA foreign_keys = OFF` inside one, and a table rebuild needs it.
PostgreSQL refuses `CREATE INDEX CONCURRENTLY` inside one.
For such a file, make the **first line** exactly this:

```sql
-- rush:no-transaction
```

`migrate` then runs the statements one by one with no `BEGIN` and no `COMMIT` of its own.
It records the version after the last statement succeeds.
`rollback` does the same for a down file that has the marker.
The file can open its own transaction.
Write the marker on the first line. A marker on a later line is a comment, and the file keeps its transaction.

A file like this is **not atomic**.
If a statement fails, the runner stops, and it does these steps:

1. It rolls back a transaction that the file left open.
2. On SQLite, it runs `PRAGMA foreign_keys = ON` again.
3. It reports the file and the statement, and records no version.

The statements that ran before the open transaction (or outside any) stay done.
After a failure, do this:

1. Read the error, and look at the database. The error says which statement failed.
2. Fix the cause (the data, or the file).
3. If the earlier statements changed the database, make the file safe to run again, or undo them by hand.
   Then run `rush db migrate` again.
4. If the whole change is in already, record it with `rush db mark-applied <version>`.

Keep the part that can fail inside the transaction of the file, as the generated rebuild does.
A `PRAGMA foreign_key_check;` statement fails the file when SQLite reports a row that breaks a key.
This works in any file. In a file with the marker, the file rolls back its own transaction first.

## Rolling back

Every generated migration has an undo from the start.
`db diff` writes a paired `<version>.down.sql` next to the up file.
It contains the reverse of what the up file does:

- `DROP TABLE` for `CREATE TABLE`. One drop also covers the indexes of the table.
- `ALTER TABLE … DROP COLUMN` for `ADD COLUMN`, in reverse order. SQLite has supported `DROP COLUMN` since 3.35, and the bundled driver is much newer.
- `DROP INDEX` for `CREATE [UNIQUE] INDEX`.
- The opposite `ALTER COLUMN … SET/DROP NOT NULL` for a nullability change.
  The `SET NOT NULL` has a `-- review:` note, because it fails if rows gained NULLs in the meantime.

`gen migration` writes a down stub next to the up stub.
`migrate` does **not** apply down files.
They do not appear in `status` as entries of their own, because they are the rollback payload of their version.

```sh
rush db rollback                   # undo the newest applied version
rush db rollback 3                 # undo the newest three, newest first
```

`rollback [n]` reads the `schema_migrations` ledger from the newest entry.
For each of the `n` newest applied versions, it applies `<version>.down.sql`.
It uses the same comment stripping, statement splitting and one-transaction-for-each-file rules as `migrate`.

Then it removes the ledger row of the version.
The version stays on disk, so `db migrate` applies it again.
Rollback rewinds. It does not delete history.
If fewer than `n` versions are applied, it rolls back all applied versions.

**The refuse-up-front policy.** Before anything runs, the command validates the *whole batch*.
Every targeted version must have a down file.
No down file may have an `-- irreversible:` marker line.
Any violation stops the rollback with an error that names the version.
Nothing is rolled back, not even the versions that have correct payloads.
A batch never rolls back half-way because of a missing payload.

An SQL failure in the middle of a batch still stops the run, and the error names the file and the statement.
The transaction of the failing version rolls back, and its ledger row stays.
Versions that the run already undid stay undone.

**Irreversibility is declared, not guessed.** Sometimes the differ makes a change that it cannot reverse cleanly.
Then the down file gets a commented `-- irreversible:` note, not a guess.
That marker makes `rollback` refuse the version until a person resolves it.

The down stub of `gen migration` starts with the marker for the same reason.
An empty down file that "succeeds" and undoes nothing would be worse than a loud stop.
Write the reverse SQL and delete the marker line. Or keep the marker on purpose, as a permanent "this cannot be undone".

`db status` flags versions that have no payload (`(no down file)` after the version).
You can see your rollback coverage at a glance.

**A rollback is not a time machine.** Down files reverse the *shape* of the schema, not the data.

A rollback of an `ADD COLUMN` drops the column **and every value that was written to it**.
A rollback of a `CREATE TABLE` drops the table and all its rows.
In production, prefer to roll *forward*: write a new migration that fixes the problem.
Use `db rollback` only in the short window between a deploy and its immediate revert.
Take a backup first.
Remember to copy by hand each hand-edit of a generated up file to its down file.

## The `schema_migrations` ledger

`migrate` creates the `schema_migrations(version TEXT PRIMARY KEY, applied_at TEXT NOT NULL, checksum TEXT)` table on demand.
It records the applied versions in it.
The *version* is the file stem (`20260610120000_add_subtitle`).
`applied_at` is an RFC 3339 UTC timestamp.
`checksum` is the SHA-256 of the file as it was applied (see [Applied files do not change](#applied-files-do-not-change)).
A ledger from 0.36 has no `checksum` column: `migrate` adds it.

`status` lists every file with its applied flag.
It marks an applied file that changed since it was applied.
It also lists each recorded version whose file is gone.
It flags versions that have no `.down.sql` payload.
`rollback` removes rows when it undoes versions.
`rehash` replaces one checksum.
Nothing else reads the table.
If you delete it, every migration looks pending again.

## The CLI

| Command | Needs | What it does |
|---|---|---|
| `rush db diff [name]` | the app's models | Calls `cargo run --quiet -- db diff [name]` (see the hook below), because the models exist only in the app binary. Writes the up file and its `.down.sql`. Takes `--features` |
| `rush db baseline [name] [--catch-up]` | the app's models | Adopts migrations: writes the baseline, records it when the tables exist, and switches `prepare_schema`. Takes `--features` |
| `rush db mark-applied <version> [--force]` | only `DATABASE_URL` | Records a version as applied without running it. It first checks that the tables, columns, NULL-ability and foreign keys of the file exist in the database. `--force` skips the check |
| `rush db migrate` | only `DATABASE_URL` | Applies pending files, standalone. It does not compile your app. It refuses when an applied file changed |
| `rush db rehash <version>` | only `DATABASE_URL` | Records the checksum of an applied file as it is now (after a deliberate edit) |
| `rush db rollback [n]` | only `DATABASE_URL` | Undoes the newest `n` applied versions with their `.down.sql` files. It is standalone, like `migrate` |
| `rush db status` | only `DATABASE_URL` | Lists the versions, and whether each is applied (and has a down file) |
| `rush db copy --from <url> --to <url>` | the app's models | Copies every table into another database, SQLite or PostgreSQL. Takes `--features`. See [Moving a database to another backend](#moving-a-database-to-another-backend) |
| `rush gen migration <name>` | — | Creates an empty timestamped file for hand-written SQL, and its `.down.sql` stub |

`migrate`, `rollback` and `status` use the same default for `DATABASE_URL` as the framework (`sqlite:rush.db`).
They read `DATABASE_POOL_SIZE` and `DATABASE_POOL_TIMEOUT` too, so `DATABASE_POOL_SIZE=1 rush db migrate` on PostgreSQL is refused (see [Several instances at once](#several-instances-at-once)).
`mark-applied` (without `--catch-up`) reads them too.
These commands connect without the models, so `connect_repo` does not apply to them.
`diff`, `baseline` and `mark-applied --catch-up` need the models, so they run through the app binary and its `connect_repo`.
`copy` runs through the app binary too, but it connects to its two URLs on its own: it reads neither `connect_repo` nor the pool variables.
They resolve a relative SQLite path against the app root.
They run the same `onrush::orm::migrations` library functions that the in-app hook uses.

`db diff` and `db baseline` compile the app. Pass the cargo features that your database needs, as for `cargo run`:

```sh
rush db diff add_subtitle --features postgres
```

## The `main.rs` hook

Before anything builds or serves, the scaffold makes the app binary its own migration tool:

```rust
# use onrush::prelude::*;
# async fn connect_repo(url: &str) -> onrush::Result<Repo> { unimplemented!() }
# async fn run() -> onrush::Result<()> {
if let Some(code) = onrush::orm::migrations::maybe_run_cli_with(|url| async move {
    connect_repo(&url).await
})
.await?
{
    std::process::exit(code);
}
let config = Config::from_env()?;
# Ok(())
# }
```

`connect_repo` is the function of `src/lib.rs` that `build_app`, the seed and the console use too.
The hook runs **before** `Config::from_env()`.
For a `db` command, the hook reads only `DATABASE_URL` and `RUSH_ENV` (`Config::database_url_from_env()`), and `connect_repo` reads the pool variables.
It needs no `SECRET_KEY_BASE`, so `RUSH_ENV=production ./my_app db migrate` works in a release step that has no cookie secret.
Serving keeps the secret check.

When the process arguments start with `db`, `maybe_run_cli_with` does these steps:

1. It connects a repo through `connect_repo`. So the command sees the same models, pool limits (`DATABASE_POOL_SIZE`, `DATABASE_POOL_TIMEOUT`), claims and repo choices as the server. It runs **without** `sync_schema`.
2. It runs `baseline`, `mark-applied`, `diff`, `migrate`, `rollback` or `status` against the migrations directory of the database in use (`./migrations`, `./migrations/<dialect>` or `RUSH_MIGRATIONS_DIR`: see [One directory for each database dialect](#one-directory-for-each-database-dialect)).
3. It returns an exit code.

Otherwise it returns `None`, and the app serves as usual.
`rush db diff` requires this hook. If the hook is missing, it refuses and shows the wiring recipe.
A refusal, a bad variable (`DATABASE_POOL_SIZE=many`) and a failed connect print one line, `error: <advice>`, and the exit code is `1`. They never print `Internal(..)`.

To make managed migrations the boot path of the app, change `prepare_schema` (`rush db baseline` does it for you):

```rust
# use onrush::prelude::*;
# use onrush::orm::migrations;
# async fn prepare_schema(repo: &Repo) -> onrush::Result<()> {
// before (dev mode):
repo.sync_schema().await?;
// after (managed mode):
migrations::migrate(repo, &migrations::migrations_dir_for(repo)).await?;
# Ok(())
# }
```

You can also call everything as a library, for custom tooling: `migrations::diff`, `baseline`, `mark_applied`, `write_migration`, `migrate`, `rollback`, `status`.

## One directory for each database dialect

The statements are SQL for one database.
SQLite and PostgreSQL differ (`BLOB` or `UUID`, `TEXT` or `NUMERIC`), so a file for one does not run on the other.
Every file that `db diff` or `db baseline` writes has a header line, `-- dialect: sqlite` or `-- dialect: postgres`.
`migrate` refuses a file for another dialect before it runs anything.
`rush gen migration` writes the header too: the dialect of `DATABASE_URL`. It also writes the file to the directory that `migrate` reads for that database (`migrations/postgres` when it exists).
A file with no header (written by hand, or by an older onrush) is applied on any database. For `baseline`, it is neutral: it says nothing about its dialect.

Choose one of these setups:

- **The same database in dev, test and production.** Run PostgreSQL in dev too, or use SQLite everywhere. This is the simple setup. One `migrations/` directory is enough.
- **SQLite in dev, PostgreSQL in production.** Keep the files of each dialect in its own directory. The rule is the same for the app, its `db` hook and `rush db`. The first match wins:

  1. `RUSH_MIGRATIONS_DIR`, when it is set.
  2. `migrations/<dialect>` (`migrations/sqlite` or `migrations/postgres`), when that directory exists.
  3. `migrations`.

  The database in use (`DATABASE_URL`) decides the dialect. So the app needs no setting for each environment. Add the second dialect with `baseline`, with `DATABASE_URL` on the new database:

  ```sh
  DATABASE_URL=postgres://… rush db baseline --features postgres
  DATABASE_URL=postgres://… rush db migrate
  ```

  When the files in `migrations/` that have a header all name another dialect, `baseline` writes `migrations/postgres/` and leaves the old files where they are. A file with no header does not count.
  When no file has a header, `baseline` cannot tell, and it refuses. Add `-- dialect: sqlite` to the first lines of each file, or create `migrations/postgres` first. From then on, SQLite uses `migrations/` and PostgreSQL uses `migrations/postgres/`. There is no `--dialect` flag: the baseline is SQL for the database that the command reads, so it needs a connection to that database.
  The second `baseline` finds `prepare_schema` already on migrations, and says so. It rewrites an old `prepare_schema` line (`migrations_dir()`) to `migrations_dir_for(repo)`, and changes nothing else in `src/lib.rs`.
  A relative path is relative to the app root for `rush db`, and to the working directory for the app. Copy the directory into your container image.
  After each model change, run `db diff` once for each dialect. Each run reads one live database, so you need `DATABASE_URL` on each database in turn.
  When the other dialect has a directory that lacks a file of the same name, `db diff` prints a note that names it, so you do not forget the second run. The note does not print when that directory has the file (a run against that database made it).
  The directories can drift, so test on PostgreSQL in CI. A data fix that uses `strftime` or another SQLite function does not run on PostgreSQL: write each file for its dialect.

### A data migration

A data migration is a hand-written file (`rush gen migration <name>`) that changes rows: a backfill, a first row, a fix.
It runs in every database that applies the files, also in each test database.
A test that expects an empty table then sees the rows of the file. Change the test, or put the rows in `src/bin/seed.rs`.

`rush gen migration` writes a `-- dialect:` header for the database in `DATABASE_URL`, so the file runs on that dialect only.
A file for the other dialect needs a twin in the other directory. The usual differences are the functions:

| Need | SQLite | PostgreSQL |
|---|---|---|
| A new uuid | `randomblob(16)` | `gen_random_uuid()` |
| The current time | `strftime('%s', 'now')` | `extract(epoch from now())::bigint` |
| A boolean | `1` and `0` | `true` and `false` |

Write the file for each dialect and test both. A file with no header runs on every database. Use it only for SQL that both dialects accept, such as `UPDATE products SET name = trim(name)`.

onrush does not translate the SQL of a SQLite database to PostgreSQL, but it copies the data: `rush db copy` moves every table to the other backend (see [Moving a database to another backend](#moving-a-database-to-another-backend)).

## Production guidance

- Run `db migrate` on deploy, **before** the new code serves traffic.
  Use a release step, an init container, or the `migrate(...)` call in `build_app` (see above).
  It is transactional, and it does nothing when the schema is current.
  The `migrate(...)` call is safe with several replicas, because of the lock (see [Several instances at once](#several-instances-at-once)).
  For a long migration, still use a release step: the other replicas wait for the lock while it runs.
- The boot pre-flight (`serve()` → `check_schema()`) is the safety net.
  A deploy that skipped its migration fails at boot, and the error names the missing table or column.
  Without it, the first request would panic.
- Commit the generated files and review them like any other source code.
  This includes the `.down.sql` files, because they are the only rollback path that you have.
- `db rollback` **loses data**. A rolled-back `ADD COLUMN` drops every value that was written to that column.
  A rolled-back `CREATE TABLE` drops every row.
  Prefer to roll forward with a fixing migration. If you must roll back, make a backup first.

## What the differ cannot detect

The differ cannot detect these changes:

- **Renames** (column or table). They appear as an add and a commented drop.
- **Type changes.** A column whose Rust type changed is not flagged, because its name still matches.

The differ *does* detect index drift.
`db diff` plans a `#[unique]` or secondary index that you add to an existing table as `CREATE [UNIQUE] INDEX`.
If you skip the migration, the boot self-check fails.
The error names the index and the `rush db diff` / `rush db migrate` fix.
Without this check, a missing unique index would let duplicate rows insert without an error.

For the two cases that the differ cannot detect, write the SQL by hand.
Edit a generated file before you apply it, or create an empty file with `rush gen migration <name>`.
Hand-written files use the same `migrate`, `status` and ledger machinery.

## Foreign keys on an existing database

From 0.30, `sync_schema` and `rush db baseline` write a `FOREIGN KEY` for each `#[belongs_to]` in the `CREATE TABLE` of the child.
The relationships chapter has [the rules](relationships.md#the-database-keeps-the-keys): `ON DELETE NO ACTION` for a required key, `ON DELETE SET NULL` for a nullable one.
A table that an older onrush created has no keys, and `sync_schema` never alters a table.
So the boot logs one warning for each missing key, and goes on:
`the database has no FOREIGN KEY for this belongs_to, so it cannot refuse an orphan row`.
`check_schema` does the same. A missing key never fails the boot.

`rush db diff add_foreign_keys` plans the keys. The plan also covers a `belongs_to` that you add to an old table.

1. **Find the orphans.** A key cannot exist while a child names a missing parent. The plan has this query as a `-- review:` note:

   ```sql
   SELECT c.* FROM "comments" c
   LEFT JOIN "posts" p ON c."post_id" = p."id"
   WHERE c."post_id" IS NOT NULL AND p."id" IS NULL;
   ```

   Delete those rows, or set a nullable key to `NULL`, or insert the missing parent.
2. **PostgreSQL.** The plan has `ALTER TABLE … ADD CONSTRAINT … NOT VALID` and then `ALTER TABLE … VALIDATE CONSTRAINT …`.
   The first statement takes a short lock and guards new writes. The second checks the old rows.
   If an orphan remains, `VALIDATE` fails and the whole file rolls back. The down file has a `DROP CONSTRAINT` for each key.
3. **SQLite** cannot add a constraint to a table. The plan depends on the column:
   - **A new nullable key column.** The plan has `ALTER TABLE "comments" ADD COLUMN "post_id" BLOB REFERENCES "posts" ("id") ON DELETE SET NULL`.
     SQLite accepts this form, so the key exists with no rebuild. The next `db diff` and the boot check find it up to date.
     The down file drops the column. This form needs a nullable column with no default.
   - **An existing column, or a required one.** The plan **rebuilds the table**, as the SQLite documentation says.
     The file starts with `-- rush:no-transaction` (see [A file that runs outside the transaction](#a-file-that-runs-outside-the-transaction)) and has these steps:
     1. `PRAGMA foreign_keys = OFF;`
     2. `BEGIN;`
     3. For each table: create `<table>__rush_new` with every key of the model, copy the rows, drop the old table, rename the new table, and create the indexes again.
     4. `PRAGMA foreign_key_check;`. A row that breaks a key fails the file, and the runner rolls back the open transaction.
     5. `COMMIT;`
     6. `PRAGMA foreign_keys = ON;`

     The down file rebuilds each table back to its old `CREATE TABLE` and its old indexes (the plan reads them from the database), so a rollback leaves the table as it was.
     The runner switches the keys on again after the file, also when the file fails.
   - **A table with a column that no model declares.** The copy would drop that column, so the plan does not rebuild the table.
     It adds a `-- review:` note. Drop the column or declare it, then run `rush db diff` again.
   - **A table with a trigger.** `DROP TABLE` drops the triggers of the table, so the plan does not rebuild it.
     It adds a `-- review:` note. Drop the triggers, run `rush db diff` again, and create the triggers again after `migrate`.

   The rebuild keeps a view that reads the table (the rename runs with `PRAGMA legacy_alter_table = ON`), an index that no model declares, and the `AUTOINCREMENT` counter of an integer key.
   The new table comes from the models. A `CHECK`, a `DEFAULT` or a `COLLATE` that only the old table has is not kept. The down file has the old `CREATE TABLE`: compare it with the new one before you apply the file.

   A rebuild copies the rows of each table once. Plan a quiet moment for a big table: SQLite holds its write lock for the whole file.
   Or delete the development database. The next `sync_schema` creates every table with its keys.
   A rebuild file that fails part-way is not rolled back as a whole: see the failure steps in the section linked above.
   A catch-up (`baseline --catch-up`, `mark-applied --catch-up`) never rebuilds a table: it runs the additive statements only.

### A key whose `ON DELETE` action changed

A key has `ON DELETE NO ACTION` when its column is required, and `ON DELETE SET NULL` when its column is nullable.
When you change a field from `Option<Uuid>` to `Uuid` (or back), the key must change too.
`rush db diff` compares the action of each key with the database, and plans the change:

- **PostgreSQL.** The plan drops the constraint, adds it again with the new action (`NOT VALID`), and validates it. The down file drops the new constraint and adds the old one.
- **SQLite** cannot change a key. The plan rebuilds the table, as above.

The plan has a `-- review:` note: `the FOREIGN KEY of `items.order_id` has ON DELETE SET NULL in the database but ON DELETE NO ACTION in the model`.
A key with the right action, but with another name, counts as up to date.

A new table in a plan comes with its keys, parents first.
On PostgreSQL, a cycle (two tables that point at each other) closes with an `ALTER TABLE … ADD CONSTRAINT` in the group of the later table.
`Repo::builder().foreign_keys(false)` writes and checks no key.

## Nullability drift

Suppose you relax a field from `T` to `Option<T>` (or tighten it back) after the table exists.
This is a **boot error**: `sync_schema` and `check_schema` fail, and the error names every drifted column.
Example: `posts.subtitle is NOT NULL in the database but Option<_> in the model`.

A NULL in a required field fails every read of that row.
A NULL written to a NOT NULL column fails every request.
So it is better to stop the mismatch at boot.

If you cannot fix the database yet, build the repo with `Repo::builder().strict_nullability(false)`.
The drift is then only a warning in the log, with structured `table` and `column` fields.
The warning appears once for each column on each boot.
`rush db diff` plans the fix:

- **PostgreSQL**: an executable `ALTER TABLE … ALTER COLUMN … DROP NOT NULL`, or `SET NOT NULL` with a `-- review:` note.
  `SET NOT NULL` fails while any row still holds NULL, so fill the values first (a field with a declared default gets the `UPDATE` that does it).
  The paired down file reverses each change.
  The down of a `DROP NOT NULL` is a `SET NOT NULL`. It fails if rows gained NULLs after the up file ran, so it has its own `-- review:` note.
- **SQLite** cannot alter the constraint of a column, so the plan **rebuilds the table**, with the steps of [Foreign keys on an existing database](#foreign-keys-on-an-existing-database).
  The new table comes from the models, so it has the new NULL-ability. The file starts with `-- rush:no-transaction`.
  The rebuild of a column that becomes NOT NULL starts with a commented recipe:

  ```sql
  -- review: `posts.subtitle` becomes NOT NULL. The copy below fails while a row holds NULL there. Backfill first: uncomment this and replace <value>.
  -- UPDATE "posts" SET "subtitle" = <value> WHERE "subtitle" IS NULL;
  ```

  Fill the value and uncomment the line, or run the `UPDATE` before you run `migrate`.
  When the model declares `#[rush(default = ..)]` for the field, the plan has no placeholder. The `UPDATE` is a real statement, with the declared default, and it runs before the copy: the rows that hold NULL get the default, as `ADD COLUMN` gives it to the rows that exist. The PostgreSQL plan does the same before `SET NOT NULL`. If a row still holds NULL, the copy fails, the runner rolls back the open transaction, and the table stays as it was.
  A column that becomes nullable needs no backfill. The rows are copied as they are.
  The down file rebuilds the table back to its old `CREATE TABLE`.
  The same exceptions apply as for a key: a table with a column that no model declares, or with a trigger, is not rebuilt, and the plan has a `-- review:` note.

`rush db diff` prints a one-line summary for each table. A nullability change reads, for example, `posts: 1 nullability change (+ review notes)` on PostgreSQL, and `posts: table rebuild (keys, NULL-ability) (+ review notes)` on SQLite.

## Moving a database to another backend

`rush db copy` copies every table of one database into another.
It works from SQLite to PostgreSQL, from PostgreSQL to SQLite, and between two databases of one kind.
Use it to move a development database to PostgreSQL, or to bring production data to a laptop.

```sh
rush db migrate                       # on the target: the schema must exist first
rush db copy --from sqlite:app.db --to postgres://app:secret@localhost/app --features postgres
```

The command runs through the app binary (it needs the models), so it takes `--features` and needs the `maybe_run_cli` hook.
It reads no `DATABASE_URL`.
The two URLs are the arguments.

**Prepare both databases.**
The target needs its schema: run `rush db migrate`, or `sync_schema` in a dev database.
Both databases must match the models of the app.
The copy runs `check_schema` on both, and it refuses a table or column that is missing or has another type.
Stop the app first.
The copy reads one snapshot of the source, but a row that the app writes after the snapshot is not in the copy.
On a SQLite source in WAL mode (the onrush default), the snapshot does not block the writes of the app, but the WAL file grows until the copy ends.
On a PostgreSQL source, the snapshot is a `REPEATABLE READ` read-only transaction.

**What it copies.**

| Table | Copied | Why |
|---|---|---|
| Every model table | yes | Rows are copied exactly: ids, uuids, `Decimal` text (`19.90` stays `19.90`), `datetime` seconds, `NULL`s, soft-deleted rows |
| `onrush_audit` | yes | A registered model of an audited resource. The trail moves with the data |
| `rush_sequences` | yes | A registered model of a `#[rush(sequence)]` column. The next number goes on where the source stopped |
| `onrush_jobs` | yes, if the source has it | The target must have it too. The migration files of the app create it (`rush db migrate`). Or leave it out with `--skip onrush_jobs`. A job that was `running` stays `running`. The reaper of the target gives it back after the visibility timeout, and the job runs again (at least once, as after a crash) |
| `onrush_idempotency_keys` | no | The keys expire after 24 hours, and a request in flight cannot move. Add it with `--table onrush_idempotency_keys` |
| `schema_migrations` | no | The ledger belongs to its database. Migrate the target to the same version |
| Sessions | no | A session is a signed cookie. No table holds it |
| Any other table | no | Name it with `--table <name>`. Both databases need it, with the same columns |

The report lists every table of the source that the copy left out.

**How it works.**
The target must be empty.
A target that has rows is refused, and the message names the tables.
`--truncate` deletes the rows of the copied tables first, in the same transaction, and the report names each table that it emptied.
`--truncate` with an empty source is refused: it usually means that `--from` and `--to` are swapped.
The copy also refuses two URLs that reach one database (`sqlite:app.db` and `sqlite:./app.db`, or `localhost` and `127.0.0.1`).
It asks the two connections, not the URLs.
No message prints a URL, because a URL can hold a password.
The copy reads each table in windows of `--batch` rows (default 1000), ordered by key, so no table is loaded whole.
It writes all tables in one transaction on the target, in foreign-key order: a parent first.
A failure, a foreign key that breaks, or a row count that differs leaves the target as it was.
On a SQLite target the foreign keys are off during the copy, and `PRAGMA foreign_key_check` runs before the commit.
On a PostgreSQL target, a table that references itself (or a cycle of tables) goes in key order.
PostgreSQL checks a key at the end of each `INSERT`, and each window is one `INSERT`.
A tree whose parents are older than their children copies.
A row that references a row of a later window breaks the key, and the copy rolls back with a hint: use a larger `--batch`, or copy into SQLite.

**The counters.**
On a PostgreSQL target, the copy moves every sequence and identity of an integer column to the largest copied value.
Without this step, the next audited write fails with `Key (id)=(1) already exists`, because the rows came in with explicit ids.
The report prints each counter that moved.
SQLite needs no step: it numbers from the largest `rowid`.

**The check.**
For each table, the rows read, the rows counted in the source snapshot and the rows counted in the target must be equal.
The command prints one line for each table, and a final line:

```text
copied shops: 12 rows
copied orders: 340 rows
copied onrush_audit: 352 rows
counter onrush_audit.id now at 352
not copied: schema_migrations
done: 3 tables, 704 rows
```

An app or a test calls the function behind the command:

```rust,no_run
// no_run: it needs a PostgreSQL server and a SQLite file.
# async fn demo() -> onrush::Result<()> {
use onrush::orm::copy::{CopyOptions, copy_database};
use onrush::prelude::*;

let source = Repo::builder().register_all().connect("sqlite:app.db").await?;
let target = Repo::builder()
    .register_all()
    .connect("postgres://app@localhost/app")
    .await?;
let report = copy_database(&source, &target, CopyOptions::new().truncate(true)).await?;
println!("{report}");
# Ok(())
# }
```

## Moving an existing SQLite app to uuid

SQLite supports both `i64` and UUID keys. New apps default to UUIDv7.
If you want to change an existing app from integer keys to UUIDs, plan two steps.

1. You change the models.
2. The offline migrator `onrush::orm::migrate_ids::to_uuid` copies the database into a new file. It replaces every id with a new uuid (v7, in the old id order, so `ORDER BY id` keeps its meaning).

The migrator opens the old file read-only and never writes to it.
The new file appears only after the migrator verifies the copy.
To roll back, swap the files.

**What users see.** Everyone logs in once more.
Sessions and MCP OAuth codes and tokens carry an integer user id, and a session that names the wrong kind of id is anonymous.
API tokens, passkeys and TOTP keys keep working, because the migrator rewrites the `user_id`s in their rows.
Password-reset and confirmation links that you already sent also carry an integer id.
They keep working only where the app verifies them with `tokens::verify_any_or_legacy`.
You can answer old URLs with a `301` (step 6).

### The steps

1. **Back up the database.** Rehearse the conversion on a copy before switching the app to the new file.
2. **Change the models.**
   - Keys and foreign keys become `Uuid`.
   - `#[rush(actor)]` owner columns follow the key of the user model. The auth tables follow it too, because they share the id type of the user.
   - Change `Path<i64>` to `Path<Uuid>`, and `conn.id()` to `conn.id_for::<R>()`.
   - Bind ids in raw SQL through `onrush::orm::sql::id_value`.

   Until the data has moved, `startup()` refuses the old file with the error "this database predates the move to uuid ids".
   Some apps read model rows before `startup()` (a cache warm-up, a seed step).
   Some apps run one-shot subcommands that never reach `startup()`.
   These apps must call `repo.check_schema().await?` right after `connect`.
   It gives the same error. Without it, the first read would panic inside the SQLite driver.
3. **Write `src/bin/migrate_ids.rs`.** The CLI cannot see your models, so the app ships its own migrator binary:

   ```rust,no_run
   # // no_run: the binary reads the two database files that its arguments name.
   # use onrush::prelude::*;
   # #[onrush::resource] struct User { #[key] #[auto] id: Uuid, #[rush(required)] email: String }
   # #[onrush::resource] struct UserPasskey { #[key] #[auto] id: Uuid, user_id: Uuid }
   # #[onrush::resource] struct UserRecoveryCode { #[key] #[auto] id: Uuid, user_id: Uuid }
   # #[onrush::resource] struct Order { #[key] #[auto] id: Uuid, placed_secs: i64, customer_id: Option<Uuid> }
   # #[onrush::resource] struct Comment { #[key] #[auto] id: Uuid, parent_id: Option<Uuid> }
   # #[onrush::resource] struct Post { #[key] #[auto] id: Uuid, pin_key: String }
   # #[onrush::resource] struct RateBucket { #[key] #[auto] id: Uuid, hits: i64 }
   use onrush::orm::Value; // not the prelude's `Value`, which is serde_json's
   use onrush::orm::migrate_ids::{self, Destination, Options, Orphans};
   use onrush::prelude::*;
   use std::path::Path;

   #[tokio::main]
   async fn main() -> Result<()> {
       let old = std::env::args().nth(1).expect("usage: migrate_ids <old.db> <new.db> [--check]");
       let new = std::env::args().nth(2).expect("usage: migrate_ids <old.db> <new.db> [--check]");

       // The NEW registry: every model uuid-keyed.
       let models = Repo::builder().register_all();

       let options = Options::new()
           .destination(Destination::Create) // Destination::Prepared for `rush db migrate` apps
           .user_model::<User>()            // required when a model has a #[rush(actor)] column
           // Columns that hold an id without a `belongs_to`: the auth tables `rush gen auth` writes for a
           // `User` model are `UserPasskey` and `UserRecoveryCode`. An API-token table is your own resource
           // (`rush gen auth` does not generate one), so name it by your type if you have one.
           .reference::<UserPasskey, User>("user_id")
           .reference::<UserRecoveryCode, User>("user_id")
           // .reference::<ApiToken, User>("user_id")   // only if the app declares an ApiToken resource
           // v7 timestamps from the app's own time column (else `#[rush(created_at)]`).
           .time_column::<Order>("placed_secs")
           // `0` meant "none" in this nullable reference.
           .zero_is_null::<Order>("customer_id")
           // A dangling reference: refuse (the default), set NULL or drop the row, per column.
           .orphans::<Comment>("parent_id", Orphans::SetNull)
           // A text column that embeds an id: rewritten in the run's transaction.
           .rewrite::<Post>(&["pin_key"], |row, maps| {
               // `row.new_id()` is this row's own new id; `maps.new_id(table, old)` is an
               // `Option` for other tables' rows.
               Ok(vec![Value::Text(format!("post:{}:pinned", row.new_id()))])
           })
           // A model table whose rows are not copied (rate-limit buckets, grants).
           .drop_rows::<RateBucket>()
           .copy_table("onrush_jobs")
           .skip_table("schema_migrations");

       if std::env::args().any(|a| a == "--check") {
           print!("{}", migrate_ids::check(models, Path::new(&old), Path::new(&new), options).await?);
       } else {
           print!("{}", migrate_ids::to_uuid(models, Path::new(&old), Path::new(&new), options).await?);
       }
       Ok(())
   }
   ```

   This code is a sketch. The `migrate_ids` rustdoc has the exact signatures, including the signature of the row hook.
   Every choice is explicit, and the migrator guesses nothing.
   The migrator refuses, and names `table.column` and the call to add, in these cases:

   - An INTEGER column that becomes a uuid is none of these: a declared `belongs_to`, an actor column, a `reference`, a `rewrite`.
   - A non-model table is neither copied nor skipped. A Litestream-replicated file lists `_litestream_seq` and `_litestream_lock` with `skip_table`.
   - A reference has orphans under the default policy.
   - `onrush_jobs` holds live jobs with arguments. `copy_live_jobs()` acknowledges that their arguments can hold old ids.
   - The old file has a view or a virtual (FTS) table that `skip_table` does not name. Recreate or rebuild those after the move.
   - A time column looks like epoch milliseconds.

   `skip_table` of a table that the file does not have is allowed (the report lists it).
   So a rehearsal on a copy without the Litestream tables uses the same options as the real run.
   You can run `--check` as often as you like. It runs the same preflight and writes nothing.
4. **Stop the app, back up the database, run `check`, then run `to_uuid` into a new file.**
   - An app on `sync_schema` uses `Destination::Create`. The migrator builds the new file with `sync_schema()`, which is what a new app boots on.
   - An app on `rush db migrate` archives `migrations/` and starts a uuid baseline.
     `rush db baseline` against an empty database writes every model table as a `CREATE TABLE`.

     A generated baseline has no `DEFAULT` clauses. If a raw `INSERT` omits a column and relies on a default, add the clause by hand.
     Build the new file with `db migrate` (for example `DATABASE_URL=sqlite:<new> <app> db migrate`), close it, and pass `Destination::Prepared`.
     The migrator then adds only its own tables and the copied ones. It leaves your DDL and your ledger as they are.
   - Rehearse with `.seed(key, minted_at)`, which makes the minted ids deterministic.
     Use the seed and time that the real run will use. Keep the seed secret, like `secret_key_base`.
   - The new file gets the permissions and owner of the old file. Run the migration as that owner or as root.
     Triggers do not fire during the copy, and copied tables keep their row ids.
   - Point `DATABASE_URL` at the new file, then run your own checks on it before the app serves.
5. **Keep `secret_key_base`.** The older advice to rotate it after you convert keys is withdrawn.
   Tokens that were signed before the move need their old MACs to verify.
   Drain the job queue before the cutover, so that no queued job carries an old id in its arguments.
6. **Answer legacy references.** The migrator leaves `onrush_id_map(table_name, old_id, new_id)` and `onrush_id_migration` in the new file.
   A unique `new_id` makes the map the reverse lookup for old log lines.
   Three helpers read the map.
   Each one answers `None` on a database without it, so the same code runs in a new app.
   None of them caches:

   ```rust
   # use onrush::prelude::*;
   # #[onrush::resource] struct Post { #[key] #[auto] id: Uuid, title: String }
   # #[onrush::resource] struct Order { #[key] #[auto] id: Uuid, total: i64 }
   # #[onrush::resource] struct User { #[key] #[auto] id: Uuid, email: String }
   # onrush::routes! { resources "/posts" => derived Post; }
   # const RESET_TOKEN_PURPOSE: &str = "user.password_reset";
   # async fn demo(conn: Conn, repo: Repo, token: &str) -> Result<()> {
   use onrush::auth::tokens;
   use onrush::orm::migrate_ids;
   use onrush::web::axum::http::header;

   // An old link `/posts/17` gets a permanent redirect to the new URL.
   async fn show(conn: Conn) -> Result<Response> {
       let id = match conn.id_for::<Post>() {
           Ok(id) => id,
           Err(_) => {
               return match conn.legacy_id_for::<Post>().await? {
                   Some(new) => Ok((
                       StatusCode::MOVED_PERMANENTLY,
                       [(header::LOCATION, path!("/posts/{id}", new).to_string())],
                   ).into_response()),
                   None => Err(Error::not_found("no such post")),
               };
           }
       };
       // ... the usual member action
   #     todo!()
   }

   // A password-reset or confirmation link sent before the move still works. Use the purpose
   // the app signs with: a generated app's is `RESET_TOKEN_PURPOSE` ("user.password_reset").
   let user_id = tokens::verify_any_or_legacy::<User>(
       conn.repo(), &conn.state().secrets(), RESET_TOKEN_PURPOSE, token,
   ).await?;

   // An id held in an external system (a payment reference, a log line).
   let new = migrate_ids::legacy_id::<Order>(&repo, 4_217).await?;
   # Ok(())
   # }
   ```

   JSON and MCP routes get no redirects. An integer id there is a `400`.
   `verify_any_or_legacy` does the ordinary checks of signature, purpose and expiry.
   Only the subject is translated. An integer subject with no map row is `None`.
   Use it with `tokens::digest_is_current` for single-use links, as before.
7. **Roll back** by pointing `DATABASE_URL` back at the old file. The migrator never wrote to it.
   This works as long as the new file has taken no writes.
   After that, the way back is forward: fix the problem and run again from a new copy of the old file.

To end the legacy-link window, find when the move happened with `migrate_ids::stamp(&repo, "migrated_at")`.
It returns `Result<Option<String>>`: the mint time of the run in Unix seconds as decimal text.
It returns `None` when the migrator `onrush_id_migration` table is missing.
Stop calling `verify_any_or_legacy` and `legacy_id` when your own limit has passed.

### What the migrator does not touch

Values outside the database stay yours:

- Cookies from a `CookieStore<T>` that hold ids. They reset through `parse_or_default`.
- Job arguments.
- Ids that external systems keep. Look them up through `legacy_id`.

Attachment storage keys keep the old integer (`{resource}/{id}/{field}/{rand}.bin`) and still resolve.
Reads and purges go through the stored key, so nothing moves in storage.

The migrator does not find ids that are hidden inside text or JSON columns.
Declare each such column with `rewrite`.
A key that stays in the old form would not collide with its new-form twin.
An idempotency guard that is built on it would then stop guarding without any warning.

This tool does not migrate PostgreSQL databases.
