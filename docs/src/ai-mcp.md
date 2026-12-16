# AI / MCP (resources as tools)

`Mcp::resource` turns the resources of a rush app into
[Model Context Protocol](https://modelcontextprotocol.io) (MCP) **tools**. An LLM or
agent can then discover and invoke the actions of a resource. This is the end-to-end
result of the introspectable `ResourceSchema` of rush. Every action becomes a typed MCP
tool with JSON-Schema input validation.

## Add the dependency

onrush is not on crates.io yet. Depend on it from git. Pin it to the same revision as the rest of your app (the scaffold uses `rev = <sha>`):

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mcp"] }
```

## Mount the MCP server

```rust
use onrush::mcp::Mcp;
use onrush::prelude::*;
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[rush(readonly)] published: bool }
# #[onrush::actions]
# impl Post {
#     #[action]
#     fn publish(&self) -> Result<Changeset<Self>> { Ok(Changeset::new().put(Post::PUBLISHED, true)) }
# }
# #[onrush::resource]
# struct Comment { #[key] #[auto] id: Uuid, #[rush(required)] body: String }

// The app's route table, `routes! { ... }`, declared once near the top of the
// crate — see Verified paths in [Controllers & Routing](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md).
onrush::routes! {
    resources "/posts" => derived Post { actions publish; };
}
# fn wire(state: AppState) {
let mcp = Mcp::new("app")
    .resource::<Post>()        // requires Post: Actions + Serialize
    .resource::<Comment>()
    .routes("/mcp");           // a single POST endpoint
let router = PolicyRouter::browser(routes(), state.clone())
    .merge(PolicyRouter::independently_authenticated(mcp));
# }
```

Mount `/mcp` as its own independently authenticated group, as `rush gen mcp` does. The
browser pipeline would answer every MCP call with a CSRF error. See
[MCP servers](mcp.md).

`Mcp::resource::<R>()` requires `R: Actions + Serialize`. `#[onrush::resource]` provides
both. Typed actions (`#[onrush::actions]` with `#[action]`) become tools next to the CRUD
tools. An actor-aware resource also needs `.oauth(..)`, so the token user is the actor. Other
resources need an edge `Policy` (see below).

## The generated MCP endpoint

