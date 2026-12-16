# ADR 0047: The first deploy of a database that predates migrations

Status: accepted (0.34).

## Context

The sixth dogfood run found a loop in the production path (R6-1, R6-2, R6-12).

- **R6-1.** A database that `sync_schema` made predates the migration files. `rush db migrate` said: use `mark-applied <baseline> --catch-up`. That command planned the gap from the **current models**. It refused when the baseline file was older than the models: "run this command from the commit that wrote it". The normal case has several migrations between the baseline and the first deploy, so the only way out was hand-written `ALTER TABLE` statements.
- **R6-2.** Every `rush db` refusal printed `error: internal error: …`, and the `rush` binary added a second line: "`cargo run -- db …` failed (exit status: 1)". A refusal read like a crash.
- **R6-12.** The tables `onrush_jobs` and `onrush_idempotency_keys` come from the `sync_schema` of their extension, not from migrations. A migrated target had no `onrush_jobs`, so `rush db copy` refused until `--skip onrush_jobs`.

## Decisions

1. **`--catch-up` reads the gap from the file.** When the file is the baseline of the current models, nothing changes: the gap is `diff(repo)`. Otherwise `mark_applied_catch_up` reads the file. It accepts only `CREATE TABLE` and `CREATE INDEX` statements (a baseline). For each table that the file creates it runs the statement when the table is missing, and `ADD COLUMN` for each missing column. It runs each missing index with `IF NOT EXISTS`. It leaves the later files for `rush db migrate`. We reuse what the models know when they know it: `add_column_sql` gives the zero value of a `NOT NULL` column and the refusal for a required uuid. A column that the models no longer declare is added from the text of the file, as nullable, with a note. The old design could not do this because onrush reads a file as text. It does not need a schema of the file: the statements of a baseline are the plain output of `sync_schema`, which the shape reader (`file_shape`) already parses for `mark-applied`.
2. **Refuse before it changes anything.** The same shape check that `mark-applied` runs finds a difference that an addition cannot fix: a column that exists with another NULL-ability, or another foreign key. The refusal names it and the next step (fix by hand, then `mark-applied`, `--force` skips the check). A required foreign key on a new column cannot be added to an existing SQLite table. That is refused with the same kind of advice.
3. **No advice loops.** The `migrate` guard names `mark-applied <version> --catch-up`, then `migrate`. A refused `--catch-up` names a command that works for that cause.
4. **A refusal is not an internal error.** A private `Refusal` type sits inside `Error::Internal`. `migrations::cli_message(&Error)` prints a refusal as its text and keeps the `internal error:` label for any other error. The status and the wire form of the error do not change: it is still a 500 for a web caller, and no `Error` variant is added. The `db` commands that run in the `rush` binary and in the app binary both use it. The `rush` binary stays silent after a delegated command that exits with `1` or `2` (the app printed its line already). It keeps its own line for any other status (a failed build, a crash).
5. **Tables of the extensions are registered.** `onrush::orm::FrameworkTable { name, statements }` is collected with `inventory`, as resources are. `onrush-jobs` registers `onrush_jobs` in the module of its SQL helpers. `onrush-web` registers the idempotency table next to `claim`. The linker keeps every registration of a linked crate (rustc keeps the `#[used]` statics of an rlib), as it does for resources. A scaffolded app with the `jobs` feature was checked with `rush db baseline`. `baseline_plan` and `diff` include the registered tables that the database lacks. `diff_for_dir` (what `rush db diff` runs) also adds a table that no file in the directory creates: an app that adopted migrations with 0.33 has the table in its database but not in its files. The statements are `IF NOT EXISTS`, so the file also runs on a database that has the table. `rush db baseline` does not refuse a database that lacks only an extension table. The statement is safe and no row can be lost.
6. **The boot calls stay.** `onrush::jobs::sync_schema` and `idempotency_sync_schema` still create their tables. An app without migrations needs them. In a migrated app they do nothing.

## Consequences

- A migrated app has no table of an extension outside its files. `rush db copy` to a migrated target needs no `--skip`.
- The idempotency table is in the baseline of every app, also when the app does not turn the idempotency on: the registration sits in `onrush-web`, which every app links, and a `#[used]` static of a linked crate is kept whatever code the app calls. A feature gate would not help: the default `introspect` feature turns on `mcp`. The cost is one empty table.
- `Repo::sync_schema` creates the registered tables too. Without it, a database that `sync_schema` made would lack `onrush_idempotency_keys` (no boot call made it), and plain `rush db mark-applied <baseline>` would refuse every such database.
- `migrate_ids` builds its new file with the model tables only (`sync_model_tables`), as before: its check refuses any other object in the new file. The next boot of the app makes the extension tables.
- A `CREATE TABLE IF NOT EXISTS` in a pending file does not trip the `migrate` guard against a `sync_schema` database.
- A baseline written by 0.33 has no extension table. `rush db diff` writes one file for it. This is an upgrade step, not a breaking change.
- We did not add a data migration helper for the two dialects (R6-18). The chapter now says that a data migration needs a file for each dialect, and shows both spellings of one statement.
