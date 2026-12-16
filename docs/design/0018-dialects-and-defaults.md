# ADR 0018 — Dialect-aware migrations and column defaults

- Status: **accepted** (2026-12-09). The parent agent approved decisions D1 to D12 (section 4).
  "Implementation deviations" (the last section) records where the code differs.
- Snapshot: `origin/main` at `13b3f1de` (0.30 development).
- Related: ADR 0008 (migrations baseline). Evidence: the dogfood notes
  `scratch-pos2/NOTES.md` steps 2 and 6, and `COMPARISON.md` findings N4, N5, 6.5, 2.2 and 3.10.

## 0. Recommendation in one paragraph

Pick the migrations directory from the database in use: `RUSH_MIGRATIONS_DIR`, else
`migrations/<dialect>` when it exists, else `migrations`. Expose it as
`migrations_dir_for(&repo)`, and use it in the scaffold, in the app `db` hook and in `rush db`.
`rush db baseline` on a database of a second dialect writes `migrations/<dialect>/` by itself, so
there is no `--dialect` flag. Make the scaffold test helper follow `TEST_DATABASE_URL`, with a
fresh PostgreSQL database for each test. Add `#[rush(default = <literal>)]`: one finisher fills the
value on every create path, and `db diff` and `baseline --catch-up` write it as the `DEFAULT` of an
added column. A column with no declared default lists its zero backfill in the output.

## 1. What exists

1. `migrations_dir()` reads only `RUSH_MIGRATIONS_DIR` (`crates/onrush-orm/src/migrations.rs`). An
   app on SQLite in dev and PostgreSQL in production must set the variable by hand for each
   environment. The dogfood run (N4) lost an hour to a dialect refusal on the wrong directory.
2. `check_dialects` refuses a file for another dialect, but it did not say how to get a directory
   for the second dialect.
3. The scaffold test helper in `crates/onrush-cli/src/generators.rs` read no
   `TEST_DATABASE_URL` on SQLite apps, and a PostgreSQL app shared one database across tests (N5).
4. `add_column_sql` gave every `NOT NULL` column the zero of its type and said nothing (6.5, 2.2).
   A `false` flag then hid rows from a list.
5. There was no way to declare a value for a column that a create leaves out (3.10): apps wrote a
   hook or a `put` in each controller.

## 2. Options

Directory (item 1):

- A. Keep the variable only. Rejected: it is per-environment state that the app cannot carry.
- B. `baseline --dialect <d>`. Rejected: the baseline is SQL from the live catalog, so it needs a
  connection to a database of that dialect anyway. The flag would only repeat `DATABASE_URL`.
- C. Pick the directory from the repo. Chosen.

Defaults (item 3):

- A. A `DEFAULT` clause in `CREATE TABLE`. Rejected: Toasty owns that DDL, and an app that
  creates rows through onrush needs no database default.
- B. Fill the value in each bridge (HTML, JSON, MCP). Rejected: three places drift.
- C. Fill the value in `finish_create`, the one create finisher. Chosen.

## 3. Verified behaviour

- `from_changes::<T>` writes `T::default()` for an absent field, so a default must run before it.
- A NOT NULL `Uuid` has no honest zero. The nil uuid is a real owner id for nobody.

## 4. Decisions

- **D1.** `migrations_dir_for(&repo)` returns `RUSH_MIGRATIONS_DIR`, else `migrations/<dialect>`
  when that directory exists, else `migrations`. `migrations_dir()` stays the variable-only form.
- **D2.** `baseline_dir_for(&repo)` is the same rule for a write. When `migrations/` holds only
  files for another dialect, it returns `migrations/<dialect>`, so the new baseline does not mix
  with them.
- **D3.** No `--dialect` flag (section 2).
- **D4.** The scaffold line is `migrations::migrate(repo, &migrations::migrations_dir_for(repo))`.
  `rush db baseline` rewrites the old line (`migrations_dir()`) on a second run and prints a note.
  The `// rush:schema-mode` marker stays.
- **D5.** The test helper follows `TEST_DATABASE_URL`. A PostgreSQL URL gives each test a fresh
  database. A SQLite scaffold with a PostgreSQL URL needs `--features postgres`, and the panic says so.
- **D6.** `#[rush(default = <literal>)]`. The literal fits the written type. A `Decimal` keeps its
  text. A `datetime` and a `decimal` column take an integer.
- **D7.** An absent field takes the default. A blank value still fails `required`. A blank numeric
  input is absent. An update never applies a default.
