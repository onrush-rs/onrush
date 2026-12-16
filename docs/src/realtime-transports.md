# Choosing a real-time transport

onrush has four ways to hold a connection open and push updates to a browser. The four ways are not interchangeable. This page puts the decision in one place. A wrong choice is easy to make, and it hurts only later.

This page is about *streaming* transports. First ask a different question: does the interaction need a persistent connection at all, or is it only click, request, swap? See [choosing htmx vs live
views](live-views-pubsub.md#choosing-htmx-vs-live-views). Most htmx needs nothing on this page.

- **[Live views](live-views-pubsub.md)** are stateful components on the server. They render HTML over a bidirectional WebSocket.
- **[Channels](channels.md)** send JSON over a WebSocket, for clients that render their own UI.
- **Derived `live;` pages** are the zero-code option. Add `live;` to a `derived` mount and the page refreshes itself after a committed write. The transport is a one-way SSE stream that carries no data. See [below](#derived-live-pages-the-zero-code-option).
- **htmx SSE** is a one-way `text/event-stream` that you write. The browser reads it with the `hx-sse` extension of htmx. **onrush has no app-facing helper for this.** See
  [below](#the-sse-option-is-not-built).

## The short answer

| If you're building | Reach for | Why |
|---|---|---|
| A list or detail page of a resource that must stay current as other people write | **`derived … { live; }`** | One word in `routes!`. No view, no JavaScript and no template work. Read [below](#derived-live-pages-the-zero-code-option) |
| Interactive, stateful UI — a form validating as you type, a board you drag things around | **Live view** | The interaction needs a return path with something stateful waiting on it |
| A read-only feed — ticker, progress bar, notification bell, log tail | **Live view**, today | SSE is the better *shape*, but a `handle_info` subscription does this now, and shipped beats shapely |
| A mobile app, an SPA, anything rendering its own UI from JSON | **Channels** | Neither of the HTML-pushing options; see [choosing channels vs. live views](channels.md#choosing-channels-vs-live-views) |
| Something whose infrastructure won't pass a WebSocket upgrade | **SSE, and build it** | The one case where the missing feature is worth writing rather than working around |

## The asymmetry that decides it

The WebSocket of a live view is *the same connection that carries the clicks of the user back*. A stateful component sits at the far end. `mount` sets the state. `handle_event` changes it. `render` produces HTML. The client morphs that HTML into the DOM.

Server-sent events cannot carry interaction. The stream is one-way by construction. Every click therefore leaves through a second path, as an ordinary HTTP request. A normal handler receives it, and that handler has no memory of the stream. You must hold and key any state yourself.

This is the whole difference, and most of the table below follows from it. If your feature never sends anything *back*, the simplicity of SSE is real. When it does send something back, you re-implement the part that live views already own.

## Point by point

This table comes from the onrush source and from the source of the pinned htmx build (`4.0.0`, `hx-sse.js`). It does not come from the overview docs of either project. htmx 4 changed enough that advice for any version misleads.

| | Live views | htmx SSE |
|---|---|---|
| Direction | Bidirectional; one socket carries events up and diffs down | Server to client only; interaction is a separate request |
| Transport | WebSocket, via HTTP upgrade | `text/event-stream` read with `fetch` — the extension uses no `EventSource` |
| Connections per page | One, multiplexed across every mounted view | One per `hx-sse` element; several hit the HTTP/1.1 six-per-host cap |
| Server-side state | A stateful component per connection | None offered; whatever the stream remembers is yours |
| DOM updates | Morphed in, so focus and cursor survive a re-render | A message with no `event:` field is swapped into the target; a named one fires a DOM event you trigger off |
| Keyed list updates | `StreamOp::Insert` / `Delete`, keyed by DOM id | Hand-rolled, typically with `hx-swap-oob` |
| Reconnection | Backoff, then re-joins every view on the page | Backoff with jitter and a cap, `Last-Event-ID` resumption, pauses on a backgrounded tab |
| Auth | Session cookie + per-join CSRF, signed params grants, topic policy | Whatever the route does — though the layout's inherited `X-CSRF-Token` rides along (see below) |
| Pub/sub | `handle_info(topic, msg)` subscribes a view to a topic | Nothing wires the hub to a stream; you bridge it |
| Presence, clustering (experimental) | Works with [presence](presence.md) and cluster fan-out | Not wired |
| Infrastructure | Every proxy and CDN in the path must pass a WebSocket upgrade | Plain HTTP, but response buffering must be off (`X-Accel-Buffering: no` on nginx) |
| Exists in onrush | Yes, `onrush-live` | No app-facing helper |

If you build the SSE side, note this detail: `hx-sse` streams with
`fetch`, not with the `EventSource` of the browser. Native `EventSource` cannot send
custom headers. An SSE design that uses it would have a CSRF problem.
htmx uses `fetch`, so the stream request carries the `X-CSRF-Token` header like any other htmx request. The default layout puts this header on
`<body>` (see [Sessions, CSRF & Security](sessions-csrf-security.md#htmx-sends-the-token-automatically)).

## Trade-offs

**Live views** have these advantages:

- One place handles both directions. There is no second path to secure or keep consistent.
- A component model keeps state beside the render that uses it.
- Morphing means that a re-render during typing does not remove the caret.
- Keyed streams mean that you do not re-send the list when you append one row.
- The hard parts are already done: auth, reconnection, presence, and cluster fan-out.

Live views have these costs:

- Memory scales with the number of mounted views. Each view holds state for as long as its socket is open.
- The upgrade must survive your infrastructure. That failure comes from the environment and shows up late.
- They are heavy for a one-way feed. "Push me a number every ten seconds" becomes a stateful component.

**htmx SSE** is a much smaller idea. An endpoint writes events and an attribute reads them. There is nothing to mount. It is plain HTTP, so proxies, CDNs and `curl` all understand it. It holds no state for each connection, so it is cheap and survives a restart. Resumption is free. A backgrounded tab stops consuming. One widget can stream without involving the rest of the page.

It also has these disadvantages:

- It is not built (see below).
- It is one-way. Every interaction is a separate request to a handler that knows nothing about the stream.
- It opens one connection for each element.
- It has no keyed list operations.
- It is one more script to load and pin, in addition to htmx.

## Derived `live;` pages: the zero-code option

A `derived` mount can opt in to `live;`:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
# }
onrush::routes! {
    resources "/posts" => derived Post { live; };
}
```

The mount then adds two `GET` routes, `/posts/live` and `/posts/{id}/live`. Each one is a Server-Sent Events stream. The index page and the show page open the stream through a small script (`live-region.js`).

- **The stream carries no data.** It sends only `refresh` (get the page again) and `gone` (the viewer cannot read the record now).
- **The refresh is the normal page.** The browser gets its own URL again with the same session. The same code and template render it. The first paint and the refresh cannot differ.
- **Each viewer sees their own scope.** The stream reads under the actor of the viewer, after a committed write. It sends `refresh` only if the page changed.
- **It works on a nested child.** Write `live;` in the block of the child. The parent does not imply it.

Use it when the page is a list or a detail view of a resource. It is a one-way feed, so it cannot carry clicks. For that, use a live view. The full rules are in [Live views](live-views-pubsub.md#derived-pages-that-refresh-themselves).

## The SSE option is not built

The `live;` stream above is not a general helper. `onrush-web` exposes **no app-facing SSE helper** for your own streams. The framework also streams SSE
internally. `dev_reload.rs` uses `axum::response::sse` for live reload, and the
MCP transport streams. Axum is re-exported, so an app *can* use
`axum::response::sse::Sse` directly. Nothing connects it
to [`PubSub`](live-views-pubsub.md), and there is no one-line helper for a handler.

This is not a comparison of two features that you can choose between. It compares
one feature that exists with one that you must design, build, test, and maintain. The
client half is done. The extension exists and behaves well. The server half is the work:

- A response helper that turns a pub/sub subscription into an event stream, with
  keep-alives. The internal precedent in `dev_reload.rs` is not reusable as it is.
- A method to authorize topics. Live views get this from their topic
  policy. A bare route does not.
- Backpressure and a slow-consumer policy: what happens when a client stops
  reading.
- A shutdown method, so that graceful termination does not hang on open streams.
- `TestClient` support to consume a stream. Without it, the tests depend on timing.

None of this work is exotic. It is a feature, not an afternoon. Judge it
against the read-only cases that it would improve. Today a live view with a `handle_info` subscription serves those cases, but less elegantly.

## Using htmx without any of this

Most htmx in an onrush app needs no streaming transport: a request, a
response, a swap. This path is well supported and has its own documentation. See
[htmx headers](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#htmx-headers) for the request extractors,
the response headers, and the fragment convention. With that convention, one route serves both a
full navigation and a swap.
