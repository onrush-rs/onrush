# Live Views & Pub/Sub

## onrush-live: reactivity without JavaScript

A `LiveView` is a stateful component that lives on the **server**. It renders HTML, and the browser shows it. User events travel back over a WebSocket. They change the state and cause a new render. This is the onrush version of Phoenix LiveView.

The browser receives only HTML. There is no client-side state to manage. The bundled client (inlined in the default layout) does these things:

- It multiplexes every live view on a page over **one** WebSocket.
- It morphs server renders into the DOM and does not replace it. Focus, input values, and cursor position survive.
- It reconnects with backoff after any drop, and it joins every view again.
- It keeps the idle connection alive through proxies.

## Choosing htmx vs live views

Both ship in the default layout. They serve different shapes of interactivity:

| Use **htmx** when… | Use a **live view** when… |
|---|---|
| The interaction is request-shaped: click → request → swap in the response | The UI is stateful or server-pushed: state lives across interactions, or updates arrive without a user action |
| Form submits, "load more", inline edit, delete buttons, polling a stats endpoint | Chat, presence, tickers, multi-user counters, anything synchronized across browsers via Pub/Sub |
| Each interaction is independent — no per-widget server state | The server needs to *push* (a broadcast re-renders every subscribed client) |

Rule of thumb: **request-shaped interactions → htmx; stateful or streamed UI → live views.** You can mix them freely on one page. The live client watches for DOM changes, so a `live_container` inside an htmx-swapped fragment connects automatically.

Neither is the right choice for a client that renders its own UI. Examples are a mobile app, a separately-built SPA, or any non-browser consumer. For these clients, see [Channels](channels.md). Channels are a thin JSON-over-WebSocket layer on the same `PubSub` hub, with no HTML diffing.

The table above is about *request-shaped* htmx. htmx can also hold a **streaming** connection open, through its server-sent-events extension. That extension competes with live views and does not complement them. onrush does not support it today. [Choosing a real-time transport](realtime-transports.md) covers that comparison and what support would need.

## Implementing a `LiveView`

```rust
use onrush::prelude::*;

#[derive(Default)]
struct Counter {
    count: i64,
}

#[async_trait]
impl LiveView for Counter {
    async fn mount(&mut self, params: &Value, socket: &mut Socket) {
        // Called when the view starts, with this instance's mount params.
        // Async: this is the sanctioned place to load initial state from the
        // database. Subscribe to topics here for live updates.
        self.count = params.get("start").and_then(Value::as_i64).unwrap_or(0);
        socket.subscribe("some:topic"); // optional
    }

    async fn handle_event(&mut self, event: &str, _payload: &Value, _socket: &mut Socket) -> EventResult {
        match event {
            "inc" => self.count += 1,
            "dec" => self.count -= 1,
            _ => return EventResult::Unhandled,
        }
        EventResult::Handled
    }

    async fn handle_info(&mut self, _topic: &str, _message: &[u8], _socket: &mut Socket) {
        // Called when a subscribed topic delivers a message. The topic names where
        // it arrived, so a view subscribed to several can dispatch.
        // Update state; the next render will reflect it.
    }

    fn render(&self) -> String {
        format!(
            "<button rush-click=\"dec\">−</button><span> {} </span><button rush-click=\"inc\">+</button>",
            self.count,
        )
    }
}
```

Only `render` is required. Every callback has a default.

`render(&self) -> String` returns the HTML of the view. The server pushes the HTML of a live view to every subscribed client. Any interpolated **user-controlled** value must therefore be escaped. Otherwise it is XSS that is multiplexed across all clients. The safe default is to **render a template file**. It is auto-escaped like every onrush page. Use the provided `render_template`:

```rust
# use onrush::prelude::*;
# struct Counter { count: i64 }
# #[async_trait]
# impl LiveView for Counter {
fn render(&self) -> String {
    // templates/counter.html: <div class="card">… {{ count }} …</div>
    self.render_template("counter.html", context! { count => self.count })
}
# }
```

`render_template` never panics the socket loop. It logs a render failure on the server. The browser gets a small `rush-live-error` fragment (the actual message in development, a generic one in production). A *broken* template is a boot failure anyway, through `templating::check()`. `context!` is in the prelude. When you build the string with `format!` instead, pass every user-controlled value through `escape_html`. A plain integer like `count` needs none.

Return `EventResult::Unhandled` from the fall-through arm. This makes typos **loud**. An event with no matching handler (for example a mismatch between `rush-click="incr"` and your `"inc"` arm) is logged on the server. In development, the server also pushes an error frame to the browser: `console.error` and a visible badge on the element.

### `LiveView` method summary

| Method | When called | Signature |
|---|---|---|
| `mount` | The socket joins (and once server-side for `conn.live`) | `async fn mount(&mut self, params: &Value, socket: &mut Socket)` |
| `handle_event` | `rush-click`/`rush-input`/`rush-submit` fires | `async fn handle_event(&mut self, event: &str, payload: &Value, socket: &mut Socket) -> EventResult` |
| `handle_info` | A subscribed topic delivers a message | `async fn handle_info(&mut self, topic: &str, message: &[u8], socket: &mut Socket)` |
| `render` | After mount and each callback | `fn render(&self) -> String` *(required)* |

The server catches a panic in any callback. It logs the panic and reports it to the browser in dev. The connection keeps serving. A panic during `mount` is different. The server reports it as a retryable per-view error, and the client joins that view again with backoff, because the failure can be transient. The server also skips the push when the new render of a view is byte-identical to its last render.

## Wiring a live view into the app

```rust
# use onrush::prelude::*;
# #[derive(Default)]
# struct Counter;
# #[async_trait]
# impl LiveView for Counter { fn render(&self) -> String { String::new() } }
# fn demo(state: AppState, repo: Repo) {
// 1. Register (Default-constructible views; see register_with below for others).
//    Share the registry: the socket routes and `conn.live` read the same one.
let live = std::sync::Arc::new(LiveRegistry::new().register::<Counter>("counter"));
let app = Onrush::new(Config::for_test(), repo).manage(live.clone());

// 2. Mount the WebSocket endpoint (GET /live/websocket)
let router = PolicyRouter::browser(
    Router::new().merge(onrush::live::server::routes(live)),
    state.clone(),
);

// 3. Render the live view in a page. `conn.live` returns a `SafeHtml` with the first paint
//    inside. Pass it into your template's context and print it with plain `{{ counter }}`.
async fn home(conn: Conn) -> Result<Response> {
    let counter = conn.live("counter", &Value::Null).await?;
    Ok(conn.render("home.html", context! { counter => counter }))
}
# }
```

`conn.live("counter", &params)` builds the named view from the managed `Arc<LiveRegistry>`. It runs the async `mount` on the server, with the repo of the app, and returns `<div data-rush-live="counter" data-rush-csrf="…">` with the first render inside. So the page shows real content before the socket connects, and without JavaScript. It adds `data-rush-params` when you give params. The client script in the default layout finds the element and joins it over the shared socket of the page. It opens the socket if this is the first live element. The embedded CSRF token lets the join authenticate against the session. The server-side `mount` sees the actor that the socket will see: a session that the installed `SessionAuthVerifier` rejects mounts as anonymous. A mistyped view name is a 404, and a registry that is not managed is a 500 that names the fix. If a view needs constructor arguments or shared handles, use `LiveRegistry::register_with(name, factory)` with a closure.

### Per-instance mount params

The second argument to `conn.live` (and the third to `live_container`) sets the parameters of the instance, for example "reactions for post 42" or "chat room X":

```rust
# use onrush::prelude::*;
# struct PostRef { id: i64 }
# fn demo(session: Session, post: PostRef) {
let reactions = live_container(&session, "reactions", &onrush::serde_json::json!({ "post_id": post.id }));
// …then print `reactions` in your template with plain `{{ reactions }}`.
# }
```

(The prelude re-exports the `Value` type and the `json!` macro. You need no `serde_json` dependency to build params.) The params arrive in `LiveView::mount` as `&Value`. They are **tamper-proof**. When the server renders the live container, it signs the params. The signature is an HMAC over the view, the params, and the CSRF token of the session, in `data-rush-params-sig`. The server refuses a join that presents params without a valid signature. It also accepts a grant that is stored in the session, which it uses when no signing secret is available. The client cannot edit `{"post_id": 42}` into `{"post_id": 7}`.

