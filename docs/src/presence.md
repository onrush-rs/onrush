# Presence

Presence answers "who is online, in which room, right now". Examples are the avatars in a
document header, the green dot next to a username, and the "3 people are viewing
this" counter. The [clustering chapter](clustering.md) (experimental) calls this live UI fan-out. Presence packages it. You track a participant once. Then every node in the
cluster (or only this process — the API is identical) agrees on who is there.

You add nothing: presence is **always** re-exported as `onrush::presence`. It
first shipped in **v0.4.0**, behind a feature. The feature was dropped when it became clear
that the flag gated only one `pub use`.

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0" }
```

Presence uses the `PubSub` of the app and nothing else. It has no iroh and no cluster dependency. This is why it needs no feature. Presence spans nodes when you also enable `cluster`, but presence never requires it. If you do not use the umbrella crate, you can depend
on `onrush-presence` directly.

## Tracking

Create **one** `Presence` for each app. It is a cheap, cloneable handle, like
`PubSub`. Build it from **the hub of the app itself**, `app.pubsub()`. Live sockets subscribe on this hub, so the presence diffs reach them. (A new
`PubSub::new()` would be a *different* hub, and the diffs would go nowhere.) Then
manage the handle as app state:

```rust
# use onrush::prelude::*;
use onrush::presence;
# use onrush::presence::Presence;
# async fn demo(config: Config, repo: Repo) -> Result<()> {
use onrush::presence::Presence;

let app = Onrush::new(config, repo);
let presence = Presence::new(app.pubsub());   // the SAME hub the sockets use
let app = app.manage(presence);
# Ok(())
# }
```

Track a participant with a `key` (their identity, for example a user id) and a `meta`
JSON value (what others should see, for example name, avatar, or device):

```rust
# use onrush::prelude::*;
use onrush::presence;
# use onrush::presence::Presence;
# fn demo(presence: Presence, user_id: String, name: String) {
let guard = presence.track("room:lobby", &user_id, json!({ "name": name }));
# }
# #[tokio::main(flavor = "current_thread")]
# async fn main() {
#     let pubsub = PubSub::new();
#     demo(Presence::new(&pubsub), "u1".to_string(), "Ada".to_string());
# }
```

**The guard *is* the presence.** There is no `untrack`. When you drop the guard, the participant leaves. Store the guard in the owner of the session of the participant. Examples are a live view field or a stack frame of a connection task. Cleanup is then automatic, even on
panic. Read the state back like this:

```rust
# use onrush::prelude::*;
use onrush::presence;
# use onrush::presence::Presence;
# fn demo(presence: Presence) {
presence.count("room:lobby");  // distinct keys present
presence.list("room:lobby");   // key -> Vec<meta>, one meta per live session
# }
# #[tokio::main(flavor = "current_thread")]
# async fn main() {
#     let pubsub = PubSub::new();
#     demo(Presence::new(&pubsub));
# }
```

A user with two tabs open is **one** presence with **two** metas. A join fires
when the first session of a key appears. A leave fires when the last session ends. When the user closes one
of two tabs, nothing changes outwardly.

## Live updates: diffs

Presence publishes interpreted changes, not its wire chatter, as
`PresenceDiff`s (`joins` / `updates` / `leaves`, each a `key` + `meta`). It publishes them on a
node-local pub/sub topic, `Presence::diff_topic(topic)`. Subscribe to the topic and
re-render:

```rust
# use onrush::prelude::*;
use onrush::presence::{self, Presence};
use std::collections::BTreeMap;
struct WhosHere {
    presence: Presence,
    room: String,
    online: BTreeMap<String, Vec<Value>>,
    guard: Option<presence::TrackGuard>,
}

#[async_trait]
impl LiveView for WhosHere {
    async fn mount(&mut self, params: &Value, socket: &mut Socket) {
        // Typed access, not `params["k"].to_string()` — Display JSON-encodes a
        // Value, so a string id would come back wrapped in quotes.
        let room_id = params["room_id"].as_i64().unwrap_or(0);
        self.room = format!("room:{room_id}");
        if socket.connected() {
            // Only a real (joined) socket participates and gets updates;
            // the disconnected SSR pass just renders the current list.
            let user = params["user_id"].as_str().unwrap_or_default();
            self.guard = Some(self.presence.track(&self.room, user, json!({})));
            socket.subscribe(&Presence::diff_topic(&self.room));
        }
        self.online = self.presence.list(&self.room);
    }

