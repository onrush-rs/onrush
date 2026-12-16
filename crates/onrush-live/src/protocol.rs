//! The wire protocol between the browser client and the live views — **v2,
//! multiplexed**: one WebSocket per page, every live view on it.
//!
//! Messages are small JSON objects tagged with a `t` field. The client half lives
//! in `onrush_view::layout::LIVE_CLIENT_JS`; keep the two in sync (the layout's
//! tests assert the client handles every [`Outgoing`] variant by name).
//!
//! ## Instance refs
//!
//! Each `[data-rush-live]` element joins the shared socket with a client-generated
//! instance **ref** (an opaque string, unique per page). Every frame in both
//! directions carries the ref it belongs to ([`Incoming::Join`],
//! [`Incoming::Event`], [`Incoming::Leave`]; [`Outgoing::Render`],
//! [`Outgoing::Redirect`], [`Outgoing::Error`]) so one connection serves N views
//! without ambiguity. Only the keepalive pair ([`Incoming::Ping`] /
//! [`Outgoing::Pong`]) is connection-level.
//!
//! ## Per-ref errors (what v1's close codes became)
//!
//! v1 refused a join by closing the whole socket with a `44xx` close code. With
//! multiplexing, a refused join must not take down the page's *other* views, so
//! the same codes now ride a **per-ref** [`Outgoing::Error`] frame:
//!
//! - `fatal: true` + a code in `4400..4500` (see the `ERR_*` constants): retrying
//!   this join can never succeed (invalid CSRF, tampered params, unknown view).
//!   The client marks the ref dead — it is never re-joined, not even after a
//!   reconnect — while the socket and every other view keep working.
//! - `fatal: false` + [`ERR_MOUNT_FAILED`]: the view's `mount` panicked, which may
//!   be transient (database down). The client retries *that ref's* join with
//!   backoff over the healthy socket. (v1 closed the socket with code 1011 here.)
//! - `fatal: false`, no code: a dev-only diagnostic (unhandled event, handler
//!   panic) — logged and badged, no retry semantics.
//!
//! The `reason` text is populated in dev and empty in prod — exactly the
//! information v1's close frames carried (code always, reason dev-only).
//!
//! The whole socket still closes for **protocol violations** (an unparseable
//! frame closes with [`CLOSE_PROTOCOL_ERROR`]) and transport problems; both are
//! retried by the client with backoff, re-joining every live element.

use serde::{Deserialize, Serialize};

/// Join was rejected and retrying with the same frame cannot succeed (generic).
/// Rides a fatal per-ref [`Outgoing::Error`] frame.
pub const ERR_REJECTED: u16 = 4400;
/// The CSRF token or the signed mount params failed verification.
pub const ERR_FORBIDDEN: u16 = 4403;
/// The requested view name is not registered.
pub const ERR_UNKNOWN_VIEW: u16 = 4404;
/// The view's `mount` panicked — possibly transient, so this one is **not** fatal:
/// the client re-joins the ref with backoff. (Mirrors v1's retryable 1011 close.)
pub const ERR_MOUNT_FAILED: u16 = 1011;
/// Close code for a protocol violation (an unparseable frame): the only failure
/// that still takes the whole socket, since a peer speaking the wrong protocol
/// can't be trusted with any ref. RFC 6455's standard "protocol error" code.
pub const CLOSE_PROTOCOL_ERROR: u16 = 1002;
/// Close code sent to every open socket when the server begins shutting down
/// (RFC 6455 "going away"). Not an error: the client reconnects with its ordinary
/// backoff, to the next process.
pub const CLOSE_GOING_AWAY: u16 = 1001;
/// Close code for a connection whose session stopped being valid *after* it was
/// established — the app revoked it (a password change, "log out everywhere", an
/// admin killing an account). Whole-socket, because identity is a property of the
/// connection rather than of any one joined ref.
///
/// The client treats this differently from every other close: it reloads the page
/// rather than silently re-joining its views. A soft re-join would re-mount them as
/// an anonymous visitor inside a page whose *surrounding* HTML — the nav bar, the
/// user menu — was rendered for the identity that just went away, which reads as
/// "still logged in, but everything is empty". The reload goes through the ordinary
/// reconnect backoff, so a mass revocation can't turn into a synchronized reload
/// storm.
pub const CLOSE_SESSION_REVOKED: u16 = 4401;