### Server-rendered first paint

Use `conn.live` for a page that people open or crawl. It runs the view's own `mount` and `render` on the server. The first paint is the same code path as the live render, so the two cannot drift. When the socket joins, the server runs `mount` again and morphs the result over the first paint.

`live_container(&session, "counter", &params)` is the variant with no first paint. It returns an empty container that fills in when the socket connects. A client with no JavaScript, and `curl`, see nothing in it. Use it for a widget where a blank flash does not matter, or when you have no `Conn`. Two more forms exist:

```rust
# use onrush::prelude::*;
# async fn demo(registry: LiveRegistry, session: Session, state: AppState, id: i64) -> Result<()> {
// With no `Conn`: the same render, with the registry, session and repo passed by hand.
let widget = live_render_with_repo(&registry, &session, state.repo(), "reactions",
    &onrush::serde_json::json!({ "post_id": id })).await?;

// Hand-written initial markup (already escaped, so a `SafeHtml`):
let widget = live_container_with(&session, "counter", &Value::Null,
    SafeHtml::from_trusted("<span>0</span>"));
# Ok(())
# }
```

A mistyped view name returns an error at render time, where you are looking. It does not return a silently blank widget. (`live_render` takes no repo: a view that reads the database needs `live_render_with_repo` or `conn.live`.)

### The locale of a live view

A live view speaks the language of the request that mounted it. `conn.live` puts the language tag of the request in `data-rush-locale`. The signature (or the session grant) covers the tag together with the params, so the client cannot change it. The join frame echoes it. The server then resolves the locale again with the resolver of the app (`Onrush::error_pages(..locale(..))`), so the page and the socket use the same catalogue.

- `socket.locale()` is the `ErrorLocale` of the view. `socket.locale().tag()` is the tag (`"pl"`). `socket.locale().message("clinic-greeting", &[("name", "Ola")])` reads a message of the app catalogue by its full Fluent id. It gives `None` when the catalogue has no such message.
- `socket.locale()` is the same value on the first paint (`conn.live`) and after the join, when the resolver reads `?locale=` (see the next item).
- The socket asks the resolver for a request to `/?locale=<tag>`, with no cookie and no `Accept-Language`. The resolver of `onrush::i18n` reads that parameter first. A resolver of your own must also read the `locale` query parameter. If it does not, the view gets the default of the resolver after the join.
- An app that runs two versions side by side (a rolling deploy) can send a page from a 0.39 server and a socket to a 0.38 server. The 0.38 server does not know the tag, so it refuses the join of a view with params (`4403`). In production the client then reloads the page once. The reload goes to a server again, so the view joins when that server runs 0.39.
- `render_template` adds `locale` to the template context, as the tag of the viewer. So `{{ t("greeting") }}` follows the viewer with no code in the view. This applies in `render` and in `mount`, `handle_event` and `handle_info` (a stream item that a callback renders). A `locale` that you put in the context yourself wins. It also adds `rush_time_zone`, the app zone (`RUSH_TIME_ZONE`), so `{{ ts | local_time }}` and `{{ ts | local_date }}` print the same local time as a page does. A `rush_time_zone` that you put in the context wins.
- A container that has no locale (`live_container`, `live_render`, or an app with no resolver) gives English.

```rust,ignore
// `ignore`: the app needs a catalogue.
async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
    self.title = socket
        .locale()
        .message("shop-title", &[])
        .unwrap_or_else(|| "Shop".to_string());
}
```

Do not pass `conn.locale().tag()` through the params. That workaround is no longer needed.

## In-template event attributes

| Attribute | Action |
|---|---|
| `rush-click="event_name"` | Fires `handle_event` on click |
| `rush-input="event_name"` | Fires `handle_event` on input change |
| `rush-submit="event_name"` | Fires `handle_event` on form submit |
| `rush-keydown="…"` / `rush-keyup="…"` | Fires on a key press in/on the element; payload carries `key` |
| `rush-key="Escape"` | Filters `rush-keydown`/`rush-keyup` to one [`KeyboardEvent.key`] |
| `rush-focus="…"` / `rush-blur="…"` | Fires when the element gains/loses focus |
| `rush-value-*="…"` | Attaches data to the event payload |
| `rush-debounce="300"` | Waits for `rush-input`/`rush-keydown`/etc. to go quiet for the given ms, then fires once — batches keystrokes into one event |
| `rush-throttle="300"` | Fires immediately, then drops further triggers on the element until the window elapses — rate-limits double-clicks or a held key |

[`KeyboardEvent.key`]: https://developer.mozilla.org/en-US/docs/Web/API/UI_Events/Keyboard_event_key_values

`rush-debounce` and `rush-throttle` apply to every triggering attribute (`rush-click`, `rush-input`, `rush-submit`, `rush-keydown`, `rush-keyup`, `rush-focus`, `rush-blur`), not only to input. At most one applies to an element. `rush-debounce` wins if both are present, because "wait for quiet" and "fire immediately" cannot combine. Gating is per attribute. An element can carry two independent triggers (`rush-keydown` + `rush-keyup`, or `rush-focus` + `rush-blur`). The client debounces or throttles each trigger on its own. A quick focus then blur still sends both events, not only the last one.

Prefer `rush-debounce` over `rush-throttle` for `rush-input`. Throttle fires on the leading edge, so the trailing keystrokes of a burst are never sent. The server can keep a stale value after typing stops.

Escape-to-close then needs one attribute and no client fork:

```html
<input rush-keydown="close" rush-key="Escape" rush-input="search" placeholder="Search…">
```

`rush-value-*` attributes on the triggering element become payload fields. This is how per-row buttons identify their row. Write them directly into the HTML that your `render` returns:

```rust
# use onrush::prelude::*;
# struct Item { id: i64 }
# fn demo(posts: Vec<Item>) -> String {
let mut html = String::new();
for post in &posts {
    // handle_event sees payload["id"] == post.id (as a string)
    html.push_str(&format!(
        "<button rush-click=\"delete\" rush-value-id=\"{}\">Delete</button>",
        post.id,
    ));
}
html.push_str("<input rush-input=\"search\" rush-debounce=\"300\" placeholder=\"Search…\">");
# html
# }
```

Inputs also send `payload["value"]`. A `rush-submit` form sends its fields.

### Loading state

When a triggering element fires, the client adds a `rush-<attr>-loading` class to it. The classes are `rush-click-loading`, `rush-submit-loading`, `rush-input-loading`, `rush-keydown-loading`, `rush-keyup-loading`, `rush-focus-loading`, and `rush-blur-loading`. The client clears every such class when a frame for the ref of that view comes back. A slow round trip gets visible feedback. A fast round trip never shows a stuck state. The built-in stylesheet dims the element (`opacity: .6`) by default. Style the class yourself for anything more. Some events produce no visible change, for example an idempotent click or a keypress that the server ignores. No frame comes back for these events. A fallback timer of 10 seconds clears the class in that case, so an element is never left dimmed forever.

```css
.rush-submit-loading { cursor: wait; }
```

## The client, and the one-socket-per-page design

A page opens **one** WebSocket, however many live views it shows (protocol v2, Phoenix-style multiplexing). Each `[data-rush-live]` element joins that shared socket with a client-generated instance **ref**. Every frame in both directions (`render`, `stream`, `event`, `error`, `redirect`, `leave`) carries the ref. The server routes by ref to the right per-view session. On the server, one connection task owns one `LiveSession` for each joined ref. The views stay fully isolated. Each has its own state, its own pub/sub subscriptions, and its own render skipping. They share only the transport. When an element leaves the DOM, the client sends a `leave` for its ref. The server drops only the session of that view (and its subscriptions).

Failures have the same scope. The server answers a refused join with a **fatal per-ref error frame**. A refused join is, for example, an invalid CSRF token, tampered params, or an unknown view name. The frame carries the same `44xx` code that the v1 protocol used as a close code. Only that ref dies. The client never joins it again, even after a reconnect. Every other view on the socket keeps working. The whole connection closes only in these cases:

- a protocol violation (an unparseable frame);
- a transport problem;
- a server shutdown (Close `1001`, "going away"). The bundled client reconnects with backoff and joins its live views again. If a view had already patched, the client reloads the page through the same backoff.

In development, the error frame carries the reason. In production, the browser sees only the bare code. The server logs the detail.

The inlined client has no build step and no dependency. It handles these tasks:

