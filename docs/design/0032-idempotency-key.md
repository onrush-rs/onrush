# ADR 0032 — `Idempotency-Key` on JSON writes and MCP tools

- Status: **accepted** (2026-12-10), as part of the third dogfood run fixes.
- Evidence: `scratch-pos3/COMPARISON.md`, missing feature 4. A till retries a `POST`
  over a bad network, and the sale must not happen twice.

## 1. Context

A client cannot tell a lost request from a lost response. It retries. For `GET` this is safe. For a
`POST` that creates a sale, a retry sells twice. The POS app wrote a unique `receipt_no` column to
guard against it. That guard is per resource and per app, and it answers a retry with a `409`
instead of the first result.

The IETF draft `draft-ietf-httpapi-idempotency-key-header` and the API of Stripe name one fix:
the client sends an `Idempotency-Key` header. The server runs the write once and keeps the
response.

## 2. Decision

### 2.1 Semantics

- The store key is the **actor**, the **key**, the **method** and the **path**. Another user
  with the same key has another entry. The same key on another path is another request.
- The first request with a key runs. Its response (status, body, `Content-Type`, `Location`) is
  stored.
- A retry with the same **fingerprint** gets the stored response and the header
  `Idempotent-Replayed: true`. The fingerprint is a hash of the body, the query and the content
  type.
- The same key with another fingerprint is `422` (`idempotency_key_reused`).
- A retry while the first request runs is `409` (`idempotency_key_in_flight`, with
  `Retry-After: 1`).
- A claim with no response that is older than `IdempotencyConfig::in_flight_timeout` (5 minutes by
  default), or that a server error left behind, is `409` (`idempotency_key_outcome_unknown`, with no
  `Retry-After`). See 2.4.
- A key is 1 to 255 visible ASCII characters. Another value is `400` (`idempotency_key_invalid`).
- A key expires after `IdempotencyConfig::ttl` (24 hours by default). A request with an expired
  key runs as a new request. A claim in flight lives for at least `in_flight_timeout`, also with a
  shorter `ttl`, so a short `ttl` cannot let a retry run beside the first request.
- What happens after the handler answers depends on the status (`idempotency::outcome`):
  - **Store**: `2xx`, `3xx` and `4xx`, except `408`, `425` and `429`. These are final answers.
  - **Release**: `425`, `429` and `503`. They say "try later". `425` and `429` come before the
    work. onrush answers `503` when the database is busy, the pool is empty, or the database ended
    the transaction (deadlock, serialization), and each of these rolls the write back.
  - **Unknown**: every other status (`408`, `500`, `502`, `504`) and a panic. The claim is kept
    with the state `unknown`. See 2.4.
- A caller with no identity (anonymous) gets no idempotency. The key has no owner to scope it to,
  and a shared scope would leak one caller's response to another. The header is ignored for it.

### 2.2 Opt in for each mount

`JsonApi::new().idempotency(IdempotencyConfig::default())` and `Mcp::new(..).idempotency(..)`.
The default is **off**.

- The feature needs a table. A default that needs a table would break every existing app at boot.
- It changes the behaviour of a retry from "run again" to "replay". An app should choose that.
- `IdempotencyConfig::required(true)` makes a missing key on a write a `400`.

### 2.3 Storage

- The table `onrush_idempotency_keys` belongs to onrush. It is created like the table of the jobs:
  `onrush::json::idempotency_sync_schema(&repo)` (also `onrush::mcp::idempotency_sync_schema`)
  once at boot, next to `repo.sync_schema()`. The migrations differ ignores it.
- Raw SQL that is portable across SQLite and PostgreSQL. `scope` (a SHA-256 hex of the
  actor, key, method and path) is the primary key. Times are `BIGINT` milliseconds.
- The claim is one `INSERT .. ON CONFLICT (scope) DO NOTHING`. Two parallel requests cannot both
  win. An expired entry is taken over with a compare-and-swap on its `expires_at`.
- Expired rows are deleted by the way: about one claim in 64 prunes. `idempotency_prune(&repo)`
  is public for a scheduled job.

