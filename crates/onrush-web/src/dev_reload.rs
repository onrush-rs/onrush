//! Dev-only browser auto-reload for `rush dev`.
//!
//! [`routes`] is merged onto the app's router by [`crate::Onrush::serve`] — and
//! **only** there, via [`crate::Onrush::merge_dev_reload`], gated on
//! `Config.environment.is_dev()`. App code never calls this module directly, and
//! there is no flag anywhere to turn it on outside that one check: in every other
//! environment `/__rush/dev/reload` is simply a route that does not exist (a plain
//! 404, like any other unmounted path) — the same "no route in prod" guarantee
//! [`onrush_core::error::dev_mode`] gives everywhere else in the framework,
//! enforced one layer up (at router-build time, rather than inside a handler)
//! because a reload channel that only *refused* requests in production would
//! still leak that it exists.
//!
//! Two thin endpoints on one path, sharing a single process-wide broadcast
//! channel:
//!
//! - `GET /__rush/dev/reload` — a Server-Sent Events stream. The page's
//!   `dev_reload_js` (see `onrush_view::layout`, auto-injected into every page
//!   rendered through the shared layout whenever `dev_mode()` is on) subscribes
//!   to it and reloads the page on every `reload` event.
//! - `POST /__rush/dev/reload` — `rush dev`'s trigger for a template-only edit
//!   (minijinja's `AutoReloader` — see `onrush_view::templating` — already
//!   re-reads the template on the next render, so that path needs no rebuild or
//!   restart, just this nudge to refresh whatever tab is already open).
//!
//! **The rebuild-and-restart path deliberately does *not* go through the POST
//! trigger above.** A Rust rebuild kills this whole process and starts a new
//! one — [`channel`]'s broadcast channel, and every subscriber connected to it,
//! die right along with it, so any reload sent *after* the restart (the only
//! correct order — sending it before would race the new process not being up
//! yet) is posted into a channel with nobody listening: the old subscribers are
//! gone, and the browser tab's own `EventSource` reconnect (native to the SSE
//! spec, no client code needed) hasn't necessarily happened yet by the time the
//! POST lands. `rush dev`'s own retries can't fix this — they only prove the new
//! process is *listening*, not that a browser has *resubscribed* to it. This
//! was `rush dev`'s original design and it was broken: it worked only by luck of
//! timing, which meant in practice it essentially never worked.
//!
//! The fix doesn't try to win that race at all — it makes the race not matter.
//! Every event this endpoint ever sends (including the opening frame, which
//! carries no reload of its own) is tagged `id: <epoch>`, where `epoch` (see
//! [`process_epoch`]) is a value chosen once, randomly, the first time this
//! process's dev-reload channel is used — unique to *this* process's lifetime.
//! Per the SSE spec, a browser's `EventSource` remembers the last `id:` it saw
//! and resends it as a `Last-Event-ID` request header on every reconnect
//! attempt, entirely on its own. So when a subscriber (re)connects here, this
//! handler compares the incoming `Last-Event-ID` against its *own* epoch: a
//! mismatch proves the tab was last talking to a *different* (and, since this
//! endpoint's whole channel is process-local, necessarily now-dead) process —
//! i.e. it reconnected across a `rush dev` restart and may have missed the
//! reload that process could never deliver. That reload is sent immediately, as
//! the very first frame of the new connection, instead of waiting on the
//! ordinary broadcast channel a `POST` would have to land on. No id at all (a
//! genuinely first-ever connection) or an id matching this process's own epoch
//! (a reconnect that *isn't* a restart — a network blip, say) get the ordinary
//! quiet opening frame instead. A build that fails never restarts this process
//! at all, so the epoch never changes and nothing forces a reload; a build that
//! never completes never even reaches here.
//!
//! No CSRF/session/origin check guards the trigger: it isn't reachable through
//! `browser_pipeline`/`api_pipeline` at all (see the `mark_pipeline_covered`
//! layer `merge_dev_reload` applies), and the worst a hostile page could do by
//! POSTing to it is force an unwanted reload of a local dev tab — it can't read
//! or change anything. Acceptable for a loopback-only developer tool that, again,
//! is not part of a production binary.

use std::convert::Infallible;
use std::sync::OnceLock;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::get;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};

use crate::state::AppState;

/// How fast the browser's `EventSource` retries after a dropped connection —
/// covers the gap between the old process dying and the new one accepting
/// connections during a rebuild+restart. Browsers default to ~3s, which would
/// make every rebuild feel sluggish even after the new build is ready.
const RETRY: Duration = Duration::from_millis(300);

