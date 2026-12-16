# ADR 0008 — Adopting managed migrations (baseline, guards, dialects)

- Status: **accepted** (2026-12-09). The maintainer approved the direction. "Implementation deviations" (the last section) records where the code differs.
- Snapshot: file and line references are for `main` at `a9c99a94` (0.29.0).
- Source: the dogfood run in `scratch-pos/NOTES.md`, steps 2 and 6.5 to 6.7, and finding 10 (the migrations part).

## 1. Context

### 1.1 The symptom

An app starts on `sync_schema`. Data builds up. A model gains a field. Boot fails with the drift error, and the error says: run `rush db diff`, then `rush db migrate`.
That path leads nowhere:

1. `rush db diff` compares the models with the **live** database. The tables exist, so the file holds only `ALTER TABLE … ADD COLUMN`.
2. The scaffold comment says: replace `sync_schema` with `migrate`. Every test now fails with `no such table`. Tests boot on `sqlite::memory:`, and no file creates the table.
3. Keep `sync_schema` instead, and `rush db migrate` fails on a fresh dev database with `duplicate column name`. `sync_schema` created the column.

The workaround was to diff against an empty database to get a baseline, and to insert the `schema_migrations` row by hand with `sqlite3`.

### 1.2 Where it comes from

- `diff` (`crates/onrush-orm/src/migrations.rs:239`) reads the live catalog. The `CREATE TABLE` branch runs only for a missing table. There is no way to ask for the full create plan.
- `migrate` (`:823`) never looks at the models or at the live tables. It runs files in order.
- `Repo::sync_schema` (`repo.rs:453`) never looks at the ledger.
- The only mention of a baseline in the book is one line in the uuid-move section (`docs/src/migrations.md`, "plans every model table as a `CREATE TABLE`").
- The scaffold (`templates/app_lib.rs.in:80-87`) puts the choice in a comment. The seed binary (`app_seed.rs.in:34`) hard-codes `sync_schema`, so it cannot follow the app.
- `rush db` standalone commands hard-code `root.join("migrations")` (`main.rs`, `with_repo`), and `maybe_run_cli` hard-codes `Path::new("migrations")`.
- A file has no dialect. SQLite files use `BLOB` and `TEXT`. Run on PostgreSQL, the first `CREATE TABLE` fails with `type "blob" does not exist`. Run SQLite files on a PostgreSQL-flavoured database and the type check fails with a confusing error (finding 7).
- `rush gen resource` knows nothing about migrations. In a migrations app the generated tests fail with `no such table`.
- `rush db diff` already forwards `--features` (`split_cargo_feature_flags`, `delegate_to_app`). Finding 6 is fixed on main. It was not documented for `db`, so this ADR documents it and keeps `baseline` on the same path.

## 2. Options

**A. Do nothing except write a doc section.** The traps stay. A doc cannot make `diff` write a CREATE.

**B. `rush db migrate --fake <version>` only.** It covers the ledger row. It does not write the baseline, and it does not fix the tests.

**C. `rush db baseline` plus guards (chosen).** One command does the writing, the ledger and the switch. Guards turn the late database errors into messages that name the fix.

**D. Make `migrate` skip statements whose effect exists.** Too magic. A migration that "applied" without running is a silent wrong state.

**E. Make `sync_schema` and `migrate` one call (`repo.prepare_schema(mode)`).** It hides the choice from the app. The app code is the right place for it: one small function the user can read.

## 3. Decision

### 3.1 `baseline`

`rush db baseline [name] [--catch-up]` (default name `baseline`) runs in the app binary, because it needs the models.

1. Refuse when the migrations directory already holds a migration, or when the ledger records a version.
2. Read the live catalog. Count the model tables that exist.
3. **None exist** (new or test database): outcome `Pending`.
4. **Some exist, and `diff` finds no statements**: outcome `Recorded`.
5. **Some exist, and `diff` finds statements**: without `--catch-up`, refuse and write nothing. With it, outcome `CaughtUp`.
6. Write `<ts>_<name>.sql` and `.down.sql`: a `CREATE TABLE` (and indexes) for **every** model, whatever the live state. It is the same SQL that `sync_schema` runs.
7. `Recorded`: insert the ledger row, without running the file. `CaughtUp`: run the diff's statements and insert the ledger row in **one transaction**.
8. The CLI then rewrites the marked line in `prepare_schema` (section 3.4).

