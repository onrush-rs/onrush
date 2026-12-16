# ADR 0035 - Migration edges: NULL-ability, key actions, dialect headers

- Status: **accepted** (2026-12-10), as part of the fourth dogfood run fixes.
- Evidence: `scratch-pos4/COMPARISON.md`, section F (R4-B1, R4-2, R4-3, R4-4, R4-22, R4-25), `NOTES.md` S2, S4, S5, S6.

## 1. Context

The fourth run moved a POS app from SQLite to PostgreSQL and changed a key from nullable to required. Five edges of `rush db` failed:

1. `rush db baseline` on the second dialect refused when one migration file had no `-- dialect:` header. `rush gen migration` wrote none.
2. SQLite: a column that becomes `NOT NULL` got `-- review:` notes only.
3. The differ did not see a key whose `ON DELETE` action changed.
4. `rush db mark-applied` recorded a file whose `NOT NULL` or key action the database lacked. The next boot failed.
5. Two hint texts were false or raw.

## 2. Decisions

### 2.1 A header-less file is neutral

`flat_dir_is_foreign` decides from the headers that exist. A directory is foreign to a dialect when at least one file names another dialect and no file names this one. A file with no header says nothing. When no file has a header, the directory stays flat, and the baseline refuses with the way out (a `migrations/<dialect>` directory, or a header).

`rush gen migration` writes `-- dialect: <dialect of DATABASE_URL>` and writes to the directory that `rush db migrate` reads for it. A file that an older onrush wrote has no header: it is neutral, not wrong.

### 2.2 One rebuild for every SQLite change that needs it

The differ already rebuilt a table for a missing key. The reasons for a rebuild are now: a missing key, a NULL-ability drift, a key-action drift. The new table comes from the models, so it has the right constraints. A column that becomes `NOT NULL` gets a commented `UPDATE … WHERE … IS NULL` at the start of the rebuild. It is a comment because only the person knows the value. The copy fails on a `NULL`, and the transaction of the file rolls back: the table stays as it was. The same exceptions as before apply (triggers, columns that no model declares).

### 2.3 Key-action drift

`LiveForeignKey` reads `ON DELETE` (SQLite `pragma_foreign_key_list.on_delete`, PostgreSQL `pg_constraint.confdeltype`) and the constraint name (PostgreSQL). A key that matches by columns and parent, but not by action, is drift. PostgreSQL drops the live constraint by its name and adds the model key (`NOT VALID`, then `VALIDATE`). The old constraint is rebuilt from the catalog for the down file: `TableChanges.restore_keys`. SQLite rebuilds the table. The boot check does not warn about it: the app has run like this before.

### 2.4 `mark-applied` reads more of the file

`file_shape` now keeps, for each table, the NULL-ability of the columns that the file creates, adds or alters, and the keys that it creates (inline `REFERENCES`, `FOREIGN KEY`, `ADD CONSTRAINT`). It follows `DROP CONSTRAINT`, `SET/DROP NOT NULL`, renames and drops. A primary key column is left out: the backends differ. `--force` and `--catch-up` are unchanged. Rejected: a full SQL parser. The reader stays a small word scanner over the statements that onrush and its generators write, and it ignores what it does not know.

A file older than the database can raise a false alarm: a later file may have tightened a column that an earlier file created nullable. The same holds for a dropped column today. `--force` is the answer.

### 2.5 Wording

The NOT NULL uuid hint says what is true: the plan stops at the first such column, so the next `rush db diff` can plan the rest. A `postgres://` URL in a build without the driver is a named error that says to enable `onrush/postgres`. The text still holds Toasty's message, because the test lanes skip on it.

## 3. R4-25: two directories, two runs

`rush db diff` reads one live database. An app with `migrations/` and `migrations/postgres/` needs one run for each. Done now: after `db diff` writes a file, it names the directory of the other dialect and says to run it there too.

Not done (future work): `rush db diff --dialect postgres` that plans without a live database of that dialect. Two designs:

- **From the models against an empty schema.** This is the baseline, not a diff. It cannot know what the last migration did.
- **From the models against a shadow schema** that is built by applying the existing files of the directory to a scratch database. This needs a PostgreSQL server for the shadow, so it removes no live database from the flow, and it needs a reader of the files that is as good as a database.

Neither is cheap and safe, so the reminder and the CI advice (test on PostgreSQL) stay.
