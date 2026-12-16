# ADR 0016 — A scope class for every MCP tool

- Status: **accepted** (2026-12-09). The maintainer approved the direction: fix each finding of
  the POS dogfooding run "airtight". "Implementation deviations" (the last section) records where
  the code differs.
- Snapshot: file and line references are for `main` at `3edfe8c7` (release 0.29.0 plus #429 to #436).
- Source: the finding "a read-scoped token writes". Repro: a test in the POS app that creates an
  order with a token that holds only `mcp:read`.
- Related: ADR 0004 (typed actions on every edge), ADR 0014 (hide CRUD operations).

## 0. Decision in one paragraph

Every MCP tool has a **scope class**: `Read`, `Write` or `Named(scope)`. The generated tools of a
resource are `Read` for `list` and `show`, and `Write` for everything else. A tool that declares no
class is `Write`.
`Mcp` (not `OAuth`) owns the mapping from class to scope: `read_scope(..)` (default: none),
`write_scope(..)` (default `mcp:write`) and the loud opt-out `any_scope_may_write()`. A call that
authenticates with an access token must hold the scope of the tool's class. `tools/list` for such a
token hides the tools that it cannot call, and a direct `tools/call` is a tool error that names the
missing scope. A call without a token is not checked. The builder advertises the scopes that tools
need in `scopes_supported`, so the built-in Authorization Server (which treats that list as a
ceiling) can grant them.

## 1. What exists

- `OAuth::require_scope` (`crates/onrush-mcp/src/auth/mod.rs`, `authenticate`) checks the scope for
  the whole endpoint, before the body is parsed. It cannot tell `memo_list` from `memo_destroy`.
- `McpCtx::require_scope` is an opt-in check inside one tool. A generated tool does not call it.
- The edge `Policy` gets `AuthzContext`, which has no scopes. `#[rush(operations(..))]` narrows
  every edge, HTML included, so it is not a way to make one edge read-only.
- `docs/src/mcp.md` showed `require_scope("mcp:read")` next to `.resource::<Post>()`. A reader
  who copied it had an endpoint where a read token wrote.
- `tools/list` was `cacheScope: public` and the same for every caller.

## 2. Options

1. **Document it.** Rejected: the safe default must be the working default.
2. **`#[rush(operations(..))]`.** Rejected: it changes every edge.
3. **Put scopes in `AuthzContext`** and let an edge `Policy` decide. Rejected as the fix (see
   section 6): every app must then write a policy to get the safe behaviour.
4. **A scope class on `ToolDef`, enforced by the server.** Accepted.

## 3. Decisions

- **D1. The class lives on the tool.** `ToolDef::scope: ToolScope`. The generated tools set it. A
  hand-written tool declares it with `#[mcp_tool(read)]`, `#[mcp_tool(write)]` or
  `#[mcp_tool(scope = "x")]` (or `ToolDef::with_scope`). A bare `read` and `write` beside the
  `read_only` hint is easy to confuse, but the hint is advice to a client and the class is a gate.
  A tool that declares nothing is `Write` (see D8).
- **D2. Only `list` and `show` are read.** A typed action is a write even when it declares
  `mutating = false`: the hint is not a security claim, and a collection action creates a row.
  A `_many` tool is a write.
- **D3. `Mcp` owns the mapping.** The tools are on `Mcp`. `OAuth` is the transport of tokens and
  also covers external issuers, and has no list of tools. `Mcp::routes` pushes the needed scopes
  into the `OAuth` it freezes, for `scopes_supported`.
- **D4. Secure default.** The write scope defaults to `mcp:write`. There is no setting that leaves
  writes open by accident: the opt-out is `any_scope_may_write()`. The default read scope is none,
  so a read tool needs only the endpoint check.
- **D5. Only a token is checked.** The check runs when `McpCtx::token()` is `Some`. A session
  cookie has no scopes, and an endpoint with no `.oauth(..)` has no tokens.
- **D6. The listing hides.** `tools/list` filters by the token's scopes. Because the answer now
  depends on the caller, it is `cacheScope: private` whenever a scope could hide a tool, and
  `public` otherwise (no token, or no tool has a needed scope).
- **D7. The refusal is a tool error.** A refused `tools/call` returns `isError: true` with the text
  ``the token is missing the scope `mcp:write` that tool `memo_create` requires``. It is the same
  shape as the `guard` refusal and `ctx.require_scope`. The tool and the data layer do not run.
  The tool name is not hidden from the refusal, so a client can tell "scope" from "unknown tool".
- **D8. A tool with no class is `Write`** (changed in validation; the first draft had an
  `Unclassified` class with no check). A hand-written tool that writes and declares nothing was
  the same hole as the finding, one layer up: the macro default decided whether a read token could
  write. The two failure modes are not equal. `Write` by default fails closed and loudly: a
  read-only tool that is not marked `read` is hidden from a read token, and a direct call names
  the scope `mcp:write`; the fix is one word. `Unclassified` by default fails open and silently.
  The cost is a break for an app whose read token calls a hand-written read tool; the MCP section of
  the upgrade guide names it. The `read_only` hint does not imply `Read`, for the reason of D2. A
  tool that wants "any token" writes `read` (the read scope is off by default). The variant is
  removed, not kept as an opt-out: `read` and `scope = "x"` cover every case.
- **D9. A scope is one token.** `read_scope`, `write_scope` and a `Named` scope must be one RFC 6749
  scope token (not empty, no space, quote or backslash). `Mcp` panics at build time and the macro
  gives a compile error. A scope with a space can never equal a granted scope, so it would close
  its tools to every token with no hint why.
- **D10. A cookie never replaces a token.** With `.oauth(..)`, `OAuth::authenticate` requires a
  valid Bearer on every request: a missing or failing token is a `401` before the body is read.
  There is no fall-back to the session cookie, so a client cannot present a cookie to dodge the
  class check. The check reads `McpCtx::token()`, which is `Some` exactly when a principal came
  from the token. Without `.oauth(..)` there are no tokens and no scopes, so there is nothing to
  check; the data layer and the edge `Policy` stay the gate.
- **D11. A client that asks for no scope still gets every supported scope**, now `mcp:write`
  too. Kept: RFC 6749 lets the AS pick a default, the consent page of a non-static client shows
  the resolved scopes (it renders the `scope` of the code claims, which is filled before the
  page), and a static client is one the developer enrolled. Making the default read-only would
  silently hide the write tools from every client that sends no `scope`, with no error to read.
  A refresh grant takes no `scope` parameter and copies the scope of the refresh token, so it
  cannot widen a grant.

## 4. API

```rust
Mcp::read_scope(impl Into<String>) -> Self      // default: none
Mcp::write_scope(impl Into<String>) -> Self     // default: "mcp:write"
Mcp::any_scope_may_write() -> Self              // opt out of the write scope
pub const onrush::mcp::builder::DEFAULT_WRITE_SCOPE: &str
enum ToolScope { Read, Write, Named(String) }   // #[non_exhaustive], #[default] Write
ToolDef::scope: ToolScope;  ToolDef::with_scope(ToolScope) -> ToolDef
#[mcp_tool(read)]  #[mcp_tool(write)]  #[mcp_tool(scope = "x")]
```

## 5. Migration and breaking impact

Breaking, pre-1.0: a token that holds only `mcp:read` can no longer write, and can no longer call a
hand-written tool that declares no class (mark a reading tool `read`). A token from the
built-in server that was issued before keeps its scopes, so the client signs in again with
`mcp:read mcp:write`. A client that asks for no scope gets every supported scope, including
`mcp:write` (that rule of the built-in server is unchanged). An external issuer that uses other
names sets `write_scope(..)`. Section 19 of `upgrading-0.30.md` has the steps. `ToolDef` is
`#[non_exhaustive]`, so the new field is not breaking for callers.

## 6. Non-goals

- **Scopes in `AuthzContext`.** Not done. `AuthzContext` is shared by every edge, and a scope is a
  token concept that the cookie edges do not have. The class check runs before the policy, so a
  policy never needs it for the common case. An app that wants a per-resource scope uses
  `#[mcp_tool(scope = "x")]` for its own tools.
- **A step-up `403 insufficient_scope` for a tool call.** The OAuth spec lets a server answer a
  call with `403` and the needed scope so a client can ask again. The endpoint check does this
  already for `require_scope`. A tool-level refusal is a tool error, like `ctx.require_scope`,
  because the tool is known only after the body is parsed. A step-up can follow without a break.
- **Resources and prompts.** `resources/read` and `prompts/get` have no class. They read, and
  they carry their own `ctx.require_scope(..)`.
- **A scope for each resource** (`post:write`). `write_scope` is one scope for the server. Use one
  `Mcp` for each trust level, or `scope = "x"` on a hand-written tool.

## 7. Test plan

`crates/onrush-mcp/tests/tool_scopes.rs`:

- a read token does not list, and cannot call, `create`, `update`, `destroy`, a member action,
  `_many` and a collection action, nor a hand-written write tool or a `scope = "x"` tool. No row
  changes. Reads and an unclassified tool still work.
- a write token lists and runs all of them.
- a session caller on an endpoint with no `.oauth(..)` is unchecked, and the list stays `public`.
- a token listing is `private`.
- `any_scope_may_write()` restores the old behaviour and stops advertising `mcp:write`.
- `read_scope` and `write_scope` replace the defaults.
- discovery advertises `mcp:write`, the read scope and the scope of a named tool.
- the macro sets the declared class, and a tool with no class (macro or `ToolDef::from_handler`)
  is `Write`; two classes, or a `scope` that is not one token, is a compile error (`tests/ui`).
- a scope that is not one token panics in `read_scope`, `write_scope` and `add_tool`.
- a cookie beside no Bearer, or beside a bad one, is a `401`; a cookie beside a read token is
  still refused a write.
- a near scope (`mcp:writer`, `mcp:wr`, `MCP:WRITE`) does not match `mcp:write`.
- a legacy-era request (`MCP-Protocol-Version: 2025-11-25`, no modern `_meta`) is checked and
  filtered the same way.
- through the real built-in server: a token granted `mcp:read` cannot write (the repro), and one
  granted `mcp:read mcp:write` can.

Verified by removal: disabling the check in `call_tool` and the filter in `list_tools` makes four
of these tests fail. Validation repeated it for each guard (see section 8).

## 8. Implementation deviations

Four existing tests (`resource_auth`, `token_revocation`, `uuid_app`) minted a `mcp:read` token to create rows. They now ask for `mcp:read mcp:write`, which is the upgrade step. `ScopePolicy` is `pub(crate)`; `DEFAULT_WRITE_SCOPE` is public in
`onrush_mcp::builder`.

Validation (adversarial review, 2026-12-09):

- Every path that runs a tool goes through `McpServer::call_tool`: the modern and the legacy era
  share `transport::route`, an MRTR retry is an ordinary `tools/call`, the transport takes one envelope for
  each POST (a JSON-RPC batch is not served, and whatever does parse goes through the same
  `dispatch`), and `subscriptions/listen`, `resources/*`,
  `prompts/*` and `server/discover` run no tool. `onrush-webmcp` copies only the metadata of a
  `ToolDef` (it has no handler), and `onrush-introspect` mounts without `.oauth(..)`. No bypass
  was found.
- Scope matching is exact on whole tokens (`split_whitespace` of `scope`, or the `scp` array of an
  external JWT). An `scp` that is a string, not an array, fails to deserialize, so the token is
  refused (closed, not open).
- `tools/list` for a token is `cacheScope: private` whenever any tool needs a scope; the listing is
  `public` only when it is the same for every caller.
- D8 and D9 were added here. `Unclassified` is removed.
