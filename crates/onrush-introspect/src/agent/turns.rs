//! The live-turn registry: what the server keeps between `POST /turns` and the SSE stream the
//! browser reads it back on.
//!
//! # Why the server holds turns but not the conversation
//!
//! The transcript lives in the **browser**, in `sessionStorage`, and is resent in full on every
//! turn. That looks backwards for a chat feature until you account for how `rush dev` works: a
//! Rust edit rebuilds the binary, and `AppProcess::shutdown` **SIGKILLs** the process to swap
//! it. A server-side conversation would therefore be destroyed several times an hour, in the
//! ordinary course of the exact workflow this feature exists to support. Anything the server
//! keeps has to be scoped to something shorter than "the developer's train of thought", so it
//! keeps only turns in flight.
//!
//! # Why a turn is addressable at all, rather than one streaming POST
//!
//! The obvious shape — `POST /message` that responds *with* the event stream — breaks on this
//! feature's central use case. The agent edits a template; minijinja's `AutoReloader` picks it
//! up; `rush dev` POSTs `/__rush/dev/reload`; `dev-reload.js` calls `location.reload()`; and
//! the response stream dies mid-turn. That happens **every time a template edit succeeds** —
//! the failure is coupled to the feature working, not to anything going wrong.
//!
//! So a turn gets an id and its own `GET /turns/{id}/events` stream, every event carries a
//! monotonic `id:`, and a reconnecting `EventSource` resends the last one it saw as
//! `Last-Event-ID` (natively, with no client code — the same spec behaviour `dev_reload.rs`
//! leans on for restart detection). [`subscribe`] replays everything past that sequence number
//! and then continues live, so the reload the agent caused costs the developer nothing.
//!
//! # Epoch
//!
//! [`epoch`] is chosen once, randomly, per process — the same device, and for the same reason,
//! as `dev_reload::process_epoch`. A Rust rebuild replaces the process and every turn id with
//! it. Without an epoch the overlay cannot distinguish "your turn is gone because the server
//! restarted" from "your turn id is wrong", and would either hang or lie; with it, the overlay
//! compares the epoch it booted with against the current one and reports an interrupted turn
//! honestly.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::{broadcast, oneshot};

/// How many finished turns to keep addressable. Small on purpose: the only reason a finished
/// turn needs to still exist is so a tab that reloaded during it can reconnect and read the
/// tail it missed. Beyond a handful, retaining them is just a leak with a nicer name.
const MAX_RETAINED_TURNS: usize = 8;

/// Per-turn cap on retained events, so one runaway turn can't grow without bound.
///
/// Sized against how events are actually produced: streamed text arrives roughly one event
/// per token, so a single long reply is thousands of events — a cap of 2,000 (the first
/// version) was hit by ordinary answers, and events dropped from the ring's front are exactly
/// the ones a reloading tab needs to replay. Twenty thousand covers any conversational turn
/// with a wide margin at trivial memory cost for a one-developer dev server; [`subscribe`]
/// additionally reports the gap honestly if the cap is ever actually crossed.
const MAX_EVENTS_PER_TURN: usize = 20_000;

/// Absolute bound on retained turns, in-flight ones included. [`create`] prefers pruning
/// *finished* turns and leaves running ones alone; this cap is the backstop that keeps
/// memory finite if many turns are abandoned mid-flight.
const HARD_CAP_TURNS: usize = 32;

/// Broadcast backlog. A lagging subscriber is not a problem here — it reconnects and replays
/// from the ring via `Last-Event-ID`, which is the whole point of the design.
const BROADCAST_CAPACITY: usize = 256;

