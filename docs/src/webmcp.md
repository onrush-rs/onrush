# WebMCP

> Experimental: this extension is outside the release's compatibility policy. See [Experimental extensions](experimental.md).

The `onrush-webmcp` extension crate implements the **server-side half** of
[WebMCP](https://github.com/webmachinelearning/webmcp). It does three things:

- You describe tools in Rust.
- The crate validates them against the spec before they reach a browser.
- The crate renders the JS bootstrap that registers them with `document.modelContext`.

A browser AI agent (a copilot sidebar or an extension) can then discover the tools. It
can call them directly against the *current page*, with no separate server round-trip.

WebMCP is a draft of a W3C Web Machine Learning Community Group. It is **not on the
standards track**. It is implemented today behind a Chrome origin trial (Chrome 149-156
at the time of writing). **Chrome is the only implementer.** No other browser engine has
shipped it or has publicly signaled intent to ship it. Treat everything in this chapter
as **experimental**. The API shape can still change. The API can fail to leave the origin
trial. It can fail to ship outside Chrome.

The crate is a sibling of [`onrush-mcp`](mcp.md) (see [AI / MCP](ai-mcp.md)). It does not
replace it. Those crates stand up a *server* MCP endpoint. An external client connects to
it over HTTP, with its own OAuth story. WebMCP has no OAuth story. The tool runs **in the
page that the user already has open**. The session cookie that is already in the browser
authenticates it. The tool calls a route that already exists.

**Do not use this crate in these cases:**

- An external or headless agent (a CI bot, a scheduled job, a server-to-server
  integration) never has a Chrome tab open on your page.
- The feature must keep working in a browser other than Chrome, or with the origin trial
  off.
- The feature must work outside the own session of a signed-in user. WebMCP has no auth
  story of its own. It uses the session cookie that is already in the tab.

[`onrush-mcp`](mcp.md) is for all three cases.

## Enrolling in the origin trial

Everything below assumes that the origin of your app is enrolled in the WebMCP origin
trial of Chrome. Without enrollment, `document.modelContext` and
`navigator.modelContext` stay `undefined`. This is true even when the Rust code and the
generated script are correct.

1. Register for a trial token for the WebMCP trial at the
   [origin trials console](https://developer.chrome.com/origintrials) of Chrome.
2. Do one of these two things. Either one is enough. You do not need both.
   - Serve `<meta http-equiv="origin-trial" content="TOKEN">` in the `<head>` of every
     page.
   - Send an `Origin-Trial: TOKEN` response header on every response.

For local development, you can skip the token. Enable
`chrome://flags/#enable-webmcp-testing` in your own browser instead.

**This is a different setting from `webmcp_headers` (`Origin-Agent-Cluster: ?1`, below).
The two give the identical symptom, so people confuse them.** Both are independent
prerequisites for `document.modelContext` to exist. They work by different mechanisms.

- The origin trial is the own enrollment gate of Chrome for the API. It has no relation to
  any header that this crate sends.
- `Origin-Agent-Cluster: ?1` of `webmcp_headers` is a document-isolation requirement.
  The spec adds it on top (see "Mounting the headers" below for the reason).

`document.modelContext` can read `undefined` when either one is missing. Do not assume
that the *other* one is the fix. Two mistakes are easy to make. You can mount
`webmcp_headers` when you never enrolled in the trial. Or you can enroll in the trial when
the header mount was the actual gap. This note exists to prevent both.

## Add the dependency

```toml
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["webmcp"] }
```

## Describe a tool, register it, embed the script

```rust
use onrush::prelude::json;
use onrush::webmcp::{HttpMethod, WebMcpRegistry, WebMcpTool};

let mut registry = WebMcpRegistry::new();
registry
    .add(
        WebMcpTool::new("search_posts")
            .description("Search posts by title")
            .input_schema(json!({
                "type": "object",
                "properties": { "q": { "type": "string" } },
                "required": ["q"],
            }))
            .endpoint(HttpMethod::Get, "/posts/search"),
    )
    .expect("a fresh, valid, uniquely-named tool always registers");

let script = registry.script();
```

`WebMcpRegistry::add` runs the same checks that the browser never reports loudly. It
rejects these cases:

- an empty or overlong name,
- a name with a character outside `[A-Za-z0-9_.-]+`,
- a blank description,
- a schema that is not a JSON object,
- a tool with no execution attached,
- two tools that share a name. This is the largest blind spot of the browser. The second
  `registerTool` call would silently shadow the first.

`script()` is a `String` of plain JavaScript. It has no `<script>` tags of its own. Embed
it in your page shell:

```jinja
<script>{{ webmcp_script | safe }}</script>
```

Pass `webmcp_script => registry.script()` (or the equivalent in your route that builds the
registry) into the template context.

`script()` is pure and deterministic. The same registry always renders the same `String`.
Usually the tool table does not change for each request. Tools are typically a fixed list
at boot. In that case, call `registry.script()` once at boot. Pass the cached `String`
into every render. Do not rebuild the registry and render again on every request.

An **empty** registry renders `""`. It does not render the runtime with an empty tool
table. This is also the answer to "how do I turn WebMCP off". Build the registry
conditionally (behind a config flag, an env var, or whatever the app already uses).
Rendering an empty registry costs nothing.

**What `.endpoint(...)` must point at.** The result of the tool is the response body of
the route. The runtime gives it to the model as plain text, verbatim (`resp.text()`, not
HTML-aware). Suppose you point `.endpoint(Get, "/posts/search")` at your normal
server-rendered `/posts/search` page. The model then receives the *entire rendered HTML
document* as its "answer". This includes the nav, the footer and the script tags.

Prefer a route that returns something that a model can use:

- JSON,
- plain text,
- a fragment that you would use for an `htmx` or `fetch` partial.

Suppose the only route that exists renders full pages. Then add content negotiation. Use
an `Accept: application/json` branch, or a `?format=json` query parameter that your
handler checks. Do not ship the whole page into every tool call. Every extra kilobyte of
layout boilerplate is context that the model spends without answering anything.

**Mark untrusted content as untrusted.** The route behind an `.endpoint(...)` tool can
render content that another user (or the public) wrote. Examples are search results over
user-generated posts, a comment thread, and a product listing with customer reviews. In
this case, set `untrusted_content_hint` on the tool:

```rust
use onrush::webmcp::{HttpMethod, WebMcpTool};
use onrush::webmcp::ToolAnnotations;

let tool = WebMcpTool::new("search_posts")
    .description("Search posts by title")
    .annotations(ToolAnnotations::default().untrusted_content_hint(true))
    .endpoint(HttpMethod::Get, "/posts/search");
```

This is not decoration. The crate gives the model the response of the endpoint verbatim.
The model cannot tell the markup of the app from text that a stranger typed into a form.
Without the hint, anyone who can put content into the response of that route can plant
instructions. Examples of such content are a product review, a comment and a display
name. A model can treat those instructions as coming from the app, not from another
user. This is a prompt-injection vector, and it is real on any route that user-generated
content backs. `.annotations(...)` defaults to both hints `false`. Also set
`read_only_hint(true)` on any tool that only reads.

## The two execution shapes

The `execute` callback of a tool is one of two things. The crate never generates
bespoke JS for each tool. It generates only one of these two shapes, dispatched
generically from a JSON table. The crate's own docs explain why this matters for the
escaping story.

- **`.endpoint(method, path)`** calls `fetch` on an existing, same-origin app route. The
  call carries the session cookie (`credentials: "same-origin"`). `path` must be a
  same-origin absolute path (it starts with a single `/`). `validate()` rejects anything
  else.
  - `HttpMethod::Get` serializes the arguments as a query string.
  - `HttpMethod::Post` form-encodes the arguments into the body
    (`application/x-www-form-urlencoded`). This is the one content type that an existing
    server-rendered form route already accepts. It sends the CSRF token of the page
    **both** as the `_csrf_token` form field and as the `X-CSRF-Token` header. The CSRF
    middleware of `onrush_web` reads the field for a form-encoded request. It consults
    the header only for a content type that is not a form. A real form submission and a
    `.endpoint(Post, ...)` tool call therefore authenticate in the same way.
  - This shape makes WebMCP cheaper than a server MCP endpoint. There is no OAuth
    handshake. There is no second argument-validation path. The call lands on the same
    route that a real form submission uses, through the same `browser_pipeline` and CSRF
    checks.
  - Non-scalar arguments (an object or array property in the `inputSchema` of the tool)
    are still sent. An array is sent as repeated fields. An object is JSON-encoded into
    one field. The route on the other end must expect this shape.
  - A key that starts with `_` is dropped before it leaves the page. The routing of
    onrush treats `_method` and `_csrf_token` in a special way. `validate()` rejects a
    property of this kind in `inputSchema` (see below). So you learn about the drop
    before it happens.
- **`.page_local(handler_name)`** dispatches to `window[handler_name]`. This is a JS
  function that the app registered itself. Use it for a tool that touches only page or
  client state (to toggle a panel, or to scroll to a section). It calls no server route.

**The page-local handler contract.** The generated runtime calls
`window[handler_name](args, options)`. It returns the result unmodified.

- An `.endpoint(...)` tool needs no extra work. The runtime wraps the `fetch` response
  into the result shape that the model expects.
- A `.page_local(...)` handler gets no such help. It must build and return that shape
  itself: `{ content: [{ type: "text", text: "…" }] }`. On failure, add `isError: true`.
- A handler can return a promise. The runtime awaits it before it gives the result to the
  model.
- `args` carries the arguments of the call (one property for each `inputSchema`
  property).
- `options` is passed through unchanged from what WebMCP gives the runtime (today, an
  `AbortSignal` at `options.signal`).

```js
window.toggleTheme = function (args, options) {
  document.documentElement.classList.toggle("dark", args.theme === "dark");
  return { content: [{ type: "text", text: "Theme set to " + args.theme }] };
};
```

Every `.endpoint(...)` `fetch` (both methods) also carries an
`onrush::webmcp::TOOL_CALL_HEADER: <tool name>` request header. `TOOL_CALL_HEADER` is the
exported constant for the literal `"X-Onrush-WebMCP"`. A route or middleware can use it, so
it does not need to retype the string.

Nothing else marks a tool-initiated request apart from a human who clicks around the same
page. The cookie, the CSRF token and the content type are the same. Without the header,
you cannot do three things:

- see agent traffic in logs,
- rate-limit agent traffic separately from human traffic,
- answer "did an agent ever call this route" after the fact.

The header carries no secret. Do not trust it as an authorization signal, because any
page script can set the same header on its own `fetch`. It is an observability marker. It
is not a security boundary.

**Redirect-after-POST.** A route behind a `.endpoint(Post, ...)` tool can respond as an
onrush form route normally does: a `303` redirect on success. `fetch` follows the redirect
by default. The "result" of the tool is then the rendered HTML of the **follow-up page**,
with `resp.ok` true. It is not a confirmation of the action that just happened.

A session can expire during the call and redirect to the login page. This reads the same
way: `resp.ok`, some HTML, and no sign that anything went wrong.

If your route redirects, choose one of two options:

- Give the model a smaller thing to look at. For POST-and-confirm actions that the model
  calls, return a follow-up JSON or plain-text response, not a redirect.
- Accept that the model receives the markup of the destination page as its "result".
  Choose a destination page that is short enough to not matter.

## Where the CSRF token comes from

The page shell of `onrush_view` already emits `<meta name="csrf-token" content="…">` on
every session-rendered page (see [Sessions, CSRF & Security](sessions-csrf-security.md)).
This is the default of the crate. A `.endpoint(HttpMethod::Post, ...)` tool reads the token
from there with no configuration. An app that keeps the token somewhere else overrides it
for each tool:

```rust
use onrush::webmcp::{CsrfLocator, HttpMethod, WebMcpTool};

let tool = WebMcpTool::new("create_comment")
    .description("Post a comment on the current article")
    .endpoint(HttpMethod::Post, "/comments")
    .csrf_locator(CsrfLocator::new("body", "data-csrf-token"));
```

`HttpMethod::Get` never sends a CSRF token. This matches the CSRF policy of onrush: the
framework never checks it on `GET`.

An app can keep the token in a nonstandard place *everywhere*, not for one tool only. It
then sets a registry-wide default. It does not repeat the same `CsrfLocator` at every
`.csrf_locator(...)` call:

```rust
use onrush::webmcp::{CsrfLocator, WebMcpRegistry};

let registry =
    WebMcpRegistry::new().with_csrf_locator(CsrfLocator::new("body", "data-csrf-token"));
```

Precedence:

1. The `.csrf_locator(...)` of a tool wins when it is set.
2. Otherwise, the `.with_csrf_locator(...)` value of the registry applies.
3. Otherwise, `CsrfLocator::default()` applies (the meta-tag convention of `onrush_view`).

## Mounting the headers

`document.modelContext` is **absent from the document entirely** without
`Origin-Agent-Cluster: ?1`. This is not defense-in-depth. It is a functional prerequisite
for the feature to exist. Mount the header middleware yourself, next to the own
`security_headers` of `onrush_web`. Mount it **on the top-level `Router` of the app. Add
it last, after every route.** Do not mount it only on the pages that embed the generated
script.

`Router::layer` wraps only the routes that you added to the router *before* the
`.layer(...)` call. A route that you add afterward bypasses it entirely. So this must be
the last thing that you build on the full router of the app. `security_headers` and
`browser_pipeline` follow the same rule (see
[Sessions, CSRF & Security](sessions-csrf-security.md)):

```rust
use onrush::prelude::*;
use onrush::webmcp::middleware::webmcp_headers;
# async fn home() -> &'static str { "home" }
# async fn search_posts() -> &'static str { "[]" }

let router: Router = Router::new()
    .route("/", get(home))
    .route("/posts/search", get(search_posts))
    // ...every other route...
    .layer(from_fn(webmcp_headers));
```

A mistake here is silent and easy to miss in testing. `Router::new().layer(from_fn(...))`
before you add any route wraps an empty router. The app never sends the header to real
traffic, and `document.modelContext` is `undefined` everywhere. There is no error and no
warning. This is the failure that the browser never reports loudly, which is the premise
of this crate. Here only the mount-site choice catches it. `validate()` does not.

The browser decides origin isolation once for each origin and each browsing-context
group. The first response that the browser loads from that origin decides it. The
decision is **sticky for the lifetime of that group**. A tab that is already open when you
deploy does not pick up a header change (added or removed) until it navigates fresh.
Chrome logs a console warning on a later disagreement. It does not decide again.

There are two consequences:

- Suppose you scope the header to a sub-router. A user who reaches the WebMCP page by
  navigating from elsewhere on the same site never gets an isolated document. The same
  page works when the user opens it directly in a new tab.
- If you remove this middleware, open tabs are not killed at once. For a switch that takes
  effect immediately, see the empty-registry behavior of `WebMcpRegistry::script` above.
  With an empty registry, no tools are registered, regardless of the origin-isolation
  state of the tab.

The middleware is deliberately **not** part of the app-wide `harden` of `onrush-web`.
Origin isolation is a real behavior change, because it affects agent-cluster allocation.
A framework must not turn it on for an app that never asked for WebMCP. Besides
`Origin-Agent-Cluster`, the middleware sets `Permissions-Policy: tools=(self)`. It merges
this into any `Permissions-Policy` value that a handler already set. It does not replace
unrelated directives.

## Content-Security-Policy

The output of `script()` is for embedding as a plain inline `<script>`. It works as it is
under a CSP with `script-src 'self' 'unsafe-inline'`. It does **not** work under a
nonce-based policy. This includes the own recommended recipe of onrush (see
[Content-Security-Policy](sessions-csrf-security.md) and `onrush::web::csp`):
`script-src 'self' 'nonce-{nonce}'`.

When a browser sees a nonce on `script-src`, it ignores `'unsafe-inline'` entirely. A bare
`<script>{{ webmcp_script | safe }}</script>` with no `nonce` attribute is silently
blocked. `document.modelContext.registerTool` never runs. Every tool that this crate
registered disappears. Nothing in the console points at CSP as the cause.

If your app manages a `CspPolicy`, stamp the nonce of the request onto the tag that you
own. Do the same as for any other inline script that a handler renders:

```rust
use onrush::prelude::*; // CspNonce, CspNonceApplied, Extension, Response, IntoResponse
# use onrush::webmcp::WebMcpRegistry;
# use std::sync::LazyLock;
# #[allow(non_upper_case_globals)]
# static registry: LazyLock<WebMcpRegistry> = LazyLock::new(WebMcpRegistry::new);

async fn page(nonce: Extension<CspNonce>) -> Response {
    let html = format!(
        r#"<script nonce="{}">{}</script>"#,
        nonce.0.0,
        registry.script(),
    );
    let mut resp = html.into_response();
    resp.extensions_mut().insert(CspNonceApplied); // opts this response into the CSP header
    resp
}
```

The own `page` and `page_template` of `onrush_view` do this automatically for the
live-client script. A handler that renders `webmcp_script` outside that default layout
must do it itself. This is the same as for any other inline script under a nonce-based
policy.

## The declarative (form) API

WebMCP also lets the browser compile a `<form>` directly into a tool. The browser reads
`toolname`, `tooldescription` and `toolautosubmit` from the form. It reads
`toolparamdescription` from its controls. There is no imperative registration.
`onrush::webmcp::declarative` renders these attributes HTML-escaped. This matches how
`onrush::view::form::Form` escapes every other attribute that it emits:

```rust
use onrush::webmcp::declarative::{toolautosubmit_attr, tooldescription_attr, toolname_attr};

let form_open_tag = format!(
    "<form{}{}{}>",
    toolname_attr("create_comment"),
    tooldescription_attr("Post a comment on the current article"),
    toolautosubmit_attr(false),
);
```

**The two settings of `toolautosubmit` mean different things for consent.**

- `false` (the example above): the browser fills and focuses the fields of the form. It
  does not submit. The human still clicks the button, as if the human typed the values.
- `true`: a tool call can submit the form with **no human in the loop at all**. The model
  decides to post the comment, and it posts.

`true` is correct for some tools. Examples are a low-stakes action that is easy to undo.
`true` is wrong for other tools. Examples are anything that sends money, deletes
something, or is public and hard to take back. Choose for each form, deliberately. Do not
default to `true` because it is more convenient for the model.

## Bridging existing MCP tools

An app can already have [`onrush-mcp`](mcp.md) tools (through `#[mcp_tool]` or
[`Mcp::resource`](ai-mcp.md)). With the `webmcp-mcp` feature, it can project the metadata
of one tool into a WebMCP draft:

```toml
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["webmcp-mcp"] }
```

```rust
# use onrush::prelude::*;
# use onrush::mcp::{McpCtx, mcp_tool};
# #[onrush::resource]
# struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String }
# #[mcp_tool(read_only)]
# async fn search_posts(ctx: McpCtx, query: String) -> Result<Vec<Post>> { Ok(vec![]) }
use onrush::webmcp::{HttpMethod, WebMcpTool};

// `search_posts()` builds the ToolDef of an `#[mcp_tool]`-annotated function.
let draft: WebMcpTool = (&search_posts()).into();
let tool = draft.endpoint(HttpMethod::Get, "/mcp"); // wherever your MCP endpoint is mounted
```

`From<&onrush::mcp::tool::ToolDef>` maps the name, description, input schema and
annotations straight across. It does **not** attach an execution. An MCP `ToolDef` is a
Rust-side async handler. It is not an HTTP endpoint or a page-local JS function. Only the
caller knows which of those two shapes (if either) is the correct target. Call
`.endpoint(...)` or `.page_local(...)` before you register the tool, as for any other
`WebMcpTool`. `validate()` (through `WebMcpRegistry::add`) rejects a bridged tool that is
missing one. It rejects a hand-built tool in the same way.

The bridge does not carry the [scope class](mcp.md#scopes-of-tools) of the tool. WebMCP has no
OAuth token. The route that you attach is the gate, so put it behind your usual checks.

MCP and WebMCP tool names use different grammars. MCP places no character restriction on
tool names. The crate does **not** silently change the name of a bridged tool that WebMCP
rejects. It carries the name through verbatim. `validate()` catches it, as it catches a
bad hand-typed name.

## Testing note

onrush has no headless browser in its own CI or test setup. You do not need one to use
this crate. Every piece of it is pure, deterministic Rust: tool validation, script
rendering, the `<script>`-context escaper, the HTML-attribute escaper and the header
middleware. Tests cover them without running the generated JavaScript.

Therefore nothing in the test suite of `onrush-webmcp` proves that the generated script
calls `registerTool` correctly against a real (or simulated) `ModelContext`. Verify this
by hand. Use a Chrome with the origin trial enabled, and test against your own app.
