# Sessions, CSRF & Security

## The browser pipeline

Apply `browser_pipeline` to all HTML routes. Without it, there is no session and no CSRF
protection:

```rust
# use onrush::prelude::*;
# async fn about() -> &'static str { "about" }
# async fn home() -> &'static str { "home" }
# onrush::routes! { get "/" => home; }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let app = Onrush::stateless(Config::for_test()).await?;
# let state = app.state().clone();
// `routes()` comes from the app's `onrush::routes! { ... }` block — see
// Verified paths in [Controllers & Routing](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md). It already
// wires `resources "/posts" => PostsController;`; `.route("/about", …)` still
// composes with it exactly like `Router::new()` would.
let router = PolicyRouter::browser(routes().route("/about", get(about)), state.clone());
# let _ = router;
# Ok(())
# })
# }
```

`PolicyRouter::browser` applies `browser_pipeline` to the whole group. It also certifies the
group for strict mode (`RUSH_STRICT_PIPELINE=1`), which rejects a raw `.layer(..)`. The
lower-level form is `.layer(from_fn_with_state(state.clone(), browser_pipeline))`. Use it
only when you compose the layers yourself.

The pipeline runs three things in this order:

1. **Session.** The pipeline verifies the signed session cookie (HMAC-SHA256). It inserts
   a `Session` handle into the request extensions. If the session changes, the pipeline
   signs it again and writes it back.
