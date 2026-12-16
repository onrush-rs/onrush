# MCP servers

The `onrush-mcp` extension turns an onrush service into a
[Model Context Protocol](https://modelcontextprotocol.io) (MCP) server. An LLM or agent can
discover and call your **tools**, read your **resources**, and use your **prompts**. It does
this over the same HTTP server that runs the rest of your app. You can protect it with
**OAuth**.

It is the shared core behind [`Mcp::resource`](ai-mcp.md) (Resource to tools) and
[`onrush-introspect`](introspection-observability.md) (framework introspection). This page
describes the direct API for building your own server.

The fastest start is the generator. Run it from inside an app:

```sh
rush gen mcp my_app
```

The generator does these things:

- It writes `src/mcp.rs`. The file has an example `#[mcp_tool]` and a `routes()` function that
  mounts it at `/mcp`.
- It enables the `mcp` feature of onrush in your `Cargo.toml`. The MCP framework ships as a
  feature of the one pinned `onrush` dependency. It is not a separate crate to add.
- It declares `pub mod mcp;`.
- It inserts the mount line in the correct place (see below).

It prints the last two steps as a recipe only when an anchor is missing. To do it by hand, add
the feature name to the dependency that you already have. onrush is **not** on crates.io, so
keep the git and tag form:

```toml
# Cargo.toml
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mcp"] }
```

## A server in a few lines

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[rush(actor)] author_id: Uuid }
use onrush::mcp::{Mcp, McpCtx, mcp_tool};

/// Search published posts by title.
#[mcp_tool(read_only, read)]   // `read`: a token without `mcp:write` can call it
async fn search_posts(ctx: McpCtx, query: String, limit: Option<u32>) -> Result<Vec<Post>> {
    let posts = ctx.repo().as_actor(ctx.actor()).query::<Post>()?
        .filter(Post::TITLE.like(format!("%{query}%")))
        .limit(limit.unwrap_or(10) as usize)
        .all().await?;
    Ok(posts)
}

let router = Router::new().merge(
    Mcp::new("blog")
        .version(env!("CARGO_PKG_VERSION"))  // serverInfo.version: your app's version
        .tool(search_posts)                  // a custom tool
        .resource::<Post>()                  // + Post's CRUD as tools
        .routes("/mcp"),                     // -> Router<AppState>
);
```

The tool reads through `ctx.repo().as_actor(ctx.actor())`, so the owner rule and the `#[policy]` rules of `Post` apply. `ctx.repo()` alone is the trusted repo and returns every row.

`.routes(path)` returns a `Router<AppState>` that you `.merge` into your app. It mounts a single
`POST` that speaks the JSON-RPC of MCP (`server/discover`, `tools/list`, `tools/call`, …). This
is exactly what a client that speaks protocol revision `2026-07-28` expects.