### 2.4 The guarantee, and its window

The brief asked for the claim in the **same transaction** as the write. That is not possible
here, and this ADR says why.

- A JSON handler calls repo verbs (`create`, `update`, `run`). Each opens its own transaction
  inside the verb. A middleware that wraps the handler does not own that transaction. To put the
  claim inside it, every verb and every action would need a transaction that the caller passes in.
  That is a different change, and it would still not cover a typed action that calls an external
  system.
- So the claim is committed **before** the write. The response is stored **after** the write
  commits. Two commits, with the write between them.

What this gives:

- **Before the key expires, a write runs again only after a "release" answer.** The claim is
  committed first. A retry after a crash, a client that hangs up, or a parallel request finds the
  claim.
- **A response is never stored for a write that did not commit.** The response is stored only
  after the handler returns.
- **A finished write always has a stable answer.** A response that is too large to keep, or that
  is not UTF-8 text, is stored as a marker: its status and the header
  `Idempotent-Response-Omitted` (`too-large`, `not-text`, or `unreadable` when the body stream
  failed). The first client gets the whole response. A retry gets the marker. An earlier draft
  released the key in this case, and a retry wrote a second time.

Why a `500` does not free the key. A `500` can come after the write committed: the response failed
to serialize, an action returned an output that the edge did not expect, or the connection broke
during `COMMIT`. The status alone cannot tell this case from a rollback. Stripe stores a `500` and
replays it. The brief for this change asked not to store a `5xx`, because a server error is not a
final answer. So onrush keeps the claim with the state `unknown` and stores no response. A retry
gets `409` (`idempotency_key_outcome_unknown`). It must read the state, and send a new key if the
write did not happen.

Why a `503` frees the key. onrush answers `503` only from the database layer: a busy SQLite, an
empty pool, a lost connection, a timed-out transaction, a deadlock or a serialization failure.
Each of these ends the transaction before it commits, except a connection lost during the
`COMMIT` itself. That case is rare, and its outcome is unknown to the database client too. This
ADR accepts it: it is the one known path where a retry can run a committed write again before the
key expires. A route of the app that answers `503` after its write commits has the same risk.

The window:

- If the process dies **between** the claim and the commit of the write, the key stays claimed
  and no write happened.
- If the process dies **between the commit of the write and the store of the response**, the write
  happened and the key stays claimed.
- If the store of the response fails (a database error), the same happens. onrush logs it.

In each case a retry gets `409` (`idempotency_key_in_flight`, `Retry-After: 1`) until
`in_flight_timeout` has passed since the claim, and then `409`
(`idempotency_key_outcome_unknown`) until the key expires. The client cannot tell the first case
from the second. It must read the state (for example `GET`) before it uses a new key. The two
codes make the stuck state visible: a client stops its retry loop at
`idempotency_key_outcome_unknown`, where `Retry-After` would make it spin for a day. A request that
runs for longer than `in_flight_timeout` also shows `idempotency_key_outcome_unknown` to a retry.
It still stores its response when it ends, and later retries replay it.

The choice is "at most once" over "at least once". For a sale, a duplicate is worse than a
blocked retry. The expiry bounds the block.

Two smaller limits:

- `complete` matches the scope and the state `in_flight`, not the claim itself. A request that
  runs for longer than both `ttl` and `in_flight_timeout` can lose its claim to a retry, and then
  both store a response. The defaults (24 hours, 5 minutes) make this theoretical.
- A replayed response is the one stored when the first request ended. A role or a row that
  changed since then does not change it. The key, the actor and the expiry bound this.

A client that **hangs up** does not open this window on the JSON API: the layer runs the handler
in its own task, so the write finishes and its response is stored even if nobody waits for it.
On MCP the call runs on the request task. A client that leaves while the call runs drops the
call, and the key stays claimed until it expires, because the work may be partly done.

### 2.5 Where the layer sits

