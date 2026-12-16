# Channels (onrush-channels)

`onrush-channels` is a thin JSON-over-WebSocket layer on top of the
[`PubSub`](live-views-pubsub.md) hub of the app. It is for SPA, mobile, and other non-browser
clients that subscribe to topics and exchange JSON messages
**without** the server-rendered HTML diffing of [live views](live-views-pubsub.md).
A channels client renders its own UI from raw JSON. A live view client renders the HTML that the server pushes.

## Choosing channels vs. live views

| | Live views | Channels |
|---|---|---|
| Client renders | Server (HTML diffs pushed over the wire) | Client (raw JSON) |
| Best for | Server-rendered pages, `htmx`-adjacent apps | SPA/mobile apps, any non-browser client |
| Wire unit | A mounted *view* (`join{view, ...}`) | A pub/sub *topic* (`join{topic, ...}`) |
| Auth | Session cookie + per-join CSRF | Bearer token *or* session cookie + CSRF |

There is a third option. It is the server-sent-events extension of htmx, which pushes HTML one-way over plain HTTP. onrush does not build it in today. [Choosing a real-time
transport](realtime-transports.md) compares all three.

Both options use the same `PubSub` hub. A topic that a live view subscribes to and a
topic that a channels client joins are the same kind of topic. They are interchangeable.
You can run both in the same app. For example, a browser dashboard built with live views and a
mobile app can talk to the same rooms over channels. Each sees the activity of the other through shared topics. You write no bridging code.

## Add the dependency

You add nothing: channels is **always** re-exported as `onrush::channels`, the
same as [presence](presence.md). It uses the `PubSub` of the app and pulls in no
third-party dependency, so there is no feature to enable.

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0" }
```

If you do not use the umbrella crate, you can depend on `onrush-channels` directly:

```toml
[dependencies]
onrush-channels = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0" }
```

## Mount the endpoint

```rust
# use onrush::prelude::*;
# fn demo(state: AppState) {
use onrush::channels::routes;
use onrush::channels::policy::{shared, AllowAll};
use onrush::web::axum::Extension;

let app: Router = Router::new()
    .merge(routes("/channels/websocket"))
    // REQUIRED: install a ChannelPolicy.
    // Without one, every join/publish is denied — secure by default.
    .layer(Extension(shared(AllowAll)))
    .with_state(state);
# }
```

`routes` returns a plain `Router<AppState>`. Merge it into your router tree where a WebSocket
upgrade endpoint belongs. This is the same way that `server::routes` of `onrush-live` mounts `/live/websocket`.

## The wire protocol

A client connects and joins a topic. Then either side can publish:

```text
→ {"type":"join","ref":"1","topic":"room:lobby"}
← {"type":"joined","ref":"1","topic":"room:lobby"}
→ {"type":"publish","ref":"2","topic":"room:lobby","event":"shout","payload":{"text":"hi"}}
← {"type":"published","ref":"2","topic":"room:lobby"}
← {"type":"event","topic":"room:lobby","event":"shout","payload":{"text":"hi"}}
```

The last `event` frame goes to **every** connection that joined `room:lobby`.
This includes the publisher, because `PubSub::broadcast` does not distinguish
the sender from a subscriber. `r#ref` is an id that the client chooses. The server echoes it on the
matching reply. A client with several joins or publishes in flight can then tell
which reply answers which request.

`leave` unsubscribes. The request `{"type":"leave","ref":"3","topic":"room:lobby"}` gets the reply
`{"type":"left",...}`. This is a clean ack, even for a topic that the client never joined.
`ping`/`pong` is an application-level keepalive. The native
`WebSocket` API of a browser cannot send WS-protocol pings from JS, so the protocol
carries its own. `onrush-live` does the same for the same reason.

A denied or malformed request gets the answer `{"type":"error","ref":"2","reason":"..."}`.
A frame that cannot be parsed (not only a semantically invalid one) closes the whole
connection with WebSocket close code `1002` (Protocol Error). The only
legitimate client is one that speaks this exact protocol. A frame that
does not parse means a confused or malicious peer.

When the server shuts down (a deploy, SIGTERM, `AppState::request_shutdown()`), it closes every open
socket with close code `1001` (Going Away). This is not an error. A channels client should
reconnect with backoff and join its topics again. It should not treat every close as fatal.

## Publishing from plain app code

You do not need the wire protocol to reach a channels topic. Any
server-side code can publish to
the same topic that a channels client joined. Examples are a controller action and a background job. The code needs no WebSocket connection
of its own:

```rust
# use onrush::prelude::*;
# fn demo(state: AppState) {
use onrush::channels::encode;

state.pubsub().broadcast("room:lobby", encode("shout", &json!({"text": "hi from the server"})));
# }
```

