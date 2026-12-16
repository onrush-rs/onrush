# ADR 0021 — FOREIGN KEY constraints for every `belongs_to`

- Status: **accepted** (2026-12-10). The maintainer approved the direction: fix each finding of
  the second POS dogfooding run "airtight". "Implementation deviations" (the last section)
  records where the code differs.
- Snapshot: file references are for `main` at `838c9cc9`.
- Source: `scratch-pos/NOTES.md` and `scratch-pos2/COMPARISON.md`, finding 3.10.
- Related: ADR 0018 (dialects and defaults), `docs/src/migrations.md`.

## 0. Decisions in one paragraph

1. Every `#[belongs_to]` of a registered model gets a `FOREIGN KEY` in the database. Toasty writes
   none, so onrush adds the clause to the `CREATE TABLE` of `sync_schema` and of `rush db baseline`.
2. `ON DELETE`: a **required** key is `NO ACTION`; a **nullable** key is `SET NULL`. The first
   turns an orphan into an error that names the constraint. The second is the detach that onrush
   already performs, now also guaranteed against a raw `DELETE`.
3. SQLite enforces keys per connection. The toasty driver sets `PRAGMA foreign_keys = ON` on each
   connection, and a test pins it.
4. An existing table keeps its schema. `rush db diff` plans `ADD CONSTRAINT … NOT VALID` plus
   `VALIDATE CONSTRAINT` on PostgreSQL, and `-- review:` rebuild notes on SQLite (it cannot add a
   constraint). The boot check **warns** about a missing key. It never fails.
5. Creation order is topological (parent first). PostgreSQL needs the parent to exist, so a key
   that closes a cycle becomes an `ALTER TABLE … ADD CONSTRAINT` in the group of the later table.
   SQLite does not look at the parent when it creates a table, so it takes every key inline.

## 1. Context

- `crates/onrush-orm/src/repo.rs` `sync_schema` called `Db::push_schema`, which Toasty implements
  with plain `CREATE TABLE` statements. `migrations.rs` `create_table_sql` asks the same Toasty
  generator for `baseline_plan` and `diff`. Neither has a `FOREIGN KEY`.
- The cascade lives in onrush: `destroy`, `purge` and the bulk `destroy_all`/`purge_all` delete the
  children of a declared `has_many` first, and detach a nullable `belongs_to` (AGENTS.md,
  "Relationships"). A one-sided `belongs_to` silently orphans. A hand-written `DELETE` or a bug
  orphans too.
- `fk_storage.rs` already checks that a key column and its parent share a storage class.
- The toasty SQLite driver sets `PRAGMA foreign_keys = ON` for each connection it opens
  (`toasty-driver-sqlite-0.12.0/src/pragma.rs`, `Pragmas::default`).

## 2. Options for `ON DELETE`

| Option | Raw `DELETE` of a parent | Fits the cascade of onrush |
|---|---|---|
| `RESTRICT` | refused | yes, but it is checked per row, and a self reference cannot delete a whole tree in one statement |
| `NO ACTION` | refused at the end of the statement | yes |
| `CASCADE` | deletes the children behind onrush's back: no notices, no policy, no soft delete | no |
| `SET NULL` on every key | not possible on a required column | no |
| `NO ACTION` (required) and `SET NULL` (nullable) | refused, or detached | yes |

`CASCADE` is out: onrush sends change notices and counts rows for each deleted child, and a
database-side cascade would skip both. `RESTRICT` is out because PostgreSQL checks it for each row,
so a bulk delete of a tree (parent and child in one statement) can fail by row order. `NO ACTION`
checks at the end of the statement on both databases.

For a nullable key, onrush detaches the children itself. `SET NULL` gives the same result to
anything else that deletes the parent, so no path leaves a dangling value.

A one-sided `belongs_to` (no `has_many` on the parent) used to orphan. Now a hard delete of a
parent with children fails with the constraint error. That is the airtight behaviour and it is
breaking. A soft delete is an `UPDATE` and does not touch the constraint.

## 3. Design

### 3.1 Which keys