- JSON: a middleware over the whole router of the `JsonApi`, inside `api_pipeline`. It needs the
  session and the `AppState`. `pipeline` now puts a clone of the state in the request
  extensions. The layer is also public (`onrush::web::idempotency::layer`), so a hand-written
  route can use it.
- It covers `POST`, `PUT`, `PATCH` and `DELETE` of the mount: CRUD, typed actions, collection and
  many actions, because they are all routes of the same router.
- The layer reads the request body (limit 2 MiB) and the whole response body. A response over
  `max_response_bytes` (1 MiB) is returned in full and stored as a marker (2.4). The JSON API
  builds each body in memory, so the buffer adds no new peak. A hand-written route that streams a
  large body under the layer is buffered.
- `pipeline` puts a clone of `AppState` in the request extensions. `AppState` is one `Arc`, so the
  clone is one reference count for each request, and it is dropped with the request. A handler
  could already reach the state through `State`. Nothing in onrush serializes the extensions.

### 2.6 MCP: the key is in `_meta`

MCP has no header for it, and the HTTP header would apply to the whole POST, not to one call. The
two places for a per-call key are an argument and `params._meta`.

- A tool argument shows in every tool schema. A model can see it, invent it, or reuse it. It
  changes the arguments that onrush validates, and a client that checks the schema strictly would
  refuse a key it did not know.
- `params._meta` is the place that the protocol defines for metadata about a request. The modern
  protocol already puts the version and the client capabilities there. The host of the model sets
  it, as it does for a retry. It is in no schema.

So the key is `params._meta["idempotency-key"]`. A replayed result carries
`_meta["idempotent-replayed"] = true`. A read-only tool ignores the key. The scope is the caller,
the key, `tools/call` and the tool name.

- **Store**: a result that is not `isError`. A result over `max_response_bytes` is stored as a
  marker (`_meta["idempotent-response-omitted"] = "too-large"`, a short text and no structured
  content).
- **Release**: an `isError` result with a public message (a validation failure, a refusal, not
  found), a JSON-RPC error other than `-32603`, an input request (MRTR) and a refusal because the
  server is busy. A tool error is not an HTTP status, so there is no `4xx` to keep. onrush raises
  these before the write, or the write rolled back.
- **Unknown**: an `isError` result that hides a server error (`internal error`, or a result that
  failed to serialize after the tool finished), a JSON-RPC `-32603`, and a timeout. These can come
  after the write committed.

A custom tool that writes and then returns a public error frees the key, and a retry writes again.
onrush cannot see the write. The MCP chapter says so.

### 2.7 OpenAPI

A mount with `idempotency(..)` adds to every write operation the header parameter
`Idempotency-Key` (`required` follows the config), the response header `Idempotent-Replayed` on
each `2xx`, and the `409` and `422` answers.

## 3. Rejected

- **A default of on.** See 2.2.
- **The claim in the same transaction.** See 2.4.
- **Storing `5xx`.** Stripe stores and replays a `500`. The brief for this change asked not to:
  a server error is not a final answer, and a replayed `500` hides a later success. onrush keeps
  the claim as `unknown` instead (2.4), so the write still does not run twice.
- **Freeing the key after a `500`, a panic, or a response too large to keep.** Each can follow a
  committed write. An earlier draft did this, and a retry wrote twice.
- **A `_meta` plus a header on MCP.** Two places for one value invite a mismatch.
- **Keys with no actor scope.** A key would be a bearer of another caller's response.

## 4. Consequences

- A new table that an app creates once. The apps that do not call `.idempotency(..)` see no
  change, except that the request extensions hold an `AppState`.
- The CORS default allows the request header `Idempotency-Key`.
- Tests: `crates/onrush/tests/idempotency.rs` (replay, mismatch, `409`, expiry, a short `ttl`, the
  in-flight timeout, isolation by actor, a client that hangs up, `500`, `503`, a panic, a response
  too large to keep, OpenAPI, and on MCP an internal error after a write, a timeout and a large
  result), run on SQLite and, with `TEST_DATABASE_URL`, on PostgreSQL.