2. **Origin verification.** This applies to every method that is not `GET`, `HEAD` or
   `OPTIONS`. This is a wider net than the own `POST`/`PUT`/`PATCH`/`DELETE` allowlist
   of CSRF below. An exotic verb therefore also gets origin protection. The pipeline
   rejects a request that the browser itself reports as cross-origin. It does this before
   CSRF reads the body. See [Cross-origin request protection](#cross-origin-request-protection)
   below.
3. **CSRF.** For state-changing methods (`POST`/`PUT`/`PATCH`/`DELETE`), the pipeline
   verifies the CSRF token. A request without a valid token gets a `403 Forbidden`.

The pipeline also does two quieter things:

- **Error re-rendering.** A `?`-bubbled `Error` that comes out of a handler is rendered
  again for the client. The client gets the styled HTML error page or a JSON envelope.
  The `Accept` header of the request decides which one. The browser pipeline defaults to
  HTML. `api_pipeline` defaults to JSON.
- **A "you forgot the pipeline" tripwire.** The pipeline marks the request as pipelined.
  Suppose you extract a `Session` on a route *outside* any pipeline. This is the classic
  mistake: sessions silently do not persist and CSRF is off. A development-only
  `tracing::warn!` then names the path and the fix. It appears once for each path and
  never in production.

A second tripwire works on the response side. It works even when the handler never
touches a `Session`. `serve()` installs a **pipeline coverage guard**. The guard inspects
every `POST`/`PUT`/`PATCH`/`DELETE` response for the marker of the pipeline.

- A mutating route that neither pipeline covers logs a `warn` once for each route in
  development. In production it logs a `tracing::error` once for each route. The
  response is still served.
- Each message names the exact fix: `PolicyRouter::browser(router, state)`, or `PolicyRouter::api` for JSON.
- Set `RUSH_STRICT_PIPELINE=1` to fail such requests closed with a 500.
- A route can be *deliberately* free of the pipeline (for example, a webhook receiver).
  It certifies itself with `.layer(from_fn(mark_pipeline_covered))`. Both names are in
  the prelude.
- `404` and `405` responses are exempt, because no handler ran.

## The `Session` extractor

```rust
# use onrush::prelude::*;
async fn my_handler(session: Session) -> Result<Response> {
    // Read a value
    let val: Option<String> = session.get("key");

    // Write a value
    session.put("key", "value");

    // Delete a value
    session.delete("key");

    // Force a new session id (useful after login to prevent session fixation)
    session.cycle();

    // Consume the flash message (set by redirect_with_flash)
    // Handled automatically by page_template()
    Ok(Response::default())
}
# fn main() {}
```

The session is **tamper-evident**. The app signs its cookie payload with `SECRET_KEY_BASE`
(HMAC-SHA256). A cookie with an invalid signature is treated as an empty session.

### Session TTL and key rotation

The `Max-Age` of the cookie matches the expiry of the signed payload (`DEFAULT_TTL_SECS`).
The cookie therefore expires when the payload can no longer verify. The app always
**signs** cookies with the current `SECRET_KEY_BASE`. It **verifies** them against the
current secret *and* an optional previous secret (`SECRET_KEY_BASE_PREVIOUS`). During a
rotation, cookies that the previous secret signed keep verifying until they expire
naturally. There is no forced logout. The app issues them again under the current secret.

## Typed cookie stores: `CookieStore<T>`

`Session` is the cookie for exactly one thing: the signed bag of strings behind login,
flash and CSRF. `onrush::web::cookie::CookieStore<T>` is the general-purpose version. It
stores any `T: Serialize + DeserializeOwned` as JSON in its own cookie. Examples are a
cart, a set of preferences and a visit counter. The cookie can be signed.

```rust
# use onrush::prelude::*;
use onrush::web::axum::http::HeaderMap;
use onrush::web::cookie::{cookie_store, raw_cookie};
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
struct Cart {
    items: Vec<String>,
}

async fn add_item(headers: HeaderMap) -> Result<Response> {
    let raw = raw_cookie(&headers, "cart");
    let committed = cookie_store::<Cart>("cart", raw)
        .parse_or_default()
        .update(|cart| cart.items.push("widget".to_owned()))
        .commit()?;

    let mut resp = Html(format!("{} items in cart", committed.value().items.len())).into_response();
    committed.apply_to(&mut resp); // only now does a Set-Cookie exist
    Ok(resp)
}
# fn main() {}
```

The client can read *and write* an unsigned store (`cookie_store`). This is acceptable
for a low-stakes value that the client already controls, such as a UI preference. When
the value must not be forgeable, use `signed_cookie_store(name, raw, secrets)`.

- It signs with the same HMAC-SHA256-over-`SECRET_KEY_BASE` machinery that `Session`
  uses. It is not a second signing scheme.
- It checks `secrets` current-first, as `Session::verify_any` does. Pass
  `&state.secrets()` to accept a cookie that was signed during a `SECRET_KEY_BASE`
  rotation.
- `Session` has only one cookie name. `CookieStore<T>` is for many stores in each app. So
  its MAC also binds the **name** of the cookie. A value that was signed for
  `pending_discount` fails to verify if someone replays it under `applied_discount`, even
  under the same secret.

### Reading is a separate, fallible step

`cookie_store` and `signed_cookie_store` return an `UnparsedCookieStore<T>`. Reading the
incoming cookie into `T` is deliberately its own step. A cookie can be **absent** (never
set). A cookie can also be **present but malformed**. Typically, the shape of `T` changed
since the app issued the cookie, so its old JSON no longer deserializes.

- `parse()` keeps the two cases apart: `Ok(None)` for absent, `Err` for malformed.
- `parse_or(value)`, `parse_or_else(f)` and `parse_or_default()` treat absent and
  malformed **in the same way**. Both fall back.

This collapse is deliberate. You cannot migrate a cookie that is already in the browser
of a client when the fields of `T` change. Suppose the `parse_or*` family failed on a
shape change. Every returning visitor with an old cookie would get an error as soon as the
new shape shipped. The error would never stop, because the browser keeps sending the same
stale cookie. A fallback costs that one visitor the stored value (a cart or a
preference). This is cheap compared to a broken page. Use `parse()` only when you want to
report corruption, not reset it silently.

The same reasoning applies to the tampering of a **signed** store. A cookie whose
signature does not verify against any secret in the ring reads back like a missing
cookie. `parse()` never distinguishes "this was forged" from "this was not there". This
mirrors how `Session::verify` folds a forged session cookie into an empty session.

### Nothing is written until `commit`

After the parse, reads (`read`/`get`) and mutations (`set`/`update(f)`) touch only the
in-memory value. Mutators return the store, so they chain. **The store produces no
`Set-Cookie` until `commit()`**. `commit()` serializes the value (and signs it, for a
signed store). It returns a `Committed<T>` that carries the value and the pending header.
Call `.apply_to(&mut response)` to attach the header.

If you drop a `CookieStore` without a commit, or call `rollback()` to say so explicitly,
the store discards the pending change. Nothing before `commit` touched a response. So
"persist the cookie only after the rest of the request succeeds" is the natural shape of
the code. Do the fallible work first and `commit()` last. A `?` that exits **before**
`commit()` leaves the cookie exactly as it was. It does this silently, because there is
nothing to report yet.

**After** `commit()` or `remove()`, this silence ends. `#[must_use]` alone cannot catch
a handler that computes a `Committed<T>` and never calls `.apply_to(...)`. Even a
legitimate-looking `committed.value()` read satisfies it. An example is a read to render
the new state into a template. `Committed<T>` and the result of `remove()` therefore back
that guarantee with a check at drop time. Suppose you drop one that never had
`.apply_to(...)` (or the explicit `.rollback()`) called. The drop logs a
`tracing::error!`. It does this in development *and* in production. It **never panics**,
deliberately. The drop cannot tell the difference between two cases. In one case, a real
`.apply_to(...)` was forgotten. In the other case, a `?` legitimately exited on a later,
unrelated step after a good `commit()`. If an exit after `commit()` or `remove()` is a
routine path in your handler, call `.rollback()` there explicitly. This states that the
abandonment was deliberate and silences the log.

**That log is a runtime diagnostic. It is not a compile-time guarantee.** Nothing in the
type system stops a handler from computing a `Committed<T>`, dropping it, and returning a
response with no `Set-Cookie` header. The check only makes the mistake *visible*, and
only where something listens. With no `tracing` subscriber installed, `tracing::error!` is
a no-op. A forgotten `.apply_to(...)` is then completely silent, as it was before this
check existed.

`Session` avoids this problem by design. The `finalize` step of the pipeline applies its
write automatically, regardless of what the handler does. Nothing can be forgotten. But
that method needs exactly one `Session` for each request, in a fixed slot. `CookieStore<T>`
is deliberately unbounded: any number of independently named, differently typed stores
for each request. To give it the same compile-time guarantee, you would have to redesign
how `CookieStore` threads through the pipeline. A change to this check is not enough. If
a lost cookie write would be a real incident for your app, do two things:

- Make sure that production installs a `tracing` subscriber. Most onrush apps already do,
  for request logging. The log then has somewhere to go.
- Review `.apply_to(...)` call sites as you would review an `.unwrap()`.

To overwrite a cookie without reading its current contents, call `set(value)` on the
unparsed store. It skips the parse step entirely. To clear a cookie (for example, on
logout), call `remove()` on the parsed or the unparsed store. It queues an expiring
removal instead of a value. Like `commit`, it writes nothing until you `apply_to` the
result.

### Attributes

The defaults mirror those of the session cookie: `Path=/`, `HttpOnly`, `SameSite=Lax`,
not `Secure`. Override them on the unparsed store before the parse with `.path(...)`,
`.http_only(bool)`, `.same_site(SameSite::Strict)`, `.secure(bool)`,
`.max_age_secs(n)` and `.domain(...)`.

## CSRF protection

Every state-changing form must include the CSRF token. The `Form` builder does this
automatically:

```rust
# use onrush::prelude::*;
# fn form(session: Session) -> SafeHtml {
Form::new("/posts")
    .csrf(session.csrf_token())
    .field(Field::text("title"))
    .submit("Save")
# }
# fn main() {}
```

The token is embedded as `<input type="hidden" name="_csrf_token" value="…">`. The
pipeline verifies it on every `POST`, `PUT`, `PATCH` and `DELETE`:

- For `application/x-www-form-urlencoded` bodies: the pipeline reads the token from the
  `_csrf_token` field.
- For bodies that are not forms (JSON): the token must be in the `X-CSRF-Token` header.

### The token is on every page: `<meta name="csrf-token">`

Every session-aware page carries the CSRF token of the session in the document head. A
session-aware page is any page that you render through `page_template(&session, …)`. This
is the convention of Rails and Phoenix:

```html
<meta name="csrf-token" content="…">
```

Client-side code (fetch helpers, and the `TestClient` of `onrush-test`) can therefore find
a valid token on *any* page. The page does not need to render a form or a live mount.
`page` and `page_template` wrap the body in the default layout *with* the CSRF meta
injected. The `layout_template` helper has no session. It is **deliberately free of
tokens**. Use it on cached or static pages, where a baked-in token must never be shared
across sessions.

### htmx sends the token automatically

The same session-aware pages also put the token on `<body>` as an inherited `hx-headers`.
**Every** htmx request from the page therefore sends `X-CSRF-Token`:

```html
<body hx-headers:inherited='{"X-CSRF-Token": "…"}' hx-headers='{"X-CSRF-Token": "…"}'>
```

This matters for htmx requests that are not `<form>` submissions. An example is an
`hx-delete` on a button. Those requests carry no hidden `_csrf_token` field. The pipeline
would reject them otherwise. A `<form>` that `Form` builds still sends the hidden field
also. Either one satisfies the check.

Three details explain that markup:

- **`:inherited` is required.** htmx 4 made attribute inheritance opt-in. A bare
  `hx-headers` would apply to `<body>` alone.
- **The page emits both spellings deliberately.** htmx searches ancestors for
  `[hx-headers:inherited]`. It searches for `[hx-headers]` when
  `htmx.config.implicitInheritance` is on. The official `hx-compat` extension enables this
  *by default*, unless you set `htmx.config.compat.useExplicitInheritace = true`. With
  both spellings, either mode finds the token. The request does not fail with a 403 that
  has nothing to point at.
- **htmx resolves inheritance against the live DOM.** Content that htmx swaps in later is
  therefore also covered, even though a fragment response never renders the layout again.

A page that the session-less `layout` or `layout_template` renders has no token to
inherit. A state-changing htmx request from a cached or static page gets a 403. This is
correct, for the same reason that those pages carry no `<meta>` token.

### Diagnostic 403s in development

In production, a CSRF failure is the deliberately terse `403` "invalid or missing CSRF
token". In **development**, the 403 body says exactly which precondition failed. It also
says what to do:

- *no token submitted*: the form is missing the hidden field ("build forms with
  `Form::new(action).csrf(session.csrf_token())`"), or a request that is not a form did
  not send `X-CSRF-Token`;
- *token submitted but no session cookie*: this app or pipeline did not serve the form
  page, so there is nothing to verify against;
- *session has no stored token*: a stale or expired cookie, or a cookie that a different
  `SECRET_KEY_BASE` signed;
- *token mismatch*: a stale form. The session was cycled (for example, by login) after the
  app rendered the form.

### CSRF in the API pipeline

For JSON API routes, use `PolicyRouter::api` (the `api_pipeline`) instead of
`PolicyRouter::browser`:

```rust
# use onrush::prelude::*;
use onrush::json::JsonApi;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let app = Onrush::stateless(Config::for_test()).await?;
# let state = app.state().clone();
let api = JsonApi::new()
    .resource::<Post>("/api/posts")
    .into_router();
let router = PolicyRouter::api(api, state.clone());
# let _ = router;
# Ok(())
# })
# }
```

`api_pipeline` enforces CSRF **only when the request carries a session cookie**. This is
the case that CSRF protects (ambient cookie authentication). Pure token or Bearer
clients send no session cookie. They are exempt and need no CSRF token. A
*cookie-authenticated* JSON client that makes a state-changing request must send the token
in the `X-CSRF-Token` header.

Errors out of `api_pipeline`, including its CSRF `403` responses, default to the **JSON
envelope**. They do not default to the HTML error page. An API client never receives HTML.
In both pipelines, the `Accept` header can negotiate either way.

## Cross-origin request protection

CSRF tokens close the classic CSRF hole. But the `SameSite=Lax` of the session cookie
still leaves one gap open. A request that is forged from a **sibling subdomain** of the
same site (`evil.app.example` against `app.example`) is same-*site*. `SameSite=Lax` still
lets the cookie ride along. `verify_origin` closes that gap. It uses a signal that a CSRF
token cannot see: what the browser itself says about where the request came from.

Both pipelines run this check **alongside** CSRF tokens, not instead of them. This is
defense in depth. It runs *before* CSRF, because it is a header check and reads no body:

- For every request whose method is not `GET`, `HEAD` or `OPTIONS`, the `Sec-Fetch-Site`
  header that the browser provides must be `same-origin` or `none` (a direct navigation).
  `same-site` is rejected on purpose. That is the sibling-subdomain case above.
- Older browsers that predate `Sec-Fetch-Site` send only `Origin`. For those browsers, the
  check compares the host of the `Origin` header with the own host of the request.
- A request with **neither** header passes. Those requests come from clients that are not
  browsers (`curl`, server-to-server calls). They attach no cookies ambiently. Nobody can
  forge them through the browser of a victim. The check has nothing to protect against for
  them.

`browser_pipeline` runs the check on every request whose method is not `GET`, `HEAD` or
`OPTIONS`. `api_pipeline` runs it only when the request carries a session cookie. This is
the same condition that it already uses for CSRF. A legitimate cross-origin call of a
Bearer-token API client has no ambient cookie for a forged page to use. The check never
catches it.

Suppose a page on another origin legitimately calls your app cross-origin. Trust that
origin explicitly. `manage` the config, so that the pipelines see it:

```rust
# use onrush::prelude::*;
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let config = Config::for_test();
# let repo = Repo::builder().connect("sqlite::memory:").await?;

use onrush::prelude::*;
use onrush::web::origin::OriginConfig;

let app = Onrush::new(config, repo)
    .manage(OriginConfig::new().trust_origin("https://widget.example.com"));
#
# let _ = app;
# Ok(())
# })
# }
```

**`trust_origin` only lifts the origin check above. It does not touch CSRF.**
`browser_pipeline` enforces CSRF (`_csrf_token`/`X-CSRF-Token`) unconditionally. Consider a
cross-origin `POST` from a page that this app did not render (an external form, a
third-party redirect). It still needs a valid onrush CSRF token. It can never carry one.
`trust_origin` alone does not get it through. People are often confused about this for
**OAuth callbacks**, so here are the details:

- The own OAuth support of onrush (`onrush::auth::oauth`, see the
  [Authentication](authentication.md) chapter) uses the standard `response_mode=query`
  authorization-code flow. The provider redirects the browser back to your callback with
  `?code=...&state=...` as a plain **`GET`**. This needs neither `trust_origin` nor any
  pipeline change. `GET` is exempt from both origin verification and CSRF outright, by
  design, because a safe method cannot change state. You configure nothing here.
- Suppose you integrate a provider that insists on `response_mode=form_post`. The IdP
  sends `code` and `state` back as a form body with `POST`, not as query parameters. That
  request is a genuine cross-origin `POST`. A route that `browser_pipeline` serves cannot
  accept it. `trust_origin` does not fix this, because CSRF is the actual blocker, not the
  origin check. Do this instead:
  1. Give that one callback its own route outside `browser_pipeline`.
  2. Verify the OAuth `state` parameter yourself. This *is* the CSRF protection of this
     endpoint. It is the standard OAuth threat model, not the session-bound token of
     onrush.
  3. A real cross-site `form_post` navigation never carries your `SameSite=Lax` session
     cookie anyway. So redirect (`303`) to an ordinary same-origin `GET` route that
     `browser_pipeline` covers as normal. Finish `session.log_in(...)` there.

`trust_origin` is useful in the case that it was built for. An
[`api_pipeline`](#csrf-in-the-api-pipeline) endpoint is called cross-site by a client that
*does* carry the session cookie. An example is `SameSite=None`, set for an authenticated
widget that your own JS embeds on a partner's page. That client *can* read
`session.csrf_token()` and send it back in `X-CSRF-Token`. `trust_origin` clears the origin
check for that caller. CSRF is satisfied normally, as for any other header-token client. A
cross-site `api_pipeline` call that carries **no** session cookie needs neither check
(see above). It never needed `trust_origin`.

Without a managed `OriginConfig`, the defaults apply: no trusted origins and the check
on. `OriginConfig::dangerously_disable_origin_verification()` turns the check off
entirely. The name is loud on purpose. Without the check (and without CSRF tokens, which
this check supplements), nothing stops a state-changing cross-origin request. The check is
also available as the plain function `onrush::web::origin::verify_origin`. It is also
available as the standalone `onrush::web::origin::origin_verification` layer. Use them for a
router that does not go through either pipeline but still needs the protection. The
`form_post` callback recipe above uses this shape.

## Security headers

`Onrush::serve` applies these headers by default to all responses that it serves:

| Header | Value |
|---|---|
| `X-Content-Type-Options` | `nosniff` |
| `X-Frame-Options` | `DENY` |
| `Referrer-Policy` | `strict-origin-when-cross-origin` |

These are defaults only. A handler that sets its own value (for example,
`X-Frame-Options: SAMEORIGIN`) keeps it. The framework intentionally does not set a
`Content-Security-Policy`. A useful CSP is specific to the app, so the app owns it. The
next section describes the part that rush *does* supply: a nonce. With the nonce, a strict
CSP does not need to allow-list its own inline live-client script.

Apply the headers to a raw router without the full `Onrush` boot:

```rust
# use onrush::prelude::*;
# async fn handler() -> &'static str { "ok" }
let router = Router::new()
    .route("/", get(handler))
    .layer(onrush::web::axum::middleware::from_fn(security_headers));
# let _: Router<AppState> = router;
```

## Content-Security-Policy

`Onrush::serve` mints a fresh, unpredictable nonce for every request. It always does this,
whether or not you use the nonce. The live-client `<script>` and `<style>` tags of the
default layout are inline. A `script-src`/`style-src` CSP that is strict enough to be
useful would otherwise need one of two things. It would need `'unsafe-inline'` for them,
which defeats the point. Or it would need a hash allow-list that you maintain by hand
every time the client JS changes.

Sending a `Content-Security-Policy` header at all is opt-in. `manage` a `CspPolicy`
closure. It maps the nonce of the request to the header value.

```rust
# use onrush::prelude::*;
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let config = Config::for_test();
# let repo = Repo::builder().connect("sqlite::memory:").await?;
use onrush::prelude::*;

let app = Onrush::new(config, repo).manage(CspPolicy::new(|nonce| {
    format!(
        "default-src 'self'; script-src 'self' 'nonce-{nonce}'; \
         style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'self'"
    )
}));
# let _ = app;
# Ok(())
# })
# }
```

`style-src` is deliberately looser than `script-src`. With the default
`Stylesheet::Builtin`, the layout emits the built-in CSS of rush as a bare `<style>` tag
with **no** nonce. Only the own `<style>` and `<script>` of the live client get one. A
nonce in `style-src` makes the browser ignore `'unsafe-inline'`. So
`style-src 'self' 'nonce-{nonce}'` would silently strip the styling of a default app,
while `script-src` stayed correctly strict. Tighten `style-src` only when you can
allow-list the CSS of the app in another way:

- a self-hosted sheet (`Assets::stylesheet(Stylesheet::Href(…))`, a `<link>` that plain
  `'self'` covers),
- a precomputed `'sha256-…'` of the exact bytes of the inline stylesheet.

With no `CspPolicy` managed, nothing changes from before this feature existed. The app
sends no header. The `<script>` and `<style>` tags of the layout render with no `nonce`
attribute. `CspPolicy` is deliberately not a full CSP builder. The allow-list for an image
CDN, a fonts host or the own script source of htmx is entirely specific to the app. So
`CspPolicy` gives you the nonce and stays out of the way. It does not guess a directive
list for you.

`page` and `page_template` stamp the nonce of the current request onto the layout
automatically (through `Session::csp_nonce`). Only these do this, and only after you
manage a `CspPolicy`. A handler that renders its own inline `<script>` outside the default
layout reads the same nonce with `axum::Extension<CspNonce>`. It needs no separate
extractor.

Not every response gets the header, even with a `CspPolicy` managed. Only a response that
actually embedded the nonce gets it. These responses render with no nonce: a cached
`StaticPage`, a `layout_template` page that has no session, and the built-in error page of
the framework. They correctly get **no `Content-Security-Policy` header at all**. A
`nonce-…` that does not match the HTML would make the browser block the inline assets that
the header exists to allow. That is worse than no header. Suppose a handler renders its
own inline script with a nonce outside `page` and `page_template`. Insert
`onrush::web::csp::CspNonceApplied` into the extensions of the response
(`resp.extensions_mut().insert(CspNonceApplied)`). The response then gets the header in the
same way.

A CSP nonce, like a CSRF token, is good only for the one response that the app minted it
for. Never use it on a cached page or a page without a session (`layout_template` or
`render_template`, or a `StaticPage`). Those pages intentionally render with no nonce.
They also render with no CSRF token.

## CORS

Cross-origin requests are off until you opt in. A cross-origin request is a page on one
origin that calls the endpoints of this app from the browser. `Cors` and `cors_layer` are
a thin wrapper of rush over the `CorsLayer` of tower-http. The wrapper is secure by
default. It adds the `Access-Control-Allow-*` headers. It answers the preflight `OPTIONS`
for the origins that you allow. Both come through `use onrush::prelude::*;`. Apply it as
one layer on the router. Typically you apply it app-wide and outside the pipeline:

```rust
# async fn handler() -> &'static str { "ok" }
use onrush::prelude::*;

// By code: an explicit allow-list.
let router = Router::new()
    .route("/api/posts", get(handler))
    .layer(cors_layer(["https://app.example", "https://admin.example"]));
# let _: Router<AppState> = router;
```

`Cors::from_env()` reads `RUSH_CORS_ALLOWED_ORIGINS`. This is a comma-separated list, and
`*` is allowed. The allow-list is then config, not code. `Cors::layer()` builds the
`CorsLayer`:

```rust
# async fn handler() -> &'static str { "ok" }
use onrush::prelude::*;

let router = Router::new()
    .route("/api/posts", get(handler))
    .layer(Cors::from_env().layer());
# let _: Router<AppState> = router;
```

The defaults are secure:

- **Unset or empty disables CORS.** The layer allows *no* origin. A missing config never
  silently opens the API to the whole web.
- **`*` is honored, but never with credentials.** The Fetch spec forbids wildcard plus
  credentials, and browsers reject it. rush therefore keeps
  `Access-Control-Allow-Credentials` off whenever the allow-list is `*`. An explicit
  allow-list *does* enable credentials. Cookie-authenticated cross-origin calls then work.
- The layer allows the safe methods and the common request headers (`Accept`,
  `Content-Type`, `Authorization`). It uses a modest preflight `max-age`.

## Rate limiting

`RateLimit` is a bounded, in-memory request throttle for each client. It counts requests
for each client in a fixed window. It answers `429 Too Many Requests` when a client
exceeds its budget. `RateLimit` and `rate_limit_layer` are in the prelude. Build the
limiter where the app is wired. It is `Clone`, with an `Arc` inside. Share the one handle.
Do not make a new one for each request. Wire the middleware with `from_fn_with_state`:

```rust
# async fn handler() -> &'static str { "ok" }
use onrush::prelude::*;
use onrush::web::ratelimit::rate_limit_layer;
use std::time::Duration;

// 100 requests per minute per client.
let limiter = RateLimit::new(100, Duration::from_secs(60));

let router = Router::new()
    .route("/api/posts", get(handler))
    .layer(from_fn_with_state(limiter, rate_limit_layer));
# let _: Router<AppState> = router;
```

Request limiter configuration:

- `.with_max_entries(usize)` caps the request table (default 100,000 keys). On overflow,
  the limiter evicts expired buckets first. Then it evicts the oldest live bucket. A
  client that sprays spoofed source addresses can churn the table. It cannot grow the
  table without bound.
- `.trust_forwarded_for(bool)` trusts the `X-Forwarded-For` header for the client IP.
  Enable this **only** behind a trusted proxy that rewrites the header. The client
  supplies the header, and it is trivially spoofed otherwise.

```rust
use onrush::prelude::*;
use std::time::Duration;

let limiter = RateLimit::new(60, Duration::from_secs(60))
    .with_max_entries(50_000)
    .trust_forwarded_for(true);   // behind a trusted proxy
# let _ = limiter;
```

The client key is the IP of the client. The limiter resolves it in this order:

1. a trusted `X-Forwarded-For` (when enabled),
2. the peer address of axum's `ConnectInfo<SocketAddr>` (present when you serve with
   `into_make_service_with_connect_info`),
3. a single shared fallback bucket.

A misconfigured deployment therefore **fails closed**. Everyone shares one budget. The
limiter does not stop limiting.

To count by something other than the address, for example the API token, use
`RateLimit::keyed_by`. The [JSON API chapter](json-api.md#a-rate-limit-for-each-token) has the recipe.

A client over its budget gets a `429` with a `Retry-After` header (seconds until the
window resets). The limiter renders its own body. It negotiates HTML or JSON from the
`Accept` header of the request. No surrounding pipeline can render a 429 again without
resetting the status.

## Body size limit

`Onrush::serve` (through `Onrush::harden`) applies a default body-size limit. It turns
oversize requests into `413 Payload Too Large`. The `Params` extractor propagates `413`
correctly. It does not flatten it to `400`. The cap is `Config::max_body_bytes`
(`MAX_BODY_BYTES`, default 8 MiB). A group can override it with `PolicyRouter::body_limit`
(the last call wins). The [request timeout](deployment-configuration.md#request-timeout)
(30 s by default since 0.18) also covers reading the body. An upload group therefore also
needs a larger `.timeout()` or `.no_timeout()`.

## Panics

The framework catches handler panics. They become a logged `500`. The connection is never
dropped. In **development**, the panic message appears on the styled error page. This
includes targeted hints for the common Toasty boot mistakes. The page shows more than
"Service panicked", so you do not have to look in stderr. In production, the app never sends the message to the client.

## `#[rush(private)]` — secret fields

A field marked `#[rush(private)]` has these properties:

- It is **not** mass-assignable. Even if a client includes it in the request params,
  `cast` and `drop_external_private` drop it before the database write.
- It is **omitted entirely** from serialized output (`serde::Serialize`, JSON responses).
  `Debug` output prints it as `"[redacted]"`.
- It is **settable internally** only through `Changeset::put` (see the
  [Changesets chapter](changesets-validation.md)).
- It does **not** appear in the public `fields` of the resource in the schema.

The framework enforces this structurally. `#[derive(Resource)]` generates the `Serialize`
and `Debug` impls that redact private fields. Do not also add
`#[derive(Debug, serde::Serialize)]` on such a model. That would be a conflicting impl.

## Hardening

`Onrush::harden(router, body_limit_bytes)` applies:
- A catch-panic layer (see [Panics](#panics): detail in development, generic in production).
- A body-size limit (`413` on overflow).
- Security headers.
- The observability middleware (a per-request `x-request-id`, metrics, one structured access-log line).

`Onrush::serve` applies this automatically. Use it directly only if you build the server
outside `Onrush`.

## HTTPS and `Secure` cookies: the `__Host-` prefix

In `production` mode (`RUSH_ENV=production`), the app issues the session cookie in its
hardened form. It renames the cookie from `_rush_session` to **`__Host-_rush_session`**.
The cookie is `Secure`, scoped to `Path=/`, with no `Domain`. `__Host-` is a guarantee
that the browser enforces (RFC 6265bis). Only a response that satisfies all three
attributes can set a cookie under that name prefix. Two attacks therefore fail outright.
A network attacker downgrades the connection to plain HTTP. A sibling subdomain tries to
shadow the cookie with its own `Domain=example.com`. In both cases, the browser refuses
to store their cookie under that name at all.

In `development` and `test` mode, the cookie keeps its plain `_rush_session` name and has
no `Secure` flag. `__Host-` requires `Secure`. `Secure` requires HTTPS. The plain-HTTP
localhost server of `cargo run` has no HTTPS. The in-memory `TestClient` never negotiates
real TLS. This is not a runtime HTTPS *detection*, which is unreliable behind a
TLS-terminating proxy. The name is obviously different for each `RUSH_ENV`. The
developer tools of the browser show which mode a cookie came from. Nobody has to infer it.

`AppState::hardened_cookies()` is `true` only in `Environment::Production`. It is the
single flag that drives the name and the `Secure` attribute together. See
`onrush::web::session::cookie_name`.

**Deploying this changes the cookie name in production.** The browser of every user who
is signed in holds a cookie under the old `_rush_session` name. The server no longer looks
for it when it starts to issue `__Host-_rush_session`. This is a one-time mass logout on
the deploy that introduces it, and you cannot avoid it (see the changelog). Nothing is
lost. The app deletes no session *data*. The cookie that the client holds for the old
name no longer matches. The next request of every user goes through a new, empty session.
The user sees a login form, not an error.

In production, run behind a TLS-terminating reverse proxy (nginx, Caddy, a load
balancer).

## Strict routing and key rotation

`RUSH_STRICT_PIPELINE=1` checks certification before the boot hooks and handlers.
Compose each raw Axum route group first. Then use
`PolicyRouter::browser(raw, app.state().clone())` or `PolicyRouter::api(...)`. Merge or
nest those policy routers. Certify independently authenticated webhooks explicitly with
`PolicyRouter::independently_authenticated(raw)`, after you install their protocol. Raw
opaque routers fail the strict startup, even when their inner pipeline is correct. The
old guard at response time remains as a diagnostic.

`app.final_router(policy).await?` builds the same middleware as `serve`. Drive it with
`TestClient::from_final` in tests. The application owns the request error mode and the
strict and admin policy. Booting a development app therefore cannot change the production
error visibility of another app.

Both the current and the previous signing key must be at least 32 bytes. Outside
loopback development and test, they must not be known placeholders. Use `rush gen secret`.
Length alone does not establish entropy. Cookies with an old key verify across live
WebSockets and uploads, channels, MCP and built-in OAuth, and also HTTP. Revocation checks
still apply. Remove a weak old key immediately. The affected sessions must sign in again.
They do not keep a forgeable verification key for rotation.

Peer throttling groups IPv6 clients by /64. IPv4-mapped addresses normalize to IPv4.
Forwarded addresses must parse as IP addresses. Malformed or oversized values fall back to
the actual peer. `.trusted_proxy_hops(n)` selects the nth address from the right. Use it
for a deployment with exactly n trusted, unavoidable proxies that append actual peers.
`trust_forwarded_for(true)` uses one trusted hop. The middleware installs its normalized
`ClientKey` in the request extensions for downstream authentication throttles.

URL-encoded query and body inputs permit at most 1024 pairs each. The check runs before
decoding or CSRF parsing. HTTP extractors reject excess pairs with 413.
