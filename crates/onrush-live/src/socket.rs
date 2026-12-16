//! The [`Socket`] — a live view's connection to the outside world.
//!
//! A view's own fields hold its state; the `Socket` is how it reaches *beyond*
//! itself: subscribing to [`PubSub`] topics so it re-renders when something
//! happens elsewhere, broadcasting to other views, or asking the browser to
//! navigate. Phoenix calls the equivalent `socket`; so do we.

use std::collections::HashMap;
use std::sync::Arc;

use onrush_core::reserved::is_change_topic;
use onrush_orm::changes::{ChangeNotice, bulk_topic, parent_topic, record_topic, resource_topic};
use onrush_orm::{ActorRepo, AnyId, Claims, Repo, Resource};
use onrush_pubsub::{PubSub, RecvError};
use onrush_web::authz::actor_from_session_unchecked;
use onrush_web::{Actor, MemoCache, Session};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::policy::{SharedTopicPolicy, TopicAction};
use crate::protocol::{StreamAt, StreamOp};

/// Max concurrent topic subscriptions (forwarder tasks) one connection may hold. A view
/// that subscribes in `handle_event` lets a client drive subscriptions; each one holds a
/// forwarder task and a broadcast receiver, an unbounded resource a single socket could
/// otherwise exhaust. Re-subscribing to an already-subscribed topic is a no-op, and
/// [`unsubscribe`](Socket::unsubscribe) frees budget, so the cap counts *live* topics.
const MAX_SUBSCRIPTIONS: usize = 64;

/// A pub/sub message as delivered to the connection: the topic it arrived on plus
/// the payload bytes. The topic is an `Arc<str>` so per-message delivery doesn't
/// clone the topic string.
pub(crate) type Info = (Arc<str>, Vec<u8>);

/// Limits for one named upload slot, declared via [`Socket::allow_upload`].
///
/// The client learns a slot's config (and the signed ticket that goes with
/// it) from a dedicated frame the connection loop sends right after `mount`
/// returns — not from anything `render()` embeds in HTML, since `render` has
/// no `Socket` access to read a per-connection value from. These limits are
/// then **advisory for the browser**: the client pre-validates a file against
/// them (right accept filter, early size check) before ever starting an
/// upload. The security boundary is server-side: the built-in
/// `POST /live/uploads` route re-derives this exact config from the signed
/// ticket (see `crate::upload_grant`) rather than trusting anything the
/// client asserts, so a tampered client can't loosen what the server
/// actually enforces.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadConfig {
    /// How many files this slot accepts at once.
    pub max_entries: usize,
    /// Per-file size cap, in bytes.
    pub max_size: u64,
    /// Accepted types, HTML `accept` attribute syntax (`"image/*"`, `".pdf"`,
    /// `"application/pdf"`). Empty means "anything".
    ///
    /// The server reads this list against the uploaded **bytes** too, since the
    /// client's asserted type and filename are only its word: content that
    /// sniffs as markup (HTML/XHTML/SVG/XML) is refused unless the list names
    /// such a type (`".svg"`, `"text/html"`, `"text/*"` — an empty list names
    /// nothing, so it doesn't take markup either), and the extension of the
    /// stored object comes from the sniffed format or from this list, never from
    /// the client's filename. See the `POST /live/uploads` handler.
    pub accept: Vec<String>,
}

impl Default for UploadConfig {
    /// One file, 8 MiB, any type — the same per-file default
    /// `onrush_web::UploadLimits` uses for a plain (non-live) upload route.
    fn default() -> Self {
        UploadConfig {
            max_entries: 1,
            max_size: 8 * 1024 * 1024,
            accept: Vec::new(),
        }
    }
}

/// One file successfully stored through a live upload slot — the payload
/// [`Socket::uploaded_entries`] returns after the browser's upload completes
/// and the server verifies its completion ticket.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UploadEntry {
    /// The client-generated id naming this entry within its slot (distinct
    /// files in the same slot get distinct refs).
    pub entry_ref: String,
    /// The client-asserted original filename (display only — never used to
    /// build the storage key's path components unsanitized).
    pub filename: String,
    /// The stored content type.
    pub content_type: String,
    /// The stored size, in bytes.
    pub size: u64,
    /// The key the file was stored under — pass this to your
    /// [`Storage`](onrush_web::Storage) to load, delete, or build a URL for it.
    pub key: String,
}

/// One declared upload slot: its config, the signed ticket the browser needs
/// to present to `POST /live/uploads`, and the entries stored through it so
/// far this connection.
struct UploadSlot {
    config: UploadConfig,
    /// Minted by the connection loop (it alone holds the signing secret) and
    /// sent to the client in the same pass that announces this slot — empty
    /// until then. [`Socket::upload_ticket`] filters the empty placeholder
    /// out, so reading it before the loop has had a chance to mint it (e.g.
    /// synchronously right after calling [`Socket::allow_upload`]) returns
    /// `None` rather than a ticket that doesn't actually verify anywhere.
    ticket: String,
    entries: Vec<UploadEntry>,
}

/// A handle passed to live-view callbacks. Cheap to hold; created per connection.
pub struct Socket {
    pubsub: PubSub,
    /// The app's repo, when the connection carries one (see [`repo`](Self::repo)).
    repo: Option<Repo>,
    info_tx: mpsc::Sender<Info>,
    redirect: Option<String>,
    /// Queued by push_patch/replace_patch; drained by push_render into one
    /// Outgoing::Patch frame per callback (last call wins, like redirect).
    patch: Option<(String, bool)>,
    /// Per-callback queue of stream operations, drained by the connection loop
    /// after the callback returns (like [`redirect`](Self::redirect)) and sent
    /// as one [`Outgoing::Stream`](crate::protocol::Outgoing::Stream) frame.
    stream_ops: Vec<StreamOp>,
    /// Queued by [`reply`](Self::reply); drained by the connection loop right
    /// after a hook-originated `handle_event` call returns, into one
    /// [`Outgoing::Reply`](crate::protocol::Outgoing::Reply) frame (last call
    /// wins, like redirect/patch — a handler replies at most once per event).
    reply: Option<Value>,
    /// Queued by [`push_event`](Self::push_event); drained by `push_render` into
    /// one [`Outgoing::PushEvent`](crate::protocol::Outgoing::PushEvent) frame
    /// per entry, in call order (accumulates across a callback like
    /// `stream_ops`, since a handler may push more than one hook event).
    push_events: Vec<(String, Value)>,
    /// One forwarder task per subscribed topic, keyed by topic so subscriptions can
    /// be looked up, deduplicated, and individually torn down.
    forwarders: HashMap<String, JoinHandle<()>>,
    session: Session,
    /// The request-scoped `#[memoize]` cache — shared with the page that mounted
    /// this view when constructed via
    /// [`live_render_with_cache`](crate::live_render_with_cache), otherwise a fresh,
    /// private cache local to this connection (see [`memo_cache`](Self::memo_cache)).
    memo: MemoCache,
    policy: Option<SharedTopicPolicy>,
    /// Whether this socket serves a real WebSocket connection (`true`) or the
    /// throwaway disconnected render `live_render` runs server-side (`false`).
    connected: bool,
    /// Upload slots declared via [`allow_upload`](Self::allow_upload), keyed
    /// by name.
    uploads: HashMap<String, UploadSlot>,
    /// The roles of the connected user, read at `refresh_claims`: the user id they belong to,
    /// the claims, and when they were read.
    claims: Option<(AnyId, Claims, std::time::Instant)>,
    /// The locale of the request that mounted the view (see [`locale`](Self::locale)).
    locale: std::sync::Arc<onrush_web::error::ErrorLocale>,
}

/// How long a connection keeps the roles it read. A role change reaches an open live view
/// within this time, at the next event or notice.
const CLAIMS_TTL: std::time::Duration = std::time::Duration::from_secs(5);

