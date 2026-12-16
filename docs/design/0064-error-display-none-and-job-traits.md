# ADR 0064: Readable validation errors, quiet `none`, job traits in the prelude

Status: accepted (0.38).

## Context

The tenth dogfood run found four small surprises. `?` on an `Error::Validation` in a seed printed `validation failed` and nothing else (R10-s1-1, R9-4). An `Option<SafeHtml>` printed `none` in a page (6.10). `ctx.enqueue(..)` needed an import of a trait that the prelude lacked (R10-s4-1). `rush db rehash` took only the full file name (R10-s4-2).

## Decisions

1. **`Display` of `Error::Validation` lists the fields.** The format is `validation failed: <field>: <message>, <message>; <field>: ..`. It is cut at 300 characters, with `(and N more field(s))`. It prints messages and never input values, so a `private` or `Secret` value cannot reach a log. We did not change `Debug` (it printed the fields already) or any wire output.
2. **The template engine prints nothing for `none`.** We set a minijinja formatter on the base environment. Stock minijinja prints a word (`none`, and `None` in later versions). The formatter calls the stock escape formatter for every other value, so escaping does not change. We did not special-case `SafeHtml`: the cause is the generic `none` output, not the type.
3. **`ActionJobs` and `TxJobs` are in the prelude with the `jobs` feature.** A method of a trait needs the trait in scope, and the names do not clash with other prelude items. We did not make the methods inherent: `onrush-orm` cannot depend on `onrush-jobs`.
4. **One resolver reads every `<version>` of `rush db`.** It takes the full name, a `.sql` file name, or a prefix that fits exactly one file and is at least as long as its timestamp. A shorter prefix names nothing: `mark-applied --force` writes the ledger with no check, so `2` must not pick the only file by chance. A prefix that fits several files is a refusal that lists them. The CLI prints the full name it resolved. `rollback` takes a count, not a version.
5. **`rush routes` boots on `sqlite::memory:` when `DATABASE_URL` is unset.** A set variable is kept. `rush db` commands still use `sqlite:rush.db`: they are meant to touch a database.