`foreign_keys::declared` walks the `belongs_to` fields of the compiled Toasty schema. A key gets a
clause when the referenced columns are the primary key or a unique index of the parent.
Name: `<table>_<column>_fkey` (the PostgreSQL default).

### 3.2 `CREATE TABLE`

`migrations::create_groups(repo, backend, tables, existing)` orders the tables (parent first, a
depth-first walk, self references ignored) and places each key:

- SQLite: inline, always.
- PostgreSQL: inline when the parent is the table itself, exists already, or is earlier in the
  order. Otherwise `ALTER TABLE child ADD CONSTRAINT …` follows the `CREATE TABLE` of the parent
  (the later table of the pair, so both exist).

`sync_schema` creates the missing tables through `create_groups` (no more `push_schema` for SQL
backends). `baseline_plan` and `diff` use the same function, so the three agree byte for byte.

### 3.3 Existing tables (`rush db diff`)

The catalog probe reads the live keys (`pragma_foreign_key_list`, `pg_constraint`). A declared key
that no live key matches (same columns and parent, any name) is planned:

- PostgreSQL: `ADD CONSTRAINT … NOT VALID` then `VALIDATE CONSTRAINT …`, with a `-- review:` note
  that holds an orphan query. The plan also covers a new relation on an old table and a table that
  never had keys.
- SQLite: no statement. `-- review:` notes give the orphan query and the rebuild steps.

The plan lists the `CREATE TABLE` groups first, then the changes to existing tables, so a new key
can point at a table that the same plan creates. The down file reverses an add with `DROP
CONSTRAINT`, and drops a cycle key before the `DROP TABLE` of its parent.

### 3.4 Boot

`check_schema` and `sync_schema` log one `tracing::warn!` for each declared key that the database
lacks. The boot goes on, because the app ran like this before.

## 4. Cascade order

The checks below are tests, not assumptions (section 6): the single destroy, `purge`, the bulk
`destroy_all`/`purge_all` with the temporary table on PostgreSQL, `delete_unless_last`, and the
nullable detach must all run with the constraint on.

## 5. Migration and breaking impact

- A new database gets the keys. An old database keeps its tables. Its boot warns, and
  `rush db diff add_foreign_keys` plans the keys (PostgreSQL) or the rebuild notes (SQLite).
- **Breaking:** a hard delete of a parent that has children and no `has_many` fails. A write of a
  key that names no parent fails. Tests that wrote dangling keys must create the parent.
- Upgrade guide: find the orphans first (the query is in the plan notes and the guide).

## 6. Test plan

SQLite and PostgreSQL cases in `crates/onrush-orm/tests/common/fk_cases.rs`: a raw delete is
refused; a raw insert with a dangling key is refused; destroy, purge, bulk cascade and the nullable
detach work; a nullable key is detached by a raw delete; a self reference and a cycle create; the
baseline and diff output (snapshots); the boot warning; an old database upgrades through the diff.
Verify by removal: drop the clause and the raw-delete tests must fail.

## 7. Toasty's nested create (decided after the first implementation)

A probe ran every nested shape of Toasty 0.12 with the keys on, on SQLite and PostgreSQL. Toasty
orders the inserts of one builder call by **data dependency**, not by relation
(`toasty-0.12.0/src/engine/lower/relation.rs`: `plan_mut_has_n_associate_insert` lowers the child
insert as a sub-statement of the parent; `plan_mut_belongs_to_associate_stmt` makes the parent
insert a dependency of the child):

| Shape | SQLite | PostgreSQL |
|---|---|---|
| `Parent::create().kids([..])`, `#[auto] Uuid` parent | refused (children first) | refused (children first) |
| `Parent::create().solo(..)` (optional `has_one`), `Uuid` parent | refused | refused |
| `Kid::create().parent(Parent::create()..)` (`belongs_to` create) | works | works |
| `Parent::create().kids([..])` or `.solo(..)`, `#[auto] i64` parent | works | works |

A uuid key exists before the insert, so the child insert has no dependency on the parent row and
runs first. An `i64` child needs the key that the database assigns, so the parent runs first.

Options:

1. Keep the keys. onrush never uses a nested create, and the uuid shape is documented as
   refused. **Chosen.**