Why the baseline always describes the **current** models, and why `--catch-up` exists: a baseline of an older model would need the old models. The tool has only the new ones. So the database is brought up to the models first. The catch-up statements are the additive ones that `diff` plans (`ADD COLUMN` with a `NOT NULL DEFAULT` backfill, `CREATE INDEX`), so rows stay. Commented review lines (drops) never run.

`rush db mark-applied <version>` records any existing file without running it. It is standalone, like `migrate`. `baseline` uses the same internal function.

### 3.2 The guards

| Guard | Where | Message names |
|---|---|---|
| `sync_schema` on a database with ledger rows | `Repo::sync_schema` | `migrate`, `rush db baseline` |
| `migrate` with an empty ledger and a pending file that creates an existing table | `migrations::migrate` | `rush db mark-applied <version>`, `rush db baseline` |
| `db diff` with pending migrations | `check_ready_for_diff` | `rush db migrate` |
| `db diff` on a database with model tables, an empty ledger and no files | `check_ready_for_diff` | `rush db baseline [--catch-up]` |
| `migrate` of a file whose dialect differs | `migrations::migrate` | `RUSH_MIGRATIONS_DIR` |

The `sync_schema` guard costs one catalog probe per boot. It refuses only when the ledger has a row, so a dev database that never ran a migration is unchanged.
The `migrate` guard parses `CREATE TABLE` names from the pending files. It runs only when the ledger is empty. It is a message improvement: without it, the database would fail anyway.

### 3.3 Dialects and the directory

- `diff` and `baseline` write `-- dialect: sqlite|postgres` after the first comment line. `migrate` checks every **pending** file before it runs any. A file with no header applies (hand-written, older).
- `onrush::orm::migrations::migrations_dir()` returns `RUSH_MIGRATIONS_DIR`, else `migrations`. The app's `build_app` (through `prepare_schema`), `maybe_run_cli` and `rush db` all call it. A relative path is relative to the app root for `rush db` and the working directory for the app.
- **Both dialects are supported by convention, not by translation.** The user keeps `migrations/sqlite` and `migrations/postgres`, selects one with the variable, and runs `diff` once for each. The book recommends the same database kind in dev and production, and says why. Translating SQL between dialects is out of scope: the differ plans from a live catalog, which is per database.
- `MigrationPlan` gains `pub dialect: Option<&'static str>`.

### 3.4 The scaffold and the generators

- `rush new` writes `pub async fn prepare_schema(repo: &Repo) -> onrush::Result<()>` in `src/lib.rs`. Its body is `repo.sync_schema().await // rush:schema-mode`. `build_app` and `src/bin/seed.rs` call it. The `// rush:schema` anchor stays where it was, after the call.
- `rush db baseline` replaces the marked line with `migrations::migrate(repo, &migrations::migrations_dir()).await.map(|_| ())`. An app without the marker gets a printed recipe. The console binary does not touch the schema, so it needs no change.
- `rush gen resource` (derived, controller and `--json`) prints `rush db diff add_<table>` when the app uses migrations: a migration file exists, or `src/lib.rs` calls `migrations::migrate(`. It does not run `diff` itself. A diff compiles the app and reads the dev database, which may be behind. Printing is safe, and the new guard stops a wrong diff.

## 4. Exact API

```rust
// onrush::orm::migrations
pub const MIGRATIONS_DIR_ENV: &str = "RUSH_MIGRATIONS_DIR";
pub fn migrations_dir() -> PathBuf;
pub fn baseline_plan(repo: &Repo) -> Result<MigrationPlan>;
pub async fn baseline(repo: &Repo, dir: &Path, name: &str, catch_up: bool) -> Result<BaselineReport>;
pub async fn mark_applied(repo: &Repo, dir: &Path, version: &str) -> Result<()>;
pub async fn check_ready_for_diff(repo: &Repo, dir: &Path) -> Result<()>;
pub struct BaselineReport { pub path: PathBuf, pub version: String, pub outcome: BaselineOutcome }
#[non_exhaustive]
pub enum BaselineOutcome { Pending, Recorded, CaughtUp(Vec<String>) }
// MigrationPlan { pub tables, pub dialect: Option<&'static str> }
```

CLI: `rush db baseline [name] [--catch-up] [--features …]`, `rush db mark-applied <version>`. The app binary hook accepts the same arguments.

## 5. Error messages