/// A message arriving from the browser.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Incoming {
    /// Sent once per live element to (re)mount its view on this connection.
    Join {
        /// The client-generated instance ref naming this element on the shared
        /// socket. Required: a join without one is a protocol violation.
        r#ref: String,
        /// The registered name of the view to mount.
        view: String,
        /// The session's CSRF/authenticity token, read by the client from the live
        /// element's `data-rush-csrf` attribute. The server verifies it against the
        /// session loaded from the cookie before mounting, so a cross-site socket (which
        /// can't read the token out of the app's same-origin DOM) can't mount a view.
        /// Defaults to empty when absent, which fails verification — a clean reject.
        #[serde(default)]
        csrf: String,
        /// The mount params, verbatim from the element's `data-rush-params` attribute:
        /// the exact JSON string `live_container` rendered. The server verifies its digest
        /// against the grant `live_container` stored in the (HMAC-signed) session before
        /// parsing — so a client can present params the server rendered for it, but
        /// cannot mint or modify them. Absent means "no params" (`Value::Null`).
        #[serde(default)]
        params: Option<String>,
        /// The element's `data-rush-params-sig`: a stateless HMAC over
        /// `(view, params, CSRF token)`. Accepted as an alternative to the session
        /// grant, so mounts added after the socket opened still verify.
        #[serde(default)]
        params_sig: Option<String>,
        /// The element's `data-rush-locale`: the language tag of the request that rendered the
        /// container. The signature (or the grant) covers it with the params, so the client
        /// cannot change it. Absent means the view has no locale (English).
        #[serde(default)]
        locale: Option<String>,
    },
    /// A DOM event the user triggered (click, input, submit), routed by the
    /// `rush-click` / `rush-input` / `rush-submit` attributes — **or** an event a
    /// client-side JS hook pushed via `this.pushEvent(...)`, distinguished by
    /// `hook_ref`.
    Event {
        /// Which joined view the event belongs to.
        r#ref: String,
        /// The event name the view's `handle_event` switches on.
        event: String,
        /// Arbitrary event payload (form fields, input value, `rush-value-*` data).
        #[serde(default)]
        payload: serde_json::Value,
        /// Present when this event was pushed by a JS hook's `this.pushEvent(event,
        /// payload, callback)` rather than a `rush-*` DOM binding: an opaque,
        /// client-generated id correlating the eventual [`Outgoing::Reply`] back to
        /// the hook's callback. A handler that calls
        /// [`Socket::reply`](crate::Socket::reply) only has it delivered when this
        /// is present — a plain `rush-click` has nowhere to route a reply to.
        #[serde(default)]
        hook_ref: Option<String>,
    },
    /// The element left the DOM: drop its view (and the view's pub/sub
    /// subscriptions) without touching the connection's other views.
    Leave {
        /// Which joined view to drop. Unknown refs are ignored (the leave may race
        /// a server-side teardown).
        r#ref: String,
    },
    /// The browser finished `POST`ing a file to `/live/uploads` for one of this
    /// view's declared upload slots ([`Socket::allow_upload`](crate::Socket::allow_upload)).
    /// `ticket` is the signed completion certificate that route returned — the
    /// connection loop verifies it (see `crate::upload_grant`) before trusting
    /// anything about the claimed entry, so a client can't assert that some
    /// key it never actually stored belongs to its own upload slot.
    UploadComplete {
        /// Which joined view this upload belongs to.
        r#ref: String,
        /// The upload slot's name — cross-checked against the ticket's own
        /// embedded name, not trusted on its own.
        name: String,
        /// The signed completion ticket from `POST /live/uploads`'s response.
        ticket: String,
    },
    /// Client keepalive — **connection-level**, one per socket regardless of how
    /// many views are joined. The browser can't send protocol-level WebSocket pings
    /// from JS, so the client sends this application-level frame every ~30s to keep
    /// idle proxies from reaping the connection; the server answers
    /// [`Outgoing::Pong`].
    Ping,
}