- **D8.** The finisher fills the value before the field rules and the hook, so the hook sees it.
- **D9.** Compile errors: a literal of the wrong type or range, a value that `min`, `max`,
  `min_length`, `max_length`, `one_of` or `scale` refuses, a blank default on a `required` text
  field, a duplicate, and the combination with key, `auto`, `private`, `actor`, `skip`, `parent`,
  `attachment`, timestamps and `soft_delete`. A `Uuid` takes none.
- **D10.** `diff` and `baseline --catch-up` write `ADD COLUMN … [NOT NULL] DEFAULT <lit>` in the
  literals of the dialect. A NOT NULL column with no default keeps the zero and gains a
  `-- review: backfill:` line (also printed by the catch-up commands).
- **D11.** The non-`Option` `Uuid` column stays refused. The error now carries the one-statement
  recipe (`ADD COLUMN … NOT NULL DEFAULT <owner uuid>`). The app chooses the owner, so onrush does not generate it.
- **D12.** `CREATE TABLE` gets no `DEFAULT` (section 2).

## 5. API

```rust
pub fn migrations_dir_for(repo: &Repo) -> PathBuf;
pub fn baseline_dir_for(repo: &Repo) -> PathBuf;
pub fn resolve_dir(root: &Path, dialect: Dialect, for_baseline: bool) -> PathBuf;
pub fn backfill_notes(plan: &MigrationPlan) -> Vec<String>;
pub struct BaselineReport { /* … */ pub notes: Vec<String> }
pub struct CatchUp { pub statements: Vec<String>, pub notes: Vec<String> }
pub enum Constraint { /* … */ Default(DefaultLit) }
#[non_exhaustive] pub enum DefaultLit { Bool(bool), Int(i64), Number(&'static str),
                                        Text(&'static str), Decimal(&'static str) }
```

`Resource::rush_defaults()` (doc-hidden) and `RegisteredMeta::defaults` carry the list.

## 6. Error messages

- `default` does not fit the type: ``#[rush(default = ..)] on `stock` needs an integer literal``.
- `default` below `min`: names the bound.
- A NOT NULL uuid column: the message prints the `ALTER TABLE … ADD COLUMN … DEFAULT` form for the dialect.

## 7. Breaking and migration impact

- `mark_applied_catch_up` returns `CatchUp`, not `Vec<String>`. Use `.statements`.
- `BaselineReport` gains `notes`. `Constraint` and `RegisteredMeta` gain a variant and a field.
- The generated `prepare_schema` uses `migrations_dir_for`. An old line keeps working on one dialect.
- A `NOT NULL` backfill now prints a review line. No file changes.

## 8. Test plan

- ORM: defaults on SQLite and PostgreSQL (`default_cases.rs`), diff with defaults on both
  (`migration_default_cases.rs`), the directory rule, the backfill notes.
- Macros: 13 compile-fail cases and one pass case.
- CLI: generator grammar (`default=`), the helper text, the snapshots and the pins.
- Local run of the scaffold-smoke steps against a throwaway PostgreSQL.
- Removal checks: each fix is reverted once and its tests must fail.

## 9. Implementation deviations

- **Supported types.** D6 named "the written type". The derive accepts a default only on `bool`,
  `i64`, `f64`, `String` and `Decimal` (or an `Option` of one). onrush reads no other scalar
  type (`FromValue`), so a `u8` or `f32` default would only move the error to another line.
- **Order in the finisher.** D8 put the fill before the field rules. It also runs after the
  mass-assignment guard. Otherwise a cast value on a `readonly` column hid the default, the
  guard then dropped the value, and the row got the zero of the type.
- **`Option` columns.** An absent key takes the default. An explicit `null` stays `null` (a
  client can clear the column on a create). A blank number input on an `Option` column casts
  to `null`, so it also stays `null`. On a plain column, a blank number input is "not sent"
  and takes the default.
- **Nullable `ADD COLUMN`.** D10 wrote `DEFAULT` for `NOT NULL` columns. A nullable column with a
  declared default also gets `DEFAULT <lit>`, so the rows that exist read the declared value.
- **`rush db baseline` with no marker.** The printed recipe now names `migrations_dir_for(&repo)`.
- **CLI grammar.** `default=V` takes no text with a quote, backslash, brace or control character
  (the `{…}` grammar cannot carry them). Write such a default on the model.
- **Not checked at compile time.** A text default is not checked against `email` or `url`. A
  create that relies on a bad one fails with the field error of that rule.