- **DOM morphing**: the client morphs server HTML into the existing DOM and does not replace it with `innerHTML`. The focused input, its value, and the cursor survive re-renders while you type.
- **Reconnection**: the client uses exponential backoff with jitter after any drop (deploy, network blip, proxy timeout). The new socket joins **every** live element on the page again (fresh server state, morphed over the current DOM). Each mount element gets a `rush-live-disconnected` CSS class while the socket is down. You can style this degraded state. Permanent per-view rejections (bad CSRF, unknown view) are fatal error frames, and the client never retries them. After a transient mount failure (the view panicked while it loaded), the client joins only that view again, with its own backoff. Usually only the live value of the *focused* form control survives a render. Everything else syncs to the server, because server state is authoritative. The first render after a reconnect is different. The fresh server mount has no memory of anything typed before the drop. The client therefore preserves the current value of **every** form control, not only the focused one. A network blip does not wipe a half-filled form.
- **Keepalive**: one application-level ping/pong loop for each socket defeats idle proxy timeouts.
- **Late mounts**: a `MutationObserver` joins any `[data-rush-live]` element that is added after page load, over the shared socket. It opens the socket if the page had none. Live widgets inside htmx-swapped fragments therefore work. Removed elements send a `leave`. The socket closes itself when the last live view is gone.
- **Redirects**: `socket.redirect("/done")` in a callback navigates the browser. Navigation is page-wide, so the connection closes behind it.
- **Dev visibility**: in development, the client logs join rejections, unhandled events, and handler panics to the browser console and marks the element with a badge (`data-rush-error`). In production, the server logs them only.
- **JS hooks**: `<div rush-hook="Chart">` pairs with a registered lifecycle object. Use hooks where you really need client-side JS (a chart, an editor, a map):

  ```html
  <script>
    window.onrushHooks = {
      Chart: {
        mounted(el)   { el._chart = renderChart(el, JSON.parse(el.dataset.points)); },
        updated(el)   { el._chart.setData(JSON.parse(el.dataset.points)); },
        destroyed(el) { el._chart.teardown(); },
      },
    };
  </script>
  ```

  `mounted` fires **once for each element**. The morph preserves matched nodes. A re-render therefore calls `updated` (after every server render) and does not tear your widget down. `destroyed` fires when the morph removes the element. Feed data to the hook through the `data-*` attributes that your `render` writes.

  Every lifecycle callback runs with `this` bound to the own context object of the hook. A hook can therefore do more than read `data-*` attributes. It can talk to the server, and the server can talk to it:

  ```html
  <script>
    window.onrushHooks = {
      Chart: {
        mounted(el) {
          el._chart = renderChart(el);
          // hook -> server: fire-and-forget, or await a reply via the callback.
          this.pushEvent("chart:ready", {width: el.clientWidth}, function(reply) {
            el._chart.setZoom(reply.default_zoom);
          });
          // server -> hook: Socket::push_event reaches every listener for this name.
          this.handleEvent("chart:data", function(payload) {
            el._chart.setData(payload.points);
          });
        },
      },
    };
  </script>
  ```

  On the server, `this.pushEvent` uses the same `handle_event` as a `rush-click`. Reply from it with `Socket::reply`:

  ```rust
  # use onrush::prelude::*;
  # struct Chart { saved_zoom: f64 }
  #
  # #[async_trait]
  # impl LiveView for Chart {
  async fn handle_event(&mut self, event: &str, payload: &Value, socket: &mut Socket) -> EventResult {
      match event {
          "chart:ready" => {
              socket.reply(json!({"default_zoom": self.saved_zoom}));
              EventResult::Handled
          }
          _ => EventResult::Unhandled,
      }
  }
  # fn render(&self) -> String { String::new() }
  # }
  ```

  A reply reaches only the `pushEvent` callback of a hook. A plain `rush-click` event that calls `reply` has no callback to answer, so the server drops the reply silently. `Socket::push_event` works in the other direction. It is not tied to the answer of a particular call. Call it from `mount`, `handle_event`, or `handle_info` (a new pub/sub message, for example). It notifies every `handleEvent("chart:data", ...)` listener on the page, whenever the server has something to say.

### `mount` and the disconnected render

With the SSR path (`conn.live` or `live_render`), the `mount` of a view runs **twice**. It runs once on the server for the HTTP response. It runs again when the socket joins. `Socket::connected()` tells the two runs apart. Keep the disconnected pass cheap and gate live-only work:

```rust
# use onrush::prelude::*;
# struct Room {  }
# impl Room { async fn load_initial_state(&mut self) {} }
# #[async_trait]
# impl LiveView for Room {
async fn mount(&mut self, params: &Value, socket: &mut Socket) {
    self.load_initial_state().await;      // both passes want real content
    if socket.connected() {
        socket.subscribe("room:42");       // only a live socket receives
    }
}
# fn render(&self) -> String { String::new() }
# }
```

(On the `live_container` path, `mount` runs once, connected.)

## File uploads

A form with a file input does not force a full-page fallback. Declare a named **upload slot** in `mount`. Set the limits, the accepted types, and the number of files:

```rust
# use onrush::prelude::*;
# struct Upl {  }
#
# #[async_trait]
# impl LiveView for Upl {
async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
    socket.allow_upload("avatar", UploadConfig {
        max_entries: 1,
        max_size: 5 * 1024 * 1024,
        accept: vec!["image/*".to_string()],
    });
}
# fn render(&self) -> String { String::new() }
# }
```

Render the matching markup. Use `rush-upload="name"` on a file input, or `rush-drop-target="name"` on a container for drag-and-drop. Both feed the same upload path. Use either one or both:

```html
<input type="file" rush-upload="avatar">
<div rush-drop-target="avatar">Drop an image here</div>
```

This is the whole client-side story. You do not interpolate a per-request token into your `render()`. (`render()` has no `Socket` access to read one from anyway.) The server sends a dedicated frame right after `mount` returns, when `allow_upload` needs a ticket. The client learns the config of each slot and a signed ticket from that frame.

### What actually happens on upload

File bytes never travel on the live WebSocket. That channel carries only small JSON control frames, as before. When the user selects or drops a file:

1. The browser pre-checks it against `accept` and `max_size` of the slot. This is for UX only: it skips a doomed request early.
2. The browser sends it with `fetch` to the built-in `POST /live/uploads` route. The request carries the signed slot ticket. This plain multipart route reuses the existing streaming `FormData`/`Storage` machinery of `onrush-web` without change. [The uploads chapter](uploads.md) describes the same machinery for a regular (non-live) route. Here a live view reaches it and not a controller. The route derives the *exact* config that the server granted from the ticket. It does not use anything that the client asserts. It stores the file through the [`SharedStorage`](uploads.md) of your app. You must `.manage` it at boot, as for any other upload route.
3. The JSON response of the route carries a second signed **completion ticket**. The client relays it back over the live socket. The socket verifies it before it records anything. A client cannot claim that a key that it never stored belongs to its own slot.
4. The `handle_event("rush:upload_complete", payload, socket)` of your view fires. This is a reserved event name that the framework synthesizes. If you do not implement it, you get no "unhandled event" warning. At this point, the socket has already recorded the entry. Your view can now react. Most often, it copies `socket.uploaded_entries("avatar")` into its own state, so that `render()` can show it. (Again, `render` has no `Socket`, so anything that it needs must live on `self`.)

```rust
# use onrush::prelude::*;
# struct Upl { avatar_entries: Vec<UploadEntry> }
#
# #[async_trait]
# impl LiveView for Upl {
async fn handle_event(&mut self, event: &str, _payload: &Value, socket: &mut Socket) -> EventResult {
    if event == "rush:upload_complete" {
        self.avatar_entries = socket.uploaded_entries("avatar").to_vec();
        EventResult::Handled
    } else {
        EventResult::Unhandled
    }
}
# fn render(&self) -> String { String::new() }
# }
```

### When an upload fails

A file can fail in these ways: it is too big, it has the wrong type, it is past `max_entries`, the route refuses it (`413`/`415`/`429`/`5xx`), or a network error loses it. A failed upload no longer fails silently. The client reports it in three ways:

- The `handle_event("rush:upload_error", payload, socket)` of your view fires. It is reserved like `rush:upload_complete`: you get no "unhandled event" warning if you do not implement it. The payload is `{"name", "filename", "reason", "status"}`. `reason` is `"too_large"`, `"not_accepted"`, `"too_many"`, `"network"`, `"server"` or `"disconnected"`. The last value means that the file is stored, but the socket was down when the completion was due. Only the DOM event and the class report this case, because the server cannot tell the view over a dead socket. `status` is the HTTP status when there was one. The client asserts this payload, so use it to render a message. Never use it as proof of anything.
- The input or drop target gets a `rush-upload-error` class and a bubbling, cancelable `rush:upload-error` DOM `CustomEvent`. The `detail` of the event is the same object. The class stays across re-renders while the element still feeds the same upload slot. It clears when the next upload to the same slot starts, from any input or drop target that feeds it.
- A `<span class="rush-upload-message" role="alert">` with a default message appears right after the input, unless a listener calls `preventDefault()` on that DOM event. The span has the class `rush-client-only`, so re-renders leave it and your own markup alone. It is removed when the next upload starts, or when a render removes its input or points it at another slot. Inside a `rush-stream` container, no default message is inserted, because stream ops own the stream items. The class and the DOM event still fire, so render your own message there. You can style the message, or you can take over and render your own.

```rust
# use onrush::prelude::*;
# struct Upl { upload_error: Option<String> }
#
# #[async_trait]
# impl LiveView for Upl {
async fn handle_event(&mut self, event: &str, payload: &Value, _socket: &mut Socket) -> EventResult {
    if event == "rush:upload_error" {
        self.upload_error = payload["reason"].as_str().map(str::to_owned);
        EventResult::Handled
    } else {
        EventResult::Unhandled
    }
}
# fn render(&self) -> String { String::new() }
# }
```

The `accept` list of the slot is matched in two ways. First, it is matched against the `Content-Type` and filename that the client asserts. This is the pre-check of step 1, and the server runs it again in step 2. Second, it is matched against the bytes, which the client cannot fake. The server refuses content that sniffs as markup (HTML, XHTML, SVG, XML), unless the list names such a type (`".svg"`, `"text/html"`, `"text/*"`). An empty list names nothing, so it does not take markup either. The extension of the stored `key` comes from the sniffed format, or else from the `accept` list. It never comes from the filename of the client. So an `image/*` slot cannot be talked into storing `evil.html`, whatever the request claims. The bytes are *not* required to match the list positively. An `image/*` slot still accepts a HEIC or AVIF photo (or any other format that the sniffer does not know). A `.pdf` slot still stores any non-markup bytes that arrive.

`Socket::uploaded_entries(name)` returns `&[UploadEntry]`. Each entry has `entry_ref`, `filename`, `content_type`, `size`, and `key`. Pass `key` to your `Storage` to load or delete the file, or to build a URL. Call `socket.clear_uploads(name)` when you have *consumed* the entries (attached them to a saved record, or moved them to permanent storage). This is the "consume" half of the upload lifecycle. There is no separate API. You read the list, and you clear it when you finish with it.

### Scope, this version