/// The process-wide reload channel. Built lazily; [`routes`] is the only caller
/// (per the module doc, itself only ever merged in development), so a production
/// process — which never calls it — never allocates this either.
fn channel() -> &'static broadcast::Sender<()> {
    static CHANNEL: OnceLock<broadcast::Sender<()>> = OnceLock::new();
    // The capacity only matters if a subscriber is too slow to drain events
    // between reloads, which doesn't happen in practice: a lagged receiver just
    // misses an old reload and picks up the next one, via the `filter_map` below.
    CHANNEL.get_or_init(|| broadcast::channel(8).0)
}

/// A value unique to this process's lifetime — see the module doc's
/// "rebuild-and-restart path" section for the full rationale. Chosen once,
/// lazily, the first time a subscriber connects (never at process boot, so a
/// production process — which never calls this at all — still never generates
/// one either).
fn process_epoch() -> u64 {
    static EPOCH: OnceLock<u64> = OnceLock::new();
    *EPOCH.get_or_init(rand::random)
}

/// The dev-reload routes — see the module docs. Merge only from
/// [`crate::Onrush::merge_dev_reload`].
pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/__rush/dev/reload", get(events).post(notify))
        .route("/__rush/dev/meta", get(meta))
}

/// `GET /__rush/dev/meta` — what `rush dev` needs to know about this running
/// process that it cannot work out from the source tree.
///
/// Today that is exactly one thing: **the templates directory**. The watcher has
/// to classify every change as template-only (no rebuild — minijinja's
/// `AutoReloader` re-reads the file) or source (rebuild), and the directory an
/// app renders from is the app's own choice: [`Onrush::templates`] takes any
/// path, and real apps do pick something other than the scaffold's
/// `templates/`. `rush dev` used to hardcode that one name, so in an app that
/// chose differently *every* template edit took the slow rebuild-and-restart
/// path — which also replaces the process, killing anything mid-flight in it
/// (a dev-agent turn, most visibly).
///
/// Reported by the process that actually loads the templates, rather than
/// declared a second time in a manifest for the CLI to read: this is literally
/// the path `templating::configure_dir` was given, absolutized, so there is no
/// second copy to drift from the `.templates(…)` call that set it.
///
/// It lives in this module because this is the dev-only route group — one gate
/// (`merge_dev_reload`), one pipeline-coverage exemption, one place mounting
/// anything under `/__rush/dev`. A parallel module would duplicate all three to
/// host a single handler that answers a constant.
///
/// `templates` is `null` when the app never configured a directory — a
/// [`stateless`](crate::Onrush::stateless) marketing site, or an app that
/// renders entirely from maud. `rush dev` keeps its default in that case rather
/// than treating "no templates" as "every path is a source change".
async fn meta() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "templates": onrush_view::templating::templates_dir(),
    }))
}

/// `GET /__rush/dev/reload` — subscribe to the reload channel.
///
/// `headers`' `Last-Event-ID` (resent automatically by the browser's
/// `EventSource` on every reconnect — see the module doc) is compared against
/// this process's own [`process_epoch`]: a mismatch means the connecting tab was
/// last talking to a different, now-dead process (a `rush dev` restart happened
/// while it was disconnected) and gets the missed reload immediately, as the
/// opening frame, instead of the ordinary quiet `retry:` hint.
async fn events(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let epoch = process_epoch();
    let missed_reload = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|last_seen| last_seen != epoch.to_string());

    let reload = BroadcastStream::new(channel().subscribe())
        // A `Lagged` error only means this subscriber missed a burst of reloads
        // under a very slow client; the next one arrives normally, so it's
        // silently dropped rather than closing the stream over it.
        .filter_map(|msg| msg.ok())
        .map(move |()| Ok(reload_event(epoch)));
    let opening = if missed_reload {
        reload_event(epoch)
    } else {
        Event::default().id(epoch.to_string()).retry(RETRY)
    };
    let opening = tokio_stream::once(Ok(opening));
    // Ends with the server's drain: an SSE stream never finishes on its own, so without
    // this the graceful shutdown would wait on every open dev tab until the grace
    // period. The browser's `EventSource` reconnects to the next process.
    let shutdown = state.shutdown();
    let stream = shutdown.take_stream(opening.chain(reload));
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(20)))
}

/// The `reload` SSE event both the ordinary broadcast path and a detected
/// missed-reload-on-reconnect send — tagged with this process's `epoch` either
/// way, so a *second* reconnect (after actually reloading) still resumes with an
/// id this same process recognizes as current.
fn reload_event(epoch: u64) -> Event {
    Event::default()
        .id(epoch.to_string())
        .event("reload")
        .data("reload")
}