`routes("/mcp")` mounts a single `POST /mcp`. It speaks
[MCP JSON-RPC](https://spec.modelcontextprotocol.io), protocol revision `2026-07-28`.

The 2026-07-28 revision is **stateless**. It has no `initialize` handshake. Every request
declares its own protocol version and capabilities in `params._meta`. Build them with
`onrush::mcp::request_meta()`, or with the equivalent of your MCP client library.

The endpoint also serves legacy clients (2025-11-25 and earlier). They open with an
`initialize` handshake. The server answers it with the negotiated revision. `modern_only()`
turns this off. Then `initialize` fails with an `UnsupportedProtocolVersionError` that names
the supported versions. See
[Older clients still work](mcp.md#older-clients-still-work-onrush-is-dual-era).

| Method | Response |
|---|---|
| `server/discover` | Supported protocol versions + capabilities + server info |
| `tools/list` | All tools (one per action per resource) |
| `tools/call` | Dispatch a tool call |
| `initialize` | The negotiated legacy revision; with `modern_only()`, an `UnsupportedProtocolVersionError` |

## Connect from an MCP client (Claude Code)

`/mcp` is a Streamable-HTTP MCP endpoint. It speaks protocol revision `2026-07-28` and,
by default, the legacy revisions (see [MCP servers](mcp.md)). With the app running locally,
register it:

```bash
claude mcp add --transport http app http://localhost:4321/mcp
```

Or commit a project-scoped `.mcp.json` at the repo root. This repo ships one that wires
both the resource tools and [`onrush-introspect`](introspection-observability.md). The
config names only a transport and a URL. It has nothing about the handshake. A client that
opens with the old `initialize` handshake gets the revision that it negotiates. A
`modern_only()` server refuses that client. For the full client setup, scopes, auth
headers and a `curl` example, see
[Introspection & Observability](introspection-observability.md#connect-from-an-mcp-client-claude-code).

## Tools from resources

For a `Post` resource with CRUD actions, `tools/list` yields:

```json
{
  "tools": [
    { "name": "post_create",  "description": "Create a Post",        "annotations": {"readOnlyHint": false, "destructiveHint": false} },
    { "name": "post_list",    "description": "List Post records",     "annotations": {"readOnlyHint": true,  "destructiveHint": false} },
    { "name": "post_show",    "description": "Fetch a Post by id",    "annotations": {"readOnlyHint": true,  "destructiveHint": false} },
    { "name": "post_update",  "description": "Update a Post by id (partial update: fields you leave out keep their stored value)", "annotations": {"readOnlyHint": false, "destructiveHint": false} },
    { "name": "post_destroy", "description": "Delete a Post by id",   "annotations": {"readOnlyHint": false, "destructiveHint": true } }
  ]
}
```

Tool names are `{snake_case_resource}_{action}`: `BlogPost` → `blog_post_create`.

The `inputSchema` of each tool comes from the `accepts` list of the action and the field
constraints. For example, the schema of `post_create` includes `minLength: 3` and
`maxLength: 140` for `title`. It also has `minimum` and `maximum` for `min` and `max`,
and the `required` list.

A `Decimal` field is `{"type": "string", "format": "decimal", "pattern": …}` in every tool. The
agent must send `"19.99"` and reads the same string back, with its scale. A JSON float such as
`19.99` is a tool error that tells the agent to send a string, because a JSON number has already
lost its digits. A string schema has no `minimum`, so the `min` and `max` bounds appear in the
description (`at least 0`). `filter[price]` and `sort=price` work on PostgreSQL. On SQLite they
are a tool error that names the field (see [Exact decimals](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#exact-decimals--decimal)).

The first paragraph of the `///` doc comment on the struct and on each writable field
becomes the `description` of the tool and of the property. This text is public, like the
ungated `…/schema` endpoints. **Audit `///` on resource structs and fields before you
upgrade. Use `//` for maintainer notes.** `#[doc(hidden)]` opts one item out.
`#[rush(describe = false)]` on the struct suppresses all of them.

This works for any `#[derive(Resource)]` model, including the models that
`rush gen resource` generates. A hand-written `impl Resource` still becomes a tool if it
declares actions. Its constraints are whatever its schema reports. These are typically
none, because the schema does not read them from the fields.

## Authentication: who is the caller

Resources mount on the same builder as [`.oauth(..)`](mcp.md#oauth). A real MCP client
can therefore authenticate and act as its user:

```rust
# use onrush::prelude::*;
use onrush::mcp::{Mcp, OAuth};
# #[onrush::resource]
# struct Note { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[rush(actor)] owner_id: Uuid }
# let _ =
Mcp::new("app")
    .resource::<Note>()   // an actor-aware resource (`#[rush(actor)] owner_id`)
    .oauth(OAuth::builtin().require_scope("mcp:read"))
    .routes("/mcp")
# ;
```

The subject of the bearer token is the actor.

- `note_list` returns only the rows of that user.
- `note_create` stamps the owner.
- The record of another user is a "not found" tool error.
- A call with no token gets a `401` before any tool runs.
- `list` and `show` are read tools. `create`, `update`, `destroy` and every action are write
  tools. A token needs the scope `mcp:write` for them, and `tools/list` hides them from a token
  without it (see [Scopes of tools](mcp.md#scopes-of-tools)).
- Without `.oauth(..)` (and with no session), the caller is anonymous. An actor-aware
  resource refuses to create or list for an anonymous caller.

**Revocation reaches a built-in bearer token.** Install
`.manage(SessionRevocationVerifier::<User>::shared())`. Then `revoke_sessions` (log out
everywhere, a password change) ends every built-in access **and** refresh token that the
app issued to that user before the revocation.

- The next request with such a token gets a `401` with the Bearer challenge. This happens
  before any tool runs, generated or hand-written.
- A refresh gets an `invalid_grant`.
- Tokens of other users are not affected. Tokens that the app minted after the revocation
  are not affected.
- The check costs one user-row read for each MCP request. A failed lookup rejects the
  request (fail closed).
- With no verifier installed, nothing changes.
- Tokens that an external IdP issued are not reached (see
  [MCP servers](mcp.md#session-revocation-reaches-built-in-tokens)).

## Authorization

The app checks every `tools/call` against a `Policy` before the action runs. **No policy installed: the tool call is denied (403)**. The secure-by-default rule applies here also.

```rust
# use onrush::prelude::*;
# struct LoggedIn;
# #[async_trait::async_trait]
# impl onrush::web::authz::Policy for LoggedIn {
#     async fn authorize(&self, _ctx: &onrush::web::authz::AuthzContext<'_>, _res: onrush::web::authz::ResourceRef, _a: onrush::web::authz::Action, _id: Option<onrush::orm::AnyId>) -> Result<()> { Ok(()) }
# }
# let _: Router<AppState> = Router::new()
.layer(Extension(onrush::web::authz::shared(AllowAll)))       // public
// or
.layer(Extension(onrush::web::authz::shared(LoggedIn)))       // require auth
# ;
```

### Actor-aware resources

A resource with `#[rush(actor)]` or declared `#[policy]` fns owns its **CRUD**
authorization end-to-end. Those tools run through `Actions::run_as`. It enforces the own
rules and read scope of the resource. They need no `Policy`. With none installed, the data
layer alone decides. The app still consults an installed edge `Policy` **first**. It is a
coarse gate in front of the data layer, never instead of it. A restrictive `Policy`
therefore also refuses these tools.

**Typed actions** (`#[onrush::actions]`) are also advertised and dispatched on
actor-aware resources. They go through `run_as` with the resolved actor (see
[Typed actions as MCP tools](#typed-actions-as-mcp-tools)).

## Tool call validation and errors

A tool call that fails validation (bad changeset) returns an MCP **tool error** with `isError: true`. It does not return a JSON-RPC protocol error:

```json
{
  "result": {
    "content": [{"type": "text", "text": "validation failed: title can't be blank"}],
    "structuredContent": {"errors": {"title": ["can't be blank"]}},
    "isError": true
  }
}
```

Bad tool *arguments* are also tool errors. Examples are a missing required argument, a
wrong type and a non-scalar CRUD field. The model can read the message and try again. An
explicit `null` for an optional argument means "not provided". Only an unknown tool or a
malformed request is a JSON-RPC `-32602`.

Internal (non-public) errors are reduced to `"internal error"`. Raw database error text
never reaches the LLM. The server logs the real error (`tracing::error!`, with the tool
name).

## Example

```rust
# use onrush::prelude::*;
use onrush::json::{JsonApi, JsonResources};
use onrush::mcp::Mcp;
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, #[rush(readonly)] published: bool }
# fn wire(state: AppState) {
let policy = onrush::web::axum::Extension(onrush::web::authz::shared(AllowAll));
let api = Router::new()
    .merge(JsonApi::new().resource::<Post>("/api/posts").into_router())
    .json_schema_index("/api/_schema")
    .layer(policy.clone());
let mcp = Mcp::new("app").resource::<Post>().routes("/mcp").layer(policy);
let router = PolicyRouter::api(api, state.clone())
    .merge(PolicyRouter::independently_authenticated(mcp));
# }
```

Mount `/mcp` as its own independently authenticated group, as `rush gen mcp` does (see
[MCP servers](mcp.md)). Do not mount it under `api_pipeline`.

- The MCP transport runs its own origin check.
- Under `api_pipeline`, any call that carries the session cookie of the app must also send
  an `X-CSRF-Token`. MCP clients never send it.
- A client without cookies works under either mount.

**To mix in a hand-written tool**, use the same builder. The shipped blog example
(`examples/blog/src/lib.rs`) is
`Mcp::new("blog").tool(search_posts).resource::<Post>().routes("/mcp")`. It has a
`#[mcp_tool]` next to the CRUD of `Post`. Its test suite demonstrates `server/discover`,
`tools/list` and `tools/call` (create, list). It also shows a failing call that returns
`isError: true`. For the exact code, see
[MCP servers](mcp.md#a-server-in-a-few-lines).

## Typed actions as MCP tools

A tool also lists the fields of a struct-form input (`#[derive(ActionInput)]`) with their rules. An action that reads a `Secret` is **not** an MCP tool: a model must not see a secret or the call. The macro refuses `Secret` on an action that has the `mcp` edge, so write `edges(html, json)`.

Each `#[onrush::actions]` action (see [Typed actions](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#typed-actions)) becomes a tool `{resource}_{action}` (`post_publish`). This is the same naming as the CRUD tools. The tool takes `id` and the declared arguments of the action:

```json
{"name": "post_retitle",
 "description": "Retitle the post.",
 "inputSchema": {"type": "object", "required": ["id", "title"],
   "properties": {"id": {"type": "string", "format": "uuid"},
                  "title": {"type": "string", "maxLength": 140}}},
 "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false}}
```

- **Schema.** The schema comes from the argument fields, as for create and update.
  `format`, `enum` and `maxLength` carry over. An argument is required unless its column
  is nullable. A nullable column also accepts `null`. If the column has an `enum`, `null`
  is listed in it. The description is the first `///` paragraph of the action.
- **Annotations.** `readOnlyHint` and `destructiveHint` come from the `mutating` flag of
  the action. `idempotentHint` is `false`, because an action computes from the stored
  record. `destructiveHint: true` has the meaning of the spec. It does not mean
  "deletes". An action overwrites columns of an existing record. This is not an additive
  update, so a client can ask before it runs the action.
- **Results mirror the JSON edge**, as tool errors. A hidden or missing row is "not
  found". A readable row that the policy refuses is a forbidden error. A bad argument is a
  validation error, with `structuredContent.errors` keyed by field. Undeclared arguments
  are dropped.
- **Ordering.** The app checks an installed edge `Policy` first (`Action::Custom(name)`),
  as for CRUD. On an actor-aware or `#[policy]` resource, the data layer then decides
  with the resolved actor. It needs no `Policy`. A resource without an actor column runs
  the action as `System`. The `Policy` is its only gate, and with no policy nothing denies.
- **Edges.** `#[action(edges(json, mcp))]` restricts which edges project an action
  (default: all). An action that leaves out `mcp` gets no tool. `edges(none)` gives no tool
  and no other edge: only Rust code runs the action.

## Collection actions as MCP tools

A `#[action]` with no receiver (`fn draft() -> Result<Changeset<Self>>`) creates one row. The MCP
edge advertises it as a tool `{resource}_{name}` (`post_draft`). The tool takes **no
`id`**, only the declared arguments of the action:

```json
{"name": "post_draft",
 "description": "Run the `draft` collection action on post (creates a record)",
 "inputSchema": {"type": "object", "properties": {}, "required": []},
 "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false}}
```

- **It only adds a record**, like `create`. `destructiveHint` is therefore `false`. (A
  member action that overwrites columns has `true`.) `idempotentHint` is `false`.
- **Authorization is the create path's.** The changeset runs through create. This
  includes the guards, the per-field rules, the validation hook, the owner stamp and
  `#[policy(create)]`. It runs after the own
  `#[policy(action = draft)] fn(&Actor) -> Access` of the action. The actor is the user
  of the token, so an actor-aware resource stamps that user as the owner. The app asks an
  installed edge `Policy` for `Action::Custom("draft")` with `id: None`. A policy that
  assumed an id for `Custom(_)` must handle `None`.
- **Nested.** On a `#[rush(parent)]` resource, the tool still takes the required parent
  argument (`post_id`). It reads the parent under its own scope first. It stamps the
  parent on the new row.
- `new`, `edit`, `schema` and `live` are reserved action names (a compile error).

## Parent-scoped resources as MCP tools

A resource with a `#[rush(parent)]` foreign key (see [Relationships](relationships.md#parent-scoped-resources-rushparent))
gets the id of the parent as an explicit argument. The argument has the name of the key
column. It is **required on every tool** (`comment_list`, `comment_create`,
`comment_show`, …):

```json
{"name": "comment_create",
 "inputSchema": {"type": "object", "required": ["body", "post_id"],
   "properties": {"post_id": {"type": "string", "format": "uuid"},
                  "body": {"type": "string", "maxLength": 500}}}}
```

The call first reads the parent through the own read scope of the parent. A parent that
the caller cannot read, a missing parent and a malformed id give the same "not found"
tool error. This happens before the app touches the child. Then:

- `list` filters by the key.
- `show`, `update`, `destroy` and typed actions match the child on the key. A child of
  another parent is "not found".
- `create` stamps the key from the argument.

The key is not one of the writable fields of the child. No other argument can name a
second parent. If an edge `Policy` is installed, the app checks it first, as for any tool.

A child with no `#[rush(actor)]` and no `#[policy]` has no rule of its own. Under an
actor-aware parent, `comment_list` and `comment_show` need no edge `Policy`: the read rule of
the parent decides. The write tools and the typed actions of that child still need an edge
`Policy`, because no rule says who may write it. Under a parent that is not actor-aware, every
tool of the child needs an edge `Policy`.