impl Socket {
    /// Build a socket wired to `pubsub`, delivering subscribed messages into
    /// `info_tx` (the connection loop owns the matching receiver), and carrying the
    /// connection's authenticated `session` so views can read identity. Starts with
    /// its own fresh, private `MemoCache` — call
    /// [`set_memo_cache`](Self::set_memo_cache) (via
    /// [`LiveSession::with_memo_cache`](crate::view::LiveSession::with_memo_cache))
    /// to share the calling request's cache instead.
    pub(crate) fn new(pubsub: PubSub, info_tx: mpsc::Sender<Info>, session: Session) -> Self {
        Socket {
            pubsub,
            repo: None,
            info_tx,
            redirect: None,
            patch: None,
            stream_ops: Vec::new(),
            reply: None,
            push_events: Vec::new(),
            forwarders: HashMap::new(),
            session,
            memo: MemoCache::new(),
            policy: None,
            connected: true,
            uploads: HashMap::new(),
            claims: None,
            locale: std::sync::Arc::new(onrush_web::error::ErrorLocale::default()),
        }
    }

    /// Hand the socket the locale of the request that mounted the view.
    pub(crate) fn set_locale(&mut self, locale: std::sync::Arc<onrush_web::error::ErrorLocale>) {
        self.locale = locale;
    }

    /// The locale of the request that mounted this view: the one that the pages of the same
    /// request used. `conn.live` signs its tag into the container. The socket resolves it
    /// again with the resolver of the app (`Onrush::error_pages(..locale(..))`), so
    /// `socket.locale().tag()` is `"pl"` for a Polish page and `message(id, args)` reads the
    /// app catalogue. English when the container carries no locale (`live_container`,
    /// `live_render`) or the app installed no resolver. `render_template` puts the tag in the
    /// template context as `locale`, so template `t()` follows it.
    pub fn locale(&self) -> &onrush_web::error::ErrorLocale {
        &self.locale
    }

    /// Read the roles of the connected user again when the cached ones are older than
    /// [`CLAIMS_TTL`] or belong to another user. The connection loop calls it before each
    /// `mount`, `handle_event` and `handle_info`, so a policy that asks `has_role` through
    /// [`actor_repo`](Self::actor_repo) sees the roles of the database. Does nothing without a
    /// repo, without a claims source, or for an anonymous connection.
    pub(crate) async fn refresh_claims(&mut self) {
        let Some(repo) = self.repo.as_ref().filter(|r| r.has_claims_source()) else {
            return;
        };
        let Some(id) = actor_from_session_unchecked(&self.session).user_any_id() else {
            self.claims = None;
            return;
        };
        if let Some((cached, _, at)) = &self.claims
            && *cached == id
            && at.elapsed() < CLAIMS_TTL
        {
            return;
        }
        let claims = repo
            .resolve_actor_or_closed(Actor::user(id))
            .await
            .claims()
            .unwrap_or_else(Claims::none);
        self.claims = Some((id, claims, std::time::Instant::now()));
    }

    /// Hand the socket the app's repo ([`repo`](Self::repo)).
    pub(crate) fn set_repo(&mut self, repo: Repo) {
        self.repo = Some(repo);
    }

    /// The app's [`Repo`], **unscoped and trusted**: a read through it sees every row, whoever
    /// is connected. Re-read through [`actor_repo`](Self::actor_repo) instead, so the data
    /// layer's rules decide what this viewer may see; reach for this only for work that is
    /// meant to ignore the viewer (and never render what it returns as theirs). Spelled out:
    ///
    /// ```ignore
    /// let repo = socket.repo().expect("a live connection carries the repo");
    /// self.posts = repo.as_actor(socket.actor()).query::<Post>()?.all().await?;
    /// ```
    ///
    /// Always `Some` on a live WebSocket connection. On the server-side disconnected render
    /// it is `Some` through [`live_render_with_repo`](crate::live_render_with_repo) and `None`
    /// through plain [`live_render`](crate::live_render), and in a bare
    /// [`LiveSession::new`](crate::LiveSession::new) test harness unless
    /// [`with_repo`](crate::LiveSession::with_repo) set one.
    pub fn repo(&self) -> Option<&Repo> {
        self.repo.as_ref()
    }