    async fn handle_info(&mut self, topic: &str, _msg: &[u8], _socket: &mut Socket) {
        if topic == Presence::diff_topic(&self.room) {
            // Re-list on any diff: simplest, and always consistent. (Decode the
            // diff with `Presence::decode_diff(_msg)` instead if you want to
            // animate individual joins/leaves.)
            self.online = self.presence.list(&self.room);
        }
    }

    fn render(&self) -> String { format!("{} online", self.online.len()) }
}
```

Register the view with the handle captured, as you do for any shared state. Construct
every field. `Presence` has no `Default`, so `..Default::default()` does not work:

```rust
# use onrush::prelude::*;
use onrush::presence;
# use onrush::presence::Presence;
use std::collections::BTreeMap;
# struct WhosHere { presence: Presence, room: String, online: BTreeMap<String, Vec<Value>>, guard: Option<presence::TrackGuard> }
# #[async_trait]
# impl LiveView for WhosHere { fn render(&self) -> String { String::new() } }
# fn demo(presence: Presence) {
let p = presence.clone();
LiveRegistry::new().register_with("whos_here", move || {
    Box::new(WhosHere {
        presence: p.clone(),
        room: String::new(),
        online: BTreeMap::new(),
        guard: None,
    })
});
# }
# #[tokio::main(flavor = "current_thread")]
# async fn main() {
#     let pubsub = PubSub::new();
#     demo(Presence::new(&pubsub));
# }
```

When the browser tab closes, the socket dies and the view is dropped. The guard
drops with the view. Then `handle_info` fires for everyone else, with the leave. You do not clean up by hand.

> **Topic policies**: live sockets check `TopicPolicy` on `subscribe`. If your
> app restricts topics, allow the `onrush:presence:diff:` prefix for the rooms
> that a client may watch.

## Watching without participating

A dashboard that lists a room without a join holds a *watch*:

```rust
# use onrush::prelude::*;
use onrush::presence;
# use onrush::presence::Presence;
# fn demo(presence: Presence) -> std::collections::BTreeMap<String, Vec<Value>> {
let _watch = presence.watch("room:lobby");   // read-only interest
presence.list("room:lobby")                  // now populated
# }
# #[tokio::main(flavor = "current_thread")]
# async fn main() {
#     let pubsub = PubSub::new();
#     demo(Presence::new(&pubsub));
# }
```

State for a topic exists only while someone tracks or watches it.
`list`/`count` on a topic that nobody tracks or watches return empty. This matches the
lazy topics of the hub: a room that nobody looks at costs nothing.

## Updating meta

`guard.update(json!({ "typing": true }))` replaces the meta of that session
everywhere. It arrives as `updates` in the diff. A second call with the same value is a
no-op, so heartbeats do not cause update spam.

## How it works across nodes

Cluster delivery is [best-effort, at-most-once](clustering.md#delivery-semantics-read-this).
Presence therefore uses **heartbeats and TTLs, not an event log**:

- Each node announces everything that it tracks again at each `heartbeat` (default 15 s).
  The announcement uses a reserved `onrush:presence:wire:{topic}` broadcast. This is the same transparent
  path as any other broadcast, so it spans the registered cluster.
- A node expires a remote entry with a leave diff if it does not hear from the entry within `ttl` (default 45 s). This is how the users of a **crashed** node go offline. No message
  announces the crash. Their entries age out. With the defaults, an
  entry survives two lost heartbeats and disappears on the third.
- A node that starts to watch a topic broadcasts a hello. Peers announce again
  promptly (with a small jitter). A new node converges in well under a
  second and does not wait for a heartbeat.
- A deliberate leave (a guard drop) broadcasts immediately. TTL is the fallback,
  not the norm.

You set the timing for each `Presence`:

```rust
# use onrush::prelude::*;
use onrush::presence::{self, Presence};
use std::time::Duration;
use onrush::presence::PresenceConfig;
# fn demo(pubsub: PubSub) {
let presence = Presence::with_config(&pubsub, PresenceConfig {
    heartbeat: Duration::from_secs(5),   // snappier offline detection...
    ttl: Duration::from_secs(15),        // ...at 3x the announce traffic
});
# }
# #[tokio::main(flavor = "current_thread")]
# async fn main() {
#     demo(PubSub::new());
# }
```

Keep `ttl` a comfortable multiple of `heartbeat` (the constructor rejects
`ttl <= heartbeat`). Give every node the same values. A node with a short
TTL that watches a node with a long heartbeat will flap.

On a single node the same machinery runs with zero configuration. The wire
messages never leave the process. Your presence code does not change when
you go distributed. This is the purpose of the design.
