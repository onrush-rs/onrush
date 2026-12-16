# Caching

onrush has four caching layers. This table lists them from smallest to largest:

| Layer | What it caches | Keyed by | Lifetime |
|-------|----------------|----------|----------|
| [`#[memoize]`](#memoize-per-request-memoization) | a function's result | its arguments | one request |
| `Cache` — this page | typed values: query results, view models, rendered fragments | app-chosen strings | TTL, cross-request |
| [`cached_include`](#fragment-caching-in-templates) | a rendered partial's HTML | app-chosen strings | TTL, cross-request |
| [Static pages (ISR)](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#static-pages-isr) | whole rendered pages | URL path + query | TTL, cross-request |

The last three layers are per-node, in-memory and TTL-limited. You can purge them over
PubSub. They are a real *cache*. A value can outlive the request that computed it, and a
stale hit is possible (but bounded). `#[memoize]` is different. It never outlives the
request that filled it. You choose no TTL and you invalidate nothing.

## `#[memoize]`: per-request memoization

Annotate a function. The framework then computes its result at most once for each
request, no matter how many places call it. This is the per-request equivalent of
memoization in libraries such as the `cache()` of React. It is explicitly **not** a
cross-request cache. Each new request starts with an empty cache. To keep a value
beyond the request that computed it, use the data `Cache` below.

```rust
# use onrush::prelude::*;
# use std::sync::Arc;
# #[onrush::resource]
# struct User {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] name: String,
# }
use onrush::prelude::*;

#[memoize]
async fn current_user(cache: &MemoCache, state: &AppState, user_id: Uuid) -> Option<User> {
    state.repo().fetch::<User>(user_id).await.ok().flatten()
}
```

Call `current_user(&cache, &state, user_id).await` from three places while the app
handles one request. For example, call it from a controller, a template global and a
live view mounted on the same page. The app queries the database **once**. The second
and third calls return the cached value. The framework never runs the body again.

Note that `session: &Session` is not a parameter. A session is rebuilt for each request
or connection. It has no meaningful cache key of its own. `#[memoize]` would need
`Session: Hash + Eq` to accept it directly, and `Session` deliberately does not
implement them (see [Requirements](#requirements) below). Take the concrete value that
you need out of the session, here `user_id`, *before* you call the memoized function.
[The controller below](#reaching-the-cache-from-all-three-call-sites) does this.
`Repo` has the same problem: it is not `Hash + Eq` either. Pass `&AppState` instead.
`&AppState` is safe to pass directly (next section).

### Why a `MemoCache`, not a `Cx`

Some frameworks have one context object that lives for the whole request. Examples are
the implicit scope of React Server Components and the `Cx` of topcoat. These frameworks
can give `cache()` callers a plain borrow that lives as long as the request. onrush has
no such object. A request passes through axum extractors and pipelines. No single
context value goes everywhere. So `#[memoize]` needs an explicit handle:
`MemoCache`. It is a cheap-to-clone handle backed by an `Arc`, like [`Session`].
`middleware::browser_pipeline` and `api_pipeline` install a fresh `MemoCache` into the
request extensions for every request. They install a `Session` the same way.

The macro changes the return type from `T` to `Arc<T>`. This is the reason that
`MemoCache` (and not a borrow) is the correct shape. You can give an `Arc<T>` to a
template global. A template global is a `'static` closure that cannot access the stack
frame of any request. You can also keep an `Arc<T>` on the `Socket` of a live view. In
both cases you do not fight the borrow checker. A clone costs one atomic increment. This
is a fair price for not needing a `Cx`.

### Reaching the cache from all three call sites

**A controller** extracts the cache like any other extractor:

```rust
# use onrush::prelude::*;
use std::sync::Arc;
# #[onrush::resource]
# struct User {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] name: String,
# }
# #[memoize]
# async fn current_user(cache: &MemoCache, state: &AppState, user_id: Uuid) -> Option<User> {
#     state.repo().fetch::<User>(user_id).await.ok().flatten()
# }
async fn dashboard(state: State<AppState>, cache: MemoCache, session: Session) -> Result<Response> {
    let user_id: Option<Uuid> = session.user_any_id().and_then(|id| Uuid::try_from(id).ok());
    let user = match user_id {
        Some(id) => current_user(&cache, &state, id).await, // Arc<Option<User>>
        None => Arc::new(None),
    };
    Ok(page_template(&session, "dashboard.html", context! { signed_in => user.is_some() }))
}
```

`session.user_any_id()` is the supported way to read the signed-in user. It returns an
`AnyId`. An `AnyId` is `Copy + Hash + Eq`, so it is also a good cache key. `Uuid::try_from`
selects the uuid case, which is the default key. An app with an `i64` key
uses `as_i64`. Do not parse the private `_rush_user_id` entry of the session by hand.
Its text format belongs to the session.

**A live view** reads the cache from the `Socket`. The view shares the cache with the
page that mounted it when the page renders the view with `live_render_with_cache`
instead of plain `live_render`. The view also needs a way to reach `state`. The `Socket`
carries the session and the memo cache, but not the app state. Usually you store the
state on the view struct. The factory that `register_with` calls fills it in when it
builds the view:

```rust
# use onrush::prelude::*;
# async fn demo(registry: LiveRegistry, session: Session, cache: MemoCache, params: Value) -> Result<()> {
// in the controller, after computing `cache`:
let markup = live_render_with_cache(&registry, &session, &cache, "profile", &params).await?;
# Ok(())
# }
```

```rust
# use onrush::prelude::*;
use std::sync::Arc;
# #[onrush::resource]
# struct User {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] name: String,
# }
# #[memoize]
# async fn current_user(cache: &MemoCache, state: &AppState, user_id: Uuid) -> Option<User> {
#     state.repo().fetch::<User>(user_id).await.ok().flatten()
# }
struct Profile {
    state: AppState, // set by the factory `register_with` calls per connection
    user: Arc<Option<User>>,
}

#[async_trait]
impl LiveView for Profile {
async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
    let user_id: Option<Uuid> = socket.session().user_any_id().and_then(|id| Uuid::try_from(id).ok());
    self.user = match user_id {
        // Hits the entry the controller already populated — no second query.
        Some(id) => current_user(socket.memo_cache(), &self.state, id).await,
        None => Arc::new(None),
    };
}
# fn render(&self) -> String { String::new() }
# }
```

Plain `live_render` gets its own fresh, private cache. The real WebSocket join of a
live socket also gets one, because it is not part of any one HTTP request. This is a
reasonable default for a view that nobody told to share a cache.

**A template global** is a plain `'static` closure. It has no request to extract from.
So the handler puts the cache in the render context by name. [`onrush::i18n::add_t_function`]
does the same for the locale of the request. The global function reads the cache from
the `minijinja::State` that the engine always passes to it:

```rust
# use onrush::prelude::*;
# fn demo(env: &mut minijinja::Environment<'static>) {
use onrush::web::memoize;

env.add_function("current_user_name", |state: &minijinja::State| {
    let cache = memoize::template::from_state(state, "memo").expect("memo in context");
    // …call current_user(&cache, …) here…
});
# }
```

```rust
# use onrush::prelude::*;
use onrush::web::memoize;
# fn demo(session: Session, cache: MemoCache) -> Result<Response> {
Ok(page_template(&session, "dashboard.html", context! {
    memo => memoize::template::value(&cache),
    signed_in => true,
}))
# }
```

### Sync and async, and what is part of the key

`#[memoize]` works on sync and async functions. Concurrent `async` callers with the
same arguments share one computation that is in progress. For example, two parts of a
page render in parallel and both call `current_user`. The app queries the database
once, and both parts await the same result. No two queries race.

Every argument after `cache` is part of the key. Two calls hit the same entry only if
every argument is equal. Each `#[memoize]` function has its own slot. Two functions with
identical argument lists never collide. A borrowed argument (`&str` and similar) is not
cloned on a cache **hit**. Only a miss clones the value, once, to store the entry.

```rust
# use onrush::prelude::*;
# struct Locale;
# impl Locale { fn parse(_code: &str) -> Locale { Locale } }
# fn demo(cache: MemoCache) {
#[memoize]
fn locale_for(cache: &MemoCache, code: &str) -> Locale { Locale::parse(code) }

locale_for(&cache, "en-US"); // computes
locale_for(&cache, "en-US"); // cache hit — no allocation, `code` never cloned
locale_for(&cache, "fr-FR"); // different key — computes
# }
# fn main() {
#     demo(MemoCache::default());
# }
```

### Requirements

The macro enforces these rules at compile time. The error names exactly what is
missing (usually a derive to add). It points at the argument or return type.

- The first parameter must be literally `cache: &MemoCache`.
- No `self` receiver, no generics, no `&mut` arguments.
- An owned argument `T` needs `Clone + Hash + Eq + Send + Sync + 'static`.
- A borrowed argument `&P` needs `P: ToOwned` with `P::Owned: Hash + Eq + Send +
  Sync + 'static`. `&str` and `&[T]` (where `T` qualifies) satisfy this without extra work.
- The return type needs `Send + Sync + 'static`.

`Session` and `Repo` both fail the first bullet, because neither is `Hash + Eq`. Also,
the *contents* of a session are not the key that you want. Take the concrete value out
(an id or a code) and use it as the key, as `current_user` does above.

`AppState` is the one handle that is exempt. `AppState` itself does not implement
`Hash + Eq`. This is deliberate: a public type whose `==` silently means "same process"
would surprise people. Instead, `#[memoize]` recognizes an `&AppState` argument by name.
It sends the argument through `AppState::memoize_key()`. This is a `#[doc(hidden)]`
handle that compares and hashes by pointer identity (its clones share one `Arc`). So
`&AppState` is a valid key, if an unusual one. The identity equality does not leak into
the public API of `AppState`.

### Outside a pipeline

A pipeline must install the `MemoCache` before call sites can share it. A route that you
wire outside `browser_pipeline` or `api_pipeline` still works. `#[memoize]` calls return
the right value. But every extraction gets its own fresh, unshared cache, so nothing is
deduplicated. In development, the framework logs a warning that names the exact fix. It
uses the same voice as the equivalent [`Session`] diagnostic:

```text
`MemoCache` extracted on a route outside browser_pipeline/api_pipeline — #[memoize]
calls still return the right value, but every extraction gets its own fresh,
unshared cache, so nothing is actually deduplicated across the
controller/template/live-view call sites the feature is for. Fix:
PolicyRouter::browser(router, app.state().clone()) for the router
that serves this route (warned once per path, development only)
```

[`Session`]: sessions-csrf-security.md
[`onrush::i18n::add_t_function`]: i18n.md

## The data cache

Construct one `Cache` at boot. Manage it, then fetch through it anywhere:

```rust
# use onrush::prelude::*;
use onrush::web::Cache;
use std::time::Duration;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
# }
# async fn demo(config: Config, repo: Repo, state: AppState) -> Result<()> {
let cache = Cache::new(); // 10,000 entries; Cache::with_max_entries to tune
let app = Onrush::new(config, repo).manage(cache.clone());

// in a handler
let cache = state.get::<Cache>().expect("cache managed at boot");
let recent = cache
    .fetch("recent-posts:data", Duration::from_secs(60), || async {
        Ok(state.repo().query::<Post>().order_by(Post::ID, SortDir::Desc)
            .paginate(1, 5).await?.items)
    })
    .await?;
# Ok(())
# }
```

`fetch` returns `Arc<T>` for any `T: Send + Sync + 'static`. Examples are ORM rows,
view models and strings. The cache stores values as they are, with no serialization.
Concurrent fetches of the same missing key are **single-flight**. One loader runs and
the others wait. A cache in front of a slow query cannot dogpile it. The cache never
stores loader errors. The caller gets the error and the next fetch tries again.

The key alone identifies the value. Put everything that changes the value into the
key. Examples are the locale, the user and the page (`format!("sidebar:{locale}")`).

### Bounds and expiry

Entries expire lazily by TTL. The table has a cap (default 10,000 entries). On
overflow, the cache drops expired entries first, then the oldest. Values are opaque, so
the bound is a *count*. If you cache large blobs, size `with_max_entries` to match.

### Invalidation

```rust
# use onrush::prelude::*;
# use onrush::web::Cache;
# fn demo(cache: Cache) {
cache.purge("recent-posts:data");    // one key
cache.purge_prefix("recent-posts:"); // the family: :data, :html, …
cache.purge_all();
# }
# fn main() {
#     demo(Cache::new());
# }
```

To invalidate from anywhere (including other nodes), watch a PubSub topic:

```rust
# use onrush::prelude::*;
# use onrush::web::Cache;
# fn demo(cache: Cache, app: Onrush, state: AppState) {
cache.watch_purges(app.pubsub(), "onrush:cache");
// from a write path, on any node — clears recent-posts:data and recent-posts:html:
state.pubsub().broadcast("onrush:cache", b"recent-posts:*".to_vec());
# }
```

The payload grammar has three forms:

- `*` purges everything.
- `prefix*` purges a prefix.
- Anything else purges that exact key.

**Purge is advisory. TTL is the backstop.** Cluster delivery is best-effort. A message
can drop under load or during a partition. Choose TTLs for how stale you can afford to
be if a purge is missed. When the watcher detects that it missed messages (a lagged
subscription), it purges *everything*. A cold cache is better than a wrong one.
Locally, the cache does better than advisory. If a purge races a load in progress, the
cache honors the purge. It does not store the result of the load, and the next fetch
loads again.

**Never expose the purge topic to clients.** Topic policies of live sockets allow
everything by default. A client could broadcast `*` in a loop and flush your cache.
Deny the keyspace of the cache in your `TopicPolicy`. Do not deny everything with the
`onrush:` prefix for *both* actions. [Presence](presence.md) delivers its diffs on
`onrush:presence:diff:{topic}`, and live clients must stay able to **subscribe** to
them. This policy composes correctly:

```rust
# use onrush::prelude::*;
# fn demo() -> LiveRegistry {
use onrush::live::{Actor, TopicAction};

LiveRegistry::new().topic_policy(|_actor: &Actor, topic: &str, action: TopicAction| {
    match action {
        // Server-internal topics are never client-writable.
        TopicAction::Broadcast => !topic.starts_with("onrush:"),
        // Presence diffs (onrush:presence:diff:*) must stay subscribable;
        // cache purge keys are not for clients.
        TopicAction::Subscribe => !topic.starts_with("onrush:cache"),
    }
})
# }
```

## Fragment caching in templates

Register the `cached_include` function once at boot. Back it with the same cache.
Register it on the app builder, so that it is in place before the app builds any
template engine:

```rust
# use onrush::prelude::*;
use onrush::web::add_cached_include;
# use onrush::web::Cache;
# async fn demo(config: Config, repo: Repo, cache: Cache) {
let app = Onrush::new(config, repo)
    .templates("templates")
    .manage(cache.clone())
    .template_env({
        let cache = cache.clone();
        move |env| add_cached_include(env, cache.clone())
    });
# }
```

Then use it in any template:

```jinja
{{ cached_include('_recent_posts.html', 'recent-posts:html', 60, posts=recent) }}
```

On a hit, the function returns the cached HTML and does not touch the partial. On a
miss, the partial renders with **the kwargs that you pass as its whole context**. The
partial does not see the variables of the enclosing template. The function stores the
result under the key.

Two rules apply:

- **The kwargs must be deterministic for a given key.** The function reads them only on
  a miss. If the data, the locale or the user changes, change the key.
- Cache the *render*, not the *data*. `cached_include` is synchronous. Load the data in
  the handler (use `cache.fetch` if it is expensive) and pass it in.

In development, an edit to a template hot-reloads the engine. The engine registers the
function again and purges the cache. You never see a stale fragment.

## ETags and conditional GET

For dynamic responses, hash the body and let clients revalidate:

```rust
# use onrush::prelude::*;
# fn render_expensive_page() -> Result<String> { Ok(String::new()) }
async fn show(state: State<AppState>, inm: IfNoneMatch) -> Result<Response> {
    let body = render_expensive_page()?;
    Ok(conditional(&inm, &etag_of(body.as_bytes()), || Html(body).into_response()))
}
```

`conditional` answers a matching `If-None-Match` with a `304` that has no body. It sets
the `ETag` header on both paths. The comparison is weak (`W/` is ignored), as RFC 9110
specifies. `Vary` is not modeled. Do not put per-user validators on shared URLs.

[Static pages](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#static-pages-isr) get this for free. Every
cached page carries an `ETag`. A matching `If-None-Match` returns `304` with no body.
Repeat visitors use no bandwidth for pages that did not change. This also holds on a
`MISS`. The cache renders an expired but unchanged page again and stores it. The
identical bytes hash to the same validator, so only the transfer is removed.

The ETags here are *strong* (a hash of the exact bytes). This is correct today because
onrush never compresses response bodies. If you add a compression layer in front, switch
to weak ETags for the routes that it touches.


### Static-page cache security and retention

`StaticPage` is an explicit promise that the content is public and depends only on its
URL.

- Requests with a Cookie, Authorization, locale, htmx, Accept or unknown request header
  bypass cache reads and writes.
- A handler that only ignores its session does not establish anonymity.
- The cache never stores responses with private, no-store or no-cache, with any Vary,
  with Set-Cookie, or with per-request CSP nonces.
- A bypass preserves headers.

`StaticCache::bounded(dir, max_entries, max_bytes, concurrent_misses)` sets the budgets.
The defaults are 1024 entries, 64 MiB including keys and headers, and 32 concurrent
miss renders. Concurrent generation above this limit returns 503. The host (authority) and all
query parameters stay in the key. Use different cache instances for route groups with
different budgets. The cache reclaims expired one-use entries periodically.

Disk export uses one serial worker and SHA-256 filenames. It has the same entry and
body-byte budget, plus one atomic replacement file. It needs a trusted, dedicated
export directory. Purges and expiry reach the disk asynchronously. Fronting servers
must enforce freshness themselves. Remove old human-readable export files during
upgrades. The cache no longer maintains them.

Disk exports write only changed bodies. They remove purged and expired entries. The
maintenance worker wakes on mutations or at the next expiry. Idle, fresh caches do not
rewrite their bodies repeatedly. Nested routers key by the complete original URI,
including the mount prefix.