/// A message sent to the browser.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Outgoing {
    /// Morph one view's DOM to match this HTML.
    Render {
        /// The joined view this render belongs to.
        r#ref: String,
        /// The freshly-rendered HTML for the view's container.
        html: String,
    },
    /// Apply per-item operations to one or more stream containers in a view,
    /// **without** re-sending the whole list. A view marks a container
    /// `rush-stream` (its children are then owned by these ops, not by
    /// [`Render`](Self::Render) morphs) and calls
    /// [`Socket::stream_append`](crate::Socket::stream_append) /
    /// [`stream_prepend`](crate::Socket::stream_prepend) /
    /// [`stream_delete`](crate::Socket::stream_delete) /
    /// [`stream_reset`](crate::Socket::stream_reset); the ops accumulated in one
    /// callback ride a single frame. This is the O(1)-per-change path a full
    /// render can't be — one `<li>` on the wire, not the entire container.
    Stream {
        /// The joined view these ops target.
        r#ref: String,
        /// The ordered operations to apply.
        ops: Vec<StreamOp>,
    },
    /// Tell the browser to navigate elsewhere (`location.assign`). Navigation is
    /// page-wide, so the server closes the connection right after sending this.
    Redirect {
        /// The view whose callback requested the redirect.
        r#ref: String,
        /// The destination URL.
        to: String,
    },
    /// Update the browser's address bar to `to` via `history.pushState` (or
    /// `replaceState` when `replace` is true) **without** navigating — the
    /// connection and every joined view stay alive. Call after updating the
    /// view's own state (e.g. paging a [`Stream`](Self::Stream)) so the URL
    /// reflects what's on screen. Unlike [`Redirect`](Self::Redirect), the
    /// client does not reload — it rewrites history and remembers that a
    /// future reconnect must not replay the stale original params.
    Patch {
        /// The view whose callback requested the patch.
        r#ref: String,
        /// The new URL for the address bar. Must be a same-origin, relative
        /// URL (path + optional query/hash) — `history.pushState` throws on
        /// cross-origin absolute URLs, and there is no reason for a patch
        /// target to leave the app. Not validated at runtime — same trust
        /// model as [`Redirect::to`](Self::Redirect), whose destination is
        /// equally unchecked.
        to: String,
        /// `true` for `history.replaceState` (no new history entry — e.g.
        /// search-as-you-type); `false` for `history.pushState`.
        replace: bool,
    },
    /// A per-ref failure — see the [module docs](self) for the fatal/code matrix.
    /// Join-level failures (the v1 close-code replacements) are sent in every
    /// environment with the `reason` redacted outside dev; code-less diagnostics
    /// (unhandled event, handler panic) are sent in dev only.
    Error {
        /// The view the failure belongs to.
        r#ref: String,
        /// The `ERR_*` code for join-level failures; `None` for dev diagnostics.
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<u16>,
        /// Human-readable description — populated in dev, empty in prod.
        reason: String,
        /// `true` when rejoining this ref can never succeed (bad CSRF, tampered
        /// params, unknown view): the client kills the ref for good (and shows an
        /// error box when a reason is present). `false` is recoverable: retried
        /// (with a code) or merely badged (without).
        fatal: bool,
    },
    /// Reply to one hook-originated [`Incoming::Event`] (a `this.pushEvent(event,
    /// payload, callback)` call): delivered only to that call's callback, not
    /// broadcast to every hook on the view. Sent only when the event carried a
    /// `hook_ref` **and** the handler called [`Socket::reply`](crate::Socket::reply)
    /// — an event with no `hook_ref` (a plain `rush-click`) has no reply channel,
    /// and a handler that never replies sends nothing back.
    Reply {
        /// The joined view the reply belongs to.
        r#ref: String,
        /// Echoes the [`Incoming::Event::hook_ref`] this reply answers.
        hook_ref: String,
        /// The value passed to `Socket::reply`.
        payload: serde_json::Value,
    },
    /// Server-initiated push to **every** JS hook on this view that registered
    /// `this.handleEvent(event, callback)` for `event` — queued by
    /// [`Socket::push_event`](crate::Socket::push_event) from any callback
    /// (`mount`, `handle_event`, `handle_info`), not just in reply to a hook's own
    /// `pushEvent`. This is the server → hook direction; [`Reply`](Self::Reply) is
    /// the hook → server reply direction.
    PushEvent {
        /// The joined view this push belongs to.
        r#ref: String,
        /// The event name hooks match on in `this.handleEvent(event, ...)`.
        event: String,
        /// The value passed to `Socket::push_event`.
        payload: serde_json::Value,
    },
    /// Announces upload slots this view declared via
    /// [`Socket::allow_upload`](crate::Socket::allow_upload) that don't have a
    /// client-known ticket yet — sent right after any callback that declared a
    /// new one (`mount`, most commonly). The client stores each slot's ticket
    /// and config, keyed by name, for its `rush-upload`/`rush-drop-target`
    /// bindings to use; nothing in a view's `render()` HTML needs to carry a
    /// token itself, since `render` has no `Socket` to read one from.
    UploadSlots {
        /// The joined view these slots belong to.
        r#ref: String,
        /// The newly-announced slots (never empty — an empty announcement
        /// would ship no frame at all).
        slots: Vec<UploadSlotInfo>,
    },
    /// Reply to [`Incoming::Ping`].
    Pong,
}

