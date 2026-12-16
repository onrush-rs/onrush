# JSON API (onrush-json)

The `onrush-json` extension crate generates a full JSON CRUD API from a `Resource`. You
write no handler code for each endpoint. It is the Rust analogue of AshJsonApi in Elixir.
Add the dependency and you get JSON endpoints.

## Add the dependency

onrush is not on crates.io yet. Depend on it from git. Pin it to the same revision as
the rest of your app. `rush new` writes `rev = "<sha>"`. A release tag also works:

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["json"] }
```

## Mount the API

```rust
use onrush::prelude::*;
use onrush::json::{JsonApi, JsonResources};
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[rush(readonly)] published: bool }
# #[onrush::resource]
# struct Comment { #[key] #[auto] id: Uuid, #[rush(required)] body: String }
# fn wire(state: AppState) {
let api = Router::new()
    .merge(JsonApi::new().resource::<Post>("/api/posts").resource::<Comment>("/api/comments").into_router())
    // Discovery: every registered resource's schema in one endpoint
    .json_schema_index("/api/_schema")
    // REQUIRED: install an authorization Policy.
    // Without one, every data request is denied (403) — secure by default.
    .layer(Extension(onrush::web::authz::shared(AllowAll)));
// Mount the group in the API pipeline. `PolicyRouter::api` also certifies it for strict mode.
let router = PolicyRouter::api(api, state.clone());
# }
```

`Extension` is in the prelude. Apps have no direct `axum` dependency.

`PolicyRouter::api` (not `PolicyRouter::browser`) is correct for JSON routes. It applies `api_pipeline`. It loads the session.
It enforces CSRF only when a session cookie is present. By default, it renders again the
`?`-bubbled errors (including CSRF `403` responses) as a **JSON envelope**, not as an HTML
error page. The `Accept` header of the request negotiates this.

A path that no route matches has no API group of its own. When you merge `PolicyRouter` groups, the
router that holds a browser group (or an `independently_authenticated` one) answers that path.
An API-only group answers it only when every merged group is an API group. The order of `merge`
calls does not matter. So `GET /nope` with no `Accept` header gets the HTML error page in an app
that mounts both `PolicyRouter::browser` and `PolicyRouter::api`. This is also true for a path
under the prefix of an API group, such as `GET /api/nope`. A client that sends
`Accept: application/json` gets the JSON envelope. A route of an API group answers its own `405`
in JSON. A `.fallback(..)` that you set on a raw router answers every unmatched path, whatever the
order.

## Generated endpoints

`JsonApi::new().resource::<Post>("/api/posts")` mounts these routes:

| Method | Path | Action | Notes |
|---|---|---|---|
| `GET` | `/api/posts` | list | Returns a **page**: `{"items": [...], "meta": {...}}` |
| `POST` | `/api/posts` | create | Body: JSON object; returns `201 Created` |
| `GET` | `/api/posts/{id}` | show | Returns the record or `404` |
| `PUT` | `/api/posts/{id}` | update | Body: JSON object |
| `PATCH` | `/api/posts/{id}` | update | Same as PUT |
| `DELETE` | `/api/posts/{id}` | destroy | Returns `204 No Content` or `404` |
| `POST` | `/api/posts/{id}/{action}` | typed action | One route per [typed action](#typed-actions); returns the updated record |
| `POST` | `/api/posts/{action}` | collection action | One route per [collection action](#collection-actions); returns `201` and the created record |
| `GET` | `/api/posts/schema` | schema | The resource's `ResourceSchema` as JSON |

A resource that declares `#[rush(operations(..))]` mounts only the listed verbs. A request for another verb is a `405`, and `/schema` and the OpenAPI document do not list it. See [Choose the operations that the edges expose](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#choose-the-operations-that-the-edges-expose).

### A read-only mount

`JsonApi::resource_read_only::<R>(base)` mounts the read routes only: `GET {base}`,
`GET {base}/{id}` and `GET {base}/schema`. Create, update and destroy answer `405`. A typed
action has no route. `/schema` and the OpenAPI document list only what the mount serves. Use
it for a public catalogue. Reads still follow the scope of the resource and an installed
edge `Policy`. Other mounts of the same resource are not affected.

```rust
# use onrush::prelude::*;
use onrush::json::JsonApi;
# #[onrush::resource]
# struct Product { #[key] #[auto] id: Uuid, #[rush(required)] name: String }
let api = JsonApi::new()
    .resource_read_only::<Product>("/api/catalogue")   // the public side
    .resource::<Product>("/api/admin/products");        // the staff side
```

`#[rush(operations(..))]` narrows every edge at once. A read-only mount narrows one mount.