- **No live progress percentage.** `rush-uploading` is an in-flight/not CSS class (style a spinner or a disabled state). It is not a byte-level progress bar. If you need one, add it yourself with `XMLHttpRequest.upload.onprogress`. The fetch-based upload here does not expose it.
- **No request timeout on the upload route.** `POST /live/uploads` is exempt from the request timeout of the app (30 s by default), like the MCP endpoint. A slow link can therefore finish a large file. The 100 MiB ceiling bounds it. Your own plain upload routes need `timeout::Exempt` or their own group timeout (see [Uploads](uploads.md#uploads-and-the-request-timeout)).
- **No chunked/resumable uploads.** There is one request for each file. A hardcoded server-side ceiling (100 MiB) caps it, independent of the own `max_size` of any slot. A view that needs a larger file needs its own plain (non-live) upload route.
- **No cancel-mid-upload.** After `fetch` has started, the file finishes uploading (or fails) before anything happens on the client.
- **`max_entries` is enforced for each ticket, in each process.** The upload route cannot see how many entries a slot has *recorded*. It does not share memory with the live connection. It counts what it has stored for each slot ticket instead. It refuses with `429` when a ticket has stored the `max_entries` files that it granted. This happens before the surplus reaches your storage. It does not wait until the completion is relayed. When you consume the entries with `clear_uploads`, the server retires the spent ticket and announces a new one. The next round starts with a fresh allowance. There are two caveats:
  - The tally is per process. Behind a load balancer, a ticket is worth `max_entries` files *for each replica*.
  - The tally bounds one ticket, not one visitor. A visitor who mounts the view repeatedly gets a new ticket each time. Treat the files of a slot as untrusted, unattached uploads until your view has consumed them.

## Pub/Sub (`onrush-pubsub`)

`PubSub` is an in-process topic broadcast hub with bytes payloads:

```rust
# async fn demo() {
use onrush::pubsub::PubSub;

let pubsub = PubSub::new();

// Subscribe
let mut rx = pubsub.subscribe("chat:room1");

// Publish
pubsub.broadcast("chat:room1", b"hello".to_vec());

// Receive (in an async task)
while let Ok(msg) = rx.recv().await {
    // process msg: Vec<u8>
}
# }
```

Live views do not use `PubSub` directly. They use the `Socket`:

- `socket.subscribe("topic")` delivers the messages of the topic to `handle_info` (tagged with the topic). A second subscription to the same topic does nothing. Each joined view has a cap of 64 live topics. Every view on a multiplexed connection has its own budget. The connection itself is capped at 64 joined views.
- `socket.unsubscribe("topic")` stops the delivery and frees cap budget. This is how a chat view *leaves* a room.
- `socket.broadcast("topic", bytes)` publishes. It returns how many subscribers received the message.
- `socket.actor()` / `socket.session()` tell *who* is on the connection. The server resolves them from the session cookie that it verified at upgrade. They carry the same identity that a controller action would resolve. This includes [session revocation](./authentication.md#session-revocation-log-out-everywhere). If an installed verifier rejects a cookie, the cookie reaches the socket with its identity stripped. If the server revokes a session *while* the connection is open, the connection closes. The browser then reloads, and your app handles the visitor as an anonymous visitor. A live view therefore never sees an identity that has outlived its session. A user actor also holds its [roles](./authorization-actors.md#roles-manager-cashier-and-so-on). The connection reads them again at most every five seconds.
- `socket.redirect("/path")` asks the browser to navigate.

### Typed application events

Use local events to connect independent parts of the app. A subscriber
receives only values of its Rust type from the same hub. A browser topic
or a cluster peer cannot publish one. Publish after a successful commit.

```rust
use onrush::{Notifier, prelude::*};

#[derive(Clone)]
struct ProbeFailed { id: i64 }

fn subscribe(app: Onrush) -> Onrush {
    app.subscribe(Notifier::new(|event: ProbeFailed| async move {
        // Replace this with a callback that deduplicates by ID.
        println!("Failed probe {}", event.id);
        Ok(())
    }))
}

# fn emit(conn: Conn) {
conn.pubsub().emit(ProbeFailed { id: 7 });
# }
```

`serve` starts subscribers in registration order. Each processes one event
at a time. Use `start_services()` in a server test. `final_router` alone
never starts workers. To inspect messages directly in a test, call
`let mut rx = app.pubsub().listen::<ProbeFailed>()` before emitting and
read `rx.recv().await`. A lagging receiver gets `RecvError::Lagged(n)`.

`Notifier::send` and [alert callbacks](introspection-observability.md#notify-people-and-agents)
make up to three attempts with a five-second timeout each. Retries wait
one then two seconds. With `alert-webhook`, use
`Notifier::<Event>::webhook(url, token)?` for a serializable event.
Subscribers finish the current delivery during graceful shutdown. Pending
events can be lost on overflow, shutdown or restart. Put work that must
survive a restart in a [job](jobs.md) and let the queue own its retries.
Send identifiers and recheck permissions before loading sensitive data.

### Reactive cache invalidation with Pub/Sub

```rust
# use onrush::prelude::*;
# fn demo(pubsub: PubSub) {
let cache = StaticCache::in_memory();
cache.watch_purges(&pubsub, "cache:purge");
// Now broadcast path prefixes or "*" to invalidate entries:
pubsub.broadcast("cache:purge", b"/posts*".to_vec()); // purge all /posts/* cache entries
pubsub.broadcast("cache:purge", b"*".to_vec());       // purge all entries
# }
# #[tokio::main(flavor = "current_thread")]
# async fn main() {
#     demo(PubSub::new());
# }
```

## Zone and clock in a live view

`socket.time_zone()` is the zone of the app (`RUSH_TIME_ZONE`). `socket.today()` is the local day that holds now, `socket.clock()` is the clock of the app, which a test can set, and `socket.now()` is its time in Unix seconds. The four calls have the same types on every edge (see [The time of the app on every edge](deployment-configuration.md#the-time-of-the-app-on-every-edge)). A socket that has no repo gives `UTC` and the system clock.

## Live data: views that follow the database

A live view can stay current with the rows it shows without anyone broadcasting by hand. Every committed write through the
`Repo` (`create`, `update`, `destroy`, `purge`, `restore`, typed actions, the bulk writes, attachments, through `ActorRepo`
and `TxRepo` alike) produces a **change notice** after its transaction commits. The view subscribes to a resource, hears
the notice, and **re-reads through its actor's scope**:

```rust
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[rush(actor)] author_id: Uuid,
# }
use onrush::prelude::*;

#[derive(Default)]
struct PostList { titles: Vec<String> }

impl PostList {
    async fn reload(&mut self, socket: &Socket) {
        if let Some(repo) = socket.actor_repo() {
            // Scoped to the connection's actor: a post it may not read is not in the result.
            let posts = repo.query::<Post>().expect("actor-aware").all().await.unwrap_or_default();
            self.titles = posts.into_iter().map(|p| p.title).collect();
        }
    }
}

#[async_trait]
impl LiveView for PostList {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        self.reload(socket).await;            // the first paint, and the socket join
        if socket.connected() {
            socket.subscribe_changes::<Post>();
        }
    }
    async fn handle_info(&mut self, topic: &str, message: &[u8], socket: &mut Socket) {
        if Changed::<Post>::from_info(topic, message).is_some() {
            self.reload(socket).await;
        }
    }
    fn render(&self) -> String { /* ... render self.titles ... */ String::new() }
}
```

**Render the re-read, never the notice.** A notice is a hint. It holds these items:

- the table;
- the kind (`Created`, `Updated`, `Destroyed`, `Restored`, `Purged`, or a coarse `Bulk`);
- the ids;
- the names of the changed columns (never a `#[rush(private)]` one);
- the `#[rush(parent)]` key, when the row has one;
- the name of the typed action.

It carries **no row data and no actor**, so there is nothing in it to leak. Take a view that cannot read a changed row. It re-reads and finds nothing new. It renders identical HTML, and the client gets no frame. If you render a field out of the notice, you defeat this protection. Do not do it.

- `socket.subscribe_changes::<R>()` follows every write to `R`; `socket.subscribe_record_changes::<R>(id)` follows one
  record and, because a coarse bulk notice names no ids, `R`'s bulk notices too (`Changed::may_affect(id)` says whether to
  re-read). The second costs **two** of the view's 64 subscriptions. Both return `false` on the server-side first-paint
  render (`socket.connected()` is false), so they need no extra gate.
- `socket.subscribe_child_changes::<Comment>(post_id)` follows the rows of a `#[rush(parent)]` resource under one parent.
  - It uses the topic `rush:changed:{table}:in:{parent_id}` and the bulk topic: two subscriptions.
  - A resource without `#[rush(parent)]` does not compile.
  - Each notice of a parent-scoped row names its parent. This includes destroy, restore, purge and the precise notices of bulk writes.
  - Some notices cannot name the parent: a manual notice (`notify_changed_now`, `notify_changed`), `delete_unless_last`, and the key-filtered write of the attachment helpers. For a parent-scoped resource, each of these also publishes a coarse `Bulk` notice with no parent. Every parent view hears it on the bulk topic and reads again.
  - A destroy, purge or restore reads the foreign key first. This costs one extra primary-key `SELECT`.
  - The helper does not check that the actor can read the parent. Re-read through `socket.actor_repo()`, then `.under::<Post>(post_id)`. A hidden parent gives `404`.
  - A parent subscription also hears the bulk topic. Use `Changed::may_affect_parent(id)` to ignore the coarse bulk notice of another parent.
  - A coarse bulk notice goes to the bulk topic only, also when it names a parent. A parent view hears it once.
  - A row that moves to another parent (a trusted `put` of the foreign key) notifies both parents. The update reads the old key first, with one extra primary-key `SELECT`. A bulk move publishes the coarse `Bulk` notice without a parent, which every parent view hears.
- Bulk writes name their rows. `update_all`, `destroy_all` and `purge_all` collect the affected ids with `RETURNING`.
  - SQLite 3.35 and later, and PostgreSQL, support `RETURNING`.
  - The notice is an ordinary `Updated`, `Destroyed` or `Purged` notice with the ids. A parent-scoped resource gets one notice for each parent.
  - A notice names at most 1000 ids. A write over more rows, or on a composite key, publishes the coarse `Bulk(op)` notice with the true row count.
  - A record view treats a coarse bulk notice as "maybe me".
  - Before the write, a bounded probe (`SELECT 1 … LIMIT 1001`, same filters) counts the rows. The write uses `RETURNING` only when the probe finds at most 1000 rows. A purge of millions of rows therefore does not hold millions of ids in memory.
  - Rows that another writer adds between the probe and the write can push the count past 1000. The notice is then coarse.
  - Use `query.coarse_notice().purge_all()` to skip the probe and `RETURNING` for one write.
- `socket.actor_repo()` is the repo of the connection's actor. Re-read through it.
  - `socket.repo()` is the **unscoped, trusted** repo of the app. It sees every row, for every viewer.
  - If you render what `socket.repo()` returns, a viewer can see rows that they may not read. Use it only for work that ignores the viewer.
  - On the first-paint render, both repos exist when you render with `live_render_with_repo(&registry, &session, &repo, "posts", &params)`.
  - `actor_repo()` scopes the **rows**, not the **columns**. A model that you render in your own template still has every column, also one with `#[rush(read_if = ..)]`. Project the row for the viewer first: `onrush::orm::project_for(&row, &actor)` (`project_all_for(&rows, &actor)` for a list), then pass the value to the template. The derived `live;` pages do this for you (see [Field read rules](authorization-actors.md#field-read-rules)).
- These writes publish **nothing**: a write with no changes, a transaction that rolls back, a bulk write that matched
  no row, and a delete of a row that was not there.
  - A transaction publishes after its **outermost** commit.
  - A savepoint that rolls back drops its own notices. A savepoint that is released hands them to its parent.
  - A transaction that writes more than 256 rows of one resource collapses them into one coarse bulk notice. The
    notice has no ids. It has the row count and the union of the changed columns. It has the action name when every
    collapsed write came from that one action.
- Delivery is **at most once and unordered across topics**.
  - A subscriber that falls behind loses messages. A bounded queue sheds the oldest. The full inbound queue of a busy
    view sheds the newest.
  - In both cases, the live socket hands the view one synthetic **resync** notice in their place
    (`Changed::is_resync()`). A view that always re-reads therefore converges.
  - A process can crash between the commit and the publish. A view can be disconnected at the time. Neither hears the
    notice. Treat a notice as a prompt to re-read. Treat the page load as the source of truth. Never treat a notice as a
    log to replay.
- **A cascade delete notifies the children.** A destroy of a parent that declares `has_many` (or `has_one`) children removes the children too. Each child table gets the notices that a bulk delete of those rows gets.
  A bulk `destroy_all`, `purge_all` or `delete_unless_last` cascades too (see [Relationships](relationships.md)). It sends the same child notices.
  A soft `destroy_all` does not cascade, so it sends none.
  - A table with at most 1000 rows gets precise notices with the ids. A `#[rush(parent)]` child gets one notice for each parent key.
  - A table with more rows gets one coarse `Bulk` notice. Its count is at least 1001.
  - The levels below get notices too. A grandchild has its own read, so a coarse child level does not make it coarse.
  - The notices go into the outbox of the parent's own notice. A rollback sends none of them. A savepoint that rolls back drops its own.
  - The engine runs a plain `DELETE` for the children. A child with `soft_delete` is therefore removed for good, and its notice is `Purged`.
  - A child with a nullable foreign key is detached, not deleted. It gets an `Updated` notice that names the key column. Its own children stay.
  - A soft delete of the parent is an update of one column. It does not cascade, so it sends no child notice. A `purge` of the parent cascades.
  - The ORM cannot read the children after the delete. It reads them before it, with one bounded `SELECT … LIMIT 1001` for each reached table, on the same executor. A row that another writer adds between that read and the delete gets no notice.
  - A tree (a model with a nullable relation to itself) is detached one level: the direct children of the destroyed row get an `Updated` notice.
  - A required `has_one` (`HasOne<T>`) makes the engine delete the parent with the child. The parent and its children get notices too.
  - A notice never names a `#[rush(private)]` key column. For a single destroy, the notice path stops at 8 levels (the engine
    still deletes the deeper rows). A bulk delete follows each path to its end, because it deletes what it reads.
- **Raw SQL and direct Toasty writes (`repo.db()`) do not notify**: they do not pass the ORM's write path. Call
  `repo.notify_changed_now::<R>(kind, ids)` after the write, or `tx.notify_changed::<R>(kind, ids)` inside a
  transaction (buffered, published on commit, dropped on rollback).
- The topics are `rush:changed:{table}`, `rush:changed:{table}:{id}`, `rush:changed:{table}:in:{parent_id}` and
  `rush:changed:{table}:bulk`. They use the **table name** of the resource. They honour a `#[table = "..."]` override.
- **The `rush:changed:` prefix is reserved.** The cluster topic `rush:changed!batch` is reserved too.
  - The socket refuses a raw `socket.subscribe` or `socket.broadcast` on these topics, and logs it.
  - The hub refuses `broadcast`, `broadcast_local` and `forward` on `rush:changed!batch`. Only the change sink sends a batch, and only a peer's envelope reaches the relay.
  - Channels refuses a join or publish, even under `AllowAll` and with no topic policy.
  - Use the typed helpers.
- On a cluster (`onrush-cluster`, experimental), the node forwards a committed transaction as **one** envelope on `rush:changed!batch`.
  - The envelope carries every notice of the commit. A commit over 192 KiB splits into more envelopes.
  - Each receiving node expands the batch into the topics above and delivers to its own subscribers.
  - The origin node delivers locally. It does not receive its own envelope.
  - The node does not know remote subscriptions, so it forwards **every** committed write. It sends one envelope for each commit, not two or more for each row.
  - Change notices can fill only half of the bounded forward queue. The cluster drops and counts the rest, and a view resyncs on its next notice. Your own broadcasts and credential revocations keep the other half.
- **Rolling upgrade.** The batch is a new, versioned wire format: `{"v":1,"b":[notice, ...]}`. Each notice keeps its unchanged format.
  - A node ignores a batch version that it cannot read.
  - A node of 0.22 or older publishes no change notices. During a rollout, a write that such a node serves wakes no view on any node.
  - Upgrade all nodes of a cluster that serves live views in one rollout.
- Notices are on by default. `Repo::builder().change_notices(false)` is the kill switch for a process that must not pay
  the (small) buffering cost. There is no per-call opt-out. A quiet write that leaves a view stale is a silent
  bug. Tests read the notices with `onrush_test::ChangeLog`.

### Coalescing: one notice per resource for a busy view

A view that reads on every notice does one read for each write. For example, 500 viewers of a list and 50 writes each second cause 25,000 scoped reads each second. The connection loop prevents this with coalescing.

- A view is busy while its `handle_info` and its render run.
- Notices for the view queue during this time.
- After that, the loop merges the queued notices for each resource.
- The loop calls the view one time for each resource, and then renders one time.
- There is no timer. A view that keeps up gets each notice alone, with no added delay.
- The loop merges only the notices in the queue (256 messages at most).

The merge follows these rules:

- `ids`: the loop keeps the ids in first-seen order. The limit is 64 ids (`onrush::web::change_coalesce::MAX_COALESCED_IDS`). With more ids, the loop drops them and the kind becomes `Bulk(Mixed)`. A bulk notice (it has no ids) in the group also drops the ids, because the list would not be complete. The count is the sum.
- `kind`: if the kinds are different, the kind becomes `Bulk(Mixed)`. With 64 ids or fewer, the ids stay as hints. `Changed::may_affect(id)` still gives an answer.
- `fields`: the loop keeps the union.
- `action` and `parent`: the loop keeps the value only if all notices have the same value.
- The merged notice uses the topic of the first notice, at the position of the first notice.
- Messages that are not change notices pass through unchanged.

A resync notice always wins. A resync notice that the loop merges with other notices stays a resync notice. Coalescing never changes "something was lost" into a smaller hint. Each resource in the batch gives exactly one notice, so the signal is never lost. The limits are constants. You cannot change them.

### Derived pages that refresh themselves

Write `resources "/posts" => derived Post { live; };` to make the derived index page and show page follow the data. You write no view code. This feature is opt-in. It works with `actions …;`, with `with Pages`, and with a nested block on the same mount.

The mechanism has three parts:

1. The page wraps its body in a live region: `<div id="rush-live-region" data-rush-live-url="…">`. A small script opens an `EventSource`. The script has the CSP nonce of the request. The index page uses `GET {base}/live` (it keeps `?page=`). The show page uses `GET {base}/{id}/live`.
2. The stream carries no data. It sends `refresh` (get this page again) or, on a show page, `gone`.
   - The stream subscribes to the change notices of the resource.
   - After a notice, it waits 100 ms for the burst to end, and then it drains the queue.
   - It reads one time under the scope of the viewer. It uses the query of the page (`ActorRepo`, `under` for a nested parent, the actor that the framework checks for revocation).
   - It makes a digest of what the page shows.
   - It sends `refresh` only if the digest changed.
   - A write that the viewer cannot read sends no frame. A write that rolls back sends no frame.
3. The refresh is a plain `GET` of the page. The script replaces the content of the region. It keeps checked checkboxes. It waits while the viewer types in the region. The first paint and the refresh use the same code, the same template and the same scope.
   - After the swap, the script calls `htmx.process` on the region, because htmx 4 does not watch the DOM. `hx-*` markup in a custom template then works after a refresh.
   - Inline `<script>` elements inside the region do not run again after a swap. Put scripts outside the region.
   - A region that is not in the document now closes its stream and does nothing. This happens, for example, after htmx swaps the page body for a boosted link. A page that the browser restores from the back-forward cache opens its stream again.

The vendored htmx 4 has no SSE support and no WebSocket support. The bytes contain no `hx-sse`, no `hx-ws` and no `EventSource`. For this reason, the transport is the `EventSource` of the browser.

A live view on the WebSocket needs one registry entry for each resource. It also needs a second renderer of the page. The stream avoids both. The `routes!` line mounts it. A viewer who cannot read a record gets `404` before the stream opens. A `GET` needs no CSRF token. The stream adds no surface that the page does not have.

Note these points:

- Each open page holds one HTTP connection. A browser allows six connections for each origin on HTTP/1.1. Use HTTP/2 for many live tabs.
- The stream compares the digest of the page at each connect. A write between the render and the connect causes an immediate refresh. A dropped stream also causes a refresh.
- Delivery is at most once, as described above.
- A stream of a signed-in viewer checks the session again, as a live socket does. It checks at each `ConnectionRecheckInterval` (30 seconds by default), and immediately after a `rush:credential_revoked` notice. A revoked session ends the stream. The browser then connects again, with a normal check.
- The digest covers the records that the page shows. It does not cover `can.*` and `allowed`. A change of policy alone does not cause a refresh.
- A `Controller` mount refuses `live;` at compile time. A repeated `live;` is also an error.
- A nested derived child takes `live;` too. See "Nested children" below.

#### Nested children

A nested derived child opts in inside its own block:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[has_many] comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(parent)] #[index] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
#     #[rush(required)] body: String,
# }
# onrush::routes! {
resources "/posts" => derived Post {
    resources "/comments" => derived Comment { live; };
}
# }
```

The child adds two streams: `GET /posts/{post_id}/comments/live` and `GET /posts/{post_id}/comments/{id}/live`. The pages and the streams use the same code.

- **The parent is checked first.** The stream finds the parent with `conn.under::<Post>()`, as the child pages do. A hidden or missing parent gives `404` before the stream opens. If the viewer loses access to the parent later, the stream reads again at the next notice that it hears. The index stream then ends, and the show stream sends `gone`. The browser connects again and gets `404`. Until that notice, the stream stays open and sends nothing.
- **The stream listens to one parent.** The index stream subscribes to `rush:changed:{table}:in:{parent}` for its own `post_id`, and to the bulk topic of the child. It does not subscribe to the whole table.
  - A write to the comments of another post does not wake the stream. No re-read happens.
  - A coarse bulk notice that names another post reaches the stream through the bulk topic. The stream drops it with `Changed::may_affect_parent`. No re-read happens.
  - A coarse bulk notice that names no parent (for example, a bulk move to another parent) can concern any post. The stream reads one time.
  - The show stream listens to the record topic and the bulk topic, as for a top-level mount.
- **A moved row refreshes both parents.** A write that moves a comment to another post notifies the old parent and the new parent. The old index drops the row. The new index gets it. The show stream of the old parent sends `gone`.
- **The read is the page query.** The stream reads under the scope of the viewer, through `under` the parent. A private child of another user changes nothing for this viewer, so no frame goes out.
- **A destroyed parent ends the child streams.** The cascade sends a notice for each child, on the parent topic of the destroyed parent (see "Live data" above). The index stream reads again and finds no parent, so it ends. The browser connects again and gets `404`. The show stream sends `gone`. A soft delete of the parent sends no child notice, so its streams stay open until the next child notice.
- **Each mount opts in on its own.** `live;` on the parent does not make the child live. `live;` on the child does not make the parent live. Both can be live.

**The parent page does not refresh when its children change.** The derived show page of a parent prints a table of its children. The stream of the parent watches the parent record only. A change in a child does not change the digest of the record. A refresh would find the same digest and send nothing. For this reason, the parent stream does not listen to its children. A custom parent page that shows child data (a count, for example) has two options:

- Put the child index in the page, with its own live region.
- Use a live view with `socket.subscribe_child_changes::<Comment>(post_id)`.

A custom (ejected) template stays live if it prints two context values around its body:

```html
{% block content %}
{{ live_open }}   {# opens the region <div>; empty without `live;` #}
  …the page body…
{{ live_close }}  {# closes it and adds the script; empty without `live;` #}
{% endblock %}
```

Both values always exist. They are empty when the mount is not live, so one template serves both cases. The refresh replaces everything inside the region. Keep client state (an open dialog, a draft) outside the region. A template from before 0.23 has neither tag, so it is not live. `rush eject` writes both tags.

## Full example: per-post reactions, shared across viewers

This example follows the `Reactions` view of `examples/blog/src/lib.rs`. State lives in the process (keyed by post id). Every viewer of a post subscribes to the same topic. A reaction broadcasts the new count, so *every* open tab updates at once.

The registry below is shorter than the registry of the blog. `build_live_registry()` of the blog also sets a `topic_policy` and registers two more views (`my_posts` and `post_comments`):

```rust
# use onrush::prelude::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
# struct PostRef { id: Uuid }
type ReactionCounts = Arc<Mutex<HashMap<Uuid, u64>>>;

fn reactions_topic(post_id: Uuid) -> String {
    format!("post:{post_id}:reactions")
}

struct Reactions {
    counts: ReactionCounts,
    post_id: Uuid,
    hearts: u64,
}

#[async_trait]
impl LiveView for Reactions {
    async fn mount(&mut self, params: &Value, socket: &mut Socket) {
        // Which post is this widget for? From live_render's params — granted to
        // the session, so a client can't remount it for another post.
        self.post_id = params
            .get("post_id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse().ok())
            .unwrap_or_default();
        self.hearts = *self.counts.lock().unwrap().get(&self.post_id).unwrap_or(&0);
        socket.subscribe(&reactions_topic(self.post_id));
    }

    async fn handle_event(&mut self, event: &str, _payload: &Value, socket: &mut Socket) -> EventResult {
        match event {
            "react" => {
                let hearts = {
                    let mut counts = self.counts.lock().unwrap();
                    let count = counts.entry(self.post_id).or_insert(0);
                    *count += 1;
                    *count
                };
                self.hearts = hearts;
                socket.broadcast(&reactions_topic(self.post_id), hearts.to_string().into_bytes());
                EventResult::Handled
            }
            _ => EventResult::Unhandled,
        }
    }

    async fn handle_info(&mut self, _topic: &str, message: &[u8], _socket: &mut Socket) {
        // Another viewer reacted: the broadcast carries the new count.
        if let Ok(hearts) = String::from_utf8_lossy(message).parse() {
            self.hearts = hearts;
        }
    }

    fn render(&self) -> String {
        // The fragment lives in templates/reactions.html. It renders through the same
        // autoescaping engine as every page:
        //   <div class="card"><button rush-click="react">❤️ React</button>
        //   <strong> {{ hearts }} {{ noun }}</strong></div>
        let noun = if self.hearts == 1 { "reaction" } else { "reactions" };
        self.render_template("reactions.html", context! { hearts => self.hearts, noun => noun })
    }
}

# async fn demo(config: Config, repo: Repo, conn: Conn, post: PostRef) -> Result<()> {
// Registered with a factory closure (the view needs the shared counts handle).
// `server::routes` and `conn.live` both need the registry, so keep it in an Arc and
// `manage` it on the app. `conn.live` reads it back from the state.
let counts: ReactionCounts = Arc::new(Mutex::new(HashMap::new()));
let registry = Arc::new(LiveRegistry::new().register_with("reactions", move || {
    Box::new(Reactions { counts: counts.clone(), post_id: Uuid::nil(), hearts: 0 })
}));
let app = Onrush::new(config, repo).manage(registry.clone());
let router = PolicyRouter::browser(
    Router::new().merge(onrush::live::server::routes(registry)),
    app.state().clone(),
);

// In the post's show handler — server-rendered with the real count inside:
let reactions = conn.live("reactions", &onrush::serde_json::json!({ "post_id": post.id })).await?;
# Ok(())
# }
```

## Streams: O(1) list updates

By default, a live view update ships its **whole container** HTML. The server keeps the last render for each connected client to skip byte-identical pushes. Take a growing list, for example a chat log, an activity feed, or search results. For such a list, one changed item costs O(list) on the wire and in memory every time. **Streams** fix this. Mark a container `rush-stream` and push operations for single items. Do not re-render the list.

The children of a `rush-stream` container belong to stream ops, not to full renders. The morph of the client updates the attributes of the container and leaves its children alone. So `render()` emits only the shell (the view holds no list), and each new item is one small frame:

```rust
# use onrush::prelude::*;
#[derive(Default)]
struct Chat { seq: i64 }

#[async_trait]
impl LiveView for Chat {
    async fn mount(&mut self, _p: &Value, socket: &mut Socket) {
        if socket.connected() {
            socket.subscribe("room:lobby");
        }
    }

    // A message arrives over pub/sub → append one <li>, not the whole log.
    async fn handle_info(&mut self, _topic: &str, msg: &[u8], socket: &mut Socket) {
        self.seq += 1;
        let body = escape_html(std::str::from_utf8(msg).unwrap_or(""));
        socket.stream_append("log", &format!("m-{}", self.seq),
            format!("<li id=\"m-{}\">{}</li>", self.seq, body));
    }

    fn render(&self) -> String {
        // The shell only. Cap the DOM with rush-stream-limit; the client trims
        // the far end after each insert.
        r#"<ul id="log" rush-stream rush-stream-limit="200"></ul>"#.to_string()
    }
}
```

The stream API on `Socket`:

| Call | Effect |
|---|---|
| `stream_append(container, id, html)` | Add an item at the end (chat) |
| `stream_prepend(container, id, html)` | Add at the start (newest-first feeds) |
| `stream_insert(container, id, html, StreamAt)` | The general form |
| `stream_delete(container, id)` | Remove the item with that DOM id |
| `stream_reset(container)` | Clear the container (e.g. switching rooms) |

Each item has its own DOM `id` as its key. The item element must carry `id="{id}"`. When you insert an `id` that is already present, the client **updates it in place** and does not duplicate it. Appending again is therefore idempotent. Ops that you queue in one callback ride a single frame. The server sends it right after the render, which is usually skipped. Add `rush-stream-limit="N"` to bound the list. After each insert, the client drops items from the end opposite the insert.

**First paint & SSR.** `render()` owns the initial children of the container only on first appearance. After that, stream ops manage them. For a server-rendered first paint ([`live_render`](#server-rendered-first-paint)), emit the initial items inline in `render()`. They morph in once, and stream ops take over from there. For a list that you seed live, leave the shell empty and call `stream_append` for the initial page in `mount` (gated on `socket.connected()`). Stream ops that you queue during the disconnected SSR pass have nowhere to go, because there is no socket yet. The server drops them with a warning. This is why you need the `connected()` gate.

**Reconnect.** A dropped socket loses all server-side view state. On reconnect, the client joins again, and the server runs `mount` again for each view from scratch. The accumulated stream items would be stale. Their ids could also collide with the fresh ids of a re-mounted view. **The client therefore clears every `rush-stream` container before the first render of the reconnect.** A view that must survive a reconnect should reseed in `mount`. This is the Phoenix pattern:

```rust
# use onrush::prelude::*;
# struct Chat {  }
# struct Msg { id: String }
# impl Msg { fn render(&self) -> String { String::new() } }
# async fn recent_messages() -> Vec<Msg> { vec![] }
# #[async_trait]
# impl LiveView for Chat {
async fn mount(&mut self, _p: &Value, socket: &mut Socket) {
    if socket.connected() {
        socket.subscribe("room:lobby");
        // Reseed the recent window from your store so a reconnect restores it.
        for m in recent_messages().await {
            socket.stream_append("log", &m.id, m.render());
        }
    }
}
# fn render(&self) -> String { String::new() }
# }
```

A chat without a store, like the one above, keeps no backlog. After a reconnect, its log starts empty. The view never received the messages that were broadcast during the disconnect, because pub/sub does not replay. If you need the backlog to return, give the view a backing store and reseed as shown.

Escaping is still the job of the renderer. The server broadcasts the HTML that you pass to a stream op to every viewer. Run interpolated values through `escape_html`, exactly as in `render`.

## Live navigation (`push_patch`)

`socket.redirect` is a full page load. Every joined view on the connection
tears down. Some state changes *within* the same view, for example paging, sorting, or
filtering (especially together with [streams](#streams-o1-list-updates)).
For this state, `push_patch` and `replace_patch` update the address bar of the browser without closing
the socket:

```rust
# use onrush::prelude::*;
# struct Things { page: i64, items: Vec<Item> }
# struct Item { id: i64 }
# impl Things { async fn reload(&mut self) {} fn item_html(&self, _i: &Item) -> String { String::new() } }
# #[async_trait]
# impl LiveView for Things {
async fn handle_event(&mut self, event: &str, payload: &Value, socket: &mut Socket) -> EventResult {
    match event {
        "next_page" => {
            self.page += 1;
            self.reload().await;                       // your own state update
            socket.stream_reset("items");               // ...reflected via streams...
            for item in &self.items { socket.stream_append("items", &item.id.to_string(), self.item_html(item)); }
            socket.push_patch(format!("/things?page={}", self.page)); // ...and the URL
            EventResult::Handled
        }
        _ => EventResult::Unhandled,
    }
}
# fn render(&self) -> String { String::new() }
# }
```

`push_patch` adds a history entry (`history.pushState`). `replace_patch` does not
(`history.replaceState`). Use it for state that changes rapidly and
should not spam the back button, for example search-as-you-type.

**This is server-initiated only.** The view computes its own new state and
supplies the destination URL. No params ever arrive from the client, so
`push_patch` does not interact with the mount-params grant at all. There is no
`handle_params` callback. A client cannot (yet) *request* a patch by
a click on a link. That is a larger "live routes" feature for later.

**Every URL that you pass to `push_patch`/`replace_patch` must be independently
GET-able and must produce the same view.** The WebSocket can reconnect after a
patch (a network blip, a server restart). The client then cannot safely replay the
original join, because the state of the view has moved on. The original mount params
no longer describe what is on screen. Instead, the client forces a real page load at the
*current* (already-patched) address. This works only if that URL is a real
route that your app serves. Browser back and forward behave in the same way today.
There is no way yet to reconstruct patched state from history alone, so going back
always reloads. Forward progress through `push_patch`/`replace_patch` never
tears the connection down. Only navigation *away* from the place where the patches
of the socket have taken you does.

## Pub/Sub topic policies

By default, a live connection can subscribe to, or broadcast on, *any* topic string. That is fine for public topics. But `user:42` or `org:7:admin` carries data that only some connections should see or send. A `TopicPolicy`, installed on the registry, is consulted with the `Actor` of the connection before every subscribe and broadcast:

```rust
# use onrush::prelude::*;
# #[derive(Default)]
# struct Counter;
# #[async_trait]
# impl LiveView for Counter { fn render(&self) -> String { String::new() } }
use onrush::live::policy::{TopicAction, TopicPolicy};
use onrush::prelude::{Actor, AnyId};

/// Only let a connection touch `user:<id>` topics when it *is* that user. `AnyId` parses an
/// integer or a canonical uuid, so this one rule serves an app whose user ids are either kind.
struct OwnTopicsOnly;

impl TopicPolicy for OwnTopicsOnly {
    fn authorize(&self, actor: &Actor, topic: &str, _action: TopicAction) -> bool {
        match topic.strip_prefix("user:") {
            Some(id) => matches!(actor.user_any_id(), Some(uid) if id.parse::<AnyId>() == Ok(uid)),
            None => true, // non-user topics are public here
        }
    }
}

# fn demo() {
let live = LiveRegistry::new()
    .register::<Counter>("counter")
    .topic_policy(OwnTopicsOnly);
# }
# fn main() {
#     demo();
# }
```

Notes on the API:

- The `user:{id}` idiom compares in `AnyId` space: `id.parse::<AnyId>() == Ok(actor_id)`. A user id is its decimal text, or a uuid in canonical lowercase hyphenated form. The simple, braced, urn and uppercase uuid spellings parse to nothing, so one user has exactly one topic name. To read the id, use `user_any_id()`, or `user_id_as::<K>()` for one key kind. Release 0.24 removed the `i64`-only `actor.user_id()`.
- `authorize` is a plain **sync** function that returns `bool`: `true` allows and `false` denies. `TopicAction` distinguishes `Subscribe` (reading) from `Broadcast` (writing). A policy can therefore allow read-only access to a topic.
- Install it with `LiveRegistry::topic_policy(…)`. Its order relative to `.register` calls does not matter.
- Any matching closure is a policy too, so a quick rule needs no new type:

  ```rust
  # use onrush::prelude::*;
  # use onrush::live::policy::TopicAction;
  let live = LiveRegistry::new().topic_policy(
      |actor: &Actor, topic: &str, _: TopicAction| {
          topic.strip_prefix("user:").map_or(true, |id| {
              matches!(actor.user_any_id(), Some(uid) if id.parse::<AnyId>() == Ok(uid))
          })
      },
  );
  ```

- Policies are **allow-by-default**: with none installed, all topics are allowed. This is a deliberate choice, not an oversight. But it trusts *your view code*, not the client. The `mount` params are server grants with an integrity check (HMAC-verified against the session, so the server rejects a tampered join before your view sees it). Topics that you derive purely from `mount` are therefore safe with no policy installed. `handle_event` payloads are different. They are JSON that the client supplies. Your handler can derive a topic from one (a room switcher like `socket.subscribe(payload["room"])`). That topic *is* untrusted input that passes through your code. Validate it yourself. Or install a `TopicPolicy`, so that a denied `subscribe` fails closed and does not trust whatever the client sent.
- Perhaps you build a client-driven pub/sub surface: a browser sends its own topic string directly over the wire, with no server view code in between. Use [`onrush-channels`](channels.md) for it. Its `ChannelPolicy` is **deny-by-default**, because there the transport itself hands the topic straight from the client.
- The server resolves the actor from the *current* session of the connection on each check. A login or logout in the middle of a connection therefore takes effect.
- A denied `subscribe` installs nothing (the view never hears the topic). A denied `broadcast` is a no-op that returns `0`. Both log a warning on the server.

## Testing live views

`LiveSession` drives a view directly, with no WebSocket. Use it in these ways:

- `mount` with params and assert the markup.
- `handle_event`, and assert the `EventResult` and the re-render.
- Receive broadcasts with `try_next_info`.
- Check `take_redirect`.
- For a streaming view, `take_stream_ops` returns the `Vec<StreamOp>` that the callback queued. You can then assert on the ops without a browser (`StreamOp` and `StreamAt` are both in the prelude).

See [Testing](testing.md#testing-live-views-with-livesession).