/// One upload slot's client-facing shape, as carried by
/// [`Outgoing::UploadSlots`]. Mirrors [`crate::Socket`]'s
/// [`UploadConfig`](crate::UploadConfig) plus the signed ticket the browser
/// presents back to `POST /live/uploads`.
#[derive(Debug, Clone, Serialize)]
pub struct UploadSlotInfo {
    /// The slot's name, matching its `rush-upload`/`rush-drop-target` attribute.
    pub name: String,
    /// The signed slot ticket (see `crate::upload_grant`).
    pub ticket: String,
    /// How many files this slot accepts at once.
    pub max_entries: usize,
    /// Per-file size cap, in bytes.
    pub max_size: u64,
    /// Accepted types, HTML `accept` attribute syntax. Empty means "anything".
    pub accept: Vec<String>,
}

impl Outgoing {
    /// Serialize to the JSON text sent over the socket.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("outgoing messages are serializable")
    }
}

/// Where [`StreamOp::Insert`] places a new item in its container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamAt {
    /// Prepend — newest-first feeds.
    Start,
    /// Append — chat-style, oldest-first.
    End,
}

/// One operation on a `rush-stream` container (see [`Outgoing::Stream`]). Items
/// are addressed by their DOM `id`, so inserts are idempotent: an insert whose
/// `id` already exists morphs that item in place rather than duplicating it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum StreamOp {
    /// Insert (or, if `id` is already present, update in place) an item.
    Insert {
        /// The `id` of the stream container.
        container: String,
        /// The item's own DOM `id` — the identity used for morph/dedup/delete.
        id: String,
        /// The item's HTML (a single element whose `id` matches `id`).
        html: String,
        /// Prepend or append.
        at: StreamAt,
    },
    /// Remove the item with this `id` from the container, if present.
    Delete {
        /// The `id` of the stream container.
        container: String,
        /// The item's DOM `id`.
        id: String,
    },
    /// Remove every item from the container (e.g. switching rooms).
    Reset {
        /// The `id` of the stream container.
        container: String,
    },
}