/// One thing that happened during a turn. Serialized as the SSE `data:` payload.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum AgentEvent {
    /// Visible assistant text, streamed as it arrives.
    Text { text: String },
    /// A tool call started. `args` is a short display summary, not the full input.
    ToolStart { name: String, args: String },
    /// A tool call finished.
    ToolEnd { name: String, ok: bool },
    /// A file changed on disk; carries the unified diff for the panel to render.
    Diff { path: String, diff: String },
    /// Run a tool **in the browser** and post the result back — see [`await_browser_tool`].
    BrowserTool {
        call_id: String,
        name: String,
        input: Value,
    },
    /// The model's safety classifiers declined the request. Surfaced as an ordinary message
    /// rather than an error: it is a normal outcome with a `200`, not a failure.
    Refusal { category: Option<String> },
    /// The stored session id names a conversation Claude Code no longer has, so the overlay
    /// must forget it. Pushed immediately *before* the `Error` that explains it.
    ///
    /// Without this the panel is a one-way door. `POST /turns` mints the session id and the
    /// overlay persists it synchronously, before the CLI has been spawned let alone succeeded,
    /// and nothing on either side ever cleared it — so once the id named a session that does
    /// not exist (the first turn failed before Claude Code filed it; the store was pruned; or,
    /// most likely of all, `sessionStorage` is keyed by *origin* and the developer ran a second
    /// project on the same `localhost:4321` in the same tab), every subsequent message ran
    /// `--resume <dead uuid>` and failed identically, forever, with no in-app way out.
    SessionReset,
    /// The turn ended.
    Done { stop_reason: String },
    /// The turn failed.
    Error { message: String },
}

/// A turn in flight, or recently finished.
struct Turn {
    /// Every event so far, with its sequence number — the replay log.
    events: Vec<(u64, AgentEvent)>,
    /// Live feed for subscribers already attached.
    tx: broadcast::Sender<(u64, AgentEvent)>,
    /// Next sequence number.
    next_seq: u64,
    /// Set when the turn is over, so a late subscriber replays and closes rather than hanging.
    done: bool,
    /// Browser tool calls awaiting their result, keyed by `call_id`.
    pending: HashMap<String, oneshot::Sender<Value>>,
}