Every connection that joined `room:lobby` receives the message as an ordinary
`{"type":"event", ...}` frame. It looks the same as a message that a client
published. `encode` and `decode` are a pair. `encode` is what a `publish`
frame does internally before it calls `PubSub::broadcast`. `decode` is what
a joined connection does to turn the raw bytes of a topic back into an
event/payload pair. Use them directly only when you publish to (or
consume) a channels topic from plain app code and not from a WebSocket
client. The crate does both automatically for a real connection.

## Authorizing topics: `ChannelPolicy`

**Channels are secure by default, unlike the `TopicPolicy` of live views.** The `Socket::subscribe` call of a live view is a server-side call. A *trusted view* makes it on a topic
that *it* chose. A channels client sends the topic name itself, straight
off the wire. This is the same "who may ask for what" shape that the `Policy` of `onrush-json`
already guards. So a channels connection with **no policy
installed is denied every subscribe and publish**. It is not allowed by default.
Install `AllowAll` (as in the mount example above) to opt in to a
deliberately public channels server. This is a conscious choice, and `onrush-json` requires the same choice.

```rust
# use onrush::prelude::*;
use onrush::channels::policy::{ChannelAction, ChannelPolicy};
use onrush::prelude::{Actor, AnyId};

// Only let a connection touch `user:<id>` when it *is* that user. `AnyId` parses an
// integer or a canonical uuid, so the same rule serves an app with either kind of user id.
struct OwnTopicsOnly;
impl ChannelPolicy for OwnTopicsOnly {
    fn authorize(&self, actor: &Actor, topic: &str, _action: ChannelAction) -> bool {
        match topic.strip_prefix("user:") {
            Some(id) => matches!(actor.user_any_id(), Some(uid) if id.parse::<AnyId>() == Ok(uid)),
            None => true, // non-user topics are public here
        }
    }
}
```

A user id in a topic is its decimal text, or a uuid in canonical lowercase hyphenated form
(`user:0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60`). Other uuid spellings parse to nothing, so
they never match an actor. Compare ids through `user_any_id()` as above.

A bare closure `Fn(&Actor, &str, ChannelAction) -> bool` also implements
`ChannelPolicy`. Use it for quick rules without a new type. Install it the same
way, with `shared(...)`.

A policy can ask `actor.has_role("manager")` when the repo has a claims source (see
[Roles](authorization-actors.md#roles-manager-cashier-and-so-on)). The connection reads the
roles at the upgrade. It reads them again before a frame, at most every five seconds. A join
that a policy allowed stays open after a role change.

## Authenticating the connection

The WebSocket upgrade resolves the `Actor` of the connection with
`onrush::web::authz::actor_from_request`. It checks a bearer token first and a session
cookie second. This is the same resolution that the generated CRUD of `onrush-json`
already uses:

- **A non-browser or mobile client** authenticates with
  `Authorization: Bearer <token>`. See the `api_token` section of the
  [Authentication chapter](authentication.md) to issue a token. The native `WebSocket` API of a browser
  cannot set that header, but a WS client library outside a browser sandbox
  can. To enable it, install a `SharedBearerVerifier` the same way that `onrush-json` does
  (`AppState::manage`).
- **A browser JS client** authenticates with the session cookie, the same
  way that a live view socket does. A browser sends a cookie with *any*
  cross-site request. A malicious page cannot attach a header in the same way. Therefore a session-authenticated connection also
  needs a CSRF token on every `join`
  and `publish` frame. The server verifies the token against the session:

  ```text
  → {"type":"join","ref":"1","topic":"room:lobby","csrf":"<session's csrf token>"}
  ```

  This matches the per-join CSRF check of `onrush-live`. Here it also covers `publish`. A `publish` does not need a prior `join`, so a
  check on join only would not protect it. A **bearer-token-authenticated**
  connection skips this check. A script that sets its own `Authorization` header
  is not the cross-site browser attack that CSRF defends against. A fully **anonymous** connection (no session, no bearer token) also skips it,
  because no privileged identity rides along to protect. An `Origin` check at upgrade
  time (like the one in `onrush-live`) is defense in depth on top of the CSRF
  check. It is not a replacement for it.

## A known v1 limitation: no CLI generator

There is no `rush gen channels` yet. Mount the route and install a policy by
hand, as shown above. This is a natural follow-up. `onrush-auth` made the same scope cut for its `api_token` and `oauth` modules.

The framework topic prefixes `rush:` and `onrush:` are reserved. Channels refuse both
subscriptions and publications on these prefixes before the application policy runs,
even with `AllowAll`. Use application prefixes such as `room:` for client topics.