`json_schema_index("/api/_schema")` lists the schema of every registered resource.
`JsonApi::openapi("/api/openapi.json")` serves an OpenAPI 3.1 document for its mounted API
(see [OpenAPI document](#openapi-document)).

## Pagination, sorting, and filtering

`list` never returns an unbounded array. It returns a page. The page has the metadata that
a client needs to build "page X of Y" and prev/next controls:

```json
{
  "items": [{"id": 1, "title": "Hello", "published": true}],
  "meta": {
    "page": 1, "per_page": 25, "total": 42,
    "total_pages": 2, "has_prev": false, "has_next": true
  }
}
```

The query parameters are below. The framework validates every field name against the
schema of the resource before it reaches the database. An unknown field, a bad value or an
unsupported operator gives a `400` that names the problem. The client never gets a raw ORM
error or a `500`:

| Param | Example | Notes |
|---|---|---|
| `page` | `?page=2` | 1-based; default `1` |
| `per_page` | `?per_page=50` | Default `25`, capped at `100` (silently, not rejected) |
| `sort` | `?sort=views` / `?sort=-views` | One field; `-` prefix for descending |
| `filter[field]` | `?filter[published]=true` | Exact match; repeat for more fields, AND-combined |
| `filter[field][contains]` | `?filter[title][contains]=rust` | Text fields only: case-insensitive substring match (`%`, `_` and `\` in the value are literal); ASCII-only case folding on SQLite |
| `filter[field][ne]` | `?filter[status][ne]=draft` | Not equal, on any field |
| `filter[field][gt]`, `[ge]`, `[lt]`, `[le]` | `?filter[price][ge]=5&filter[price][lt]=10` | Number, `Decimal`, `#[rush(decimal)]` and `datetime` fields. A range is two parameters |
| `filter[field][in]` | `?filter[qty][in]=1,5,10` | Any field. A comma-separated list of 1 to 100 values. A value cannot contain a comma |
| `format` | `?format=csv` | `csv` answers a CSV file, `json` (the default) a page. See [CSV export](#csv-export) |
| `headers` | `?format=csv&headers=names` | CSV only: the header row shows the column `titles` (the default) or the raw column `names`. `names` adds no label column |

```sh
curl "/api/posts?filter[published]=true&sort=-views&per_page=10&page=2"
```

The value of a filter has the type of the field, the same text that a form takes:
a `datetime` field takes `2026-07-04T12:00`, a date (`2026-07-04`) or epoch seconds,
a `#[rush(decimal)]` field takes major units (`12.34`), and a `Decimal` field takes exact decimal text.
A value that does not fit, `NaN`, or an operator that the type lacks (`gt` on text) is a `400` that names the filter.
SQLite and PostgreSQL give the same answers, also for a `Decimal` column.
The OpenAPI document lists one query parameter per field and operator, with the type of the field.
The MCP list tool takes the same operators as `{"filter": {"price": {"ge": "5", "lt": "10"}, "qty": {"in": [1, 5]}}}`.

`sort` and `filter[field]` reach further than the set of writable fields that a `POST` or
`PATCH` body accepts. These columns are also queryable:

- the `#[key]` column,
- the owner column of `#[rush(actor)]`,
- the framework-managed timestamps.

So `?sort=-id` and `?sort=-created_at` work. These are the two most common "newest first"
orderings. None of those three columns is mass-assignable.

Two kinds of column stay off-limits everywhere, including here:

- `#[rush(private)]` columns. Sorting by a secret column would leak information about it
  through the order of the response, even if the app never serializes its value.
- The `#[rush(soft_delete)]` marker column. Every read already excludes soft-deleted rows
  unless the query opts in to see them. A filter on the marker would validate and then
  always return nothing.

A column with `#[rush(read_if = path::fn)]` is off-limits for a viewer that the function refuses
(0.33). `sort` and `filter[..]` answer `400` with the text of an unknown field, and the list of
known fields leaves the column out. So a client cannot probe a hidden value. See
[Field read rules](authorization-actors.md#field-read-rules).

`#[rush(hide(..))]` is layout for the derived pages only. The JSON API serves a column that has `hide(index, show)`. For this reason `JsonApi::resource` logs a warning at build time for each column that no read page shows and that has no `read_if`. To keep a secret out, use `read_if` or `private`.

The owner scoping of an actor-aware resource (`#[rush(actor)]`) and the `filter[...]` and
`sort` of a request compose in the same SQL query. Pagination stays exact. The reported
`total` still counts only the rows of that user. The app does not fetch everything and
filter in memory.

**`filter[...]` does not support these:**

- Operators other than the ones above (`like`, `or`, a nested group). For these, use a
  hand-written endpoint with [the query builder](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#the-query-builder-repoquerypost).
- Ranges on text, `bool` and uuid columns: they have no order for a client (a text order
  depends on the collation of the database).

**Resources with a hand-written `impl Resource`** (not `#[derive(Resource)]`) have no
query bridge. The framework generates the bridge from the fields of the model. These
resources cannot paginate, sort or filter at all. `GET /api/widgets` with no query params
still returns every record in the same `{items, meta}` shape (as a single, unpaginated
page). If you add `?page=`, `?sort=` or `?filter[...]=` to such a request, the result is a
`400` that names the limitation. Declare the model with `#[derive(Resource)]` to use these
params.

## CSV export

`GET /api/posts?format=csv` answers `text/csv` in place of a page. The same works on a derived index (`/posts?format=csv`), which shows a `Download CSV` link. A program can send `Accept: text/csv` instead (JSON API only). The query wins when both are present. `format` is `csv` or `json`. Any other value is a `400`.

`?format=csv` is the main spelling because a plain link can carry it. A link cannot set a header.

```sh
curl -H "Authorization: Bearer $TOKEN" "/api/posts?format=csv&filter[published]=true&sort=-created_at" -o posts.csv
```

The file has the rows and the columns of the JSON list:

- **The same rows.** The request goes through the same edge policy and the same read scope as the JSON list: the owner rule, a `#[policy(read)]`, and the parent of a nested mount (a hidden parent is a `404`). The `filter[..]` and `sort` parameters work as they do on the list. `page` and `per_page` are ignored.
- **The same columns.** The columns are the key, every writable and `readonly` column, the owner column and the timestamps, in declaration order. A `#[rush(private)]` column never appears. A relation, the soft-delete marker, a `skip` column and an attachment key do not appear either. `hide(..)` changes the HTML pages only, so it does not change the file.
- **The header.** The header row names every column the way the derived pages do: its `#[rush(title)]`, else its humanized name (`Created at`). A `*_id` column with no relation drops `_id` (`cashier_id` is `Cashier`). A foreign key whose target names its rows (`#[rush(label)]` or `label_with`) is followed by a second column with the label. The owner column (`#[rush(actor)]`) gets the same label column when the app names its user model (`Repo::builder().actor_model::<User>()` or `claims_from`) and that model has a label. The key keeps its own column, named by its humanized name (`Customer id`), and the label column is named by the relation (`Customer`), or by the `title` of the key. The label is read as the viewer. A row that the viewer may not read prints `(hidden)`, and never its name. For a target that is not actor-aware, an installed edge policy must allow `List` of the target (one check for each export). With no policy, the viewer must be signed in, or the app must mount the derived pages of the target with `list` on their HTML edge. A date-time column (`datetime`, `created_at`, `updated_at`) is ISO 8601 with its offset, in the zone of the app: `2026-12-03T15:05:07+01:00`. A `Decimal` is its exact text, and `NULL` is an empty cell. Add `headers=names` to get the raw column names and no label column, for a program that reads the file. The times keep their zone.
- **Streamed, with a maximum.** The server reads 500 rows at a time and writes each window to the response. The table is never in memory. There is no page size. The hard maximum is 100,000 rows (`onrush::web::csv::MAX_ROWS`). A larger export is a `400` before the first byte, and the message asks for a `filter[..]`. Each window starts after the last row of the window before it (on the sort column and the key), so a row that another writer adds or deletes during the download does not make a row repeat or go missing. A row that changes during the download shows the values that the window read. A failure after the first byte breaks the download: the client gets an incomplete transfer, never a file that looks complete. The same holds when the table grows past the maximum while the download runs: the body ends with an error. A window is read only after the client took the chunk before it.
- **Safe in a spreadsheet.** A text cell that starts with `=`, `+`, `-`, `@`, a tab, a carriage return or a line feed gets a leading `'`, so the spreadsheet does not run it as a formula. The check looks past leading spaces, and it also takes the full-width `＝`, `＋`, `－` and `＠`. A cell that is a plain number, such as `-12.50`, keeps its sign. A cell with a comma, a quote or a line break is in quotes (RFC 4180). Lines end with CRLF, and the file has no byte order mark.
- **Headers of the response.** `Content-Type: text/csv; charset=utf-8`, `Content-Disposition: attachment; filename="posts.csv"`, `Cache-Control: no-store` and `Vary: Accept`. The JSON list sends `Vary: Accept` too, because `Accept: text/csv` changes its answer.

OpenAPI lists `format` and `headers` on the list operation and `text/csv` in its `200` response. The MCP list tool has no CSV form: it pages.

## A rate limit for each token

`RateLimit` counts requests for each client address. `RateLimit::keyed_by` counts them by a key of your choice. `bearer_token_key` is the key of a `Authorization: Bearer` request. It holds a fingerprint of the token (128 bits of its SHA-256), so the table never holds a token. A request with no bearer token falls back to the client address, so no request is unlimited.

```rust
use onrush::prelude::*;
use onrush::json::JsonApi;
use onrush::web::ratelimit::{bearer_token_key, keyed_rate_limit_layer, rate_limit_layer};
use std::time::Duration;
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String }
# fn wire(state: AppState) {
// 120 requests a minute for each token.
let per_token = RateLimit::new(120, Duration::from_secs(60)).keyed_by(bearer_token_key);
// 600 requests a minute for each address. A client that sends a new token for each request
// gets a new token budget each time, so this outer limit is what stops it.
let per_address = RateLimit::new(600, Duration::from_secs(60));

let api = JsonApi::new()
    .resource::<Post>("/api/posts")
    .into_router()
    .layer(Extension(onrush::web::authz::shared(AllowAll)))
    // `layer` wraps what is already there: the last layer runs first.
    .layer(from_fn_with_state(per_token, keyed_rate_limit_layer))
    .layer(from_fn_with_state(per_address, rate_limit_layer));
let router = PolicyRouter::api(api, state);
# let _ = router;
# }
```

A token over its budget gets a `429` with a `Retry-After` header. The body is a JSON envelope for a client that asks for JSON. Build the limiters once where the app is wired and share the handles. The state is in memory, so each process has its own budget. The keys of a token are not checked: a request with a made-up token counts under its own key, until the table is full (`with_max_entries`) and the oldest key goes. So a client that sends many made-up tokens can push a real token out of the table, and that token starts again with a full budget. The limit for each address in front of it is what stops that: keep it, and keep `with_max_entries` well above what one address can send in one window.

## The same validation pipeline

JSON writes flow through the **same `Changeset`** as HTML forms:

- A body that is not an object gives `400 Bad Request`.
- A field with an array or object value gives `400 Bad Request` (scalars only).
- Validation failures return `422 Unprocessable Entity` with a JSON body:
  ```json
  {"code": "validation", "errors": {"title": ["can't be blank", "should be at least 3 characters"]}}
  ```
- `null` field values mean "not provided". The changeset omits the field.
- `PUT` and `PATCH` are **partial updates**. Fields that are absent from the body keep
  their current values. A body of just `{"title": "New"}` succeeds even when `body` is
  `required`. A field that the client explicitly sends as `""` still gives a 422.
- An empty object (`{}`) also gives a `422`. The message is a form-wide base error
  (`{"code": "validation", "errors": {"_base": ["no changes to apply"]}}`). The envelope is
  the same as for any other validation failure.
- `null` means "not provided". One consequence is that you cannot *clear* a nullable
  column through this API. That is a server-side write.

## Error envelope

Every error that the app answers as JSON has a machine-readable `code`. A single-message
error also has `error`, the message without any English prefix:

```json
{"code": "not_found", "error": "the post"}
```

Match on `code`. Never match on the `error` text. The `error` text is for people. The app
translates it where it installs an error locale. Validation failures carry `errors` (above)
instead of `error`.

| `code` | Status | Meaning |
| --- | --- | --- |
| `bad_request` | 400 | malformed input |
| `unauthorized` | 401 | sign-in required |
| `forbidden` | 403 | not allowed. The `error` text is the reason of `Access::deny_with(..)` when the policy gave one. A reason with a message key (`deny_with_key`) prints its English default: the JSON edge never translates, and the `code` never changes |
| `csrf` | 403 | missing or invalid CSRF token |
| `origin` | 403 | cross-origin request refused |
| `not_found` | 404 | no such route or record |
| `method_not_allowed` | 405 | wrong HTTP method |
| `timeout` | 503 | the request ran out of time |
| `conflict` | 409 | state conflict |
| `idempotency_key_in_flight` | 409 | a request with this `Idempotency-Key` still runs |
| `idempotency_key_outcome_unknown` | 409 | the first request with this `Idempotency-Key` did not finish; check the state, then use a new key |
| `idempotency_key_reused` | 422 | this `Idempotency-Key` was used with another request |
| `idempotency_key_invalid`, `idempotency_key_missing` | 400 | the `Idempotency-Key` is not valid, or required and absent |
| `payload_too_large` | 413 | body or upload over the limit |
| `unsupported_media_type` | 415 | unsupported content type |
| `validation` | 422 | field errors in `errors` |
| `too_many_requests` | 429 | rate limited (see `Retry-After`) |
| `internal` | 500 | server error (message hidden) |
| `panic` | 500 | a handler panicked (message hidden) |
| `not_implemented` | 501 | action not implemented |
| `service_unavailable` | 503 | temporarily unavailable |

New codes can be added. Treat an unknown code as its status class.

## Idempotency-Key

A client that retries a write over a bad network must not write twice. Opt in for a mount, and the
client sends one `Idempotency-Key` header for each logical write:

```rust
use onrush::prelude::*;
use onrush::json::{IdempotencyConfig, JsonApi, idempotency_sync_schema};
# #[onrush::resource]
# struct Sale { #[key] #[auto] id: Uuid, #[rush(required)] item: String, #[rush(actor)] cashier_id: i64 }
# async fn wire(repo: Repo, state: AppState) -> Result<()> {
// Once at boot, next to `repo.sync_schema()`. The table is `onrush_idempotency_keys`.
// An app with migrations has the table from them (`rush db baseline`, `rush db diff`).
idempotency_sync_schema(&repo).await?;
let api = JsonApi::new()
    .resource::<Sale>("/api/sales")
    .idempotency(IdempotencyConfig::default()) // 24 hours, key optional
    .into_router();
let router = PolicyRouter::api(api, state);
# let _ = router;
# Ok(())
# }
```

The layer covers `POST`, `PUT`, `PATCH` and `DELETE` of the mount: CRUD, typed actions, collection
actions and many actions. Mount it behind `PolicyRouter::api`, which supplies the session.

- The first request with a key runs. onrush stores its response (status, body, `Content-Type` and
  `Location`) for this actor, key, method and path.
- A retry with the same key and the same body gets the stored response. The header
  `Idempotent-Replayed: true` marks it. The write does not run again.
- The same key with another body (or query) is `422` with the code `idempotency_key_reused`.
- A retry while the first request still runs is `409` with the code `idempotency_key_in_flight`
  and `Retry-After: 1`.
- onrush stores a final answer: `2xx`, `3xx` and `4xx`, except `408`, `425` and `429`.
- A response body over `IdempotencyConfig::max_response_bytes(..)` (1 MiB) or that is not text
  goes to the client in full, but onrush stores only a marker. A retry gets the status, no body,
  and the header `Idempotent-Response-Omitted` (`too-large` or `not-text`). The write does not
  run again.
- `425`, `429` and `503` free the key, and the retry runs again. These refuse the work, or the
  database rolled it back (onrush answers `503` when the database is busy or ends a transaction).
- Every other error (`500`, `408`, a panic) can come after the write committed. onrush keeps the
  key with the outcome "unknown". A retry gets `409` with the code
  `idempotency_key_outcome_unknown` and no `Retry-After`. Read the state of the resource. If the
  write did not happen, send a new key.
- A key is 1 to 255 visible ASCII characters. Another value is `400` (`idempotency_key_invalid`).
  `IdempotencyConfig::required(true)` also makes a missing key `400` (`idempotency_key_missing`).
- A key expires after `IdempotencyConfig::ttl(..)`. The default is 24 hours. A key in flight
  stays valid for at least `IdempotencyConfig::in_flight_timeout(..)` (5 minutes), also with a
  shorter `ttl`.
- The key belongs to the caller. Another user with the same key gets a separate entry. An
  anonymous caller has no identity: onrush ignores the header for it.
- The write runs in its own task. A client that hangs up does not cancel it, and the response is
  stored for the retry.

**The guarantee.** onrush commits the claim before the write and stores the response after it.
Before the key expires, a retry runs the write again only after a `425`, `429` or `503`. If the
process dies between the two commits, the key stays claimed. A retry gets `409`
(`idempotency_key_in_flight`), and after `in_flight_timeout` the code
`idempotency_key_outcome_unknown`. Read the state before you use a new key. The claim cannot join
the transaction of the write, because each repo verb opens its own. See
[ADR 0032](https://github.com/onrush-rs/onrush/blob/main/docs/design/0032-idempotency-key.md).

The OpenAPI document lists the header on every write, the `Idempotent-Replayed` response header
and the `409` and `422` answers. `onrush::json::idempotency_prune(&repo)` deletes expired rows. A
claim also prunes about one time in 64. For a hand-written route, use
`onrush::web::idempotency::layer`.

## Uuid keys

A resource with the key `#[key] #[auto] id: Uuid` is mounted exactly like an `i64` one.
`Uuid` is the default key. `i64` keys run on SQLite and PostgreSQL. The id is a canonical
hyphenated string everywhere it appears: `"id": "67e55044-…"` in bodies,
`/api/notes/67e55044-…` in URLs, and `filter[id]=…`. The member URL also accepts any form
that `Uuid::from_str` accepts (uppercase, simple). Responses are always canonical. A
segment that is not a uuid (an integer included) gives a `400` before the handler runs.
In OpenAPI, the member `id` parameter and the output `id` are
`{"type":"string","format":"uuid"}`. The document of an `i64` resource is unchanged
(`{"type":"integer"}`).

## Authorization

### Deny by default

The data endpoints (list, show, create, update, destroy) consult a `Policy` that you
install as an axum `Extension`. **No policy installed: every request gets 403
Forbidden.** This is the secure default. You must opt in consciously.

```rust
# use onrush::prelude::*;
# struct LoggedIn;
# #[async_trait::async_trait]
# impl onrush::web::authz::Policy for LoggedIn {
#     async fn authorize(&self, _ctx: &onrush::web::authz::AuthzContext<'_>, _res: onrush::web::authz::ResourceRef, _a: onrush::web::authz::Action, _id: Option<onrush::orm::AnyId>) -> Result<()> { Ok(()) }
# }
# let api: Router<AppState> = Router::new()
// Public API
.layer(Extension(onrush::web::authz::shared(AllowAll)))

// Custom policy (e.g. require login)
.layer(Extension(onrush::web::authz::shared(LoggedIn)))
# ;
```

The `…/schema` introspection endpoints are **not** gated. They publish the first
paragraph of the `///` doc comments on a resource struct and its writable fields as
`description`. The OpenAPI document carries them also. A `#[rush(title = "..")]` on a field is its
JSON Schema `title` there, and one on the struct is the `title` of the component schema. It is a
name only: it changes no rule. **Audit `///` on resource structs
and fields before you upgrade. Use `//` for maintainer notes.** `#[doc(hidden)]` opts one
item out. `#[rush(describe = false)]` on the struct suppresses all of them.

`Policy::authorize` receives the target id as `Option<AnyId>`. It is `Some` on show,
update and destroy. It is `None` on list and create. `AnyId` is the type-erased key
(`AnyId::Int(i64)` or `AnyId::Uuid(Uuid)`). Compare it with `id == Some(AnyId::from(7))`.
Or read it back with `id.and_then(|i| i.as_i64())` or `as_uuid()`.

### Actor-aware resources

A resource can declare `#[rush(actor)]` or `#[policy]` fns. The JSON edge then routes the request through
`Repo::as_actor`. With no `Policy` installed, the data layer alone decides. The app still
checks an installed `Policy` first. It is a coarse gate in front of the data layer, never
instead of it:

```rust
# use onrush::prelude::*;
use onrush::json::JsonApi;
# fn wire(state: AppState) {
// This resource needs NO Policy installed:
#[onrush::resource]
struct Note {
    #[key] #[auto] id: Uuid,
    #[rush(required)] title: String,
    #[rush(actor)] author_id: Uuid,  // owner column
}

// Mount with NO layer(Extension(AllowAll)):
let api = Router::new()
    .merge(JsonApi::new().resource::<Note>("/api/notes").into_router());
let router = PolicyRouter::api(api, state.clone());
# }
```

The app resolves the actor from the session. Each user sees only the notes of that user.
The app hides records that the user does not own as `404`, not `403`.

A resource with `#[rush(sign_in_required)]` answers an anonymous call with `401` (`{"code": "unauthorized"}`),
whatever its read policy would return. Without the flag, a read policy decides, and an anonymous
list can be an empty `200`. See [Authorization & Actors](authorization-actors.md#sign-in-required).

## Relationship IDs

For `#[many_to_many(through = PostTag, editable)] tags: ManyToMany<Tag>`,
a flat post mount adds `GET /api/posts/{id}/relationships/tags` and
`PUT` at the same path. GET uses show permission. PUT uses update permission
and replaces the whole visible set atomically. Read-only mounts expose GET only.

The request for PUT and both responses have the shape `{"ids":[1,2]}` for
integer tags. Use canonical UUID strings for UUID tags. Send `{"ids":[]}`
to clear the selection. IDs come back sorted and distinct. The limit is 200.
An unavailable target returns 422 and leaves existing links intact. OpenAPI
lists each enabled relationship. See [Many-to-many](relationships.md#many-to-many).

## Typed actions

The body of the route holds the column arguments and the fields of a struct-form input (`#[derive(ActionInput)]`). A bad value is a `422` keyed by field. OpenAPI and `/schema` describe both. A unit-enum field (`#[derive(InputEnum)]`) is a string property with an `enum` of its wire names, and an unknown name is a `422`. A `Secret` field is `writeOnly` with `format: password`. The `422` body and the response never hold its value. The route zeroes the secret values in its params when the call ends. It also tries to zero the request body, but that rarely works behind a real server. A single-frame body is usually a slice of the shared read buffer of hyper, and onrush zeroes only a uniquely owned buffer. Expect the body to stay in memory.

`JsonApi::resource` projects the `#[onrush::actions]` of a resource (see
[Typed actions](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#typed-actions))
as member routes, `POST {base}/{id}/{action}`. The route dispatches through the data layer
(`Actions::run_as` with the actor of the request). It never goes around the data layer.

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[rush(readonly)] published: bool }
#[onrush::actions]
impl Post {
    /// Publish a draft so readers can see it.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> { Ok(Changeset::new().put(Post::PUBLISHED, true)) }

    /// Retitle the post.
    #[action(args(Post::TITLE))]
    fn retitle(&self) -> Result<Changeset<Self>> { Ok(Changeset::new()) }
}
```

```text
POST /api/posts/6b1c.../retitle
{"title": "A new headline", "published": true}

200 OK
{"id": "6b1c...", "title": "A new headline", "published": false, "author_id": 7}
```

- **Request.** The body is a JSON object of the declared arguments of the action (empty is
  `{}`). The app drops any other key (here `published`). It does not reject it. A nullable
  argument can be left out or be `null`. A non-nullable argument is required. A non-empty
  body must be sent as JSON (`application/json` or `application/*+json`). Otherwise the
  result is a `415`, as for `PATCH`. A body that is not valid JSON, or not an object of
  scalars, gives a `400`. The app reads the body before authorization, as it does for
  `PATCH`. A malformed request therefore gets the same status on both routes.
- **Response.** `200` with the updated record, redacted exactly like `show`.
- **Errors.** `404` when the row is hidden from the caller or missing. `403` when the row
  is readable but the policy refuses the action. `422` on validation, with the same
  envelope as `update`.
- **The order of authorization is the order of CRUD.** An installed edge `Policy` is a gate
  first. The app asks it about `Action::Custom("retitle")` with the id. With none
  installed, the data layer decides for an actor-aware or `#[policy]` resource. An
  anonymous caller gets a `404` on a hidden row and a `403` on a readable one, as for
  `PATCH`. A resource without an actor column stays deny-by-default (`403`) until a
  `Policy` allows it.
- **Edges.** `#[action(edges(json, mcp))]` restricts which edges project an action
  (default: all). An action that leaves out `json` gets no route, no OpenAPI operation and
  no entry in `/schema`. `edges(none)` projects the action onto no edge: only Rust code runs
  it.
- **Bound.** `JsonApi::resource::<R>` requires `R: Actions`. `#[derive(Resource)]` already
  provides it. A hand-written `impl Resource` adds the empty `impl Actions for R {}`.

### Collection actions

A `#[action]` with **no receiver** acts on no stored row. It creates one. `JsonApi::resource`
projects it as `POST {base}/{name}` (no id in the path):

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[rush(readonly)] published: bool }
#[onrush::actions]
impl Post {
    /// Start an empty draft owned by the caller.
    #[action]
    fn draft() -> Result<Changeset<Self>> { Ok(Changeset::new().put(Post::TITLE, "Untitled")) }
}
```

```text
POST /api/posts/draft
{}

201 Created
Location: /api/posts/6b1c...
{"id": "6b1c...", "title": "Untitled", "published": false, "author_id": 7}
```

- **Request and response.** The body is a JSON object of the declared arguments. The rules
  are the same as for a member action: the app drops undeclared keys, a content type that
  is not JSON gives `415`, and malformed JSON gives `400`. The answer is `201` with the
  created record, shaped like `show`. It has a `Location` header that names the record.
- **Authorization.** The changeset runs through the **create path**. This includes the
  guards, the per-field rules, the validation hook, the owner stamp and
  `#[policy(create)]`. It runs after the own `#[policy(action = draft)] fn(&Actor) -> Access`
  of the action.
  - An anonymous caller on an owner-scoped resource gets a `401`.
  - A refusal by either policy gives a `403`.
  - Invalid input gives a `422`.
  - An installed edge `Policy` is a gate first. The app asks it `Action::Custom("draft")`
    with `id: None`. A policy that assumed an id for `Custom(_)` must handle `None`.
- **Nested.** Under a `#[rush(parent)]` mount, the app reads the parent first (hidden gives
  `404`). It stamps the created child with the parent.
- **Reserved names.** `new`, `edit`, `schema` and `live` cannot name an action (compile error).
  They would shadow the own paths of the resource.
- **Spec.** OpenAPI lists the action as `POST {base}/{name}` (no `id` parameter, `201`
  response). `/schema` carries it with `"member": false`.

### Bulk over selected ids: `#[action(many)]`

An action opts in to the bulk form with `#[action(many)]`. Use it beside `args(..)` and
`edges(..)`. It is for member actions only. `many` on a collection action is a compile
error. `JsonApi::resource` then also mounts `POST {base}/{name}`. This is a static segment
beside `{id}`. Collection and member action names share one namespace for each resource.
The route therefore never meets the route of a collection action. Without `many`, there is
no such route. The path answers `405`. You can reach the action in bulk only through
[`run_many`](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#typed-actions)
in Rust.

```text
POST /api/posts/retitle
{"ids": ["6b1c...", "93aa..."], "title": "A new headline"}

200 OK
{"items": [{"id": "6b1c...", "title": "A new headline", ...}, {"id": "93aa...", ...}]}
```

- **Request.** `ids` is a required array of ids, in the key type of the resource (uuid
  strings, or integers on `i64` keys). Every other key is a declared argument of
  the action. The app applies the arguments to every id (cast and validated once). The
  `ids` key is never an argument. These cases give a `400` before the app asks the edge
  `Policy` about any id:
  - a malformed id,
  - a missing `ids`,
  - more than `onrush::orm::RUN_MANY_MAX` (100) ids, counted as sent.

  A repeated id runs once. `[]` runs nothing and answers `{"items": []}`. Deny-by-default
  still holds: a resource that is not actor-aware, with no edge `Policy` installed, gives a
  `403` whatever `ids` holds. The content-type rule is the rule of the single action
  (`415`).
- **All or nothing.** The call is one transaction. Each id gets its own row lock and its
  own authorization, exactly as `POST {base}/{id}/{name}` does.
  - Any id that is hidden or missing gives a `404` for the whole call.
  - An id that the policy refuses gives a `403`.
  - A validation failure gives a `422`. Its `_base` message names the id. The app keeps the
    field errors.
  - On any failure, nothing changed.
  - The app processes rows in ascending id order. This order decides which of several
    failing ids the call reports.
- **Response.** `200` with `{"items": [..]}`. The items are the updated records, shaped like
  `show`. They are in the order that the client sent the ids (duplicates once).
- **Authorization.** The app asks an installed edge `Policy` for `Action::Custom("name")`
  **once for each distinct id, with `Some(id)`**. It never asks with `None`, which means a
  collection action. A policy that you wrote for the single route therefore covers the bulk
  form unchanged. The first refusal ends the call. Otherwise the rules are the same as for
  the single route: the data layer decides for an actor-aware resource. Any other resource
  is deny-by-default.
- **Nested.** Under a parent mount (`/api/folders/{folder_id}/items/{name}`), the app reads
  the parent first under the scope of the actor (hidden: `404`). Every id must be a child
  of the parent. A child of another parent gives a `404`.
- **Documents.** OpenAPI gets one more operation, `POST {collection}/{name}`. Its
  `operationId` is `{resource}_{action}_many`. It has a request body with the required
  `ids` array (`maxItems` 100) and the arguments. It has `200`, `400`, `403`, `404` and
  `422` responses. `GET {base}/schema` marks the action `"many": true`.

## Nested resources: `#[rush(parent)]`

A resource whose foreign key is marked `#[rush(parent)]` (see
[Relationships](relationships.md#parent-scoped-resources-rushparent)) is mounted under its
parent. The id of the parent is the one placeholder of the base:

```rust
# use onrush::prelude::*;
use onrush::json::JsonApi;
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[has_many] comments: HasMany<Comment> }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] body: String,
#     #[index] #[rush(parent)] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
# }
let api = JsonApi::new()
    .resource::<Post>("/api/posts")
    .resource::<Comment>("/api/posts/{post_id}/comments");   // nested mount
```

Every route of the child first reads the parent through the **own read scope of the
parent**. The routes are `GET` and `POST` on the collection, `GET`, `PUT`, `PATCH` and
`DELETE` on a member, typed actions, and `schema`. All of these give `404` before the app
touches the child:

- a parent that the caller cannot see,
- a parent that does not exist,
- a malformed id.

The other rules are:

- The list is filtered by the key.
- Members are matched on the key. A child of another parent gives `404`.
- Create stamps the key from the path with `put`.
- Update cannot change the key.
- A `post_id` in a request body is ignored.
- An installed edge `Policy` is still the first gate.
- A child with no `#[rush(actor)]` and no `#[policy]` is **read** with no edge `Policy` when
  its parent is actor-aware (or is itself such a child). The read rule of the parent decides
  who lists and shows the comments of a post. No rule says who may **write** such a child, so
  create, update, destroy and every typed action stay deny-by-default. Install an edge
  `Policy`, or give the child rules of its own (an owner column, or `#[policy(read)]` with the
  write policies). A chain with no actor-aware link is deny-by-default for every route.
  The derived pages differ: they trust every resource that is not actor-aware.
- The OpenAPI document lists `post_id` as a required path parameter of every operation of
  the mount.
- A flat mount of a `#[rush(parent)]` resource panics at boot. A placeholder on a resource
  without `#[rush(parent)]` also panics at boot.

## Private fields

The app never publishes fields marked `#[rush(private)]` in list and show responses. The
framework enforces this structurally. `#[derive(Resource)]` generates a `Serialize` impl
that omits private fields. The secondary `redact()` call in onrush-json is an additional
layer of defense in depth.

The `/schema` endpoint does not include private fields in the `fields` array.

## Fields with a read rule

A column with `#[rush(read_if = path::fn)]` is served only to the viewers that the function
accepts (0.33, ADR 0042). The function is `fn(&Actor) -> bool`, and it reads the roles of the
viewer. The JSON edge resolves the actor of the request, with its roles, then drops the column
from every row that it returns: `list`, `show`, the answer of `create` and `update`, the rows of
an action, and the CSV file. A hidden column is **absent**, never `null`.

- **Filter and sort.** A hidden column is an unknown field for that viewer: `400`.
- **Writes.** A viewer who cannot read a column cannot write it. The value in the body is dropped,
  and the stored value stays.
- **Schema.** `GET {base}/schema` and the OpenAPI document are the same for every viewer. They
  mark the column with `"x-read-restricted": true` (in the output and input schemas, the filter
  parameters and the `/schema` field lists).
- **`System`.** An app that reads the model through `Repo` sees every column.

There is no per-mount knob such as `omit(..)`.
A public catalogue and a back office are two viewers of one resource, so one rule per column
serves both. The rule asks about the viewer, and an anonymous visitor is a viewer.
See [Field read rules](authorization-actors.md#field-read-rules).

## Example from the blog

This is the wiring of `examples/blog/src/lib.rs`, shortened. JSON and MCP are two route
groups. Each group has its own pipeline:

```rust
# use onrush::prelude::*;
use onrush::json::{JsonApi, JsonResources};
use onrush::mcp::Mcp;
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[rush(readonly)] published: bool }
# fn wire(state: AppState) {

// JSON: session, cookie-gated CSRF and JSON errors.
let api = JsonApi::new()
    .resource::<Post>("/api/posts")
    .openapi("/api/openapi.json")
    .into_router()
    .json_schema_index("/api/_schema");

// MCP authenticates its own callers. The browser and API pipelines would reject its
// calls, so MCP is its own group.
let mcp = Mcp::new("blog").resource::<Post>().routes("/mcp");

let router = PolicyRouter::api(api, state.clone())
    .merge(PolicyRouter::independently_authenticated(mcp));
# }
```

`Post` is actor-aware (`#[rush(actor)] author_id`), so the API needs no edge `Policy`. The
data layer decides, with the same rules as the HTML pages:

- The `#[policy(read)]` of `Post` lets every caller read the published posts. An anonymous
  `GET /api/posts` returns them, and not a `401`. An author also sees their own drafts.
- A draft of another author is a `404`.
- A write needs an actor. An anonymous `POST /api/posts` is a `401`.
- A write to a published post of another author is a `403`.

A resource that is not actor-aware has no actor rule. Its API stays deny-by-default (`403`)
until you install an edge `Policy`.

See [MCP](mcp.md) for the MCP side.

## Schema format

`GET /api/posts/schema` returns:

```json
{
  "name": "Post",
  "fields": [
    {
      "name": "title",
      "type": "text",
      "constraints": ["required", {"min_len": 3}, {"max_len": 140}]
    },
    {
      "name": "body",
      "type": "text",
      "constraints": ["required", {"min_len": 1}]
    },
    {
      "name": "published",
      "type": "bool",
      "constraints": []
    }
  ],
  "queryable_fields": [
    {"name": "id", "type": "integer", "constraints": []},
    {"name": "title", "type": "text", "constraints": ["required", {"min_len": 3}, {"max_len": 140}]},
    {"name": "body", "type": "text", "constraints": ["required", {"min_len": 1}]},
    {"name": "published", "type": "bool", "constraints": []}
  ],
  "relationships": [],
  "identities": [],
  "actions": [
    {"name": "create", "kind": "create", "accepts": ["title", "body", "published"], "member": false, "returns": "record", "mutating": true},
    {"name": "list",   "kind": "read",   "accepts": [],                              "member": false, "returns": "collection", "mutating": false},
    {"name": "show",   "kind": "read",   "accepts": [],                              "member": true,  "returns": "record", "mutating": false},
    {"name": "update", "kind": "update", "accepts": ["title", "body", "published"], "member": true,  "returns": "record", "mutating": true},
    {"name": "destroy","kind": "destroy","accepts": [],                              "member": true,  "returns": "unit",   "mutating": true}
  ]
}
```

`fields` is the mass-assignable (writable) surface. This is what a `POST` or `PATCH` body
accepts. `queryable_fields` is the broader set that `sort` and `filter[...]` can use (see
[above](#pagination-sorting-and-filtering)). It is `fields` plus the key, owner and
timestamp columns. None of those is writable. All of them are legitimate things to sort or
filter by. The MCP edge (`Mcp::resource`) reads this same spec to build tool schemas.

A typed action appears in `actions` with `"typed": true`, its `edges` and an `args` list.
`args` has the field spec of each argument plus `required`. An action whose `edges` leave
out `json` is omitted:

```json
{"name": "retitle", "kind": "custom", "accepts": ["title"], "member": true, "returns": "record",
 "mutating": true, "description": "Retitle the post.", "typed": true, "edges": ["html", "json", "mcp"],
 "args": [{"name": "title", "type": "text", "constraints": ["required"], "required": true}]}
```

## OpenAPI document

Use `JsonApi` to declare routes and OpenAPI together. Only resources that you mount in this
builder appear in its document. If you register a model with the ORM, this does not
advertise a JSON endpoint.

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[rush(readonly)] published: bool }
# fn wire(state: AppState) {
let api = onrush::json::JsonApi::new()
    .resource::<Post>("/api/posts")
    .openapi("/api/openapi.json")
    .into_router()
    .layer(Extension(onrush::web::authz::shared(AllowAll)));
let router = PolicyRouter::api(api, state.clone());
# }
```

The builder records the actual base paths, including arbitrary prefixes and pluralization.
Supply full external paths and merge its router into the app. If you nest the router under
another prefix, the externally visible paths change after the app generated the document.
The document includes all resource declarations, even when you add them after `.openapi()`.
Each document belongs to its builder. There is no process-global route registry and no
cached document. `.document(OpenApiInfo { title, version })` and
`openapi_document(&api, info)` build a value with custom metadata.

The mounted routes expose collection GET/POST and member GET/PUT/PATCH/DELETE. Member
operations document `id` and 404. Writes document 422. List responses use `{items, meta}`.
Operation ids include the mount index, so aliases remain unique.

A collection action is one more operation, `POST {base}/{name}`. It has no `id` parameter.
It has a `201` response of the same `NameOutput`.

Each member typed action that the JSON edge projects is one more operation,
`POST {base}/{id}/{action}`.

- Its `operationId` is `{resource}_{action}` (`post_publish`). If the id is already taken,
  the app appends the mount index. A CRUD operation can take it. The same resource at an
  earlier mount can also take it.
- Its `description` is the first paragraph of the `///` of the action.
- It has the `id` parameter.
- Its request body comes from the declared arguments. It uses the same property schemas
  that create and update use (`format`, `enum`, `maxLength`, `minimum`, ...). An argument is
  required unless the column is nullable. Nullable ones are `[type, "null"]`, and an `enum`
  lists `null` also. An action without arguments has no body.
- The `200` response is `NameOutput`, the same as `show`. The document also describes `403`,
  `404` and `422`.

Each resource has separate `NameCreate`, `NameUpdate` and `NameOutput` components.

- Create requiredness follows the validations.
- Update has no required properties, because PUT and PATCH are both partial updates.
- Inputs exclude private and server-managed columns.
- The app generates the output metadata together with Serialize. It includes ids, owner and
  lifecycle columns, nullable fields, and serialized skipped and attachment columns. It
  excludes private fields and deferred relationships.
- Date/time and decimal input use their canonical string shape. Output uses persisted
  integers (epoch seconds and minor units).
- A `Decimal` field is a string both ways (`"19.99"`), with `format: decimal` and a `pattern`.
  A JSON integer is exact and accepted. A JSON float such as `19.99` is a `400` that names the
  field, because a JSON number has already lost its digits. A bad string is a `422`. The same
  holds for a `Decimal` action argument. The bounds `min` and `max` appear in the description,
  because `minimum` does not apply to a string.
- Hand-written Resource implementations can implement `output_fields()`. Otherwise their
  output is described as an unconstrained object.

To upgrade existing code, change `Router::new().json_resources::<R>(base)
.json_openapi(path)` to `JsonApi::new().resource::<R>(base).openapi(path)
.into_router()`. Then apply the policy and pipeline layers. The old `json_openapi`
extension was removed, because an opaque Axum router cannot expose its resource
registrations. `json_resources` was the same mount without OpenAPI. 0.24 removed it.
