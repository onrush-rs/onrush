# ADR 0065: Scaffold and test-boot fixes of the tenth run

Status: accepted (0.38).

## Context

The tenth dogfood run (slots s1 and s5) found small faults in what `rush new` and `rush gen` write, and in the output of a test boot.

- **R10-s5-1.** A scaffolded app builds the password-hash crates unoptimised in dev. The generated auth tests took 36 s. With `opt-level = 3` for `argon2` and `blake2` they took 5.4 s. The onrush workspace already sets both.
- **R10-s1 5.9.** The commented dev-mailbox lines of `src/lib.rs` mounted the pages with `PolicyRouter::browser` and built a mailer that nothing used (`_mailer`). `docs/src/mailers.md` says to mount the pages outside the browser pipeline and to build the managed mailer from the mailbox.
- **R10-s1 noise.** `cargo test` of an app printed `info` lines of the ORM ("building database schema") because the test filter was `warn` for onrush crates only.
- **R10-s1 N13g.** A `#[rush(scale = 2)]` column is plain `NUMERIC` in the PostgreSQL baseline and diff.

## Decisions

1. **The scaffold optimises `argon2` and `blake2`.** `rush new` writes `[profile.dev.package.argon2]` and `[profile.dev.package.blake2]` with `opt-level = 3`. (Changed in 0.39: `rush new` no longer writes them, because cargo warns about a profile for a package that is not in the graph. Only `rush gen auth` adds them.) `argon2` is the only hash that the `auth` feature pulls in (`blake2` is its inner hash; `sha2` is cheap). `rush gen auth` adds both tables to an older app. It adds a table only when none exists for that crate, so a re-run changes nothing and an app setting is kept. It prints one note. Cargo ignores the profiles of a workspace member, so in a member `rush gen auth` edits nothing and prints the two tables to add to the workspace root.
2. **The dev mailbox is two commented steps.** Step 1 sits at `rush:manage`, before `startup()`: build the `MailboxAdapter` and manage `Mailer::new(mailbox.clone()).with_default_from(..)`. Step 2 sits in the `if in_dev` block: merge `mailbox.routes("/dev/mailbox")` with `PolicyRouter::independently_authenticated`. The app has one mailer. `mailers.md` shows the same two steps.
3. **Boot errors open with the action that fits.** The missing-column and missing-index errors say "managed by migrations" and name `rush db diff` first when the database has a ledger (`schema_migrations`). Without a ledger they keep the `sync_schema` text. The generated migration header and the `rush db diff` output name only `rush db migrate`.
4. **A test boot is quiet.** In `Environment::Test` the default filter is `warn` for every crate. Warnings and errors show. `RUST_LOG` still overrides it.
5. **`NUMERIC` keeps no `(precision, scale)`.** We did not emit `NUMERIC(p, s)`.
   - onrush enforces the scale on every write path (`too_many_decimals`, padding), so the database cannot hold a value with another scale that onrush wrote.
   - A type change would touch every existing PostgreSQL database. `rush db diff` would need to plan an `ALTER COLUMN … TYPE` for an old column, and `check_schema` would need to accept both forms. A narrower `NUMERIC(p, s)` can also fail a rewrite on a value that another writer put there.
   - The model has no precision (only a scale), so `p` would be a guess.
   - The risk is high and the gain is low. The finding is closed as "kept, and documented".

## Consequences

- The auth tests of a new app run at the optimised speed. An app of 0.37 gets the tables from `rush gen auth` or by hand.
- A person who uncomments the mailbox lines gets a working `/dev/mailbox` and one mailer. The mailer has a `default_from`: the auth mails carry no sender, and without it every one fails with "email has no sender". `rush gen mailer` after step 1 finds `app.manage(mailer)` and adds no second mailer.
- An app that relied on `info` lines of the ORM in test output sets `RUST_LOG=info`.
