# ADR 0034 - Order numbers, CSV export and a per-token rate limit

- Status: **accepted** (2026-12-10), as part of the third dogfood run fixes.
- Evidence: `scratch-pos3/COMPARISON.md`, section E, missing features 10 and 13.

## 1. Context

A shop needs "order 1042": a short number that a person reads out. The POS app used the uuid and
a hand-made counter, which two tills could read at the same time. The same app needed a CSV of a
list for the accountant, and a limit for each API token. It had none of the three.

## 2. Decision: `#[rush(sequence)]`

A resource has a column that the server numbers 1, 2, 3, and so on:

```rust
#[rush(sequence(scope = shop_id))]
number: i64,
```

`#[rush(sequence)]` counts for the whole table. `scope = column` counts for each value of the
column. The column is an `i64`. It implies `readonly`: no client sends it and no form shows it.

### 2.1 Gap-free, not gap-allowed

**Chosen: gap-free.** The number is taken inside the transaction of the create. A create that
fails (a validation rule, a unique key, a policy, a lost connection) rolls the counter back too.
So an invoice series has no hole that the create caused.

Rejected: a database `SEQUENCE` or an auto-increment. They never roll back, so every failed
create leaves a hole. An auditor asks about each hole. A database sequence also has no scope.

The price is that two creates in one scope run one after the other. The second waits until the
first commits or rolls back. A busy till makes a few creates for each second, so this is cheap. A
scope with a heavy write load should not use a sequence.

A `destroy` does not give a number back. The row is gone and its number stays unused. That is a
hole that a person caused, and it is the normal rule of an invoice series. A soft-deleted row keeps
its number.

### 2.2 The counter table

onrush owns one table, `rush_sequences` (`onrush::orm::sequence::RushSequence`): a text key and
the last number. The key is `{table}.{column}` or `{table}.{column}:{scope value}`.

It is a normal Toasty model. The repo registers it when a registered resource has a sequence. So
`sync_schema`, `rush db baseline`, `rush db diff` and the boot checks know it. An app with no
sequence has no extra table.

Rejected: a table that is created with raw SQL (as `onrush_jobs` is). The migration tools would
not see it, and an app with a ledger would boot without the table.

### 2.3 One statement takes the number

```sql
INSERT INTO rush_sequences (name, value) VALUES ($1, 1)
ON CONFLICT (name) DO UPDATE SET value = rush_sequences.value + 1
RETURNING value
```

It works on SQLite (3.35 and later) and on PostgreSQL. On PostgreSQL the update locks the row until
the transaction ends. On SQLite the write transaction holds the one write lock.

The statement runs in the funnel of every create (`write::create`), on the executor of the insert.
A create that is not in a transaction (`Repo::create`, `ActorRepo::create_with`, and so on) opens
one when the resource has a sequence. A create that is already in a transaction (a collection
action, `TxRepo::create`) joins it. So no path can take a number outside the transaction of its
insert. A `put` of the column is replaced: the server owns the number. `write::create` refuses
(`500`) a sequenced create that is not in a transaction, so a new path that forgets cannot hand
out a number that a failed insert keeps.

### 2.4 The number and the scope do not move

An update that writes the number or the scope column is a `500` that names the column, on every
update path (`update`, `update_with`, actions, `update_all`). The scope column must be one that the
server sets: `readonly`, `actor` or `parent`. The derive refuses a scope column that a client can
write.

The reason is the gap-free counter. A row that moves to number 7 (or to another scope that is at
6) holds a number that the counter has not given yet. The next create in that scope takes 7, the
unique index refuses it, the create rolls back, and the counter rolls back to 6 with it. Every later
create in that scope then fails the same way. A raw `UPDATE` or `INSERT` outside onrush can do the
same, and the guide says so.

### 2.5 The database refuses a repeat

The derive makes the unique index a compile error to forget. `#[rush(sequence)]` needs `#[unique]`
on the column. `sequence(scope = shop_id)` needs the struct attribute `#[unique(shop_id, number)]`.
The counter never repeats a number, so the index is a second wall: it stops a raw `INSERT`, a
restored backup and a second writer that skips the counter.

### 2.6 A prefix or a format is the app's

`#2026-0042` is a template (`"#{{ year }}-{{ '%04d' | format(number) }}"`), not a framework
feature. The framework stores the number only.

## 3. Decision: CSV export

`GET {list}?format=csv` on the JSON API and on a derived index answers `text/csv`.

### 3.1 `?format=csv` is the primary spelling

A plain link can carry a query parameter, and a `Download CSV` link must work in a browser with no
script. A header cannot be set from a link. `Accept: text/csv` also works on the JSON API (a
program sets headers with no effort). The query wins when both are present. The derived index
reads the query only: its `Conn` has no request headers.

