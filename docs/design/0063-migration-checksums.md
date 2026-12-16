# ADR 0063: Migration checksums

Status: accepted (0.37).

## Context

The ninth dogfood run (R9-1) appended a statement to a migration file that was applied already. `rush db status` and `rush db migrate` said nothing ("nothing to apply (3 already applied)"). The database ran the old text, and the file said something else. A new database that applies the files gets a different schema than the old one.

## Decisions

1. **The ledger records a checksum for each file.** The column is `schema_migrations.checksum TEXT`, nullable. The value is the SHA-256 of the file text as lowercase hex, with `\r\n` and a lone `\r` read as `\n`. A checkout on another platform gives the same value. The text includes comments: a change of a comment is a change of the file.
2. **Every writer of the ledger records it:** `migrate`, `mark-applied` (also `--force` and `--catch-up`) and `baseline`. `rollback` removes the row.
3. **`migrate` refuses before it applies anything** when a recorded checksum differs from the file. The refusal is a plain `error:` line (`Error::refusal`) that names each file and the two ways out. `build_app` calls the same function, so the boot refuses too. We did not make it a warning: the point is that an edit is never silent, and a warning in a deploy log is silent.
4. **`status` reports and does not fix.** `MigrationStatus::modified` is true when a checksum is recorded and differs. A row with no checksum is never modified. `status` takes no lock and writes nothing.
5. **An old ledger upgrades in place.** `migrate` runs `CREATE TABLE IF NOT EXISTS` (new shape), then adds the column if the ledger lacks it (`pragma_table_info` or `information_schema`, then `ALTER TABLE .. ADD COLUMN`). It does this inside the migration lock, so replicas that boot together upgrade once. A NULL checksum is filled from the file as it is now, after the refusal check, and `MigrateReport::checksums_recorded` names the versions. This trusts the files at that moment: an edit that came before the upgrade cannot be found.
6. **One new command, `rush db rehash <version>` (`migrations::rehash`).** It replaces the checksum of one recorded version with the checksum of its file. It is the way out for a deliberate edit. We did not add a flag to `migrate` or `mark-applied`: `mark-applied` refuses a recorded version, and a flag on `migrate` would let a deploy script skip the check for every file. A `rehash` names one version and runs by hand.
7. **A down file is not checksummed.** `rollback` reads it when it runs, and it fails or succeeds on its own text.