#[cfg(test)]
mod tests {
    /// The close code is a **contract with the browser**, and the browser's half is plain
    /// JavaScript this workspace cannot execute (there is no JS engine here). What can be
    /// checked is that the two halves still name the same number: the client branches on a
    /// literal, so renumbering `CLOSE_SESSION_REVOKED` without editing `live-client.js` would
    /// otherwise turn the reload-on-revocation into a silent soft re-join — the exact failure
    /// this close code exists to prevent, reintroduced by a one-character edit.
    #[test]
    fn the_client_reloads_on_the_same_code_the_server_closes_with() {
        let js = onrush_view::layout::LIVE_CLIENT_JS;
        let branch = format!("evt.code === {}", super::CLOSE_SESSION_REVOKED);
        assert!(
            js.contains(&branch),
            "live-client.js must branch on `{branch}` — it currently doesn't, so a revoked \
             connection would silently re-join instead of reloading"
        );
    }

    /// The locale of a container is covered by its signature, so a client that does not echo
    /// `data-rush-locale` in the join is refused (4403) for every view with params. No JS engine
    /// runs here: pin that the client reads the attribute and sends the `locale` field that
    /// `Incoming::Join` parses.
    #[test]
    fn the_client_echoes_the_signed_locale_in_the_join() {
        let js = onrush_view::layout::LIVE_CLIENT_JS;
        assert!(
            js.contains("el.getAttribute('data-rush-locale')"),
            "live-client.js must read data-rush-locale"
        );
        assert!(
            js.contains("join.locale = state.locale"),
            "live-client.js must send `locale` in the join frame"
        );
        let msg: super::Incoming =
            serde_json::from_str(r#"{"t":"join","ref":"r1","view":"v","csrf":"c","locale":"pl"}"#)
                .unwrap();
        assert!(matches!(
            msg,
            super::Incoming::Join { locale: Some(ref l), .. } if l == "pl"
        ));
    }

    use super::*;

    #[test]
    fn parse_join_with_ref_and_csrf() {
        let msg: Incoming =
            serde_json::from_str(r#"{"t":"join","ref":"r1","view":"counter","csrf":"tok123"}"#)
                .unwrap();
        assert!(matches!(
            msg,
            Incoming::Join { r#ref, view, csrf, params, .. }
                if r#ref == "r1" && view == "counter" && csrf == "tok123" && params.is_none()
        ));
    }

    #[test]
    fn join_without_ref_is_a_parse_error() {
        // The ref names the instance on the shared socket; a v1-style join without
        // one cannot be routed, so it must fail to parse (the connection loop then
        // treats it as a protocol violation and closes).
        assert!(serde_json::from_str::<Incoming>(r#"{"t":"join","view":"counter"}"#).is_err());
    }

    #[test]
    fn parse_join_without_csrf_defaults_empty() {
        // An old/forged client that omits the token still parses, but with an empty token
        // that fails verification — so the server rejects it rather than erroring.
        let msg: Incoming =
            serde_json::from_str(r#"{"t":"join","ref":"r1","view":"counter"}"#).unwrap();
        assert!(matches!(msg, Incoming::Join { csrf, .. } if csrf.is_empty()));
    }

    #[test]
    fn parse_join_with_params() {
        // Params travel as the *verbatim* attribute string, not re-parsed JSON, so the
        // server can digest-check the exact bytes `live_container` granted.
        let msg: Incoming = serde_json::from_str(
            r#"{"t":"join","ref":"r2","view":"reactions","csrf":"tok","params":"{\"post_id\":42}"}"#,
        )
        .unwrap();
        assert!(matches!(
            msg,
            Incoming::Join { params: Some(p), .. } if p == r#"{"post_id":42}"#
        ));
    }

    #[test]
    fn parse_event_with_ref_and_payload() {
        let msg: Incoming =
            serde_json::from_str(r#"{"t":"event","ref":"r1","event":"inc","payload":{"by":2}}"#)
                .unwrap();
        match msg {
            Incoming::Event {
                r#ref,
                event,
                payload,
                hook_ref,
            } => {
                assert_eq!(r#ref, "r1");
                assert_eq!(event, "inc");
                assert_eq!(payload["by"], 2);
                assert!(hook_ref.is_none());
            }
            _ => panic!("expected event"),
        }
    }

    #[test]
    fn event_payload_defaults_to_null() {
        let msg: Incoming =
            serde_json::from_str(r#"{"t":"event","ref":"r1","event":"tick"}"#).unwrap();
        assert!(matches!(msg, Incoming::Event { payload, .. } if payload.is_null()));
    }

    #[test]
    fn parse_hook_event_with_hook_ref() {
        // A JS hook's this.pushEvent(...) tags the frame with hook_ref so the
        // eventual Outgoing::Reply can be routed back to its callback.
        let msg: Incoming = serde_json::from_str(
            r#"{"t":"event","ref":"r1","event":"chart:zoom","payload":{"level":2},"hook_ref":"h3"}"#,
        )
        .unwrap();
        assert!(matches!(
            msg,
            Incoming::Event { hook_ref: Some(h), .. } if h == "h3"
        ));
    }

    #[test]
    fn parse_leave() {
        let msg: Incoming = serde_json::from_str(r#"{"t":"leave","ref":"r7"}"#).unwrap();
        assert!(matches!(msg, Incoming::Leave { r#ref } if r#ref == "r7"));
    }

    #[test]
    fn parse_ping() {
        let msg: Incoming = serde_json::from_str(r#"{"t":"ping"}"#).unwrap();
        assert!(matches!(msg, Incoming::Ping));
    }

    #[test]
    fn parse_upload_complete() {
        let msg: Incoming = serde_json::from_str(
            r#"{"t":"uploadcomplete","ref":"r1","name":"avatar","ticket":"tok.mac"}"#,
        )
        .unwrap();
        assert!(matches!(
            msg,
            Incoming::UploadComplete { r#ref, name, ticket }
                if r#ref == "r1" && name == "avatar" && ticket == "tok.mac"
        ));
    }

    #[test]
    fn render_serializes_with_tag_and_ref() {
        let json = Outgoing::Render {
            r#ref: "r1".into(),
            html: "<p>hi</p>".into(),
        }
        .to_json();
        assert!(json.contains("\"t\":\"render\""));
        assert!(json.contains("\"ref\":\"r1\""));
        assert!(json.contains("<p>hi</p>"));
    }

    #[test]
    fn error_redirect_and_pong_serialize() {
        let json = Outgoing::Error {
            r#ref: "r3".into(),
            code: Some(ERR_UNKNOWN_VIEW),
            reason: "unknown live view".into(),
            fatal: true,
        }
        .to_json();
        assert!(json.contains("\"t\":\"error\""));
        assert!(json.contains("\"ref\":\"r3\""));
        assert!(json.contains("\"code\":4404"));
        assert!(json.contains("\"fatal\":true"));

        // Dev diagnostics carry no code — and the field is omitted, not null.
        let diag = Outgoing::Error {
            r#ref: "r3".into(),
            code: None,
            reason: "no handler".into(),
            fatal: false,
        }
        .to_json();
        assert!(!diag.contains("code"));

        let redir = Outgoing::Redirect {
            r#ref: "r1".into(),
            to: "/done".into(),
        }
        .to_json();
        assert!(redir.contains("\"t\":\"redirect\""));
        assert!(redir.contains("\"ref\":\"r1\""));

        assert_eq!(Outgoing::Pong.to_json(), r#"{"t":"pong"}"#);
    }

    #[test]
    fn reply_serializes_with_hook_ref_and_payload() {
        let json = Outgoing::Reply {
            r#ref: "r1".into(),
            hook_ref: "h3".into(),
            payload: serde_json::json!({"ok": true}),
        }
        .to_json();
        assert!(json.contains("\"t\":\"reply\""));
        assert!(json.contains("\"ref\":\"r1\""));
        assert!(json.contains("\"hook_ref\":\"h3\""));
        assert!(json.contains("\"ok\":true"));
    }

    #[test]
    fn push_event_serializes_with_event_name_and_payload() {
        let json = Outgoing::PushEvent {
            r#ref: "r1".into(),
            event: "chart:data".into(),
            payload: serde_json::json!([1, 2, 3]),
        }
        .to_json();
        assert!(json.contains("\"t\":\"pushevent\""));
        assert!(json.contains("\"ref\":\"r1\""));
        assert!(json.contains("\"event\":\"chart:data\""));
        assert!(json.contains("[1,2,3]"));
    }

    #[test]
    fn upload_slots_serializes_with_every_slot_field() {
        let json = Outgoing::UploadSlots {
            r#ref: "r1".into(),
            slots: vec![UploadSlotInfo {
                name: "avatar".into(),
                ticket: "tok.mac".into(),
                max_entries: 1,
                max_size: 8_388_608,
                accept: vec!["image/*".into()],
            }],
        }
        .to_json();
        assert!(json.contains("\"t\":\"uploadslots\""));
        assert!(json.contains("\"ref\":\"r1\""));
        assert!(json.contains("\"name\":\"avatar\""));
        assert!(json.contains("\"ticket\":\"tok.mac\""));
        assert!(json.contains("\"max_entries\":1"));
        assert!(json.contains("\"max_size\":8388608"));
        assert!(json.contains("\"accept\":[\"image/*\"]"));
    }

    #[test]
    fn patch_serializes_with_replace_flag() {
        let push = Outgoing::Patch {
            r#ref: "r1".into(),
            to: "/posts/1?comments_page=2".into(),
            replace: false,
        }
        .to_json();
        assert!(push.contains("\"t\":\"patch\""));
        assert!(push.contains("\"ref\":\"r1\""));
        assert!(push.contains("\"to\":\"/posts/1?comments_page=2\""));
        assert!(push.contains("\"replace\":false"));

        let replace = Outgoing::Patch {
            r#ref: "r1".into(),
            to: "/search?q=abc".into(),
            replace: true,
        }
        .to_json();
        assert!(replace.contains("\"replace\":true"));
    }

    #[test]
    fn stream_frame_serializes_with_tagged_ops() {
        let json = Outgoing::Stream {
            r#ref: "r1".into(),
            ops: vec![
                StreamOp::Insert {
                    container: "msgs".into(),
                    id: "m-9".into(),
                    html: "<li id=\"m-9\">hi</li>".into(),
                    at: StreamAt::End,
                },
                StreamOp::Delete {
                    container: "msgs".into(),
                    id: "m-1".into(),
                },
                StreamOp::Reset {
                    container: "msgs".into(),
                },
            ],
        }
        .to_json();
        assert!(json.contains("\"t\":\"stream\""));
        assert!(json.contains("\"ref\":\"r1\""));
        // Ops carry their own `op` tag and the container/id they target.
        assert!(json.contains("\"op\":\"insert\""));
        assert!(json.contains("\"at\":\"end\""));
        assert!(json.contains("\"op\":\"delete\""));
        assert!(json.contains("\"op\":\"reset\""));
        assert!(json.contains("\"container\":\"msgs\""));
    }

    #[test]
    fn stream_at_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&StreamAt::Start).unwrap(),
            "\"start\""
        );
        assert_eq!(serde_json::to_string(&StreamAt::End).unwrap(), "\"end\"");
    }
}