**Not every client speaks it yet.** Most clients still open with the old `initialize` handshake.
The endpoint also answers that handshake. It serves those clients under the revision that they
negotiate, unless you turn this off with
[`modern_only()`](#older-clients-still-work-onrush-is-dual-era).

Call `.routes(...)` from inside a running Tokio runtime. Every ordinary `#[tokio::main]` app does
this, and every scaffolded call site is in such an app. Then `subscriptions/listen` (below) can
close gracefully on shutdown. If you call it with no runtime at all, `.routes(...)` degrades and
does not panic. It skips that watcher. Any `subscriptions/listen` stream then stays open until
the client disconnects. It does not close gracefully.

**MCP is stateless (protocol revision `2026-07-28`).** There is no `initialize` handshake. Every
request declares its own protocol version and capabilities in `params._meta`.
`onrush::mcp::request_meta()` builds the minimal object (current version, no declared
capabilities) for a simple caller. A real client library does this for you.

A modern request can have a `_meta` that is present but has a missing or malformed required key.
The result is `-32602 Invalid params` that names the key. The spec makes this code mandatory for
every case of a missing required field. A version that the request declares but the server does
not implement gets `-32022 Unsupported protocol version`. The error carries `data.supported`, so
that the client knows what to try again with.

### Older clients still work: onrush is dual-era

The spec calls a server **modern** if it takes the version and the capabilities as per-request
`_meta` (2026-07-28 and later). It calls a server **legacy** if it establishes a session with an
`initialize` handshake (2025-11-25 and earlier). Most MCP clients in the wild are still legacy.
This includes the connector of Claude, which negotiates 2025-11-25.

**By default, onrush serves both.**

- It answers an `initialize` request with the negotiated revision, the capabilities and
  `serverInfo`.
- Requests that follow carry no `_meta`. The server serves them under the revision that their
  `MCP-Protocol-Version` header names.
- `server/discover` advertises both revisions.
- The modern path loses nothing. A request with `_meta` takes exactly the route that it always
  took.

Support for legacy clients is a **MAY** in the spec, so you can turn it off:

```rust
# use onrush::prelude::*;
use onrush::mcp::Mcp;
# use onrush::mcp::{McpCtx, mcp_tool};
# /// Search.
# #[mcp_tool]
# async fn search(ctx: McpCtx, q: String) -> Result<String> { Ok(q) }
Mcp::new("acme-app").tool(search).modern_only().routes("/mcp");
```

With `modern_only()`, these rules apply:

- The server refuses an `initialize` with `-32022`. The message still names the versions that this
  server supports. A legacy client has no way to fall forward. That message can be the only thing
  that it can show to a user.
- A request without `_meta` gets the `-32602` above.
- The endpoint has exactly one code path.

**What a legacy client gets, and what it does not get.** onrush assigns no session id. The spec
makes that a **MAY**. None of the stateful machinery comes back: no `Mcp-Session-Id`, no
server-to-client `GET` stream, no resumability. Three differences in fidelity come with this.
A client for tools, resources and prompts does not meet any of them in normal use:

- **Client capabilities are forgotten.** The client declares them once at `initialize`. There is
  no session to hold them. The server therefore serves every request with none declared. Only MRTR
  reads them, and MRTR is modern-only. The server refuses every `InputRequiredResult` (`-32021`)
  for a legacy caller. This is not only for the results that ask for an undeclared capability.
  No legacy result schema has a place for `resultType: "input_required"`. In both cases, the
  server refuses something that the legacy client could not have used.
- **Results carry modern-only fields** (`resultType`, `ttlMs`, `cacheScope`). They are additive.
  JSON-RPC clients ignore members that they do not know. But they are not part of the legacy wire
  shape. The `initialize` response is built without them.
- **`resources/read` reports a missing resource as `-32602`.** 2026-07-28 mandates this. The
  legacy revision used `-32002`. onrush emits one code for both eras and does not branch.
  2026-07-28 explicitly forbids emitting `-32002`.

Use `server/discover` to learn what a server supports (`supportedVersions`, `capabilities`,
`serverInfo`). It replaces the old success case of `initialize`. Add `.instructions("...")` to
`Mcp::new(...)` to include natural-language usage guidance for an LLM in that result. An example
is "call `search_posts` before `post_create` to avoid duplicates".

`serverInfo.name` is the name that you give to `Mcp::new(..)`. `serverInfo.version` is the onrush
version, until you call `.version(..)`. Pass the version of your app:
`.version(env!("CARGO_PKG_VERSION"))`. `rush gen mcp` writes this line.

**Where you mount it matters.** Keep the MCP routes **out of** the browser pipeline. MCP clients
are token and JSON callers with no CSRF token. A mount *inside* the browser pipeline would
return 403 for every call with "CSRF check failed". The `build_app` of the scaffold
(`src/lib.rs`) builds a `PolicyRouter`. Wrap the routes as independently authenticated, because
they carry their own token or OAuth auth. Then merge them in:

```rust
# use onrush::prelude::*;
# mod mcp { pub fn routes() -> onrush::prelude::Router<onrush::prelude::AppState> { onrush::prelude::Router::new() } }
# fn wire(mut router: PolicyRouter) -> PolicyRouter {
router = router.merge(PolicyRouter::independently_authenticated(crate::mcp::routes()));
# router
# }
# fn main() {}
```

## Authoring tools — `#[mcp_tool]`

Annotate an `async fn`. Its typed parameters become the JSON-Schema `inputSchema` of the tool. Its
doc comment becomes the description. Its body becomes the handler:

```rust
# use onrush::prelude::*;
use onrush::mcp::{McpCtx, mcp_tool};
# use onrush::mcp::Mcp;
# #[onrush::resource]
# struct Invoice { #[key] #[auto] id: Uuid, customer_id: Uuid, amount_cents: i64 }
/// Create an invoice for a customer.
#[mcp_tool]
async fn create_invoice(ctx: McpCtx, customer_id: Uuid, amount_cents: i64) -> Result<Invoice> {
    // …
#     todo!()
}
```

- An optional **first parameter** of type `McpCtx` receives the call context. The context has the
  database
  `repo`, the
  `actor`, the OAuth
  `scopes` and the
  session. Omit the parameter if you do not need it.
- A parameter that is not an `Option` is **required**. An `Option<T>` parameter is optional. The
  supported argument types are:
  - `String`,
  - the integer and float primitives,
  - `bool`,
  - `Vec<T>`,
  - the string-keyed maps (`serde_json::Map<String, Value>`, `HashMap<String, V>`,
    `BTreeMap<String, V>`),
  - `uuid::Uuid` (a `{"type":"string","format":"uuid"}` argument),
  - anything that implements `onrush::mcp::ArgSchema` + `serde::Deserialize`.
- **`ArgSchema` or `ActionInput`?** Use `ArgSchema` for the parameter of a hand-written `#[mcp_tool]`.
  Use `#[derive(ActionInput)]` for the arguments of a typed action of a resource
  (see [Typed actions](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#typed-actions)).
  An action runs on every edge with one set of rules, and its input struct is cast like a resource.
  A unit-enum field (`#[derive(InputEnum)]`) is a string property with an `enum` of its wire names. The tool lists the values, so a model picks one.
  An action that reads a `Secret` is never an MCP tool: the macro refuses it with the `mcp` edge.
  Do not pass a password or token to an `#[mcp_tool]` either, because a model sees the call.
- **An object parameter needs `#[derive(ArgSchema)]`** on its struct. It also needs
  `serde::Deserialize`, so that the framework can extract the value:

  ```rust
  # use onrush::prelude::*;
  # use onrush::mcp::mcp_tool;
  #[derive(serde::Deserialize, onrush::mcp::ArgSchema)]
  struct SetProductInput {
      name: String,
      price_cents: i64,
      notes: Option<String>,
  }

  #[mcp_tool]
  async fn set_product(input: SetProductInput) -> Result<()> {
      // …
  #     Ok(())
  }
  ```

  The derive builds the object schema (`properties` and `required`) straight from the named fields
  of the struct. It follows the same rule as a top-level parameter: a field that is not an `Option` is
  required, and an `Option<T>` field is optional. It nests correctly when the type of a field also derives
  `ArgSchema`. The derive reflects common `#[serde(...)]` attributes faithfully: `rename`,
  `default`, `flatten`, `skip`, and the container-level `deny_unknown_fields` (which becomes
  `additionalProperties: false`). It accepts `alias`. `skip_serializing` and
  `skip_serializing_if` shape only the generated `output_schema()`. Anything that the schema
  *cannot* reflect honestly is a compile error. The derive never guesses.

  **Do not declare the parameter as `serde_json::Value` instead.** Its schema is `{}` ("accepts
  anything"). This is honest, but it gives a client no signal that a *structured* argument is
  wanted. A client that cannot see the shape can serialize it as a string. The own deserialization
  of the server then fails on every call. This is how issue #172 was found: three tools in a
  production connector were unusable from the first call. Registration logs a `tracing` warning
  that names any tool parameter whose schema is `{}`.
- **A free-form object parameter is `serde_json::Map<String, Value>`.** Examples are a webhook
  payload, a filter document and an opaque settings map. You do not know the members ahead of time,
  but the value is a JSON *object* and nothing else. Its schema is `{"type": "object"}`. A client is
  told to send an object, although no property is named. `Value` would accept the same payloads, but
  it advertises `{}`.
  - A map with a *typed* member (`HashMap<String, i64>`) also carries its value schema as
    `additionalProperties`.
  - `#[serde(flatten)] rest: HashMap<String, Value>` is the catch-all of serde for every remaining
    key. The derive reflects it as what it is: it adds no named properties, and it does not narrow
    the parent.
  - Keep a bare `Value` for an argument that can really be *any* JSON, not just an object (a scalar
    passthrough).
- Return `Result<T>` where `T: Serialize`. `Ok` becomes the tool result. The framework strips the
  `#[rush(private)]` fields of a model. `Err` becomes a tool error. Its message respects the split
  between public and internal. Raw database text never leaks.
- Options:
  - `#[mcp_tool(read_only)]`, `#[mcp_tool(destructive)]` and `#[mcp_tool(idempotent)]` set the hints
    for the client. A hint is not a gate.
  - `read`, `write` and `scope = "x"` set the scope class, which is a gate for a token (see
    [Scopes of tools](#scopes-of-tools)). A tool with no class is `write`.
  - `name = "…"` and `description = "…"` override the defaults.
  - `timeout = "30s"` abandons a call that runs longer (see
    [Limits](#limits-timeouts-a-concurrency-cap-cancellation)).
- **Describe each argument.** A `///` doc comment on a parameter becomes the `description` of that
  property in `inputSchema`. `#[arg(description = "…")]` does the same, and it wins when both are
  present. A `///` on a field of a `#[derive(ArgSchema)]` struct also does the same. Models read
  these descriptions to fill in arguments correctly.
- **`title` and `outputSchema`.**
  - `#[mcp_tool(title = "Create invoice")]` sets a short display name.
  - `#[mcp_tool(output_schema)]` advertises the success type of the `Result<T>` return as the
    `outputSchema` of the tool. `T` must implement `ArgSchema`. You must write the return type as
    `Result<T, …>`.
  - The server does not send `outputSchema` to legacy (2025-11-25) clients, because their structured
    content must be an object. It keeps the `title`.
  - Hand-built tools use `ToolDef::from_handler(..).with_title(..).with_output_schema(..)`.
    `ToolDef` and `Tool` are `#[non_exhaustive]`. Struct literals do not compile outside
    onrush-mcp.

  The advertised `outputSchema` describes what the type *serializes* to. The `structuredContent` of
  a result must conform to it. With `#[derive(ArgSchema)]`:
  - An `Option<T>` field is nullable (`None` is written as `null`).
  - A `skip_serializing_if` field is not `required`.
  - A `skip` or `skip_serializing` field is left out.
  - `Vec`, `Option` and the maps forward to their element type.
  - `-> Result<Option<T>>` is nullable at the top level.

  A hand-written `ArgSchema` impl can serialize differently from how it deserializes. It overrides
  `output_schema()`. An `isError` result of such a tool carries no `structuredContent`, because the
  error payload would not match the schema. The field errors are in `content`.

  ```rust
  # use onrush::prelude::*;
  # use onrush::mcp::mcp_tool;
  # #[derive(serde::Serialize, onrush::mcp::ArgSchema)]
  # struct Invoice { id: String }
  #[mcp_tool(title = "Create invoice", output_schema)]
  async fn create_invoice(
      /// Customer id.
      customer: String,
      #[arg(description = "Amount in grosz.")] cents: i64,
  ) -> Result<Invoice> { Ok(Invoice { id: format!("{customer}:{cents}") }) }
  ```

Register the tool on the builder with `.tool(create_invoice)`. The macro turns the function into a
factory, so you pass it by name.

## Readable resources — `#[mcp_resource]`

Expose content that a client can *read*, not only call. A URI addresses it. The URI is fixed or a
`{var}` template. The variables of the template bind to parameters with the same name:

```rust
# use onrush::prelude::*;
use onrush::mcp::{McpCtx, mcp_resource};
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[rush(actor)] author_id: Uuid }
/// A single post rendered as JSON.
#[mcp_resource(uri = "post://{id}", mime = "application/json")]
async fn one_post(ctx: McpCtx, id: Uuid) -> Result<String> {
    // `fetch_or_404`, not `fetch`: `fetch` returns `Option<Post>`, so a deleted post
    // would serialize to the string "null" and come back as a *successful* read.
    // `as_actor`: a post that the caller cannot read is "not found" too.
    let post = ctx.repo().as_actor(ctx.actor()).fetch_or_404::<Post>(id).await?;
    Ok(onrush::serde_json::to_string(&post)?)
}
```

The resource reads as the caller, like the tool above. A post that the caller cannot read is a
`NotFound` error (`-32602`), so the client cannot tell it from a missing post.

A template variable can be a `Uuid` (`async fn one_post(ctx: McpCtx, id: Uuid)`). The framework
parses it with `FromStr`, so any form that `Uuid::from_str` accepts works. Give a uuid its own path
segment (`post://{id}`) or put it last. A `{id}-{slug}` template cuts a hyphenated uuid short at
its first hyphen.

`resources/list` lists a fixed URI (`posts://recent`). `resources/templates/list` lists a template.
Register with `.mcp_resource(one_post)`.

The error that you return decides the error code for the client. MCP distinguishes two cases. A
`NotFound` becomes JSON-RPC `-32602`. The spec
[requires](https://modelcontextprotocol.io/specification/2026-07-28/server/resources) this for a
resource that does not exist. Any other error becomes `-32603` with its detail redacted. Use
`fetch_or_404` (or `Error::not_found`) when the thing is really not there. Use `Error::internal`
only for a server that actually broke. A client must be able to tell "you asked for something that
is not there" from "the server is down".

## Prompts — `#[mcp_prompt]`

Prompts are reusable, parameterized prompt templates. Clients can show them as starters or
slash-commands:

```rust
# use onrush::prelude::*;
use onrush::mcp::mcp_prompt;
use onrush::mcp::PromptMessage;

/// Draft a social-media summary of a post.
#[mcp_prompt]
fn summarize(title: String, tone: Option<String>) -> Vec<PromptMessage> {
    vec![PromptMessage::user(format!(
        "Summarize \"{title}\" in a {} tone", tone.unwrap_or_else(|| "neutral".into())
    ))]
}
```

Each parameter becomes a declared argument (`Option<T>` means optional). Register with
`.prompt(summarize)`.

## The transport: a single stateless `POST` endpoint

`.routes(path)` mounts exactly one route, `POST {path}`. This is the whole Streamable HTTP
transport as of protocol revision 2026-07-28. That revision removed protocol-level sessions, the
standalone `GET` server-to-client stream, and SSE resumability outright.

- There is no `Mcp-Session-Id` to mint.
- There is no `GET` or `DELETE` to opt in to. A `GET` or `DELETE` to the endpoint gets the own
  `405 Method Not Allowed` of the spec.
- There is no `Last-Event-ID` to resume from.
- A client sends a broken response again with a new request id. There is no redelivery machinery
  that almost supports it.

The endpoint is exempt from the [request timeout](deployment-configuration.md#request-timeout) of
the app. Its router carries `onrush::web::timeout::disarm`, because tool calls can legitimately run
long. Only that route is exempt. A sibling route in the same policy group still times out. If it
needs the same treatment, give the group `.no_timeout()` (or `.timeout(..)`). On this endpoint,
`Mcp::tool_timeout` bounds a call instead. See
[Limits](#limits-timeouts-a-concurrency-cap-cancellation).

The endpoint also pins the `Host` of the request to the `RUSH_HOST` of the app. The comparison is
case-insensitive, and default ports are optional. This defeats DNS rebinding. A client can reach
the app under another name: a tunnel such as ngrok, `127.0.0.1` instead of `localhost`, or a proxy
that rewrites `Host`. That client gets a plain `403 untrusted MCP destination`. Set `RUSH_HOST` to
the origin that clients connect to. The server logs a warning that names the expected and the
received values.

A POST can also carry request-metadata **headers**. The body must agree with them:

- `Mcp-Method` (the JSON-RPC `method`).
- `Mcp-Name` (`params.name` or `params.uri`, on `tools/call`, `resources/read` and `prompts/get`).
- `MCP-Protocol-Version` (the same value as `io.modelcontextprotocol/protocolVersion` of `_meta`).

`onrush::mcp::standard_headers(&body)` computes them for a simple caller or a test. It is the
header-side counterpart to `request_meta()`:

```rust
let body = onrush::serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
    "params": { "name": "search_posts", "arguments": { "query": "rust" },
                "_meta": onrush::mcp::request_meta() } });
let headers = onrush::mcp::standard_headers(&body); // [("mcp-method", "tools/call"), ...]
```

A header that disagrees with the body is rejected with `400 Bad Request` and a JSON-RPC
`HeaderMismatch` error (`-32020`). The error names exactly which header disagreed, and with what.

A header that the client simply **did not send** is accepted. These headers are an assertion
mechanism. They let a gateway see what a request intends without parsing the body. All their value
is in catching a header that disagrees. A header that is not there asserts nothing. If you required
them, your endpoint would be unreachable from every client that predates SEP-2243 or does not
implement it. Today this is most clients. Something in front of your server can be supposed to
always set them. In that case, opt in to strict enforcement. A missing header then becomes the same
`HeaderMismatch`:

```rust
# use onrush::prelude::*;
use onrush::mcp::Mcp;
# use onrush::mcp::{McpCtx, mcp_tool};
# /// Search.
# #[mcp_tool]
# async fn search(ctx: McpCtx, q: String) -> Result<String> { Ok(q) }
Mcp::new("acme-app")
    .tool(search)
    .require_request_metadata()   // every metadata header now mandatory
    .routes("/mcp");
```

The endpoint also checks every request against the `Origin` validation requirement of the spec (a
defense against DNS rebinding). A `POST` whose `Origin` header disagrees with the own host of this
server is rejected with `403 Forbidden`, before any JSON-RPC processing runs. A caller that is not
a browser always passes. It sends no `Sec-Fetch-Site` or `Origin` header at all. This is the common
case for an MCP SDK client. The check reuses the own `onrush::web::OriginConfig` of your app. It is
not a second, MCP-specific allowlist. `.manage()` one on `Onrush` to trust an extra origin, or to
turn the check off. See the
Origin validation docs of
`onrush-web`.

### Cacheable results

`server/discover`, the four `.../list` methods and `resources/read` always carry two extra fields on
a `"complete"` result:

- `ttlMs`: how long, in milliseconds, a client MAY consider the response fresh.
- `cacheScope`: `"public"` (safe for any shared cache or gateway) or `"private"` (cacheable only
  within the same authorization context).

The four registry listings and `server/discover` are `"public"` with an `ttlMs` of one hour. The
registries of onrush are fixed at `.routes(...)` time and are identical for every caller.
`resources/read` is `"private"` with `ttlMs: 0`. A resource handler runs your own app code against
the context of the caller. onrush cannot promise that the result is safe to share or reuse.

You can widen either default with `McpResourceDef::cache(ttl_ms: u32, scope)`. Do this if your
resource handler is really independent of the caller. An example is
`.cache(3_600_000, CacheScope::Public)` for a static reference document. onrush defaults to the
safe reading. It never widens it for you. `ttl_ms` is `u32` milliseconds because the spec requires
`ttlMs >= 0`. There is no negative value to reject, because you cannot construct one.

The `.cache(...)` override of a resource never applies to an MRTR-retry completion. That is a
`resources/read` that carries `inputResponses` or `requestState`. The caching spec is explicit: a
result that a retry through MRTR produced "MUST NOT be cached, as they depend on inputs that are not
part of the cache key". That leg therefore always returns `ttlMs: 0` and `cacheScope: "private"`,
whatever the resource opted in to.

### Custom parameter headers — `x-mcp-header` (SEP-2243)

A tool can designate one of its parameters to be also mirrored into its own `Mcp-Param-{Name}`
header. Add `"x-mcp-header": "Name"` to that property in its `inputSchema`. The schema is raw JSON.
This works whether the schema came from `#[mcp_tool]` or was hand-built for
`ToolDef::from_handler`:

```rust
# use onrush::prelude::*;
use onrush::mcp::{ToolDef, ToolResult};
let execute_sql = ToolDef::from_handler(
    "execute_sql",
    "Execute SQL in a region",
    json!({ "type": "object", "properties": {
        "region": { "type": "string", "x-mcp-header": "Region" },
        "query": { "type": "string" } },
        "required": ["region", "query"] }),
    |ctx, args| async move { /* … */ Ok(ToolResult::json(json!({}))) },
);
```

A conforming client then sends both `arguments.region` in the body *and* `Mcp-Param-Region` as a
header. onrush validates that they agree. When the value needed it, onrush decodes the
`=?base64?…?=` sentinel first. A value needs it if it is non-ASCII, has leading or trailing
whitespace, or itself looks like the sentinel. onrush rejects a mismatch. It also rejects a header
that is present when the argument is null or absent. Both cases are a `HeaderMismatch`.

A *missing* `Mcp-Param-{Name}` for an argument that the body does carry follows the same rule as
the standard headers above. It is accepted by default. It is a `HeaderMismatch` under
`require_request_metadata()`. You can annotate only `string`, `integer` and `bool` properties that
are reachable through a pure `properties` chain. Never annotate through `items`, `$ref` or a
composition keyword.

## Asking the client for more: Multi Round-Trip Requests (MRTR)

Earlier protocol revisions let a live SSE session carry requests that the server started. A tool
could ask the LLM of the client to complete (`ctx.sample`). It could ask the user a structured
question (`ctx.elicit`). Both used that same stream. **2026-07-28 removed that stream with the
sessions that it belonged to.** It replaced them with
[Multi Round-Trip Requests](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr)
(MRTR). A handler of `tools/call`, `resources/read` or `prompts/get` does not block on a
server-to-client request. It returns an `InputRequiredResult`. The client gathers the input. It
**retries the original request as an independent request** (a different JSON-RPC `id`). The retry
carries `inputResponses` and the `requestState` that the client echoed back unmodified.

Two different things used to be mixed under "push notifications". They now have two different
places:

- **Request-scoped** notifications stay tied to the request that they are about. They ride *the own*
  response stream of that call. These are `notifications/progress` and (**Deprecated**)
  `notifications/message`. `ctx.progress(progress, total, message)` and
  `ctx.log(level, logger, data)` queue them. See "Progress and (deprecated) logging" below.
- **Long-lived, connection-scoped** change notifications move to
  [`subscriptions/listen`](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/subscriptions).
  These are the notifications for changes of tool, prompt and resource lists, and for resource
  updates. `subscriptions/listen` is a dedicated long-lived stream that a client opens as its own
  request. The registries of onrush are fixed at `.routes(...)` time. A `subscriptions/listen` call
  acknowledges correctly, but no change event fires in this revision. See the module doc of
  `transport::subscriptions` for the full story.

This is a tool that asks for elicitation. It is hand-built with `ToolDef::from_handler`. The
`#[mcp_tool]` macro does not expose the `InputRequired` path yet. Write the `ToolDef` directly for a
tool that needs it:

```rust
# use onrush::prelude::*;
use onrush::mcp::{ElicitParams, InputRequest, InputRequiredResult, ToolDef, ToolOutcome, ToolResult};
// `Value` and `json!` come from the prelude.

let greet = ToolDef::from_handler(
    "greet", "Greet the caller by name",
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |ctx, _args| async move {
        // A retry carries a verified requestState — reconstitute and finish.
        if ctx.request_state::<Value>()?.is_some() {
            let name = ctx.input_response("who")
                .and_then(|r| r.get("content")).and_then(|c| c.get("name"))
                .and_then(Value::as_str).unwrap_or("friend");
            return Ok(ToolOutcome::Complete(ToolResult::json(json!({ "greeting": format!("Hello, {name}!") }))));
        }
        // First attempt: ask for the name via elicitation.
        let request_state = ctx.mint_request_state(json!({}))?; // opaque app state, if you need any
        Ok(ToolOutcome::InputRequired(
            InputRequiredResult::new()
                .request("who", InputRequest::Elicit(ElicitParams::form(
                    "What's your name?",
                    json!({ "type": "object", "properties": { "name": { "type": "string" } } }),
                )))
                .request_state(request_state),
        ))
    },
);
```

`InputRequiredResult::new()` builds the interim result. `.request(key, InputRequest::…)` adds an
entry to `inputRequests` (`Elicit`, `Sample` or `ListRoots`). **The spec requires that you call at
least one of `.request(...)` and `.request_state(...)`.** An empty result is a bug that the
framework catches. It is not a wrong wire response that nobody notices.

`ctx.mint_request_state(data)` signs the `requestState` and returns its string. `data` is your own
opaque payload (a step name, a partial form, …). The server returns it to you verbatim through
`ctx.request_state::<T>()` when the client retries. See [Security](#requeststate-is-signed-and-verified)
below for what "signed" gives you. onrush rejects the result before it reaches the wire if it asks
for a capability (`elicitation`, `sampling` or `roots`) that the caller did not declare in
`_meta.clientCapabilities` (`-32021 MissingRequiredClientCapability`). This is the own MUST NOT of
the spec. onrush enforces it for you.

On the retry of the client, read back what it sent with `ctx.input_response(key)` (one entry of
`inputResponses`, by the same key that you assigned) or `ctx.input_responses()` (the whole object).

### `requestState` is signed and verified

The server mints `requestState`, but it round-trips through the client. The spec therefore treats it
as controlled by an attacker. A malicious or compromised client can hand back a tampered, stale or
fabricated value. `mint_request_state` signs it (HMAC-SHA256, the same domain-separated recipe that
`Session` and `CookieStore` already use; see `onrush::web::session::sign_domain`). The signature
binds four things:

- **integrity**: any tamper fails the MAC and is rejected;
- **the authenticated principal**: the `Actor` that called when the server minted it. A different
  actor that redeems it is rejected;
- **a TTL**: `onrush::mcp::DEFAULT_REQUEST_STATE_TTL_SECS` (10 minutes) by default. You can pass
  your own through `mint_request_state_with_ttl`;
- **the originating request**: the method plus a digest of its tool name and arguments (or resource
  uri, or prompt name and arguments). A replay against a *different* call is rejected.

Any failure is a `-32602 Invalid params`. onrush deliberately does not say *which* check failed. A
probing client learns nothing from the shape of its own forgery. This binding bounds the replay
window and blocks reuse across users and across requests. It does **not** guarantee single use on
its own. If a `requestState` must be redeemable at most once (a one-time code, for example), track
that yourself.

### Progress and (deprecated) logging

A handler of `tools/call`, `resources/read` or `prompts/get` can queue notifications on its own
response stream. The server delivers them immediately before the final result:

```rust
# use onrush::prelude::*;
use onrush::mcp::{McpCtx, mcp_tool};
# use onrush::mcp::Mcp;
#[mcp_tool]
async fn long_running(ctx: McpCtx) -> Result<String> {
    ctx.progress(0.5, Some(1.0), Some("halfway there"));
    // ... do the rest of the work ...
    Ok("done".to_string())
}
```

This snippet is a literal copy of a compiled doctest on `McpCtx::progress`. `cargo test --doc -p
onrush-mcp` fails if the ctx-only `#[mcp_tool]` shape that it depends on ever changes. The snippet
therefore cannot rot silently.

`ctx.progress` is a no-op unless the `_meta` of the caller carried a `progressToken` that opts in.
A progress notification means nothing without it, so there is nothing to build. When the call has
a token, the response becomes an SSE stream. It has each queued `notifications/progress` in order,
then the final JSON-RPC response. The server buffers the notifications. It sends them together with
the final response when the call returns. It does not stream them live yet.

- Notifications that you queued before a tool call times out arrive together with the timed-out
  result.
- A refused (busy) call has none.
- A timed-out resource read or prompt drops them.
- A handler that never calls `ctx.progress` keeps producing the plain `application/json` response
  that every other handler already gets. Nothing changes for existing handlers.

`ctx.log(level, logger, data)` is the same idea for `notifications/message`. It is **Deprecated**
(see below). In a new server, log to `stderr` or OpenTelemetry instead. It is a no-op, structurally
and not by convention, unless **all three** conditions hold:

1. The server called `Mcp::logging()` (also deprecated) to declare the capability. This is the own
   Capabilities MUST of the spec: "servers that emit log message notifications MUST declare the
   `logging` capability". Without `.logging()`, `ctx.log` can never emit, whatever a handler or a
   request says.
2. The `_meta` of the caller carried `io.modelcontextprotocol/logLevel`.
3. `level` is at or above the requested level.

Conditions 2 and 3 enforce "servers MUST NOT emit `notifications/message` for a request that did not
include \[logLevel]". A handler that calls `ctx.log` unconditionally on every request can never
violate either MUST.

### Limits: timeouts, a concurrency cap, cancellation

The endpoint is exempt from the [request timeout](deployment-configuration.md#request-timeout) of
the app (above). The limits that replace it live on the MCP server. All are opt-in. With none set,
a call runs until it finishes or the client goes away.

```rust
# use onrush::prelude::*;
use onrush::mcp::{Mcp, McpCtx, mcp_tool};
use std::time::Duration;
# /// Search.
# #[mcp_tool]
# async fn search(ctx: McpCtx, q: String) -> Result<String> { Ok(q) }
# #[derive(serde::Serialize)]
# struct Export;
let mcp = Mcp::new("shop")
    .tool_timeout(Duration::from_secs(30))   // default for every call
    .max_concurrent_calls(32)                // refuse the 33rd instead of queueing it
    .tool(search)
    .tool(export_orders);

/// Needs longer than the default.
#[mcp_tool(timeout = "5m")]                  // ms, s, m or h; wins over tool_timeout
async fn export_orders(ctx: McpCtx) -> Result<Export> { /* … */ Ok(Export) }
```

- **Timeouts.** `Mcp::tool_timeout(d)` bounds `tools/call`, `resources/read` and `prompts/get`.
  `#[mcp_tool(timeout = "30s")]` (or `ToolDef::with_timeout`) overrides it for one tool.
  - On expiry, a tool answers with an `isError` result that says it `timed out`. The model sees it
    and can try again or give up.
  - Resources and prompts have no error result. They answer with the JSON-RPC error `-32011`
    (`onrush::mcp::CALL_TIMED_OUT`) that carries the same message.
  - `Duration::ZERO` (or `timeout = "0s"`) means no timeout, as for the request timeout. The own
    zero of a tool switches the server default off for that tool.
  - Framework tools run in-process (`McpCtx::for_framework_tools`, the dev agent). They are not
    limited.
- **Concurrency.** `Mcp::max_concurrent_calls(n)` is one pool for those three methods. When it is
  full, the server refuses the call immediately. A tool gets `isError` with "busy, retry". A
  resource or prompt gets `-32010` (`onrush::mcp::SERVER_BUSY`). The handler never starts, not even
  its synchronous part. `0` means unlimited. A slot is freed when the call finishes, times out,
  panics, or its client disconnects. `server/discover`, the `*/list` methods and
  `subscriptions/listen` do not count.
- **Cancellation.** A timeout, or a client that disconnects before the response, drops the handler
  future at its next `.await`. The same event trips `ctx.cancelled()` (and `ctx.is_cancelled()`).
  A handler that only awaits needs nothing. Work that outlives the future must watch
  `ctx.cancelled().await` to stop or clean up. Examples are a `tokio::spawn`ed task or an external
  job. A call that finishes normally never trips it. A call whose handler panics does. A
  `notifications/cancelled` of a client does not trip it.

**Half-done work.** If you drop a future, it is cancelled at an await point, wherever that is. A
write that you made outside a transaction can be partly applied when the timeout fires or the
client leaves. Make handlers that must not be torn transactional. This is the same caveat as for the
request timeout of the app. Also make retries safe.

### Idempotent tool calls

A client that retries a mutating `tools/call` must not run the tool twice. Opt in on the server,
and the client sets a key in the `_meta` of the call:

```rust
use onrush::prelude::*;
use onrush::mcp::{Mcp, idempotency_sync_schema, IdempotencyConfig};
# #[onrush::resource]
# struct Sale { #[key] #[auto] id: Uuid, #[rush(required)] item: String, #[rush(actor)] cashier_id: i64 }
# async fn wire(repo: Repo) -> Result<()> {
idempotency_sync_schema(&repo).await?; // once at boot
let mcp = Mcp::new("shop")
    .resource::<Sale>()
    .idempotency(IdempotencyConfig::default()); // 24 hours
# let _ = mcp;
# Ok(())
# }
```

```json
{"method": "tools/call", "params": {"name": "sale_create", "arguments": {"item": "tea"},
  "_meta": {"idempotency-key": "till-7-0042"}}}
```

- The key is in `_meta`, not in the arguments. It is in no tool schema, so a model cannot invent
  it, and it does not change the arguments that onrush validates.
- The first call with a key runs. A retry for the same caller, key, mount path, tool and arguments gets the
  stored result with `_meta["idempotent-replayed"] = true`.
- The same key with other arguments is an `isError` result (`idempotency_key_reused`). A retry
  while the first call runs is one too (`idempotency_key_in_flight`).
- onrush stores a result that is not an error. A result over `max_response_bytes` (1 MiB) is
  stored as a marker: a retry gets a result with no content of the tool and
  `_meta["idempotent-response-omitted"] = "too-large"`.
- An `isError` result that names the problem (a validation failure, a refusal, `404`), a JSON-RPC
  error other than `-32603`, an input request and a "busy" refusal free the key. The retry runs
  again.
- An `isError` result that hides a server error (`internal error`), a JSON-RPC `-32603` and a
  timeout keep the key with the outcome "unknown": the work may be done. A retry gets
  `idempotency_key_outcome_unknown` until the key expires. A custom tool that writes and then
  fails with a public error frees the key: return a success, or make the write and the error one
  transaction.
- A client that disconnects while the call runs drops the call. The key stays claimed. A retry gets
  `idempotency_key_in_flight`, and after `in_flight_timeout` (5 minutes)
  `idempotency_key_outcome_unknown`.
- A read-only tool ignores the key. So does a caller with no identity.
- A key is 1 to 255 visible ASCII characters. Another value is a JSON-RPC `-32602`.

The store, the guarantee and its window are the same as for the JSON API. See
[JSON API](json-api.md#idempotency-key) and
[ADR 0032](https://github.com/onrush-rs/onrush/blob/main/docs/design/0032-idempotency-key.md).

### Observability: OpenTelemetry trace context

The spec reserves three unprefixed `_meta` keys: `traceparent`, `tracestate` and `baggage`. They are
for [W3C Trace Context](https://www.w3.org/TR/trace-context/) propagation. A caller that is already
inside a distributed trace can carry it straight into a tool, resource or prompt call. Enable it
with the same opt-in `otel` feature that the rest of onrush uses:

```toml
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mcp", "otel"] }
```

With the feature on, every dispatched request runs inside a span. This includes the long-lived
stream of `subscriptions/listen` and the `initialize` diagnostic of a legacy client. It is not only
an ordinary `tools/call`, `resources/read` or `prompts/get`. The parent of the span is any inbound
`_meta.traceparent` or `_meta.baggage`. The same `opentelemetry::global` propagator is used that the
HTTP request middleware of `onrush-web` already joins. See the
[Introspection & Observability](./introspection-observability.md) chapter for the umbrella
`onrush = { features = ["otel"] }` and the OTLP-export side. A request can come in over HTTP,
forward into a tool call, and go back out over HTTP. It stays one trace end to end. Any W3C Baggage
entries are carried along too. With the feature off (the default), MCP calls still get a `tracing`
span for local log correlation. Only the otel-parenting step is gated.

## Change notifications: `subscriptions/listen`

A client can want change notifications that the server starts (list changes, resource updates). It
opens a long-lived stream. It sends `subscriptions/listen` and opts in to a subset of four types:

```json
{ "notifications": {
    "toolsListChanged": true,
    "promptsListChanged": true,
    "resourcesListChanged": true,
    "resourceSubscriptions": ["file:///project/config.json"]
} }
```

onrush answers with `notifications/subscriptions/acknowledged` as the first message on the stream.
It tags that message, and every later message on this stream, with
`io.modelcontextprotocol/subscriptionId` in `_meta`. The value is the JSON-RPC `id` of the
`subscriptions/listen` request itself. A client that has several open subscriptions can then tell
them apart. The `notifications` field of the acknowledgment is always `{}`. It does not echo your
filter back as agreed. The next paragraph gives the reason.

**What fires on the stream today: nothing, after the acknowledgment.** The tool, resource and
prompt registries of onrush are frozen at `.routes(...)` build time. This is also the reason that
`capabilities.*.listChanged` of `server/discover` is always `false`. Nothing in this crate changes
them, or the content of a resource, while the process runs. onrush therefore has no notification
type that it can honestly agree to yet. The connection stays open. It sends a keep-alive comment
every 20s until you disconnect. A future release can add runtime registry mutation. It wires its
events onto this same stream without a change to the wire contract above.

**Graceful closure.** The server can shut down while your stream is open (Ctrl-C or SIGTERM, or the
shutdown token of the app: `AppState::request_shutdown()`, the signal of `Onrush::serve_on`). You
then get one more message before the stream closes. It is a JSON-RPC response that the `id` of your
`subscriptions/listen` request correlates. It has an otherwise empty `resultType: "complete"` result
(it carries `_meta['io.modelcontextprotocol/serverInfo']`, like every other result). This is the
signal of the spec that the subscription ended cleanly and not by an unexpected disconnect. You
write no code for it. It is automatic.

`ctx.progress` and `ctx.log` (previous section) never appear here. They ride the response stream of
the specific request that they are about, not this one.

## Cross-call state: mint your own handle

MCP is now a stateless protocol. The spec says: "state that needs to span multiple requests … MUST
be referenced by an explicit identifier the client passes on each request." A server can need to
remember something between calls (a long-running job, a multi-step wizard). It gets no protocol
session to use. It mints its own opaque handle. One tool returns the handle in its result. The next
tool takes it back as an ordinary argument:

```rust
# use onrush::prelude::*;
use onrush::mcp::{McpCtx, mcp_tool};
# use onrush::mcp::Mcp;
# async fn spawn_export(repo: Repo) -> Result<String> { Ok("job-1".into()) }
# async fn check_export(job_id: &str) -> Result<String> { Ok(job_id.into()) }
#[mcp_tool]
async fn start_export(ctx: McpCtx) -> Result<String> {
    let job_id = spawn_export(ctx.repo().clone()).await?;
    Ok(job_id) // an opaque handle — the client passes it back below
}

#[mcp_tool]
async fn export_status(ctx: McpCtx, job_id: String) -> Result<String> {
    Ok(check_export(&job_id).await?)
}
```

## Exposing a Resource's CRUD

`Mcp::resource::<R>()` builds one tool for each action of an onrush [`Resource`](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md).
The actions are `create`, `list`, `show`, `update` and `destroy`, and its typed member and
collection actions. The input schema comes from the fields and constraints of the resource:

```rust
# use onrush::prelude::*;
use onrush::mcp::Mcp;
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String }
Mcp::new("app").resource::<Post>().routes("/mcp");
```

A resource can leave out some CRUD tools with `#[rush(operations(list, show, create))]`. The tool list then has no `update` and no `destroy` tool. This is better than a policy that always refuses, because the client never sees a tool that cannot work. The same attribute narrows the JSON API and the derived pages. See [Choose the operations that the edges expose](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#choose-the-operations-that-the-edges-expose).

`Mcp::resource_read_only::<R>()` registers only `{name}_list` and `{name}_show`. The write tools and the typed actions do not exist on that endpoint, so no token and no policy can reach them. Reads still follow the scope of the resource and the edge `Policy`.

`Mcp::resource_without::<R>([..])` leaves out the tools of the operations that you list. Use it when a CRUD tool would always refuse its caller. The typical case is `order_create` beside a collection action `order_open` that is the only way to make an order. Other edges keep the operation. A typed action is `Action::Custom("name")`. A name that `R` does not have is a startup panic.

```rust
use onrush::prelude::*;
use onrush::mcp::Mcp;
# #[onrush::resource]
# struct Order { #[key] #[auto] id: Uuid, #[rush(required)] label: String }
Mcp::new("pos")
    .resource_without::<Order>([Action::Create, Action::Destroy])
    .routes("/mcp");
```

A `Uuid`-keyed resource works the same way. The member `id` property is
`{"type":"string","format":"uuid"}` in `tools/list`. The call takes the id as a string (any form
that `Uuid::from_str` accepts). Results always carry the canonical hyphenated form. An integer or
malformed `id` is a tool error ("`id` must be a UUID string"). `filter: {"id": "..."}` and
`sort: "id"` work. The `tools/list` of an `i64` resource is unchanged.

The `filter` object of the list tool takes `{field: value}` (exact match). On text fields it also
takes `{field: {"contains": "text"}}`. This is a case-insensitive substring match. `%`, `_` and `\`
in the text are literal (SQLite folds ASCII case only). It is the same `filter[field][contains]`
that the [JSON API](json-api.md) accepts.
Every field also takes `{"ne": value}` and `{"in": [v1, v2]}` (up to 100 values, none with a comma). A number, `Decimal`,
`#[rush(decimal)]` or `datetime` field takes `{"gt": ..}`, `{"ge": ..}`, `{"lt": ..}` and `{"le": ..}`
too. Operators on one field are ANDed, so `{"price": {"ge": "5", "lt": "10"}}` is a range.
A `datetime` value is `"2026-07-04T12:00:00Z"`, a date or epoch seconds. A money value is a string (`"19.99"`).
A bad value is a tool error that names the filter.

A column with `#[rush(read_if = path::fn)]` (0.33) is served only to a caller that the function
accepts. A tool result has no key for it otherwise. A `filter` or `sort` on it is the tool error
for an unknown field. A `create` or `update` argument for it is dropped. `tools/list` is the same
for every caller, so the description of the field says that it has a read rule (the schema has no
extra keyword, because a model API can refuse one that it does not know). A tool that you write
with `#[mcp_tool]` returns what you serialize: call `onrush::orm::project` on a row first. See
[Field read rules](authorization-actors.md#field-read-rules).

`#[rush(hide(..))]` is layout for the derived pages only. A tool serves a column that has `hide(index, show)`. For this reason `Mcp::resource` logs a warning at build time for each column that no read page shows and that has no `read_if`. To keep a secret out, use `read_if` or `private`.

A receiver-less `#[action]` (a collection action that creates one row) becomes a tool with no `id`.
It runs through the create path. See
[Collection actions](ai-mcp.md#collection-actions-as-mcp-tools).

A resource with a `#[rush(parent)]` foreign key takes the id of the parent as a required argument on
every one of its tools. The argument is named after the key column (`post_id`). The server first
reads the parent under its own read scope (hidden gives "not found"). It stamps the key on create
and matches it on the other tools. A child that is not actor-aware needs no edge `Policy` for
`{name}_list` and `{name}_show` when its parent is actor-aware: the read rule of the parent decides.
Its write tools and typed actions still need an edge `Policy`, or rules of its own. See
[Parent-scoped resources](ai-mcp.md#parent-scoped-resources-as-mcp-tools).

A member action that you mark `#[action(many)]` gets a second tool, `{resource}_{action}_many`
(`post_publish_many`), next to its `post_publish`.

- Arguments: `ids: string[]` (integers for an `i64` key; at most 100; a repeated id runs once; plus
  the parent argument on a nested resource) and the declared arguments of the action. The server
  applies them to every id.
- The tool runs the action over all ids in one transaction, **all or nothing**. It answers
  `{"items": [..]}` in the order given.
- One hidden or missing id gives a "not found" tool error. One id that the policy of the action
  refuses gives a "forbidden" error. A validation failure gives a keyed error that names the id. On
  any of them, nothing changed.
- Its annotations are those of the member tool (`destructiveHint` when the action mutates, never
  idempotent).
- The server asks the edge `Policy` for `Custom(name)` once for each distinct id, with the id, as for
  the member tool.
- An action without `many` has no `_many` tool. An action named `{name}_many` next to a `many`
  `{name}` is a compile error (the two would be one tool name).

Authorization mirrors the JSON API exactly. An **actor-aware** resource (`#[rush(actor)]`)
authorizes its CRUD in the data layer (owner-scoped). It needs no policy. Everything else is checked
against the edge [`Policy`](authorization-actors.md). The edge `Policy` **denies when none is
installed**, so the endpoint is never an unauthenticated write primitive. The policy (and
`McpCtx::authorize`)
receives the id as `Option<AnyId>`: `Some` for a member action, `None` for a collection action.
A resource with `#[rush(sign_in_required)]` refuses an anonymous call with the tool error
`authentication required`. An `Access::deny_with("reason")` refusal puts the reason in the text
of the tool error. `Access::deny_with_key(..)` and `Error::invalid_key(..)` print the English
default: MCP does not translate messages. `Error::invalid("message")` gives a `_base` validation error.
Mount it behind [`.oauth(..)`](#oauth). The user of the token is then the actor that an actor-aware
resource scopes by. `Mcp::resource` is the one way to expose a resource (see
[AI / MCP](ai-mcp.md)). 0.24 removed `resource_tools::<R>()` and the `onrush::ai::McpServer` shim.

## OAuth

Protect the endpoint by making it an OAuth 2.1 **Resource Server**. This is one builder call:

```rust
# use onrush::prelude::*;
use onrush::mcp::Mcp;
# use onrush::mcp::{McpCtx, mcp_tool};
# /// Search.
# #[mcp_tool]
# async fn search_posts(ctx: McpCtx, q: String) -> Result<String> { Ok(q) }
use onrush::mcp::OAuth;

Mcp::new("app")
    .tool(search_posts)
    .oauth(OAuth::builtin().require_scope("mcp:read"))
    .routes("/mcp");
```

With OAuth configured, the endpoint does these things:

- It serves **protected-resource discovery** at `/.well-known/oauth-protected-resource` (RFC 9728).
- It rejects an unauthenticated call with `401` and a `WWW-Authenticate` header. The header carries
  the discovery pointer. The client follows it to authenticate.
- It validates the `Bearer` token, which is **audience-bound** to this endpoint. It enforces scopes.
- It resolves the subject of the token into the
  `actor` of the call
  (and its scopes into `ctx.scopes()`). `ctx.require_scope("mcp:write")?` and the `Policy` path
  therefore work for token clients exactly as for cookie clients.

### Relationship tools

For a flat post resource with [editable tags](relationships.md#many-to-many),
`post_show_tags` takes the post `id` and returns `{"ids":[1,2]}` for integer tags.
`post_sync_tags` takes `id` and an array of up to 200 target `ids`. It replaces
the selection atomically. An empty array clears it. These tools follow the
show and update permissions respectively. A read-only mount omits the sync tool.

### Scopes of tools

A scope gates each tool, not only the endpoint. `require_scope` makes every call of the endpoint
hold that scope. It cannot tell a read from a write. So every tool has a **scope class**, and a
call that comes in on an access token must hold the scope of the class:

- `list` and `show` of a resource are **read** tools.
- `create`, `update`, `destroy` and every action of a resource are **write** tools. This includes
  `{name}_many` and a collection action. A typed action is a write even when it only reads.
- A write tool needs the scope `mcp:write`. A read tool needs no scope beyond `require_scope`.
- `tools/list` for a token shows only the tools that the token can call. The answer is `private`,
  so a shared cache never serves it to another token.
- A `tools/call` of a tool that the token cannot call is a tool error (`isError`) that names the
  missing scope. The data layer does not run.
- A call with no token (a session cookie, or an endpoint with no `.oauth(..)`) is not checked.
  Scopes belong to tokens.

Change the scopes on the `Mcp` builder. The write scope is advertised in `scopes_supported`, so the
built-in Authorization Server can grant it:

```rust
# use onrush::prelude::*;
use onrush::mcp::{Mcp, OAuth};

# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[rush(actor)] author_id: Uuid }
Mcp::new("app")
    .resource::<Post>()
    .read_scope("posts:read")   // optional: a scope for list and show
    .write_scope("posts:write") // default: "mcp:write"
    .oauth(OAuth::builtin().require_scope("mcp:read"))
    .routes("/mcp");
```

`any_scope_may_write()` removes the write scope. A token with only `mcp:read` can then write, as
before 0.30. Use it only when your tokens carry no useful scope and the data layer is the only gate.

A hand-written tool declares its class with `#[mcp_tool(read)]`, `#[mcp_tool(write)]` or
`#[mcp_tool(scope = "posts:admin")]`. `ToolDef::with_scope(ToolScope::Read)` does the same.
**A tool with no class is a write tool.** So a tool that you forget to mark cannot leak a write to
a read token. Mark each tool that only reads `read`, else a token without `mcp:write` cannot see or
call it. The `read_only` hint does not change the class. A scope is one name with no space.

The edge `Policy` does not see scopes. Scopes gate the tool list and the call before the policy
runs. They never replace the data-layer rules.

### Who issues the tokens

**Built-in Authorization Server** (`OAuth::builtin()`). onrush issues the tokens itself, so you need
no external IdP. Register the client. onrush then serves the full flow:

```rust
# use onrush::prelude::*;
use onrush::mcp::OAuth;
# let _ =
OAuth::builtin()
    .require_scope("mcp:read")
    .client("my-client", ["https://client.example/callback"])
# ;
```

It mounts these routes:

- `/.well-known/oauth-authorization-server` (RFC 8414),
- `GET /authorize` (PKCE is mandatory; it reuses the login and session of your app, then
  auto-consents for the signed-in user),
- `POST /token` (authorization-code grant, which gives an audience-bound access token).

Tune it with `.access_ttl(secs)` and `.login_path("/login")`.

Add `.cimd_resolver(resolver)` to accept **Client ID Metadata Documents**
([CIMD](https://datatracker.ietf.org/doc/html/draft-ietf-oauth-client-id-metadata-document-00)).
This is the *preferred* mechanism of MCP (as of 2026-07-28) for a client and a server that have no
prior relationship. The `client_id` of a CIMD client is an `https://…/…` URL. It resolves to a small
JSON document (`client_id`, `client_name`, `redirect_uris`). onrush fetches, validates and caches it
the first time that it sees the id. There is no registration round trip. There is no server-side
state that grows with every caller. Every `redirect_uris` entry in the document must meet the same
Communication Security bar as a DCR registration (**MUST** be `localhost` or HTTPS). A self-hosted
document is exactly as untrusted as a registration body, so it does not get a laxer check:

```rust
use onrush::mcp::OAuth;
use std::sync::Arc;
use onrush::mcp::HttpsResolver; // feature "oauth-cimd"

# let _ =
OAuth::builtin()
    .require_scope("mcp:read")
    .cimd_resolver(Arc::new(HttpsResolver::new()))
# ;
```

`resolver` implements the `CimdResolver` trait
(`async fn fetch(&self, url) -> Result<Fetched, CimdError>`). `Fetched` carries the body and an
optional `Cache-Control: max-age` hint. The default build carries no network dependency. For a real
fetch, wire in `HttpsResolver` (feature `oauth-cimd`, which pulls in `reqwest`). For tests or a
custom transport, use your own resolver.

`HttpsResolver` applies the CIMD abuse-protection guidance of the spec:

- a request timeout,
- no redirect following (the `client_id` of the fetched document must equal the request URL exactly,
  so a redirect could never validate anyway),
- a streaming size cap that aborts in the middle of the response and does not buffer first,
- destination checks for both literal IPv4 and IPv6 addresses and DNS answers.

The connector uses only checked public addresses. It does not resolve them a second time.
Environment proxies are disabled, redirects are refused, and TLS verification stays enabled. A
deployment with strict SSRF requirements should also filter egress at the network layer.

The redirect URI of a CIMD client is self-asserted (not vetted by a developer). It therefore goes
through the same interactive, CSRF-protected consent screen as a dynamically registered client below.
It never auto-consents. A loopback (`localhost`) redirect also gets an extra warning on the page.
Nothing in a metadata document can prove which program actually controls that port.

**Dynamic Client Registration** (RFC 7591) is **deprecated** as of MCP 2026-07-28 in favor of CIMD
above. It is kept for authorization servers that your clients can target and that do not support CIMD
yet. Add `.allow_dynamic_registration()` to let clients register themselves at `POST /register`.
Registration is anonymous, so it is **off by default**. Enable it only when you want any client to
connect.

- Registered clients are public (PKCE, no secret), bounded and node-local.
- Their redirect URIs must be `https`, loopback `http`, or a private-use scheme.
- Like a CIMD client, a self-registered client does not auto-consent. The user sees an interactive,
  CSRF-protected approval screen at `/authorize`. Statically enrolled `.client(...)`s, with trusted
  redirect URIs, still auto-consent.
- `OAuth::allow_dynamic_registration` carries a `#[deprecated]` attribute that names the migration.
- A registration can include `application_type` (from OpenID Connect Dynamic Client Registration).
  The built-in AS of onrush does not implement OpenID Connect. The spec says "non-OIDC servers safely
  ignore the parameter". So the AS accepts any string value and echoes it back unexamined. Only a
  value that is not a string gives `400 invalid_client_metadata`. That is a malformed request. It is
  not an application type that this AS does not recognize.
- An MCP client should still send an appropriate `application_type` (`"native"` for a loopback, CLI or
  desktop client, `"web"` otherwise). Authorization servers that *do* enforce it need it. Under OIDC,
  omitting it defaults to `"web"`. This can silently reject the loopback or private-use-scheme
  redirect URIs of a native app.

### The consent screen

The approval screen is the one page in your app that a third party sees in the middle of an
integration. It appears at the moment when they decide whether to grant an AI client access to their
account. onrush therefore ships it styled: a self-contained inline stylesheet, no assets, no external
requests, light and dark. It is not a bare form. It shows these things:

- the name of the client,
- the raw `client_id` beneath a self-asserted display name,
- the requested scopes,
- the full redirect URI (a CIMD-security **MUST**),
- the loopback warning above.

Its copy is localized through the same hook that the error and CSRF pages of onrush-web use. An app that already
passed `onrush::i18n::error_pages_locale` to `Onrush::error_pages` gets a translated consent screen with no extra wiring. To
translate it, add the `onrush-oauth-consent-*` message ids to your catalog:
`onrush-oauth-consent-heading`, `-intro`, `-application`, `-scope`, `-no-scope`, `-redirect`,
`-warning-label`, `-localhost-warning`, `-approve`, `-deny`, `-title`. Any key that you do not
translate keeps the English of onrush.

To render the screen in your own shell instead, install a `consent_renderer`:

```rust
use onrush::mcp::{ConsentPage, OAuth};
# use onrush::mcp::HttpsResolver;
# fn my_header() -> &'static str { "" }
# let resolver = std::sync::Arc::new(HttpsResolver::new());
# let _ =
OAuth::builtin()
    .cimd_resolver(resolver)
    .consent_renderer(|page: &ConsentPage| format!(
        "<!doctype html><html lang=\"{}\"><body>{}{}</body></html>",
        page.lang(), my_header(), page.form_html(),
    ))
# ;
```

The `ConsentPage` exposes everything that the screen needs: `client_name()`, `client_id()`,
`redirect_uri()`, `scope()` and `scopes()`, `is_loopback_redirect()`, `lang()`, and
`t(key, fallback)` for the own copy of onrush. Its string accessors are **raw and controlled by the
client**. Render them through a template engine that escapes by default. Or escape them yourself with
`onrush::mcp::auth::html_escape`.

One thing stays with onrush: `page.form_html()`. It has the POST target, the hidden fields, and the
CSRF token that is bound to the session and makes an approval unforgeable. Your markup must embed it
verbatim. If a renderer does not, onrush logs a warning and uses its built-in page for that request.
The alternative is a page that looks fine and cannot authorize anything. The check is a guard rail
against forgetting the form. It is not a sandbox, because a renderer is your own code that runs in
your own process. What makes an approval unforgeable is on the server. `/authorize/consent` computes
the CSRF token again from your app secret and the *current* session. It compares them in constant
time, whatever the page looked like.

If you own the document, you also own two obligations of the spec. The own page of onrush satisfies
them, and nothing can check them for you. Show `page.redirect_uri()` in full (a CIMD-security
**MUST**). Warn when `page.is_loopback_redirect()` is true (its **SHOULD**). Otherwise a user who
approves a `localhost` redirect cannot know which local program receives the code.

### `iss` and issuer binding (RFC 9207)

Every authorization response carries `iss` (the issuer identifier of the AS). This applies to a
success and to an error redirect. The AS metadata advertises
`authorization_response_iss_parameter_supported: true`. This is the mitigation for the mix-up attack
from [RFC 9207](https://www.rfc-editor.org/rfc/rfc9207). An MCP **client** records the issuer that it
expects before it redirects to `/authorize`. It **must** reject the authorization response, and
refuse to redeem the code, in two cases:

- A present `iss` does not match.
- `iss` is missing, once `authorization_response_iss_parameter_supported` is advertised.

onrush ships no MCP client. It ships only the Resource Server and the built-in Authorization Server.
That validation therefore has no place in this crate. An app that builds an MCP client on the HTTP
stack of onrush must implement it. The same client-side responsibility applies to persisted client
credentials. Key them by the identifier of the issuing authorization server. Never reuse them with a
different one. See
[Authorization Server Binding](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/client-registration#authorization-server-binding)
in the spec.

Add `.allow_refresh()` to also issue **refresh tokens**. `.refresh_ttl(secs)` tunes the lifetime
(default 30 days). A client then renews its access token through `grant_type=refresh_token`, without
a new authorization. Tokens **rotate** on every use. If a client reuses a spent token, the server
revokes its whole family (OAuth 2.1 rotation and reuse detection). The single-use and reuse state is
best-effort and node-local. Codes and refresh tokens are bound to a random instance epoch. A restart
invalidates outstanding grants, so spent tokens and revoked families cannot revive. Multi-node
deployments need sticky routing or an external authorization server.

### Credential-epoch binding

A password change should invalidate the credentials that the app issued before it. onrush already does
this for its own sessions. But the "changed password" epoch is a column in your own users table.
This crate cannot check it. What it gives you is the one verified claim that you need to run the check
yourself. `ctx.token()` returns the verified claims of the token beyond the subject and scopes that
`actor()` and `scopes()` already have. `TokenInfo::issued_at()` is the `iat` of the token.

```rust
use onrush::prelude::{Error, Result};
use onrush::mcp::McpCtx;

fn require_fresh_credential(ctx: &McpCtx, pw_changed_secs: i64) -> Result<()> {
    let issued_at = ctx.token().and_then(|t| t.issued_at());
    match issued_at {
        Some(iat) if iat >= pw_changed_secs => Ok(()),
        // No token, or a token with no `iat` at all, is stale too — fail closed.
        _ => Err(Error::forbidden("this credential predates the last password change")),
    }
}
```

`issued_at()` is an `Option` for two reasons. Both are deliberate:

- `ctx.token()` itself is `None` for a call with no OAuth access token at all. An example is a
  session cookie, or an endpoint with no `.oauth(...)` configured.
- A genuine OAuth call can also carry `None`. `iat` is an OPTIONAL claim in RFC 7519, so a token from
  an external IdP (`JwtVerifier` of `oauth-external`) can lack it.

In both cases, onrush passes through exactly what the verifier certified. It never invents a value.
This is why the pattern above treats "don't know" as "stale". A fabricated `0` would compare as older
than everything. That fails safe by accident. A fabricated *now* would compare as newer than
everything. That really fails open.

**What this particular check guarantees:** every access token that the app minted before the password
change fails it on its next use. It does not live out its `exp`. The exposure window of an
already-issued token no longer scales with `access_ttl`. This is what makes a longer `access_ttl`
safe to adopt.

**What it does not guarantee:** with `allow_refresh` on, `iat` alone does not bound a refresh chain.
The refresh grant of the built-in AS stamps every rotated access token with `iat = now` at the moment
of rotation. A refresh token that leaked before the password change still mints an access token whose
`iat` looks fresh. For that case, check `auth_time` instead.

### Bounding the refresh chain: `auth_time`

`TokenInfo::authorized_at()` is the OIDC Core `auth_time` claim. It is the time when the end-user
authentication that started the grant occurred. `issued_at()` is different: it is the time when
*this* token was minted. Unlike `iat`, `auth_time` does **not** reset on rotation. The refresh grant of
the built-in AS copies it straight from the own `auth_time` of the presented refresh token into every
token that it mints. This applies to the new access token and to the newly rotated refresh token. It
does not stamp it again. A refresh token that leaked before the password change therefore keeps
producing access tokens whose `iat` looks fresh but whose `auth_time` still predates the change. A
check against `auth_time` catches what a check against `iat` cannot:

```rust
use onrush::prelude::{Error, Result};
use onrush::mcp::McpCtx;

/// Bounds the whole refresh family, not just one already-issued access token — a refresh token
/// leaked before the password change is refused on its very next rotation.
fn require_fresh_authentication(ctx: &McpCtx, pw_changed_secs: i64) -> Result<()> {
    let auth_time = ctx.token().and_then(|t| t.authorized_at());
    match auth_time {
        Some(auth_time) if auth_time >= pw_changed_secs => Ok(()),
        _ => Err(Error::forbidden(
            "this credential's authentication predates the last password change",
        )),
    }
}
```

This has the same fail-closed shape as `issued_at()`, for the same reason. `auth_time` is OPTIONAL in
OIDC Core (an external IdP can omit it). Never default `None` to `iat` or to "now". Either default
would silently reintroduce the exact bypass that this claim exists to close.

**Migrating with live refresh tokens.** A refresh token that the app issued *before* this AS version
deserializes with `auth_time: None`. (`allow_refresh` and `access_ttl` shipped in 0.6.x, so a
deployment that upgrades can have live ones.) Rotating such a token therefore produces an access token
whose `authorized_at()` is also `None`. `require_fresh_authentication` above treats it as stale, like
any other claim that nobody can verify. This is deliberate, and it is the safe direction. The tempting
alternative is to treat the *rotation* time of a legacy token as its `auth_time`. That is exactly the
bypass that this section closes, moved to the upgrade boundary.

Rotation does **not** heal this. `grant_refresh` copies `auth_time` from the presented refresh token
verbatim. A family that started with `None` stays `None` through every rotation, forever. It never
acquires a real value on its own. A pre-upgrade token stops failing `authorized_at()`-based checks in
one way only: its holder completes a **fresh** authorization-code grant. This is a new family, and the
authorization step of that grant seeds it with a real `auth_time`. The token keeps satisfying a check
on `issued_at()` alone throughout, exactly as before. See the CHANGELOG for this release.

The migration case above does not affect non-refresh grants. A plain authorization-code exchange (no
`allow_refresh`, or a client that never presents a refresh token) always stamps a real `auth_time`. It
does **not** equal `iat` there. The server stamps `auth_time` when it approves the authorization
request (`handle_authorize` and `handle_consent`). It stamps `iat` later, when it exchanges the code
(`token_response`). The two differ by the time that this took, up to `CODE_TTL_SECS` (600s) if the
client held on to the code. For the first mint of a token, `auth_time` is never *later* than `iat`. The
`iat` of a rotated token keeps advancing on every rotation, and its `auth_time` does not. This is the
whole property of this section.

**The stolen-session-cookie gap, and how it is closed.** Both stamping sites resolve the session of
the caller with `onrush::web::authz::actor_from_session_checked`. So does a plain session-authenticated
`tools/call`, `resources/read` or `prompts/get` that never goes through `/authorize` at all. With
**nothing else installed**, that function is exactly `onrush::web::authz::actor_from_session_unchecked`. It reads
the user id of the signed session cookie. It consults no app-level session-revocation counter. By
default, an attacker can have a copy of the session cookie of the victim from *before* a password
change. The attacker can still complete a fresh authorization against the built-in AS *after* the
change. The `auth_time` of the resulting grant reads as authentic. `require_fresh_authentication`
above accepts it. Every token that the server rotates from that grant carries that (falsely fresh)
`auth_time` for the whole lifetime of the family.

To close this gap (issue #187, follow-up to #182), onrush needed an object-safe extension point. It
mirrors `onrush::web::authz::BearerVerifier`, for the same reason that trait exists and not a direct
call. `onrush-mcp` deliberately never depends on `onrush-auth` (auth is an opt-in extension crate). The
built-in AS therefore cannot call `onrush::auth::current_user` or read `auth_version` directly. The new
trait is `onrush::web::authz::SessionAuthVerifier`.
`onrush::auth::SessionRevocationVerifier<User>` is the ready-made implementation that `auth_version`
backs. **Install it**, in the same way that you install an `ApiTokenVerifier` for bearer tokens. The gap
above then closes for every session-authenticated MCP entry point at once, not only `/authorize`:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct User { #[key] #[auto] id: Uuid, #[rush(required)] email: String }
# impl onrush::auth::AuthUser for User { fn password_hash(&self) -> &str { "" } }
# fn wire(config: Config, repo: Repo) {
let app = Onrush::new(config, repo)
    .manage(onrush::auth::SessionRevocationVerifier::<User>::shared());
# }
```

`::shared()` returns the verifier already typed as `SharedSessionAuthVerifier`. This is the type that
`.manage()` files it under, and the only one that the lookup reads. The install therefore cannot land
in a slot that nothing consults. (`rush gen auth` now inserts this line itself. It generates a test
that fails until the line is there.)

With a verifier installed, a session that `revoke_sessions` invalidated resolves to `Actor::Anonymous`
wherever the app checks it:

- `/authorize` sends the caller back to log in. It does not mint a code.
- `/authorize/consent` refuses to approve (`401`).
- A plain session-authenticated tool call runs as anonymous. It does not run as the stale identity
  that the cookie names.
- The server never stamps an `auth_time` from a cookie that the verifier rejects.

This closes the *stolen-session-cookie* gap in the same way that `auth_time` itself closes the
*rotation* gap. Together they mean that a leaked refresh token and a leaked session cookie can no
longer forge freshness, once the owner of the account has revoked it.

### Session revocation reaches built-in tokens

The same verifier also governs the tokens that the built-in AS mints. The user authorizes in the
`/authorize` or `/authorize/consent` step, which runs with the session of the user. At this step the AS
asks the installed `SessionAuthVerifier` for the revocation epoch of the session (`auth_version` in
`onrush-auth`). It signs the epoch into the authorization code, the access token and the refresh token
as a `rev` claim. A refresh rotation copies it verbatim and never reads it again. On every request, the
Resource Server asks the verifier whether that epoch is still current for the user of the token.
`/token` asks again on the code exchange and on every refresh. After `revoke_sessions::<User>`, these
things happen:

- The earlier access tokens of the user fail with `401 invalid_token` on their next request. This
  applies to resource tools and hand-written tools alike.
- Their refresh tokens fail with `invalid_grant`.
- A fresh sign-in (at the new version) mints tokens that work.

The cost is one verifier round trip (a user-row read) for each MCP request, exactly as for a session
cookie.

Rules that you must know:

- **Fail closed.** While a verifier is installed, the server rejects a lookup error, a deleted user, a
  subject that it cannot parse, and a token with no `rev` claim.
- **No verifier installed, no change.** The server then accepts tokens as before. They carry no `rev`.
- **Tokens in flight at an upgrade.** Access and refresh tokens that the app minted before this check
  existed carry no `rev`. If the app has a verifier installed, the server refuses them. Clients get a
  `401` or `invalid_grant` once and must authorize again. A refresh cannot upgrade them, because it
  copies the missing claim forward. Apps with no verifier see nothing.
- **A custom `SessionAuthVerifier`** must implement `revocation_epoch` and `verify_epoch`. The defaults
  (`None` and `false`) make it refuse every MCP token. They do not silently skip the check. The first
  authorization that the server mints from it logs a `warn` that names the two methods.
- **External issuers** (`OAuth::external(..)`, `with_verifier` with your own `TokenVerifier`) are not
  reached. Their tokens were not minted from your sessions. Revoke at the IdP, use introspection, or
  make `map_subject` consult the account state. `map_subject` on a *built-in* token applies after the
  revocation check, which keys on the own subject of the token.
- **The check is per verifier.** It keys on `TokenVerifier::carries_revocation_epoch` (`true` only for
  `BuiltinVerifier`). A verifier of your own that delegates to `BuiltinVerifier` gets the default
  `false`. The built-in tokens that it accepts then skip the check. Forward the method, or keep the
  built-in verifier unwrapped.
- A hand-written tool can still bind to `auth_time` or `iat`
  ([Credential-epoch binding](#credential-epoch-binding)). An example is a re-authentication window
  that is shorter than the revocation epoch.

**This is opt-in, and it matters if you skip it.** If you `AppState::manage` nothing, this is not a
regression. The behavior is identical to onrush before #187 existed, session cookie for session
cookie. Suppose your app does not install a verifier. The old guidance then still applies:

- Keep session cookie lifetimes short.
- Gate a sensitive action with an `onrush_auth`-aware check (for example `onrush::auth::current_user`)
  in addition to `authorized_at()`. That path has always consulted `auth_version` directly. It loads the
  full `User` row, so the check is free where it already runs.

Installing `SessionRevocationVerifier` *does* cost something that the uninstalled path does not. It is
a database round trip on every request that resolves a user actor from a session cookie. To detect a
revocation that happened after the app minted the cookie, the check must ask somewhere that is not the
cookie. See the docs of `onrush::web::authz::actor_from_session_checked` for the full cost accounting.

**External IdP.** onrush is only the Resource Server. Plug in a verifier for tokens that your identity
provider issued. Advertise it for discovery:

```rust
use onrush::mcp::OAuth;
# use onrush::mcp::{AuthError, TokenVerifier, VerifiedToken, VerifyCtx};
# struct MyJwksVerifier;
# #[async_trait::async_trait]
# impl TokenVerifier for MyJwksVerifier {
#     async fn verify(&self, _token: &str, _ctx: &VerifyCtx<'_>) -> Result<VerifiedToken, AuthError> { unimplemented!() }
# }
# let my_jwks_verifier = std::sync::Arc::new(MyJwksVerifier);
# let _ =
OAuth::with_verifier(my_jwks_verifier)
    .authorization_server("https://accounts.example.com")
    .audience("https://api.example.com/mcp")
# ;
```

A verifier implements the `TokenVerifier` trait. It validates the token. It returns a `VerifiedToken`
(subject and scopes, plus `iat` and `auth_time` when the token carries them). The trait is `async`,
through the `async-trait` crate. Add `async-trait` to your own `Cargo.toml`. onrush does not re-export
it:

```rust
use onrush::mcp::{AuthError, TokenVerifier, VerifiedToken, VerifyCtx};

struct MyJwksVerifier { /* JWKS cache, HTTP client, … */ }
# struct Claims { sub: String, scopes: Vec<String>, iat: i64, auth_time: i64 }
# impl MyJwksVerifier {
#     fn validate(&self, _token: &str) -> Result<Claims, AuthError> { unimplemented!() }
# }

#[async_trait::async_trait]
impl TokenVerifier for MyJwksVerifier {
    async fn verify(&self, token: &str, _ctx: &VerifyCtx<'_>) -> Result<VerifiedToken, AuthError> {
        let claims = self.validate(token)?; // your signature/issuer/audience/expiry validation
        Ok(VerifiedToken::new(claims.sub, claims.scopes)
            .with_issued_at(Some(claims.iat))
            .with_auth_time(Some(claims.auth_time)))
    }
}
```

The `oauth-external` feature ships a ready-made verifier for an IdP that publishes a JWKS. You write
this impl only when that verifier does not fit. Examples are token introspection, tokens that are not
JWTs, or extra checks of your own.

**An external subject is not one of your user ids.** The `sub` in the token of your IdP names a
principal *in that IdP*. A numeric `42` there means "principal 42 of the IdP". It does not mean user 42
in your database. onrush therefore does not silently authorize it as one. Without an explicit mapping,
the actor of such a call is `Actor::Anonymous`. Link the identities yourself with `.map_subject(...)`.
Key it on the issuer that this configuration trusts:

```rust
# use onrush::prelude::*;
use onrush::mcp::OAuth;
# use onrush::mcp::{AuthError, TokenVerifier, VerifiedToken, VerifyCtx};
# struct MyJwksVerifier;
# #[async_trait::async_trait]
# impl TokenVerifier for MyJwksVerifier {
#     async fn verify(&self, _token: &str, _ctx: &VerifyCtx<'_>) -> Result<VerifiedToken, AuthError> { unimplemented!() }
# }
# let my_jwks_verifier = std::sync::Arc::new(MyJwksVerifier);
# fn linked_user_id(_issuer: &str, _sub: &str) -> Option<i64> { None }
# let _ =
OAuth::with_verifier(my_jwks_verifier)
    .authorization_server("https://accounts.example.com")
    .map_subject(|sub| match linked_user_id("https://accounts.example.com", sub) {
        Some(id) => Actor::user(id),
        None => Actor::Anonymous,
    })
# ;
```

`linked_user_id` should be your own lookup of `(issuer, subject)` to user id. Fill it when a user
connects their IdP account. `id` is the key of your user model, an `i64` or a `Uuid`. `OAuth::builtin()`
needs none of this. It mints the subject itself from the signed-in session, so it stays a first-party
user id. That subject is the canonical text of the id: decimal for an integer or a lowercase hyphenated
uuid. The server reads it back in the same way. A braced, urn, simple or uppercase uuid in a `sub`
names nobody.

## Deprecated: Roots, Sampling, Logging

MCP 2026-07-28 (SEP-2577) deprecates three features. They remain fully functional during the
twelve-month deprecation window of the spec. onrush keeps supporting them. But **new servers should not
adopt them**:

- **Roots** (`InputRequest::ListRoots`, `ClientCapabilities.roots`). Instead, pass directories or files
  through tool parameters, resource URIs, or your own server configuration.
- **Sampling** (`InputRequest::Sample`, `SamplingParams`, `ClientCapabilities.sampling`). Instead,
  integrate directly with the API of an LLM provider.
- **Logging** (`McpCtx::log`, `Mcp::logging`, `ServerCapabilities.logging`). Instead, log to `stderr`
  (stdio transports) or emit [OpenTelemetry](https://opentelemetry.io/).

Each of these carries a `#[deprecated]` attribute in the own API of onrush. If you build against them
today, you get a compiler warning that names the suggested migration. This matches the own wording of
the spec. `Elicit`, `ElicitParams`, `notifications/progress` and `ctx.progress` are **not** deprecated.
The elicitation path of MRTR and progress reporting are both still the recommended way to do what they
do.

## Connecting a client

A local client points at the endpoint through `.mcp.json`:

```json
{ "mcpServers": { "blog": { "type": "http", "url": "http://localhost:4321/mcp" } } }
```

That config is only a transport and a URL. MCP dropped the `initialize` handshake in 2026-07-28. The
schema of `.mcp.json` has no field for a protocol version or a handshake. So nothing here needs an
update for the jump, and nothing is dishonest about leaving it as it is. Both kinds of client connect.
A client that already speaks 2026-07-28 statelessly works exactly as shown above. A client that still
opens with the old `initialize` handshake gets served under the revision that it negotiates. See
["Older clients still work"](#older-clients-still-work-onrush-is-dual-era) for what this includes and
what it does not include.

Suppose you called `modern_only()`. A legacy client then gets an `UnsupportedProtocolVersionError` that
names the versions that this server speaks. It does not get a working session. In that case, exercise
the endpoint with `curl`. `onrush::mcp::standard_headers` and `request_meta()` compute the wire shape
that a conforming client sends (see the transport section above). Or use a client library that already
implements 2026-07-28.

For an endpoint that OAuth protects, the client discovers the authorization server from the
`WWW-Authenticate` header and the protected-resource metadata. It runs the OAuth flow automatically.

## See it end to end

The [blog example](https://github.com/onrush-rs/onrush/blob/main/examples/blog/src/lib.rs) wires a custom
`search_posts` tool next to the CRUD of `Post` at `/mcp`. The OAuth one-liner is shown in a comment.

External JWT verifiers bound the age of trusted JWKS to five minutes by default. Known `kid` values
expire too. After the age bound, an IdP outage rejects verification until a refresh succeeds.
`JwtVerifier::max_key_age` configures this tradeoff. `refresh_backoff` defaults to 60 seconds. It
applies to failures and unknown kids. Refreshes are synchronized. The verifier rejects excess refresh
callers immediately. Refreshes have these limits:

- a ten-second overall deadline,
- five-second HTTP deadlines,
- a 256 KiB response cap.

Redirects and environment proxies are disabled. HTTPS is required, except for explicit loopback HTTP
endpoints that local IdPs and integration tests use.

### Admission and credential boundaries

The built-in authorization server rejects undeclared scopes with `invalid_scope`. Dynamic client
registrations expire after 24 hours. Their endpoint admits at most ten requests for each peer in each
minute. Static registrations are not affected. CIMD fetches require an authenticated session. They
share a budget of 30 cache misses in each minute, four concurrent fetches, and a ten-second deadline.
Cache saturation evicts entries. It does not disable caching. These limits bound work even when a
caller changes URLs on every request.

Authorization codes and refresh tokens are bound to a cryptographically random OAuth-instance epoch. A
process restart invalidates all such grants, together with its replay ledger. Clients must authorize
again. Access tokens keep their normal expiry. Refresh families that reuse detection revoked cannot
revive after a restart. Share one cloned `OAuth` value within a process. Use sticky routing or an external provider
for multi-node deployments.

Browser MCP requests must address the configured deployment authority, even when an `Origin` is
trusted. Configure `RUSH_HOST` to the actual external origin. Clients that are not browsers and have no
browser-origin headers continue to work. Continuations bind the exact validated OAuth credential, and
also the actor and the request. Even tokens for the same user with different grants cannot exchange
continuation state. To rotate an access token, you must restart a continuation that is in progress.

Duplicate tool names, prompt names, and resource names or URI patterns panic at registration. They do
not silently shadow handlers. Subscription streams have a cap of 128 streams for each server. They
close after sixty seconds or at server shutdown. Clients can reconnect. If you drop a response, it
releases its slot immediately.