`format` is `csv` or `json`. Another value is a `400`.

### 3.2 The same rows

The export reads through the same gate and the same read scope as the JSON list: the edge policy,
the owner rule or `#[policy(read)]`, and the parent of a nested mount (a hidden parent is a `404`
before the first byte). It takes the `filter[..]` and `sort` parameters of the JSON list, and it
ignores `page` and `per_page`. The derived index lists newest first (a `created_at` column) and
the export does the same, unless `sort` says otherwise.

### 3.3 The columns

The columns are the columns that the JSON list shows and a client can query: the key, every
writable and `readonly` column, the owner column and the timestamps, in declaration order.

- A `#[rush(private)]` column never appears. Neither does a relation, the soft-delete marker, a
  `skip` column and an attachment key. The last two are in the JSON of a record. They are left out
  of the file so that the header is the same for an empty result and for a full one. A download
  of an attachment goes through its own route.
- `hide(..)` does not apply. It changes the HTML pages only (ADR 0028), as it does not change
  JSON.
- A date-time column is epoch seconds, as in JSON. A `Decimal` is its exact text. A boolean is
  `true` or `false`. `NULL` is an empty cell.
- The header row shows the `#[rush(title)]` of a column when it has one, and the column name
  when it has none. `?headers=names` shows the names for a program that reads the file. A title
  is written for a person, and a person opens a CSV in a spreadsheet. A program that needs stable
  names asks for them.

### 3.4 Streamed, with a maximum

The export reads 500 rows at a time and writes each window to the body. The table is never in
memory. There is no page cap. The hard maximum is `onrush::web::csv::MAX_ROWS` (100,000 rows).
The count and the first window run before the response starts. An export over the maximum is a
`400` that asks for a `filter[..]`, before the first byte. A failure after the first byte ends the
body with an error, so the client sees a broken download and not a file that looks complete.

The windows page by key (keyset), not by `OFFSET`. Each window reads the rows after the last row
of the window before it, in the order `(sort column, primary key)`: `c > v OR (c = v AND id > k)`
(`<` for a descending sort). A nullable sort column keeps its `NULL` rows in one block, at the end
of an ascending sort on PostgreSQL and at the start on SQLite, and the filter follows that block.
So a row that another writer inserts or deletes during the download does not make another row
repeat or go missing (an `OFFSET` window would shift by one row). The export is not one
snapshot: a row that changes during the download shows the values that its window read. A single
read transaction for the whole download would hold a pooled connection (on SQLite, the database)
for as long as a slow client reads, so it is not used.

### 3.5 CSV injection

A text cell that starts with `=`, `+`, `-`, `@`, a tab, a carriage return or a line feed gets a
leading `'`, so a spreadsheet does not run it as a formula (the OWASP rule). The check looks past
leading spaces and also takes the full-width `＝ ＋ － ＠`. A cell that is a plain number keeps
its sign, so `-12.50` stays a number. Quoting follows RFC 4180: a cell with a comma, a quote or a
line break is in quotes, and a quote is doubled. Lines end with CRLF. There is no byte order mark.
The response has `Cache-Control: no-store` and `Content-Disposition: attachment`.

## 4. Decision: a per-token rate limit

`RateLimit` already counts requests for each client address. Its key is private, so a limiter for
each API token needed a copy of the middleware.

`RateLimit::keyed_by(f)` returns a `KeyedRateLimit`. `f(headers)` returns the key, or `None` for a
request with no key. `None` falls back to the client address, so no request is unlimited.
`keyed_rate_limit_layer` is the middleware. `bearer_token_key` is the key of an
`Authorization: Bearer` request: `token:` and 128 bits of the SHA-256 of the token, so the table
never holds a token. The recipe is in the JSON chapter and in the chapter on rate limiting.

A limiter by token is no defence against a client that sends a new random token for each request:
each one is a new key, and enough new keys push the oldest key (a real token that spent its budget)
out of the bounded table. The recipe puts a limiter by address in front of it. Each limiter has its
own bounded table.

## 5. Consequences

- No breaking change. `Resource::rush_sequence` has a default. `Registered` gets a field that only
  the derive writes.
- An app that uses `rush db` migrations runs `rush db diff` after the first `#[rush(sequence)]`
  column: the plan creates `rush_sequences` and the column.
- A create of a sequenced resource takes a transaction. On SQLite that is the write lock, as for
  any transaction.
- `rush gen resource` has no sequence type. Write the attribute by hand (it is a derive-only key).
- CSV export is not in MCP. A tool result is a page, and an agent can page.