2. Emit a key only where the order is safe. The unsafe shape is a uuid parent with a `has_many`,
   which is the default and recommended declaration, so almost no key would remain.
3. Fix the order inside onrush. onrush does not wrap Toasty's builder: an app calls it directly.
4. `DEFERRABLE INITIALLY DEFERRED` on PostgreSQL only. The two backends would then disagree on
   the same code: a nested create works on PostgreSQL and fails on SQLite. A deferred key also
   moves the error to `COMMIT`, and a failed `COMMIT` on SQLite leaves the Toasty connection inside
   the transaction. Rejected.

Every create path of onrush writes one row (`rush_create` sets scalar columns only): derived
pages, JSON, MCP, `create_with`, actions, collection actions, `ActorRepo`, the auth, jobs and
admin crates, and `rush gen` code. None of them uses a nested create. The required `has_one`
pair stays without a key: Toasty demands its child in the create call of the parent, so a uuid
pair can only be created in the refused order. `nested_creates` in `fk_cases.rs` pins the table
above on both backends; it fails if a Toasty upgrade changes the order.

## 8. Implementation deviations

- **`sync_schema` no longer calls `push_schema` on SQL backends.** It creates the missing tables
  through `create_groups`, the same function as `baseline_plan` and `diff`, so the three write the
  same bytes. A backend with no catalog probe keeps Toasty's push.
  A `CREATE TABLE` that fails is still best-effort, as before: the schema verification runs
  first and names the column and the fix (on PostgreSQL a key between columns of different
  types fails the `CREATE TABLE`, and the type check explains why). The create error is
  returned only when the verification finds nothing.
- **The boot warning has a test** (`the_boot_warns_once_for_each_missing_key`), and
  `nested_creates` pins the Toasty order on both backends.
- **`create_table_sql` splits a PostgreSQL string.** Toasty hands the `CREATE TABLE` and its
  indexes over as one string on PostgreSQL. The split lets the key clause go into the
  `CREATE TABLE` and keeps one statement per entry.
- **`delete_unless_last` cascades before the root `DELETE`.** It used to delete the root first and
  the children after, which a `NO ACTION` key refuses at the end of the statement. A root `DELETE`
  that removes no row still rolls the whole transaction back, cascade included.
- **`migrate_ids` copies with `PRAGMA foreign_keys = OFF`.** The copy runs in table order, not
  parent order. `PRAGMA foreign_key_check` judges the whole file at the end of the run.
- **`onrush_test::create_sample` fills its reference keys.** A writable `belongs_to` key of a
  sample used to be a made-up key. The trusted create accepted it before; the database refuses it
  now, so a generated nested test whose parent has a flat `references` field would fail. The derive
  adds a hidden `ops` field to `ReferenceLink` (the target's schema, references and an erased
  create), and `create_sample` creates a sample row of each target first (up to four levels; a self
  reference stays `NULL`).
- **The generated controller test of a flat `references` field creates its parent.** It
  submitted `post_id = 1` (or a fixed uuid) and relied on the trusted repo to accept a dangling
  key. The PostgreSQL i64 scaffold smoke failed on it. The test now calls
  `client_with_parents`, which creates a sample parent through `create_sample`, and swaps its
  key into the form (`with_parents`).
- **`derived_relations` writes its dangling-key row with `PRAGMA foreign_keys = OFF`.** The
  test proves that a missing target prints `(hidden)`; such a row can still exist in a database
  from before 0.30.
- **`RepoBuilder::foreign_keys(false)`** is new. It is for an app that keeps a uuid nested create.
- **SQLite `diff` stays non-empty.** SQLite cannot add a constraint, so the plan for an old table
  has only `-- review:` notes, and `rush db diff` lists them until the table is rebuilt. The boot
  warning repeats on each boot (once for each key in a process).
- **Test fixtures changed.** `bulk_cascade_cases` clears its tables over several passes, a
  relationships test is now `one_sided_belongs_to_refuses_the_destroy`, and `parent.rs` and
  `uuid_raw_sql.rs` build their repos with `.foreign_keys(false)`, because they write rows whose
  parents they do not create on purpose.