#[derive(Default)]
struct Registry {
    turns: HashMap<u64, Turn>,
    /// Insertion order, for pruning oldest-first.
    order: Vec<u64>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

/// A value unique to this process's lifetime — see the module doc's "Epoch" section. Chosen
/// lazily on first use, so a process that never serves the agent never generates one.
pub(crate) fn epoch() -> u64 {
    static EPOCH: OnceLock<u64> = OnceLock::new();
    *EPOCH.get_or_init(rand::random)
}

/// Open a turn and return its id.
///
/// Ids are **random**, not sequential, for one load-bearing reason: turn ids outlive the
/// process in the browser's `sessionStorage`. After a Rust rebuild replaces the process, a
/// tab reconnects with its saved id — and with sequential ids starting at 1, the new process
/// soon *reuses* that id for a different conversation, silently attaching the old tab to a
/// stranger turn. A random `u64` makes a stale id miss (404 → the overlay reports the
/// restart honestly) rather than collide. It also makes ids unguessable, which costs nothing.
pub(crate) fn create() -> u64 {
    let mut reg = registry().lock().expect("turn registry is not poisoned");
    let id = loop {
        let candidate: u64 = rand::random();
        // Zero is excluded so a default-initialised id in a client can never match, and a
        // collision (2^-64 per try) is retried rather than clobbering a live turn.
        if candidate != 0 && !reg.turns.contains_key(&candidate) {
            break candidate;
        }
    };
    let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
    reg.turns.insert(
        id,
        Turn {
            events: Vec::new(),
            tx,
            next_seq: 0,
            done: false,
            pending: HashMap::new(),
        },
    );
    reg.order.push(id);

    // Prune finished turns beyond the retention window — but never a turn still in flight,
    // whose loop is spending API tokens and whose tab may be mid-reload: killing it because
    // seven *other* turns happened is wrong. A separate hard cap bounds the pathological
    // case (many turns abandoned mid-flight) so memory stays finite either way.
    let mut i = 0;
    while reg.order.len() > MAX_RETAINED_TURNS && i < reg.order.len() {
        let id_at = reg.order[i];
        if reg.turns.get(&id_at).is_none_or(|t| t.done) {
            reg.order.remove(i);
            reg.turns.remove(&id_at);
        } else {
            i += 1;
        }
    }
    while reg.order.len() > HARD_CAP_TURNS {
        let oldest = reg.order.remove(0);
        reg.turns.remove(&oldest);
    }
    id
}

/// Drop a turn on request, returning whether it was there. This is the **cancel** path.
///
/// Removal is the whole mechanism: the driver re-checks [`exists`] every two seconds and on
/// every line, and a turn that has gone away makes it kill the child. So there is no separate
/// "stop" channel to keep in sync with the registry — abandoning a turn and reaping its process
/// are the same act.
///
/// It exists because a wedged turn was otherwise unabandonable. `exists` only goes false via the
/// hard cap, which needs 32 *further* turns, and the overlay refuses to start another turn while
/// one is open — so the developer's only exit from a `claude` that stalled was restarting
/// `rush dev`, which is exactly the interruption this feature is meant to avoid.
pub(crate) fn remove(turn_id: u64) -> bool {
    let mut reg = registry().lock().expect("turn registry is not poisoned");
    reg.order.retain(|id| *id != turn_id);
    reg.turns.remove(&turn_id).is_some()
}

/// Is this turn still in the registry? The agent loop checks between model calls so a pruned
/// turn stops spending tokens.
pub(crate) fn exists(turn_id: u64) -> bool {
    registry()
        .lock()
        .expect("turn registry is not poisoned")
        .turns
        .contains_key(&turn_id)
}

/// Append an event to a turn: assign it a sequence number, store it for replay, and broadcast
/// it to anyone attached.
pub(crate) fn push(turn_id: u64, event: AgentEvent) {
    let mut reg = registry().lock().expect("turn registry is not poisoned");
    let Some(turn) = reg.turns.get_mut(&turn_id) else {
        return;
    };
    let seq = turn.next_seq;
    turn.next_seq += 1;
    if matches!(event, AgentEvent::Done { .. } | AgentEvent::Error { .. }) {
        turn.done = true;
    }
    if turn.events.len() >= MAX_EVENTS_PER_TURN {
        turn.events.remove(0);
    }
    turn.events.push((seq, event.clone()));
    // `send` errors only when nobody is attached — normal (the tab is mid-reload, or the turn
    // was started and the stream not yet opened). The event is already in the replay log, so
    // the reconnect will deliver it.
    let _ = turn.tx.send((seq, event));
}

/// What a subscriber gets: everything it missed, then the live feed.
pub(crate) struct Subscription {
    /// Events at or before the subscriber's position that it has not seen.
    pub(crate) replay: Vec<(u64, AgentEvent)>,
    /// Live events from here on. `None` when the turn is already finished — there is nothing
    /// more to wait for, and handing back a receiver that never yields would hang the stream.
    pub(crate) live: Option<broadcast::Receiver<(u64, AgentEvent)>>,
}

/// Attach to a turn, resuming after `after_seq` (the browser's `Last-Event-ID`).
///
/// Returns `None` if the turn does not exist — which, per the module doc, is how the overlay
/// learns its turn died with a rebuilt process.
pub(crate) fn subscribe(turn_id: u64, after_seq: Option<u64>) -> Option<Subscription> {
    let reg = registry().lock().expect("turn registry is not poisoned");
    let turn = reg.turns.get(&turn_id)?;
    let mut replay: Vec<(u64, AgentEvent)> = turn
        .events
        .iter()
        .filter(|(seq, _)| after_seq.is_none_or(|a| *seq > a))
        .cloned()
        .collect();
    // If the ring has dropped events this subscriber needed — it resumes before the first
    // retained sequence number — say so in-band rather than silently splicing the transcript
    // together across the hole. A `Text` marker, deliberately not an `Error`: an error event
    // ends the turn in the overlay, and the turn is still fine — only its early history is
    // gone.
    let first_retained = turn.events.first().map(|(seq, _)| *seq);
    let resumes_from = after_seq.map_or(0, |a| a + 1);
    if let Some(first) = first_retained
        && first > resumes_from
    {
        replay.insert(
            0,
            (
                first.saturating_sub(1),
                AgentEvent::Text {
                    text: "\n[…earlier output was trimmed from an unusually long turn…]\n"
                        .to_string(),
                },
            ),
        );
    }
    // Subscribe *while still holding the lock*, so an event pushed between the replay snapshot
    // and the subscription can't slip through the gap and be lost.
    let live = if turn.done {
        None
    } else {
        Some(turn.tx.subscribe())
    };
    Some(Subscription { replay, live })
}

/// Register a browser tool call and get the receiver its result will arrive on.
///
/// The caller emits an [`AgentEvent::BrowserTool`] carrying the same `call_id`; the overlay
/// runs it in the page and POSTs the result, which [`resolve_browser_tool`] delivers here.
pub(crate) fn await_browser_tool(turn_id: u64, call_id: &str) -> oneshot::Receiver<Value> {
    let (tx, rx) = oneshot::channel();
    let mut reg = registry().lock().expect("turn registry is not poisoned");
    if let Some(turn) = reg.turns.get_mut(&turn_id) {
        turn.pending.insert(call_id.to_string(), tx);
    }
    // If the turn vanished, `tx` drops here and the receiver resolves to `Err` immediately —
    // which the loop treats the same as a timeout. No special case needed.
    rx
}

/// Deliver a browser tool's result. Returns whether a call was actually waiting for it.
pub(crate) fn resolve_browser_tool(turn_id: u64, call_id: &str, result: Value) -> bool {
    let mut reg = registry().lock().expect("turn registry is not poisoned");
    let Some(turn) = reg.turns.get_mut(&turn_id) else {
        return false;
    };
    match turn.pending.remove(call_id) {
        Some(tx) => tx.send(result).is_ok(),
        None => false,
    }
}

/// Serializes every test that touches the process-global registry.
///
/// The registry is global on purpose — one dev server, one developer — which means tests
/// cannot run against it concurrently: `old_turns_are_pruned` deliberately fills the ring, and
/// would evict another test's turn out from under it mid-assertion. Shared across modules
/// (`agent_loop`'s end-to-end test creates a turn too), so it lives here rather than inside
/// this module's own `tests`. Poison-tolerant, so one failing test doesn't cascade into every
/// other test reporting a poisoned lock instead of its own result.
#[cfg(test)]
pub(crate) fn test_serial() -> std::sync::MutexGuard<'static, ()> {
    static TEST_LOCK: Mutex<()> = Mutex::new(());
    TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> AgentEvent {
        AgentEvent::Text {
            text: s.to_string(),
        }
    }