/// `POST /__rush/dev/reload` — `rush dev`'s trigger.
async fn notify() -> StatusCode {
    // `send` errors only when there are no subscribers (no browser tab open right
    // now) — not a failure from the caller's point of view, so it's ignored.
    let _ = channel().send(());
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, BodyDataStream};
    use axum::http::Request;
    use onrush_core::Config;
    use onrush_orm::Repo;
    use onrush_pubsub::PubSub;
    use tower::ServiceExt;

    async fn state() -> AppState {
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        AppState::new(&Config::for_test(), repo, PubSub::new())
    }

    /// Read chunks off the stream until a full SSE frame (terminated by a blank
    /// line) has accumulated, and return it. Handles either delivery in one chunk
    /// (the normal case for an in-process `oneshot` call) or split across a few.
    async fn next_frame(body: &mut BodyDataStream) -> String {
        let mut buf = String::new();
        while !buf.contains("\n\n") {
            let chunk = tokio::time::timeout(Duration::from_secs(2), body.next())
                .await
                .expect("an SSE frame within 2s")
                .expect("stream still open")
                .expect("chunk read ok");
            buf.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        buf
    }

    #[tokio::test]
    async fn subscribing_opens_an_event_stream_with_a_fast_retry_hint() {
        let router = routes().with_state(state().await);
        let resp = router
            .oneshot(
                Request::get("/__rush/dev/reload")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "text/event-stream"
        );
        let mut stream = resp.into_body().into_data_stream();
        let first = next_frame(&mut stream).await;
        assert!(first.contains("retry: 300"), "got: {first:?}");
    }

    #[tokio::test]
    async fn a_post_broadcasts_reload_to_the_open_stream() {
        let router = routes().with_state(state().await);
        let sub = router
            .clone()
            .oneshot(
                Request::get("/__rush/dev/reload")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let mut stream = sub.into_body().into_data_stream();
        let _retry_hint = next_frame(&mut stream).await; // drain the opening frame

        let notify_resp = router
            .oneshot(
                Request::post("/__rush/dev/reload")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(notify_resp.status(), StatusCode::NO_CONTENT);

        let frame = next_frame(&mut stream).await;
        assert!(frame.contains("event: reload"), "got: {frame:?}");
        assert!(frame.contains("data: reload"), "got: {frame:?}");
    }

    /// Pulls the `id: <value>` field out of a raw SSE frame, as sent by
    /// [`next_frame`] — every frame this module emits carries one.
    fn frame_id(frame: &str) -> &str {
        frame
            .lines()
            .find_map(|line| line.strip_prefix("id: "))
            .unwrap_or_else(|| panic!("no id: field in frame: {frame:?}"))
    }

    /// The blocker this guards: after `rush dev` kills and restarts the app
    /// process, the browser tab's `EventSource` reconnect (native to the SSE
    /// spec — see the module doc) resends the *old* process's last `id:` as
    /// `Last-Event-ID`. This process's own epoch is necessarily different (a
    /// fresh, randomly-chosen value — see `process_epoch`), so a stale id must
    /// be treated as "reconnected across a restart" and get the missed reload
    /// immediately, as the very first frame — not the ordinary quiet `retry:`
    /// hint, and not something waiting on a `POST` that nothing is left to send.
    #[tokio::test]
    async fn a_reconnect_with_a_stale_last_event_id_gets_the_missed_reload_immediately() {
        let router = routes().with_state(state().await);

        // Learn this process's current epoch off a first, ordinary connection
        // — needed below to prove the forced reload is tagged with *this*
        // process's epoch, not left untagged or tagged with something else.
        let first = router
            .clone()
            .oneshot(
                Request::get("/__rush/dev/reload")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let mut first_stream = first.into_body().into_data_stream();
        let opening = next_frame(&mut first_stream).await;
        let epoch = frame_id(&opening).to_string();

        let resp = router
            .oneshot(
                Request::get("/__rush/dev/reload")
                    .header("last-event-id", "not-a-real-epoch-from-a-dead-process")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let mut stream = resp.into_body().into_data_stream();
        let frame = next_frame(&mut stream).await;
        assert!(frame.contains("event: reload"), "got: {frame:?}");
        assert!(frame.contains("data: reload"), "got: {frame:?}");
        // Load-bearing per `reload_event`'s doc: without this tag, a tab whose
        // connection drops again before it finishes navigating would resend
        // the same stale id and never learn it's now current, forcing a
        // reload on every reconnect forever instead of just the first one.
        assert_eq!(
            frame_id(&frame),
            epoch,
            "the forced reload frame must carry this process's own epoch as its id: {frame:?}"
        );
    }

    /// The other half of the same guard: a reconnect carrying *this* process's
    /// own current epoch (a network blip, not a restart — the one case where
    /// nothing was actually missed) must get the ordinary quiet opening frame,
    /// not a forced reload. Without this, every reconnect at all — including
    /// the mundane ones — would reload the page.
    #[tokio::test]
    async fn a_reconnect_with_the_current_epoch_does_not_force_a_reload() {
        let router = routes().with_state(state().await);

        // Learn this process's current epoch off a first, ordinary connection.
        let first = router
            .clone()
            .oneshot(
                Request::get("/__rush/dev/reload")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let mut first_stream = first.into_body().into_data_stream();
        let opening = next_frame(&mut first_stream).await;
        assert!(!opening.contains("event: reload"), "got: {opening:?}");
        let epoch = frame_id(&opening).to_string();

        // Reconnecting with that same epoch as `Last-Event-ID` must not be
        // mistaken for a restart.
        let resp = router
            .oneshot(
                Request::get("/__rush/dev/reload")
                    .header("last-event-id", epoch)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let mut stream = resp.into_body().into_data_stream();
        let frame = next_frame(&mut stream).await;
        assert!(!frame.contains("event: reload"), "got: {frame:?}");
        assert!(frame.contains("retry: 300"), "got: {frame:?}");
    }

    #[tokio::test]
    async fn notify_with_no_open_tab_still_succeeds() {
        // A `rush dev` nudge before any tab has connected (or after the last one
        // closed) must not error — there is simply no one to tell.
        let resp = routes()
            .with_state(state().await)
            .oneshot(
                Request::post("/__rush/dev/reload")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    /// The two tests above prove the *policy* (a stale `Last-Event-ID` forces
    /// a reload) against a router running inside the test's own process, via
    /// `oneshot`. Neither exercises the property the whole design rests on:
    /// that a genuinely separate process, killed and replaced the way `rush
    /// dev` actually kills and replaces the app, really does pick a different
    /// epoch, and that a subscriber whose connection died with the old
    /// process actually gets the reload on reconnect — the real bug behind
    /// "the browser never reloads after a Rust rebuild" (see the module doc's
    /// "rebuild-and-restart path" section). This module closes that gap: it
    /// spawns this test binary as a *separate OS process* serving `routes()`
    /// on a real TCP port (the same re-exec technique
    /// `app_process::stdin_tests` uses in onrush-cli, for the same reason —
    /// the property under test only exists across a real process boundary),
    /// holds a real SSE connection open across that process being killed
    /// outright (`SIGKILL` via `start_kill`, exactly what
    /// `AppProcess::shutdown` does on every `rush dev` restart), starts a
    /// second, independent process, and asserts that *reconnecting* and
    /// replaying the first process's `Last-Event-ID` against the second
    /// gets `event: reload` — proving both halves at once: a fresh process
    /// picks a fresh epoch, and the reconnect (not a `POST` racing a process
    /// that's already dead) is what actually delivers the reload.
    mod cross_process {
        use super::*;
        use std::process::Stdio as StdStdio;
        use tokio::io::{AsyncBufReadExt, BufReader as TokioBufReader};
        use tokio::process::{Child, Command as TokioCommand};

        /// Set only on the re-exec'd server process — see the module doc above.
        const SERVER_ENV: &str = "ONRUSH_DEV_RELOAD_CROSS_PROCESS_SERVER";

        /// This test's own fully-qualified name, for the `--exact` re-exec
        /// below — see `app_process::stdin_tests::TEST_PATH` for why this is
        /// kept as one named constant rather than typed twice.
        const TEST_PATH: &str = "dev_reload::tests::cross_process::a_subscriber_connected_across_a_real_restart_gets_the_reload";

        /// Runs when [`SERVER_ENV`] is set: bind `routes()` on an ephemeral
        /// port, print it on stdout (so the parent test can connect), then
        /// serve until killed. The parent kills this process outright rather
        /// than asking it to shut down — mirroring `AppProcess::shutdown`,
        /// and so a real `rush dev` restart.
        async fn run_as_server() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("can bind an ephemeral port");
            let port = listener.local_addr().unwrap().port();
            println!("LISTENING {port}");
            std::io::Write::flush(&mut std::io::stdout()).ok();
            let app = routes().with_state(state().await);
            axum::serve(listener, app)
                .await
                .expect("serve does not error before being killed");
        }

        /// Re-exec this test binary as a server (see [`run_as_server`]) and
        /// return the child handle plus the port it reported listening on.
        async fn spawn_server() -> (Child, u16) {
            let exe = std::env::current_exe().expect("current_exe is available under `cargo test`");
            let mut child = TokioCommand::new(exe)
                .args([TEST_PATH, "--exact", "--nocapture", "--test-threads=1"])
                .env(SERVER_ENV, "1")
                .stdout(StdStdio::piped())
                .stderr(StdStdio::null())
                .stdin(StdStdio::null())
                .kill_on_drop(true)
                .spawn()
                .expect("can re-exec this test binary as a dev-reload server");
            let stdout = child.stdout.take().expect("stdout is piped above");
            let mut lines = TokioBufReader::new(stdout).lines();
            let port = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let line = lines
                        .next_line()
                        .await
                        .expect("can read the server's stdout")
                        .expect("the server reports its port before closing stdout");
                    // Searched as a substring, not a line prefix: under
                    // `--nocapture` the test harness's own "test <name> ... "
                    // progress marker has no trailing newline before our own
                    // `println!` runs, so both land on the same line.
                    if let Some((_, rest)) = line.split_once("LISTENING ") {
                        let port_token = rest.split_whitespace().next().unwrap_or(rest);
                        return port_token
                            .trim()
                            .parse::<u16>()
                            .expect("a valid port number");
                    }
                }
            })
            .await
            .expect("the server reports its port within 10s");
            (child, port)
        }

        /// Read chunks off a real `reqwest` streaming response until a full SSE
        /// frame (terminated by a blank line) has accumulated — the real-socket
        /// counterpart to `super::next_frame`, which reads an in-process
        /// `BodyDataStream` instead.
        async fn next_sse_frame(resp: &mut reqwest::Response) -> String {
            let mut buf = String::new();
            while !buf.contains("\n\n") {
                let chunk = tokio::time::timeout(Duration::from_secs(5), resp.chunk())
                    .await
                    .expect("an SSE frame within 5s")
                    .expect("chunk read ok")
                    .expect("stream still open");
                buf.push_str(std::str::from_utf8(&chunk).unwrap());
            }
            buf
        }

        /// See the module doc for the whole approach.
        #[tokio::test]
        async fn a_subscriber_connected_across_a_real_restart_gets_the_reload() {
            if std::env::var_os(SERVER_ENV).is_some() {
                run_as_server().await;
                unreachable!("run_as_server always serves until killed");
            }

            let (mut server1, port1) = spawn_server().await;

            let client = reqwest::Client::new();
            let mut resp = client
                .get(format!("http://127.0.0.1:{port1}/__rush/dev/reload"))
                .send()
                .await
                .expect("can connect to the first server");
            let opening = next_sse_frame(&mut resp).await;
            assert!(
                !opening.contains("event: reload"),
                "a genuinely first connection must not be forced to reload: {opening:?}"
            );
            let epoch1 = frame_id(&opening).to_string();

            // Kill the first process outright — no graceful shutdown, exactly
            // what `AppProcess::shutdown` (and so a real `rush dev` restart)
            // does — then reap it before starting the replacement, same as
            // `dev::run`'s `old.shutdown().await` before `AppProcess::spawn`.
            server1.start_kill().expect("can signal the first server");
            tokio::time::timeout(Duration::from_secs(5), server1.wait())
                .await
                .expect("the first server exits within 5s after being killed")
                .expect("can wait on the first server");
            // The response we're still holding is now backed by a dead TCP
            // connection — nothing more will ever arrive on it. Dropping it
            // here stands in for the browser tab whose connection died along
            // with the old process; the assertions below never read from it
            // again.
            drop(resp);

            let (mut server2, port2) = spawn_server().await;

            // Reconnect — to the *new* process, exactly as a browser's
            // `EventSource` would once the new process starts accepting
            // connections — replaying the epoch the first process handed out
            // as `Last-Event-ID`, per the SSE spec, with no client code.
            let mut resp2 = client
                .get(format!("http://127.0.0.1:{port2}/__rush/dev/reload"))
                .header("last-event-id", &epoch1)
                .send()
                .await
                .expect("can connect to the second server");
            let frame2 = next_sse_frame(&mut resp2).await;
            assert!(
                frame2.contains("event: reload"),
                "a subscriber reconnecting across a real restart must get the missed reload \
                 immediately: {frame2:?}"
            );
            let epoch2 = frame_id(&frame2).to_string();
            assert_ne!(
                epoch1, epoch2,
                "a fresh process must pick a fresh epoch — got the same epoch twice, so this \
                 test isn't actually proving anything crossed a real restart"
            );

            server2.start_kill().ok();
            let _ = server2.wait().await;
        }
    }
}