    /// The repo scoped to this connection's [`actor`](Self::actor): shorthand for
    /// `socket.repo()?.as_actor(socket.actor())`.
    pub fn actor_repo(&self) -> Option<ActorRepo<'_>> {
        self.repo.as_ref().map(|repo| repo.as_actor(self.actor()))
    }

    /// The time zone of the app (`RUSH_TIME_ZONE`), the same as `state.time_zone()` in a handler.
    /// UTC when the connection carries no repo.
    pub fn time_zone(&self) -> onrush_core::time::TimeZone {
        self.repo
            .as_ref()
            .map_or_else(onrush_core::time::TimeZone::utc, Repo::time_zone)
    }

    /// The clock of the app: the system clock, except in a test that set another.
    pub fn clock(&self) -> onrush_core::Clock {
        self.repo
            .as_ref()
            .map_or_else(onrush_core::Clock::system, Repo::clock)
    }

    /// Now, as Unix seconds, by the [clock](Self::clock) of the app.
    pub fn now(&self) -> i64 {
        self.clock().now_secs()
    }

    /// The local day that holds now in the zone of the app, by the clock of the app.
    pub fn today(&self) -> onrush_core::time::LocalDay {
        self.time_zone().today_by(&self.clock())
    }

    /// Mark this socket as the disconnected (SSR) pass — see [`connected`](Self::connected).
    pub(crate) fn set_disconnected(&mut self) {
        self.connected = false;
    }

    /// Whether this callback runs on a **live WebSocket connection** (`true`) or
    /// during the server-side disconnected render of
    /// [`live_render`](crate::live_render) (`false`).
    ///
    /// The Phoenix pattern: `mount` runs twice on the SSR path — once for the HTTP
    /// response, once when the socket joins — so keep the disconnected pass cheap
    /// and gate work that only matters on a live connection:
    ///
    /// ```ignore
    /// async fn mount(&mut self, params: &Value, socket: &mut Socket) {
    ///     self.load_initial_state().await;         // both passes need this
    ///     if socket.connected() {
    ///         socket.subscribe("room:42");          // only a live socket receives
    ///         self.start_expensive_polling();       // don't pay this for SSR
    ///     }
    /// }
    /// ```
    ///
    /// On the default `live_container` path (no SSR), `mount` runs once, connected.
    pub fn connected(&self) -> bool {
        self.connected
    }

    /// Install the connection's [`TopicPolicy`](crate::policy::TopicPolicy) (from the
    /// registry). `None` means allow-all. Set before `mount` so a view's mount-time
    /// `subscribe` is gated too.
    pub(crate) fn set_policy(&mut self, policy: Option<SharedTopicPolicy>) {
        self.policy = policy;
    }

    /// Whether the installed policy (if any) permits `action` on `topic` for this
    /// connection's [`Actor`](onrush_web::Actor). The actor is resolved from the *current*
    /// session on each check (the session is internally mutable, so a cached actor could go
    /// stale after a login/logout); resolution is just a key lookup and an int parse — the
    /// revocation check that would need a database is done once, at the upgrade, by stripping a
    /// rejected session's identity before any of this runs (see [`actor`](Self::actor)).
    /// Allow-all when no policy is installed.
    fn allows(&self, topic: &str, action: TopicAction) -> bool {
        match &self.policy {
            Some(p) => p.authorize(&self.actor(), topic, action),
            None => true,
        }
    }

    /// *Who* is on this connection, as an [`Actor`] resolved from the current session —
    /// the identity vocabulary to reach for in an event handler (e.g.
    /// `socket.actor().user_any_id()` to authorize a mutating event). The socket's cookie is
    /// verified the same way an HTTP request's is, and — when the app has installed a
    /// `SessionAuthVerifier` — a cookie that verifier rejects arrives here already stripped of
    /// its identity, so this returns [`Actor::Anonymous`] for it exactly as a checked HTTP
    /// resolution would (the check runs once, on the upgrade: see
    /// `onrush_live::server`'s `drop_revoked_identity`). A revocation issued *after* the
    /// connection opened is caught too, but not here: the connection re-verifies itself on a
    /// cadence (and immediately on a `rush:credential_revoked` notice) and is **closed** when the
    /// verifier rejects it, so this never has to return a stale identity — the socket carrying
    /// it is gone. For raw session data beyond identity, see [`session`](Self::session).
    ///
    /// A user comes with the roles that the connection read before the last callback (see
    /// `Repo::claims_from`). They are at most five seconds old.
    pub fn actor(&self) -> Actor {
        let actor = actor_from_session_unchecked(&self.session);
        match (actor.user_any_id(), &self.claims) {
            (Some(id), Some((cached, claims, _))) if id == *cached => actor.with_claims(*claims),
            _ => actor,
        }
    }

    /// The connection's session, loaded and verified from the cookie on the WebSocket
    /// upgrade. Prefer [`actor`](Self::actor) for identity; reach for the session directly
    /// only for other data a view stashed in it. The cookie is verified the same way an HTTP
    /// request's is, and a session an installed verifier rejects reaches views with its user id
    /// already removed — so reading identity straight out of it (`current_user_id_as::<K>()`) agrees
    /// with [`actor`](Self::actor). And like `actor`, it cannot go stale by outliving its
    /// session: a connection whose session stops verifying is closed rather than downgraded.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// This connection's request-scoped `#[memoize]` cache — pass it as the `cache`
    /// argument to a `#[memoize]`-annotated function from `mount`/`handle_event`/
    /// `handle_info` (there is no `Socket` in `render()`, so a memoized value needed
    /// there must be resolved earlier and stashed on the view's own fields).
    ///
    /// On the disconnected SSR pass built by
    /// [`live_render_with_cache`](crate::live_render_with_cache), this is the *same*
    /// cache the controller that rendered the page already extracted — so a lookup
    /// the controller already ran (`current_user`, the locale, a feature flag) is a
    /// cache hit here, not a second database round trip. [`live_render`](crate::live_render) and a plain
    /// WebSocket join (there's no "current request" to share once the socket is
    /// live) instead get a fresh, private cache — reasonable, since a memoized value
    /// is only ever "current" for one request/connection to begin with.
    pub fn memo_cache(&self) -> &MemoCache {
        &self.memo
    }

    /// Replace this socket's memoization cache — how
    /// [`LiveSession::with_memo_cache`](crate::view::LiveSession::with_memo_cache)
    /// shares a request's cache with the view it's about to mount.
    pub(crate) fn set_memo_cache(&mut self, cache: MemoCache) {
        self.memo = cache;
    }

    /// Subscribe this view to `topic`. From now on, every message broadcast there
    /// is delivered to the view's `handle_info` (tagged with the topic), which then
    /// re-renders. This is how a chat message from one user appears live for everyone
    /// in the room.
    ///
    /// Subscribing to a topic the socket is already subscribed to is a no-op (no
    /// duplicate delivery, no extra resource). Undo with
    /// [`unsubscribe`](Self::unsubscribe).
    ///
    /// The `rush:changed:` prefix is **reserved** for change notices and refused here, under
    /// any topic policy: subscribe through [`subscribe_changes`](Self::subscribe_changes) /
    /// [`subscribe_record_changes`](Self::subscribe_record_changes), where the topic is chosen
    /// by the resource's type and never by a string.
    pub fn subscribe(&mut self, topic: &str) {
        if is_change_topic(topic) {
            tracing::error!(
                topic,
                "live subscribe refused: `rush:changed:` is reserved for change notices; use \
                 `socket.subscribe_changes::<R>()` or `socket.subscribe_record_changes::<R>(id)`"
            );
            return;
        }
        if !self.allows(topic, TopicAction::Subscribe) {
            tracing::warn!(topic, "live subscribe denied by topic policy");
            return;
        }
        self.subscribe_unchecked(topic);
    }

    /// Subscribe to every change notice of `R` (any record, any kind), delivered to
    /// [`handle_info`](crate::LiveView::handle_info); decode with
    /// [`Changed::<R>::from_info`](onrush_orm::Changed::from_info) and **re-read** through
    /// [`actor_repo`](Self::actor_repo). The notice carries ids and column names only, never
    /// the row: render the re-read, never the notice. Returns whether a subscription is
    /// active (`false` on the server-side disconnected render, which has no live socket to
    /// deliver to, and when the 64-subscription cap is full). Gate it on
    /// [`connected`](Self::connected) like any subscription.
    ///
    /// A lagged subscription (the view fell too far behind) delivers one synthetic resync
    /// notice ([`Changed::is_resync`](onrush_orm::Changed::is_resync)) instead of silently
    /// losing the missed ones, so the view reloads.
    pub fn subscribe_changes<R: Resource>(&mut self) -> bool {
        if !self.connected {
            return false;
        }
        self.subscribe_unchecked(&resource_topic::<R>())
    }

    /// Subscribe to the change notices that name record `id` of `R`, **and** to `R`'s bulk
    /// notices (a bulk write names no ids, so a record view treats one as "maybe me"). Costs
    /// two of the 64 subscriptions. Use [`Changed::may_affect`](onrush_orm::Changed::may_affect)
    /// to decide whether to re-read. Same delivery and gating rules as
    /// [`subscribe_changes`](Self::subscribe_changes).
    pub fn subscribe_record_changes<R: Resource>(&mut self, id: R::Id) -> bool {
        if !self.connected {
            return false;
        }
        let record = record_topic::<R>(id);
        let bulk = bulk_topic::<R>();
        let needed = [&record, &bulk]
            .iter()
            .filter(|t| !self.forwarders.contains_key(t.as_str()))
            .count();
        if self.forwarders.len() + needed > MAX_SUBSCRIPTIONS {
            tracing::warn!(
                limit = MAX_SUBSCRIPTIONS,
                "live subscription limit reached; ignoring subscribe_record_changes"
            );
            return false;
        }
        let a = self.subscribe_unchecked(&record);
        let b = self.subscribe_unchecked(&bulk);
        a && b
    }

    /// Subscribe to the change notices of the rows of parent-scoped `C` under `parent`. Also
    /// subscribe to the bulk notices of `C`, because a coarse bulk write can lack its parent.
    /// This uses two of the 64 subscriptions.
    ///
    /// A resource without `#[rush(parent)]` does not compile. This is the live counterpart of
    /// `ActorRepo::under`.
    ///
    /// The function does not check that the actor can read the parent. Re-read through
    /// `socket.actor_repo().under::<P>(id)`. A hidden parent gives `404`.
    /// The coarse bulk notice of another parent also arrives. Skip it with
    /// [`Changed::may_affect_parent`](onrush_orm::Changed::may_affect_parent).
    /// The delivery and gating rules are the same as for
    /// [`subscribe_changes`](Self::subscribe_changes).
    pub fn subscribe_child_changes<C: Resource>(&mut self, parent: impl Into<AnyId>) -> bool {
        const { assert!(C::RUSH_PARENT.is_some(), "C has no #[rush(parent)] column") };
        if !self.connected {
            return false;
        }
        let in_parent = parent_topic::<C>(parent);
        let bulk = bulk_topic::<C>();
        let needed = [&in_parent, &bulk]
            .iter()
            .filter(|t| !self.forwarders.contains_key(t.as_str()))
            .count();
        if self.forwarders.len() + needed > MAX_SUBSCRIPTIONS {
            tracing::warn!(
                limit = MAX_SUBSCRIPTIONS,
                "live subscription limit reached; ignoring subscribe_child_changes"
            );
            return false;
        }
        let a = self.subscribe_unchecked(&in_parent);
        let b = self.subscribe_unchecked(&bulk);
        a && b
    }

    /// Stop the subscriptions of [`subscribe_child_changes`](Self::subscribe_child_changes) for
    /// `parent`. This also stops the shared bulk subscription. See
    /// [`unsubscribe_record_changes`](Self::unsubscribe_record_changes).
    pub fn unsubscribe_child_changes<C: Resource>(&mut self, parent: impl Into<AnyId>) -> bool {
        let in_parent = self.unsubscribe(&parent_topic::<C>(parent));
        let bulk = self.unsubscribe(&bulk_topic::<C>());
        in_parent || bulk
    }

    /// Stop the subscription [`subscribe_changes`](Self::subscribe_changes) made.
    pub fn unsubscribe_changes<R: Resource>(&mut self) -> bool {
        self.unsubscribe(&resource_topic::<R>())
    }

    /// Stop the subscriptions [`subscribe_record_changes`](Self::subscribe_record_changes) made
    /// for `id`. The bulk subscription is shared by every record of `R` this socket follows, so
    /// it is released too: call [`subscribe_record_changes`](Self::subscribe_record_changes)
    /// again for a record still shown.
    pub fn unsubscribe_record_changes<R: Resource>(&mut self, id: R::Id) -> bool {
        let record = self.unsubscribe(&record_topic::<R>(id));
        let bulk = self.unsubscribe(&bulk_topic::<R>());
        record || bulk
    }

    /// The subscription proper, after the policy and reserved-prefix decisions (the typed
    /// change helpers choose their topic by type, so they skip the policy). Whether the
    /// socket now holds `topic`.
    fn subscribe_unchecked(&mut self, topic: &str) -> bool {
        if self.forwarders.contains_key(topic) {
            tracing::debug!(topic, "already subscribed; ignoring repeat subscribe");
            return true;
        }
        if self.forwarders.len() >= MAX_SUBSCRIPTIONS {
            tracing::warn!(
                topic,
                limit = MAX_SUBSCRIPTIONS,
                "live subscription limit reached; ignoring subscribe"
            );
            return false;
        }
        let mut sub = self.pubsub.subscribe(topic);
        let tx = self.info_tx.clone();
        let topic_tag: Arc<str> = Arc::from(topic);
        let resync = ChangeNotice::resync_for_topic(topic).map(|notice| notice.encode());
        let handle = tokio::spawn(async move {
            loop {
                match sub.recv().await {
                    // The inbound queue is bounded; if the render loop has fallen behind and
                    // it's full, shed this message rather than blocking the forwarder (which
                    // would stall delivery) or growing memory without bound.
                    Ok(msg) => match tx.try_send((topic_tag.clone(), msg)) {
                        Ok(()) => {}
                        // A change notice is never shed without a trace: the view is owed a
                        // resync, so this forwarder waits for room and delivers one in its
                        // place (it is its own task, so waiting stalls nobody else; the pub/sub
                        // ring keeps buffering, and a lag there is a resync too).
                        Err(mpsc::error::TrySendError::Full(_)) => match resync.as_ref() {
                            Some(resync) => {
                                if tx.send((topic_tag.clone(), resync.clone())).await.is_err() {
                                    break; // connection gone
                                }
                            }
                            None => tracing::debug!("live info queue full; dropping message"),
                        },
                        Err(mpsc::error::TrySendError::Closed(_)) => break, // connection gone
                    },
                    // A lagged change topic lost real notices: deliver one synthetic resync
                    // notice in their place so the view reloads (waiting for room, as above).
                    // Any other topic keeps its skip-and-continue behaviour (the app owns its
                    // own message semantics).
                    Err(RecvError::Lagged(_)) => {
                        if let Some(resync) = resync.as_ref()
                            && tx.send((topic_tag.clone(), resync.clone())).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        });
        self.forwarders.insert(topic.to_string(), handle);
        true
    }

    /// Stop receiving messages from `topic`: the forwarder task is aborted and its
    /// subscription-cap budget freed. Returns `true` if the socket was subscribed.
    /// This is how a chat view *leaves* a room when the user switches — without it,
    /// the old room's messages would keep arriving forever.
    pub fn unsubscribe(&mut self, topic: &str) -> bool {
        match self.forwarders.remove(topic) {
            Some(handle) => {
                handle.abort();
                true
            }
            None => false,
        }
    }

    /// Whether the socket currently holds a subscription to `topic`.
    pub fn is_subscribed(&self, topic: &str) -> bool {
        self.forwarders.contains_key(topic)
    }

    /// How many topics the socket is currently subscribed to.
    pub fn subscription_count(&self) -> usize {
        self.forwarders.len()
    }

    /// Broadcast `payload` to `topic` — typically so *other* connected views update.
    /// Returns how many subscribers received it.
    ///
    /// The reserved `rush:changed:` prefix is refused (`0` reached): change notices are
    /// published by the ORM after a commit, never by a view or a client.
    pub fn broadcast(&self, topic: &str, payload: Vec<u8>) -> usize {
        if is_change_topic(topic) {
            tracing::error!(
                topic,
                "live broadcast refused: `rush:changed:` is reserved for the ORM's change notices"
            );
            return 0;
        }
        if !self.allows(topic, TopicAction::Broadcast) {
            tracing::warn!(topic, "live broadcast denied by topic policy");
            return 0;
        }
        self.pubsub.broadcast(topic, payload)
    }

    /// Borrow the underlying pub/sub hub.
    pub fn pubsub(&self) -> &PubSub {
        &self.pubsub
    }

    /// Ask the browser to navigate to `to` after this render cycle.
    ///
    /// The live client hands `to` to `location.assign`, which runs a `javascript:` URL as
    /// script, so `to` goes through the scheme filter
    /// ([`sanitize_url_or`](onrush_view::sanitize_url_or)) like `conn.redirect`: a refused
    /// URL navigates to `/`. A scheme filter, not open-redirect protection.
    pub fn redirect(&mut self, to: impl Into<String>) {
        let to = to.into();
        self.redirect = Some(onrush_view::sanitize_url_or(&to, "/").into_owned());
    }

    /// Take a pending redirect, if one was requested.
    pub fn take_redirect(&mut self) -> Option<String> {
        self.redirect.take()
    }

    /// Update the browser's URL to `to` after this render cycle, adding a new
    /// history entry, **without** closing the connection. Call after updating
    /// the view's own state — the accompanying `Render`/`Stream` frames carry
    /// the new content; this frame only updates the address bar. `to` must be
    /// a same-origin, relative URL. The common case is `handle_event`/
    /// `handle_info`, but any callback with `&mut Socket` access works too —
    /// including `mount`, whose queued patch is drained by the same
    /// post-callback `push_render` pass.
    pub fn push_patch(&mut self, to: impl Into<String>) {
        self.patch = Some((to.into(), false));
    }

    /// Like [`push_patch`](Self::push_patch), but replaces the current history
    /// entry (`history.replaceState`) instead of adding one — for state that
    /// changes rapidly and shouldn't spam the back button, e.g. search-as-you-type.
    pub fn replace_patch(&mut self, to: impl Into<String>) {
        self.patch = Some((to.into(), true));
    }

    /// Take a pending patch, if one was requested.
    pub(crate) fn take_patch(&mut self) -> Option<(String, bool)> {
        self.patch.take()
    }

    /// Append `html` as a new item to the `rush-stream` container with id
    /// `container`, addressed by its own DOM `id` — the O(1)-per-item update
    /// path that a full re-render can't be.
    ///
    /// The view's [`render`](crate::LiveView::render) marks the container
    /// `rush-stream` (so full renders leave its children alone) and need not
    /// hold the list at all: a new chat line is `stream_append("msgs",
    /// "msg-42", html)`, one `<li>` on the wire, not the whole log. Re-appending
    /// an `id` that's already present updates it in place. The item's own
    /// element should carry `id="{id}"`. Add `rush-stream-limit="N"` on the
    /// container to cap it — the client trims the far end after each insert.
    pub fn stream_append(&mut self, container: &str, id: &str, html: impl Into<String>) {
        self.stream_insert(container, id, html, StreamAt::End);
    }

    /// Prepend `html` to `container` — newest-first feeds. See
    /// [`stream_append`](Self::stream_append).
    pub fn stream_prepend(&mut self, container: &str, id: &str, html: impl Into<String>) {
        self.stream_insert(container, id, html, StreamAt::Start);
    }

    /// Insert `html` into `container` at `at`. [`stream_append`](Self::stream_append)
    /// and [`stream_prepend`](Self::stream_prepend) are the ergonomic shorthands.
    pub fn stream_insert(
        &mut self,
        container: &str,
        id: &str,
        html: impl Into<String>,
        at: StreamAt,
    ) {
        self.stream_ops.push(StreamOp::Insert {
            container: container.to_string(),
            id: id.to_string(),
            html: html.into(),
            at,
        });
    }

    /// Remove the item with DOM id `id` from `container` (if present).
    pub fn stream_delete(&mut self, container: &str, id: &str) {
        self.stream_ops.push(StreamOp::Delete {
            container: container.to_string(),
            id: id.to_string(),
        });
    }

    /// Clear every item from `container` — e.g. when switching rooms.
    pub fn stream_reset(&mut self, container: &str) {
        self.stream_ops.push(StreamOp::Reset {
            container: container.to_string(),
        });
    }

    /// Take the stream ops queued during this callback (the connection loop
    /// drains them after the callback and sends one `Stream` frame).
    pub(crate) fn take_stream_ops(&mut self) -> Vec<StreamOp> {
        std::mem::take(&mut self.stream_ops)
    }

    /// Reply to the hook-originated event this `handle_event` call is answering —
    /// the value reaches exactly the JS hook's `pushEvent(event, payload, callback)`
    /// that sent it, as `callback`'s argument. A no-op (silently dropped) when the
    /// event that's being handled didn't come from a hook's `pushEvent` (a plain
    /// `rush-click`, say): there is no callback on the other end to deliver to.
    /// Only meaningful from `handle_event` — `mount` and `handle_info` have no
    /// incoming event to answer, so the connection loop discards whatever this
    /// queues from those callbacks rather than let it sit and get misdelivered as
    /// the answer to some later, unrelated hook event. `payload` is serialized
    /// with `serde_json`; a value that fails to serialize (e.g. a map with
    /// non-string keys) is dropped the same way — silently, since a reply is
    /// best-effort feedback, not something a handler's control flow should depend
    /// on succeeding.
    pub fn reply(&mut self, payload: impl Serialize) {
        if let Ok(value) = serde_json::to_value(payload) {
            self.reply = Some(value);
        }
    }

    /// Take the reply queued during this callback, if any.
    pub(crate) fn take_reply(&mut self) -> Option<Value> {
        self.reply.take()
    }

    /// Push `event`/`payload` to every JS hook on this view that registered
    /// `this.handleEvent(event, callback)` for this exact event name — the server
    /// → hook direction (the reverse of a hook's own `pushEvent`, which is hook →
    /// server). Unlike [`reply`](Self::reply), this isn't tied to answering one
    /// particular incoming event: call it from `mount`, `handle_event`, or
    /// `handle_info` to notify the browser's hooks of something that happened
    /// server-side (new chart data arrived over pub/sub, say). Multiple calls in
    /// one callback all ship, each as its own frame, in call order. A `payload`
    /// that fails to serialize is dropped silently, like `reply`.
    pub fn push_event(&mut self, event: impl Into<String>, payload: impl Serialize) {
        if let Ok(value) = serde_json::to_value(payload) {
            self.push_events.push((event.into(), value));
        }
    }

    /// Take the push-events queued during this callback (drained by `push_render`
    /// into one `PushEvent` frame per entry).
    pub(crate) fn take_push_events(&mut self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.push_events)
    }

    /// Declare a named upload slot with `config` limits — usually called from
    /// `mount`. The client learns about it (and receives the signed ticket it
    /// needs to actually upload a file) from a frame the connection loop
    /// sends right after this callback returns; there's nothing further for
    /// the view to do beyond rendering the matching `rush-upload="name"` (and
    /// optionally `rush-drop-target="name"`) markup. Calling this again for a
    /// `name` that's already declared replaces its config and clears any
    /// entries already stored under it (a client mid-upload against the old
    /// config would get a ticket-mismatch rejection at completion time
    /// anyway, so there's nothing to preserve).
    pub fn allow_upload(&mut self, name: impl Into<String>, config: UploadConfig) {
        self.uploads.insert(
            name.into(),
            UploadSlot {
                config,
                ticket: String::new(),
                entries: Vec::new(),
            },
        );
    }

    /// The config an upload slot was declared with, or `None` if `name` was
    /// never passed to [`allow_upload`](Self::allow_upload) this connection.
    pub fn upload_config(&self, name: &str) -> Option<&UploadConfig> {
        self.uploads.get(name).map(|slot| &slot.config)
    }

    /// The signed ticket the client needs to present when uploading to this
    /// slot — `None` until the connection loop has minted and announced it
    /// (always true by the time a view's own `render`/subsequent callbacks
    /// run; only possibly `None` if read synchronously right after
    /// [`allow_upload`](Self::allow_upload) in the same callback that
    /// declared it, or if `name` was never declared at all).
    pub fn upload_ticket(&self, name: &str) -> Option<&str> {
        self.uploads
            .get(name)
            .map(|slot| slot.ticket.as_str())
            .filter(|ticket| !ticket.is_empty())
    }

    /// Files successfully stored through this slot so far this connection, in
    /// the order their completions arrived. Empty (never `None`) for an
    /// undeclared slot, so a view can iterate it unconditionally when
    /// rendering an entries list.
    pub fn uploaded_entries(&self, name: &str) -> &[UploadEntry] {
        self.uploads
            .get(name)
            .map(|slot| slot.entries.as_slice())
            .unwrap_or(&[])
    }

    /// Drop every entry recorded so far for `name` — call this after your own
    /// `handle_event` has done whatever it needed with
    /// [`uploaded_entries`](Self::uploaded_entries) (attached them to a
    /// record, moved them to permanent storage, …), the "consume" half of the
    /// upload lifecycle. A no-op for an undeclared slot.
    ///
    /// Consuming entries also retires the slot's ticket: the upload route
    /// only lets a ticket store the `max_entries` files it granted (see
    /// `crate::upload_budget`), so the connection loop mints and announces a
    /// fresh one right after this callback returns, giving the visitor their
    /// next `max_entries` for the next round. Only *actually* clearing
    /// something retires the ticket — clearing an already-empty slot doesn't,
    /// so a view that calls this on every event can't hand out grant after
    /// grant for uploads nobody ever completed.
    pub fn clear_uploads(&mut self, name: &str) {
        if let Some(slot) = self.uploads.get_mut(name)
            && !slot.entries.is_empty()
        {
            slot.entries.clear();
            slot.ticket.clear();
        }
    }

    /// Every declared slot's name and config, for the connection loop to mint
    /// and announce tickets for after `mount` (or any other callback) returns.
    pub(crate) fn upload_slots(&self) -> impl Iterator<Item = (&str, &UploadConfig)> {
        self.uploads
            .iter()
            .map(|(name, slot)| (name.as_str(), &slot.config))
    }

    /// Whether `name` has been declared but has no ticket yet — what the
    /// connection loop scans for after each callback to know which slots
    /// still need a ticket minted and announced.
    pub(crate) fn needs_upload_ticket(&self, name: &str) -> bool {
        self.uploads
            .get(name)
            .is_some_and(|slot| slot.ticket.is_empty())
    }

    /// Set the signed ticket for a declared slot (minted by the connection
    /// loop, which alone holds the signing secret). A no-op if `name` isn't
    /// (or is no longer) declared.
    pub(crate) fn set_upload_ticket(&mut self, name: &str, ticket: String) {
        if let Some(slot) = self.uploads.get_mut(name) {
            slot.ticket = ticket;
        }
    }

    /// Record a file as stored under `name`, once the connection loop has
    /// verified its completion ticket. Returns `false` (recording nothing) if
    /// `name` isn't declared or is already at its `max_entries` cap — the
    /// caller treats that as a rejection worth telling the client about, the
    /// same "the server, not just the browser, enforces this" stance
    /// `max_size`/`accept` already take.
    pub(crate) fn record_upload_entry(&mut self, name: &str, entry: UploadEntry) -> bool {
        match self.uploads.get_mut(name) {
            Some(slot) if slot.entries.len() < slot.config.max_entries => {
                slot.entries.push(entry);
                true
            }
            _ => false,
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        // Stop *all* forwarder tasks when the connection ends — without this every
        // closed socket would leak one task per subscription.
        for handle in self.forwarders.values() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::shared;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn the_socket_reads_the_zone_and_clock_of_the_app() {
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(PubSub::new(), tx, Session::empty());
        // No repo: UTC and the system clock.
        assert!(sock.time_zone().is_utc());
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let clock = onrush_core::Clock::for_test();
        repo.use_clock(clock.clone());
        repo.use_time_zone(onrush_core::time::TimeZone::parse("Europe/Warsaw").unwrap());
        sock.set_repo(repo);
        // 2026-12-09 23:30 UTC is already 2026-12-10 in Warsaw.
        clock.set(1_796_859_000);
        assert_eq!(sock.time_zone().name(), "Europe/Warsaw");
        assert_eq!(sock.clock().now_secs(), 1_796_859_000);
        assert_eq!(sock.today().date(), "2026-12-10");
    }

    #[tokio::test]
    async fn redirect_refuses_a_script_scheme() {
        // The client calls `location.assign(to)`, which runs `javascript:` as script.
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(PubSub::new(), tx, Session::empty());
        for bad in [
            "javascript:alert(1)",
            " JaVa\tScript:x",
            "js:alert(1)",
            "data:text/html,x",
        ] {
            sock.redirect(bad);
            assert_eq!(sock.take_redirect().as_deref(), Some("/"), "{bad:?}");
        }
        sock.redirect("/posts/1?x=javascript:y");
        assert_eq!(
            sock.take_redirect().as_deref(),
            Some("/posts/1?x=javascript:y")
        );
    }

    #[tokio::test]
    async fn broadcast_is_gated_by_policy() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let _listener = ps.subscribe("room"); // someone to receive
        let mut sock = Socket::new(ps.clone(), tx, Session::empty());

        // No policy → allow-all: the broadcast reaches the listener.
        assert_eq!(sock.broadcast("room", b"x".to_vec()), 1);

        // Deny broadcasts: the call is a no-op that returns 0.
        sock.set_policy(Some(shared(|_: &Actor, _: &str, a: TopicAction| {
            a != TopicAction::Broadcast
        })));
        assert_eq!(sock.broadcast("room", b"y".to_vec()), 0);
    }

    #[tokio::test]
    async fn denied_subscribe_receives_nothing() {
        let ps = PubSub::new();
        let (tx, mut rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps.clone(), tx, Session::empty());
        // Allow every topic except "secret".
        sock.set_policy(Some(shared(|_: &Actor, topic: &str, _: TopicAction| {
            topic != "secret"
        })));

        // A denied subscribe installs no forwarder, so a later broadcast isn't delivered:
        // a bounded wait for a message must time out.
        sock.subscribe("secret");
        assert!(!sock.is_subscribed("secret"));
        ps.broadcast("secret", b"hi".to_vec());
        assert!(
            timeout(Duration::from_millis(200), rx.recv())
                .await
                .is_err()
        );

        // An allowed topic still forwards — wait up to a generous bound, returning as soon
        // as it arrives (deterministic, no fixed sleep). The delivery carries its topic.
        sock.subscribe("public");
        ps.broadcast("public", b"yo".to_vec());
        let (topic, got) = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("message delivered within the timeout")
            .expect("channel open");
        assert_eq!(&*topic, "public");
        assert_eq!(got, b"yo".to_vec());
    }

    #[tokio::test]
    async fn repeat_subscribe_is_a_noop() {
        let ps = PubSub::new();
        let (tx, mut rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps.clone(), tx, Session::empty());
        sock.subscribe("room");
        sock.subscribe("room"); // previously: a second forwarder → duplicate delivery
        assert_eq!(sock.subscription_count(), 1);

        ps.broadcast("room", b"once".to_vec());
        let _ = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("first delivery")
            .expect("channel open");
        // Exactly one delivery: a second recv must time out.
        assert!(
            timeout(Duration::from_millis(200), rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn unsubscribe_stops_delivery_and_frees_budget() {
        let ps = PubSub::new();
        let (tx, mut rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps.clone(), tx, Session::empty());
        sock.subscribe("room:old");
        assert!(sock.is_subscribed("room:old"));

        assert!(sock.unsubscribe("room:old"));
        assert!(!sock.is_subscribed("room:old"));
        assert_eq!(sock.subscription_count(), 0);
        assert!(!sock.unsubscribe("room:old")); // already gone

        // Give the aborted forwarder a moment to wind down, then prove silence.
        tokio::time::sleep(Duration::from_millis(20)).await;
        ps.broadcast("room:old", b"ghost".to_vec());
        assert!(
            timeout(Duration::from_millis(200), rx.recv())
                .await
                .is_err()
        );

        // The budget is freed: a new subscribe works and delivers.
        sock.subscribe("room:new");
        ps.broadcast("room:new", b"hello".to_vec());
        let (topic, msg) = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("delivered")
            .expect("open");
        assert_eq!(&*topic, "room:new");
        assert_eq!(msg, b"hello".to_vec());
    }

    #[tokio::test]
    async fn subscriptions_are_capped_per_socket() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps.clone(), tx, Session::empty());

        // Subscribe past the cap to distinct topics.
        for i in 0..(MAX_SUBSCRIPTIONS + 5) {
            sock.subscribe(&format!("t{i}"));
        }
        assert_eq!(sock.subscription_count(), MAX_SUBSCRIPTIONS);

        // A within-cap topic installed a forwarder (one broadcast receiver).
        assert_eq!(ps.broadcast("t0", b"x".to_vec()), 1);
        // A topic requested past the cap was ignored — no subscriber, so no receiver.
        assert_eq!(
            ps.broadcast(&format!("t{}", MAX_SUBSCRIPTIONS + 1), b"x".to_vec()),
            0
        );
    }

    #[tokio::test]
    async fn stream_ops_queue_and_drain_in_order() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps, tx, Session::empty());

        sock.stream_append("msgs", "m1", "<li id=\"m1\">a</li>");
        sock.stream_prepend("msgs", "m2", "<li id=\"m2\">b</li>");
        sock.stream_delete("msgs", "m0");
        sock.stream_reset("other");

        let ops = sock.take_stream_ops();
        assert_eq!(ops.len(), 4);
        assert!(matches!(&ops[0], StreamOp::Insert { id, at: StreamAt::End, .. } if id == "m1"));
        assert!(matches!(&ops[1], StreamOp::Insert { id, at: StreamAt::Start, .. } if id == "m2"));
        assert!(matches!(&ops[2], StreamOp::Delete { id, .. } if id == "m0"));
        assert!(matches!(&ops[3], StreamOp::Reset { container } if container == "other"));

        // Draining is exhaustive: a second take is empty.
        assert!(sock.take_stream_ops().is_empty());
    }

    #[test]
    fn push_patch_and_replace_patch_queue_the_right_tuple() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps.clone(), tx.clone(), Session::empty());

        sock.push_patch("/posts?page=2");
        assert_eq!(
            sock.take_patch(),
            Some(("/posts?page=2".to_string(), false))
        );
        // Draining is exhaustive, like take_redirect/take_stream_ops.
        assert_eq!(sock.take_patch(), None);

        sock.replace_patch("/search?q=abc");
        assert_eq!(sock.take_patch(), Some(("/search?q=abc".to_string(), true)));
    }

    #[test]
    fn a_second_patch_call_overwrites_the_first() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps, tx, Session::empty());

        sock.push_patch("/first");
        sock.replace_patch("/second");
        // Like redirect, the last call in a callback wins — no queue.
        assert_eq!(sock.take_patch(), Some(("/second".to_string(), true)));
    }

    #[test]
    fn reply_queues_and_a_second_call_overwrites_the_first() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps, tx, Session::empty());

        assert_eq!(sock.take_reply(), None); // nothing queued yet

        sock.reply(serde_json::json!({"ok": true}));
        // Like redirect/patch, the last call in a callback wins — no queue.
        sock.reply(serde_json::json!({"ok": false}));
        assert_eq!(sock.take_reply(), Some(serde_json::json!({"ok": false})));
        // Draining is exhaustive: a second take is empty.
        assert_eq!(sock.take_reply(), None);
    }

    #[test]
    fn push_event_accumulates_in_call_order() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps, tx, Session::empty());

        sock.push_event("chart:zoom", serde_json::json!({"level": 2}));
        sock.push_event("chart:data", serde_json::json!([1, 2, 3]));

        let events = sock.take_push_events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, "chart:zoom");
        assert_eq!(events[0].1, serde_json::json!({"level": 2}));
        assert_eq!(events[1].0, "chart:data");
        assert_eq!(events[1].1, serde_json::json!([1, 2, 3]));

        // Draining is exhaustive: a second take is empty.
        assert!(sock.take_push_events().is_empty());
    }

    #[test]
    fn allow_upload_needs_a_ticket_before_the_client_can_learn_about_it() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps, tx, Session::empty());

        assert!(sock.upload_config("avatar").is_none());
        sock.allow_upload("avatar", UploadConfig::default());
        assert_eq!(sock.upload_config("avatar"), Some(&UploadConfig::default()));
        // No ticket minted yet — the connection loop hasn't run set_upload_ticket.
        assert!(sock.upload_ticket("avatar").is_none());
        assert!(sock.needs_upload_ticket("avatar"));

        sock.set_upload_ticket("avatar", "tok123".to_string());
        assert_eq!(sock.upload_ticket("avatar"), Some("tok123"));
        assert!(!sock.needs_upload_ticket("avatar"));
    }

    #[test]
    fn set_upload_ticket_on_an_undeclared_slot_is_a_noop() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps, tx, Session::empty());
        sock.set_upload_ticket("ghost", "tok".to_string());
        assert!(sock.upload_ticket("ghost").is_none());
        assert!(!sock.needs_upload_ticket("ghost")); // undeclared, not "needing" anything
    }

    #[test]
    fn record_upload_entry_respects_max_entries_and_unknown_slots() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps, tx, Session::empty());

        let entry = |r: &str| UploadEntry {
            entry_ref: r.to_string(),
            filename: "cat.png".to_string(),
            content_type: "image/png".to_string(),
            size: 10,
            key: format!("k-{r}"),
        };

        // An unknown slot records nothing.
        assert!(!sock.record_upload_entry("avatar", entry("e1")));
        assert!(sock.uploaded_entries("avatar").is_empty());

        sock.allow_upload(
            "avatar",
            UploadConfig {
                max_entries: 2,
                ..Default::default()
            },
        );
        assert!(sock.record_upload_entry("avatar", entry("e1")));
        assert!(sock.record_upload_entry("avatar", entry("e2")));
        // Past the cap: rejected, not silently accepted.
        assert!(!sock.record_upload_entry("avatar", entry("e3")));

        let entries = sock.uploaded_entries("avatar");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].entry_ref, "e1");
        assert_eq!(entries[1].entry_ref, "e2");
    }

    #[test]
    fn clear_uploads_empties_entries_but_keeps_the_slot_declared() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps, tx, Session::empty());
        sock.allow_upload("avatar", UploadConfig::default());
        sock.set_upload_ticket("avatar", "tok1".to_string());
        sock.record_upload_entry(
            "avatar",
            UploadEntry {
                entry_ref: "e1".to_string(),
                filename: "cat.png".to_string(),
                content_type: "image/png".to_string(),
                size: 10,
                key: "k1".to_string(),
            },
        );
        assert_eq!(sock.uploaded_entries("avatar").len(), 1);

        sock.clear_uploads("avatar");
        assert!(sock.uploaded_entries("avatar").is_empty());
        // The slot itself (and its config) stays declared — only entries clear.
        assert!(sock.upload_config("avatar").is_some());
        // Its ticket is retired, though: that ticket has spent part of the
        // upload route's per-ticket entry budget, so consuming the entries has
        // to earn the visitor a fresh one for the next round.
        assert!(sock.upload_ticket("avatar").is_none());
        assert!(sock.needs_upload_ticket("avatar"));

        // Clearing a slot that had nothing to clear keeps its ticket: a view
        // calling this on every event mustn't mint grant after grant.
        sock.set_upload_ticket("avatar", "tok2".to_string());
        sock.clear_uploads("avatar");
        assert_eq!(sock.upload_ticket("avatar"), Some("tok2"));

        // A no-op on an undeclared slot, not a panic.
        sock.clear_uploads("ghost");
    }

    #[test]
    fn upload_slots_lists_every_declared_slot() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps, tx, Session::empty());
        sock.allow_upload("avatar", UploadConfig::default());
        sock.allow_upload(
            "resume",
            UploadConfig {
                max_entries: 1,
                max_size: 1024,
                accept: vec![".pdf".to_string()],
            },
        );
        let mut names: Vec<&str> = sock.upload_slots().map(|(name, _)| name).collect();
        names.sort();
        assert_eq!(names, vec!["avatar", "resume"]);
    }

    #[test]
    fn reallowing_an_upload_slot_resets_its_ticket_and_entries() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps, tx, Session::empty());
        sock.allow_upload("avatar", UploadConfig::default());
        sock.set_upload_ticket("avatar", "tok1".to_string());
        sock.record_upload_entry(
            "avatar",
            UploadEntry {
                entry_ref: "e1".to_string(),
                filename: "cat.png".to_string(),
                content_type: "image/png".to_string(),
                size: 10,
                key: "k1".to_string(),
            },
        );

        // Re-declaring the slot (a view calling allow_upload again, e.g. on a
        // re-mount) starts it fresh — a stale ticket from the old config must
        // not linger and pass as valid for a new one.
        sock.allow_upload("avatar", UploadConfig::default());
        assert!(sock.upload_ticket("avatar").is_none());
        assert!(sock.uploaded_entries("avatar").is_empty());
    }

    #[tokio::test]
    async fn drop_aborts_every_forwarder() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps.clone(), tx, Session::empty());
        sock.subscribe("a");
        sock.subscribe("b");
        drop(sock);
        // Aborts are async; give them a beat, then confirm no receivers remain.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(ps.broadcast("a", b"x".to_vec()), 0);
        assert_eq!(ps.broadcast("b", b"x".to_vec()), 0);
    }

    // ---- change notices -------------------------------------------------------------

    use onrush_orm::toasty;

    #[derive(Clone, toasty::Model, onrush_orm::Resource)]
    struct Item {
        #[key]
        #[auto]
        id: onrush_orm::uuid::Uuid,
        title: String,
    }

    #[derive(Clone, toasty::Model, onrush_orm::Resource)]
    struct Shelf {
        #[key]
        #[auto]
        id: onrush_orm::uuid::Uuid,
        name: String,
        #[has_many]
        books: onrush_orm::HasMany<Book>,
    }

    #[derive(Clone, toasty::Model, onrush_orm::Resource)]
    struct Book {
        #[key]
        #[auto]
        id: onrush_orm::uuid::Uuid,
        title: String,
        #[rush(parent)]
        #[index]
        shelf_id: onrush_orm::uuid::Uuid,
        #[belongs_to(key = shelf_id, references = id)]
        shelf: onrush_orm::BelongsTo<Shelf>,
    }

    #[tokio::test]
    async fn child_change_subscriptions_follow_one_parent_and_the_bulk_topic() {
        let ps = PubSub::new();
        let (tx, mut rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps.clone(), tx, Session::empty());
        let shelf = onrush_orm::uuid::Uuid::now_v7();
        assert!(sock.subscribe_child_changes::<Book>(shelf));
        assert!(
            sock.subscribe_child_changes::<Book>(shelf),
            "repeat is a no-op"
        );
        assert_eq!(sock.subscription_count(), 2, "parent + bulk");
        let topic = format!("rush:changed:books:in:{shelf}");
        assert_eq!(ps.subscriber_count(&topic), 1);
        ps.broadcast(&topic, b"x".to_vec());
        let (got, _) = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&*got, topic);
        // Another parent's topic is not ours.
        ps.broadcast(
            &format!("rush:changed:books:in:{}", onrush_orm::uuid::Uuid::now_v7()),
            b"x".to_vec(),
        );
        assert!(timeout(Duration::from_millis(50), rx.recv()).await.is_err());
        assert!(sock.unsubscribe_child_changes::<Book>(shelf));
        assert_eq!(sock.subscription_count(), 0);
        // The raw spelling stays refused.
        sock.subscribe(&topic);
        assert_eq!(sock.subscription_count(), 0);
    }

    #[tokio::test]
    async fn a_raw_subscribe_or_broadcast_on_the_reserved_prefix_is_refused_under_allow_all() {
        let ps = PubSub::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps.clone(), tx, Session::empty());
        // No policy installed at all: allow-all.
        sock.subscribe("rush:changed:items");
        sock.subscribe("rush:changed:items:bulk");
        assert_eq!(sock.subscription_count(), 0);
        assert_eq!(ps.subscriber_count("rush:changed:items"), 0);
        // A real subscriber on the topic must not hear a view's forged broadcast.
        let mut real = ps.subscribe("rush:changed:items");
        assert_eq!(sock.broadcast("rush:changed:items", b"forged".to_vec()), 0);
        assert!(
            timeout(Duration::from_millis(50), real.recv())
                .await
                .is_err(),
            "nothing was published"
        );
        // An unreserved topic is untouched.
        sock.subscribe("room:1");
        assert_eq!(sock.subscription_count(), 1);
    }

    #[tokio::test]
    async fn the_typed_helpers_subscribe_and_deliver_and_count_two_for_a_record() {
        let ps = PubSub::new();
        let (tx, mut rx) = mpsc::channel(8);
        let mut sock = Socket::new(ps.clone(), tx, Session::empty());
        assert!(sock.subscribe_changes::<Item>());
        assert!(sock.subscribe_changes::<Item>(), "repeat is a no-op");
        assert_eq!(sock.subscription_count(), 1);
        let id = onrush_orm::uuid::Uuid::now_v7();
        assert!(sock.subscribe_record_changes::<Item>(id));
        assert_eq!(sock.subscription_count(), 3, "resource + record + bulk");
        ps.broadcast(
            &onrush_orm::changes::resource_topic::<Item>(),
            b"x".to_vec(),
        );
        let (topic, _) = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&*topic, "rush:changed:items");
        assert!(sock.unsubscribe_record_changes::<Item>(id));
        assert!(sock.unsubscribe_changes::<Item>());
        assert_eq!(sock.subscription_count(), 0);
    }

    #[tokio::test]
    async fn a_disconnected_socket_does_not_subscribe_to_changes() {
        let (tx, _rx) = mpsc::channel(8);
        let mut sock = Socket::new(PubSub::new(), tx, Session::empty());
        sock.set_disconnected();
        assert!(!sock.subscribe_changes::<Item>());
        assert!(!sock.subscribe_record_changes::<Item>(onrush_orm::uuid::Uuid::nil()));
        assert_eq!(sock.subscription_count(), 0);
    }

    #[tokio::test]
    async fn a_lagged_change_subscription_delivers_a_resync_notice() {
        // Capacity 2: three notices published before the forwarder runs lag it.
        let ps = PubSub::with_capacity(2);
        let (tx, mut rx) = mpsc::channel(64);
        let mut sock = Socket::new(ps.clone(), tx, Session::empty());
        assert!(sock.subscribe_changes::<Item>());
        let topic = onrush_orm::changes::resource_topic::<Item>();
        let notice = onrush_orm::ChangeNotice::new("items", onrush_orm::ChangeKind::Created);
        for _ in 0..10 {
            ps.broadcast(&topic, notice.encode());
        }
        let mut resynced = false;
        while let Ok(Some((t, bytes))) = timeout(Duration::from_millis(300), rx.recv()).await {
            let changed = onrush_orm::Changed::<Item>::from_info(&t, &bytes).expect("a notice");
            resynced |= changed.is_resync();
        }
        assert!(
            resynced,
            "a lagged forwarder must hand the view a resync notice"
        );
    }

    #[tokio::test]
    async fn a_change_notice_shed_by_a_full_info_queue_is_owed_as_a_resync() {
        // A busy view whose info queue is full of other traffic: the change notice that
        // arrives then must not vanish without a trace, or a view that re-reads only on
        // change notices stays stale.
        let ps = PubSub::new();
        let (tx, mut rx) = mpsc::channel(1);
        let mut sock = Socket::new(ps.clone(), tx.clone(), Session::empty());
        assert!(sock.subscribe_changes::<Item>());
        tx.try_send((Arc::from("room:1"), b"chat".to_vec()))
            .expect("fills the queue");
        let notice = onrush_orm::ChangeNotice::new("items", onrush_orm::ChangeKind::Created);
        ps.broadcast(
            &onrush_orm::changes::resource_topic::<Item>(),
            notice.encode(),
        );
        // Let the forwarder meet the full queue before the view drains it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (first, _) = rx.recv().await.unwrap();
        assert_eq!(&*first, "room:1");
        let (topic, bytes) = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("the shed notice is owed to the view")
            .unwrap();
        let changed = onrush_orm::Changed::<Item>::from_info(&topic, &bytes).expect("a notice");
        assert!(changed.is_resync(), "{changed:?}");
    }

    #[tokio::test]
    async fn another_topic_keeps_skipping_lag_without_a_synthetic_message() {
        let ps = PubSub::with_capacity(2);
        let (tx, mut rx) = mpsc::channel(64);
        let mut sock = Socket::new(ps.clone(), tx, Session::empty());
        sock.subscribe("room:1");
        for i in 0..10u8 {
            ps.broadcast("room:1", vec![i]);
        }
        while let Ok(Some((_, bytes))) = timeout(Duration::from_millis(300), rx.recv()).await {
            assert_ne!(bytes, Vec::<u8>::new());
            assert_eq!(bytes.len(), 1, "only real messages: {bytes:?}");
        }
    }
}