    #[test]
    fn events_get_monotonic_sequence_numbers() {
        let _serial = test_serial();
        let id = create();
        push(id, text("a"));
        push(id, text("b"));
        let sub = subscribe(id, None).expect("turn exists");
        let seqs: Vec<u64> = sub.replay.iter().map(|(s, _)| *s).collect();
        assert_eq!(seqs, vec![0, 1]);
    }

    /// The load-bearing property: a subscriber that reconnects with the last id it saw gets
    /// exactly what it missed and nothing it already has. This is what makes the agent's own
    /// template edit — which reloads the page — cost the developer nothing.
    #[test]
    fn reconnecting_with_a_last_event_id_replays_only_what_was_missed() {
        let _serial = test_serial();
        let id = create();
        push(id, text("seen"));
        push(id, text("missed one"));
        push(id, text("missed two"));

        let sub = subscribe(id, Some(0)).expect("turn exists");
        let texts: Vec<String> = sub
            .replay
            .iter()
            .map(|(_, e)| match e {
                AgentEvent::Text { text } => text.clone(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(texts, vec!["missed one", "missed two"]);
    }

    /// A finished turn must hand back its tail and then close, not park the stream forever.
    #[test]
    fn a_finished_turn_replays_but_offers_no_live_feed() {
        let _serial = test_serial();
        let id = create();
        push(id, text("hello"));
        push(
            id,
            AgentEvent::Done {
                stop_reason: "end_turn".into(),
            },
        );
        let sub = subscribe(id, None).expect("turn exists");
        assert_eq!(sub.replay.len(), 2);
        assert!(
            sub.live.is_none(),
            "a finished turn must not hand back a live receiver — the stream would hang"
        );
    }

    /// How the overlay learns its turn died with a rebuilt process.
    #[test]
    fn an_unknown_turn_does_not_subscribe() {
        let _serial = test_serial();
        assert!(subscribe(u64::MAX, None).is_none());
    }

    // The guard is deliberately held across the await: serializing these tests against the
    // process-global registry is the whole point, and an async-aware mutex would only move the
    // contention rather than remove the need for it. Nothing here can deadlock — the lock is
    // taken once at the top of each test and released when the test returns.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn a_browser_tool_result_reaches_the_waiting_caller() {
        let _serial = test_serial();
        let id = create();
        let rx = await_browser_tool(id, "call-1");
        assert!(resolve_browser_tool(
            id,
            "call-1",
            serde_json::json!({"ok": true})
        ));
        assert_eq!(rx.await.unwrap(), serde_json::json!({"ok": true}));
    }

    /// A result for a call nobody is waiting on (a duplicate POST, or one that arrived after
    /// the loop timed out) must be reported as unmatched rather than silently accepted.
    // The guard is deliberately held across the await: serializing these tests against the
    // process-global registry is the whole point, and an async-aware mutex would only move the
    // contention rather than remove the need for it. Nothing here can deadlock — the lock is
    // taken once at the top of each test and released when the test returns.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn an_unmatched_browser_tool_result_is_rejected() {
        let _serial = test_serial();
        let id = create();
        assert!(!resolve_browser_tool(
            id,
            "no-such-call",
            serde_json::json!({})
        ));
    }

    /// If the turn is pruned while a browser call is outstanding, the receiver must resolve
    /// (with an error) rather than leaving the agent loop parked forever.
    // The guard is deliberately held across the await: serializing these tests against the
    // process-global registry is the whole point, and an async-aware mutex would only move the
    // contention rather than remove the need for it. Nothing here can deadlock — the lock is
    // taken once at the top of each test and released when the test returns.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn a_pending_call_on_a_vanished_turn_resolves_rather_than_hanging() {
        let _serial = test_serial();
        let rx = await_browser_tool(u64::MAX, "call-x");
        assert!(rx.await.is_err());
    }