- `this database is managed by migrations (`schema_migrations` records 2 applied versions), so `repo.sync_schema()` must not run on it. Apply migrations instead: replace the call with `onrush::orm::migrations::migrate(…)` (`rush db baseline` does this edit for you). …`
- `migration `<v>` creates table `products`, but the database already has it and `schema_migrations` records no version. … use `rush db mark-applied <v>` …`
- `the database does not match the models, so it cannot be recorded as the baseline: … Wrote nothing. To apply these changes … run `rush db baseline --catch-up` …`
- `migration `<v>` was written for sqlite, but this database is postgres. Keep one migrations directory for each dialect and select it with `RUSH_MIGRATIONS_DIR` …`
- `N migrations pending in migrations. Run `rush db migrate` first …`
- The three drift errors at boot (`missing_column_error`, the index error, the standalone missing-table error) name `rush db baseline --catch-up` for an app that does not use migrations yet.

## 6. Breaking impact

- `sync_schema` refuses a database with ledger rows. An app that ran both modes on one database must drop `sync_schema`.
- `MigrationPlan` has a new field. A struct literal needs `dialect: None`.
- `migrate` and `db diff` refuse the two hand-over states. Before, they failed later with a database error, or wrote a wrong file.
- Not breaking: `prepare_schema`. An older app keeps working.

## 7. Test plan

- `crates/onrush-orm/tests/common/baseline_cases.rs`, run on SQLite (`baseline.rs`) and on PostgreSQL (`postgres.rs`, in a throwaway database, because the ledger would break the `sync_schema` calls of the other PostgreSQL tests):
  1. fresh database: `Pending`, dialect header, `migrate` applies, diff empty, `sync_schema` refused, second baseline refused;
  2. `sync_schema` database with a row: `diff` refused, `Recorded`, `migrate` is a no-op, row stays; a model change gives an ALTER file; pending blocks diff; migrate applies; a fresh database replays baseline + ALTER to the full schema;
  3. drift: refused without `--catch-up` and nothing written; with it, `CaughtUp`, row stays, the fresh replay is complete;
  4. `migrate` refuses a synced database, `mark_applied` fixes it, errors for an unknown and a repeated version;
  5. a file for the other dialect is refused with nothing applied; a file without a header applies.
- `migrations_dir` reads the variable.
- CLI unit tests: `switch_to_migrations`, the managed-app detector, the reminder, the help text. The generated app: `rush new` compiles, the scaffold test passes, and an end-to-end run (`rush db baseline`) on a scaffold app.
- Removal checks: revert the `sync_schema` guard, the `migrate` guards and the dialect check, one at a time. The matching case fails.

## 8. Not in scope (noted for later)

- `ADD COLUMN` writes `BIGINT` and `CREATE TABLE` writes `INTEGER` for the same `i64` on SQLite (finding 2, minor). Harmless on SQLite.
- Generated auth tests hard-code a SQLite file (finding 7). It belongs to the generator item.
- A `rush gen resource` that runs `diff` itself.
- A SQLite to PostgreSQL data copy tool.
- The seed binary does not run the `// rush:schema` extras (the jobs table).

## 9. Implementation deviations

- **Reminder name.** `rush gen resource` prints `rush db diff add_<table>` with the plural table name, as the book says.
- **`rush db diff --features`.** Already worked on main. No code change. The book now says so for `db diff` and `db baseline`.
- **`mark-applied` and `baseline` share one transaction helper.** `baseline --catch-up` reuses the file runner of `migrate`, so errors read `catch-up for <file> failed at statement …`.
- **PostgreSQL test lane.** The cases run in a throwaway database (`rush_baseline`). The shared test database cannot hold a ledger, because the guard would refuse the `sync_schema` calls of the other tests.
- **Seed.** Only the seed binary changed. The console binary never touched the schema.
- **Validation fixes.**
  - `baseline` removes the files that it wrote when the database step fails. A leftover file blocked the next `baseline`, and `migrate` then suggested `mark-applied` for a database that did not match the file.
  - `mark_applied_catch_up` (`rush db mark-applied <version> --catch-up`) is the production side of `baseline --catch-up`. It refuses unless the ledger is empty and the file is a baseline of the current models.
  - `rush gen auth` prints the migration reminder too.
  - The PostgreSQL nullability cases run in their own database. Their `migrate` step filled the ledger of the shared database for a moment, so a parallel `sync_schema` failed.