    /// Finished turns are dropped past the retention window so the registry cannot grow
    /// without bound — but a turn still in flight is spared (its loop is spending API tokens
    /// and its tab may be mid-reload) until the hard cap.
    #[test]
    fn finished_turns_are_pruned_but_in_flight_turns_are_spared() {
        let _serial = test_serial();
        let finished = create();
        push(
            finished,
            AgentEvent::Done {
                stop_reason: "end_turn".into(),
            },
        );
        let in_flight = create();
        for _ in 0..MAX_RETAINED_TURNS {
            create();
        }
        assert!(
            subscribe(finished, None).is_none(),
            "a finished turn past the window should have been pruned"
        );
        assert!(
            subscribe(in_flight, None).is_some(),
            "an in-flight turn must survive ordinary pruning"
        );
    }

    /// Cancelling a turn removes it, which is the entire stop mechanism: the driver's next
    /// liveness check sees it gone and kills the child. Cancelling twice is not an error the
    /// second time so much as a "nothing to do" — reported, so a client bug is visible.
    #[test]
    fn a_cancelled_turn_is_gone_and_cancelling_again_says_so() {
        let _serial = test_serial();
        let id = create();
        push(id, text("mid-thought"));
        assert!(exists(id));
        assert!(remove(id), "the first cancel removes it");
        assert!(
            !exists(id),
            "the driver's liveness check is what reaps the child"
        );
        assert!(subscribe(id, None).is_none());
        assert!(!remove(id), "a second cancel has nothing to remove");
    }

    /// The backstop: even in-flight turns cannot accumulate past the hard cap.
    #[test]
    fn the_hard_cap_bounds_even_in_flight_turns() {
        let _serial = test_serial();
        let first = create();
        for _ in 0..HARD_CAP_TURNS {
            create();
        }
        assert!(
            subscribe(first, None).is_none(),
            "the hard cap must prune even a turn that never finished"
        );
    }

    /// Ids are random and non-zero — a sessionStorage id from a dead process must miss in the
    /// new process rather than collide with a stranger's conversation (ids outlive the
    /// process in the browser; sequential ids starting at 1 collided almost immediately).
    #[test]
    fn turn_ids_are_random_not_sequential() {
        let _serial = test_serial();
        let a = create();
        let b = create();
        assert_ne!(a, 0);
        assert_ne!(b, 0);
        assert_ne!(
            b,
            a + 1,
            "consecutive ids must not be sequential — a stale id from a previous process \
             would collide with a new conversation"
        );
    }

    /// When the ring has genuinely dropped a subscriber's events, the gap is reported in-band
    /// rather than silently spliced over.
    #[test]
    fn a_replay_across_a_trimmed_ring_reports_the_gap() {
        let _serial = test_serial();
        let id = create();
        for i in 0..(MAX_EVENTS_PER_TURN + 5) {
            push(id, text(&format!("e{i}")));
        }
        let sub = subscribe(id, None).expect("turn exists");
        let (_, first) = &sub.replay[0];
        match first {
            AgentEvent::Text { text } => assert!(
                text.contains("trimmed"),
                "the first replayed event should be the gap notice, got: {text}"
            ),
            other => panic!("expected the gap notice first, got {other:?}"),
        }
    }
}
