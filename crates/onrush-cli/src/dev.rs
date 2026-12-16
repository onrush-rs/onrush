//! `rush dev` — a watching dev server with browser auto-reload.
//!
//! Today onrush hot-reloads *templates* (minijinja's `AutoReloader` — see
//! `onrush_view::templating`), but a Rust change needs a manual `cargo run`.
//! `rush dev` closes that gap: build the app, start it, watch the source tree,
//! and on a change either rebuild-and-restart (a Rust/manifest edit) or just
//! nudge the browser to reload (a template edit — the fast path, since the
//! `AutoReloader` already picks it up with no rebuild).
//!
//! Five small pieces cooperate, tied together by the event loop in [`run`]:
//!
//! - [`watch::SourceWatcher`] watches the app's source tree and debounces
//!   filesystem events into a classified [`watch::Change`] — see its module
//!   docs for the template-vs-source split. Which directory *is* the template
//!   one starts as the scaffold's `templates/` and is corrected by
//!   [`meta::templates_dir`] once the app is up, since only the app knows what
//!   it passed to `.templates(…)`.
//! - [`build::BuildTask`] compiles the app in the background, cancellable — a
//!   rebuild triggered while one is already running (see [`rebuild`]) cancels
//!   and *awaits* the stale one before starting its replacement, so there is
//!   never more than one `cargo build` in flight and never an orphaned one
//!   left compiling.
//! - [`app_process::AppProcess`] is the running application itself.
//! - [`keyboard::Keyboard`] reports the manual rebuild request (`r` + Enter).
//! - [`reload::notify`] tells the running app's browser tabs to reload, over
//!   the dev-only endpoint `onrush_web::Onrush::serve` mounts in development
//!   (see onrush-web's `dev_reload` module) — used for the fast (template-only)
//!   path only. The slow (rebuild) path needs no push from here at all: it kills
//!   and replaces the very process that endpoint lives in, so any reload posted
//!   *after* the restart could still miss a browser tab that hasn't reconnected
//!   yet — see `onrush_web::dev_reload`'s module doc for how the endpoint itself
//!   closes that gap (via the SSE `Last-Event-ID` a reconnecting tab resends on
//!   its own) instead of `rush dev` racing to notify in time.
//!
//! `rush dev` also holds the **listening socket** itself and lends it to each app
//! process it spawns ([`listener`]), so a rebuild no longer closes the port. Measured
//! on the `blog` example, hammering the server while it restarts: 3-4 connections
//! refused per restart without it, 0 with. What it cannot rescue is a request that was
//! already *in flight* when the old process was killed — that needs a graceful
//! shutdown, not a preserved socket.
//!
//! One consequence worth knowing, because it changes what a broken app looks like: with
//! the port held open, a connection arriving while no app process is alive **waits** in
//! the accept backlog instead of being refused. In the ordinary flow that is the whole
//! point (the wait is the restart, measured in tens of milliseconds). But if the app
//! panics on boot repeatedly, a browser will hang rather than fail fast. The build
//! policy below keeps that rare — a failed *build* never replaces the running app — and
//! the terminal still prints the crash either way.
//!
//! The loop's policy: the running application is only ever replaced by a
//! *successful* build. While a rebuild is in flight, and after a failed one,
//! the previous process keeps serving — a broken save never takes down what was
//! already working, and the failure prints clearly to the terminal instead of
//! `rush dev` exiting.

mod app_process;
mod build;
mod keyboard;
mod listener;
mod meta;
mod reload;
mod watch;

use std::path::{Path, PathBuf};

use app_process::AppProcess;
use build::{BuildFailed, BuildTask};
use keyboard::Keyboard;
use watch::{Change, SourceWatcher};

/// `rush dev`: parse arguments, locate the app, and hand off to the async event
/// loop on a fresh multi-thread runtime. This binary has no `#[tokio::main]` —
/// every async subcommand (`assets vendor`, `db migrate`, …) builds its own
/// runtime the same way, only where it's needed.
pub fn cmd_dev(args: &[String]) -> Result<(), String> {
    if crate::wants_help(args) {
        print_help();
        return Ok(());
    }
    let (cargo_flags, rest) = crate::split_cargo_feature_flags(args)?;
    if let Some(other) = rest.first() {
        return Err(format!(
            "usage: rush dev [--features <list>] [--no-default-features]\n       \
             unexpected argument {other:?}"
        ));
    }
    let root = crate::find_app_root()?;
    let package = crate::gen_auth::app_package_name(&root);
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|e| format!("could not start the async runtime: {e}"))?;
    runtime.block_on(run(root, package, cargo_flags))
}

fn print_help() {
    println!("usage: rush dev [--features <list>] [--no-default-features]");
    println!();
    println!("Build the app, start it, and watch src/, templates/, migrations/, and");
    println!("Cargo.toml (everything under the app root except target/ and hidden entries)");
    println!("for changes:");
    println!();
    println!("  - a Rust/manifest edit rebuilds and restarts the app;");
    println!("  - a templates edit alone does neither — minijinja's AutoReloader already");
    println!("    re-reads the template on the next render (see the Views chapter) — it");
    println!("    just nudges any open browser tab to reload.");
    println!();
    println!("The templates directory is whichever one the app passed to .templates(...):");
    println!("the running app is asked, so an app that renders from somewhere other than");
    println!("templates/ still gets the no-rebuild path. It is printed on startup when it");
    println!("differs from that default.");
    println!();
    println!("A build failure prints cargo's own diagnostics and keeps watching — the");
    println!("previous build, if any, keeps serving until a save fixes it. Press r + Enter");
    println!("to trigger a rebuild manually; Ctrl-C stops the app and exits.");
    println!();
    println!("A page rendered through onrush's layout (page/page_template/layout) gets the");
    println!("browser-reload script automatically — no wiring required.");
    println!();
    println!("--features / -F and --no-default-features are passed to `cargo build`, e.g.");
    println!("`rush dev --features postgres` for the scaffold's Postgres feature.");
    println!();
    println!("Respects the same environment variables `cargo run` would: PORT / RUSH_PORT /");
    println!("BIND_IP for the bind address, RUSH_HOST for the external URL, DATABASE_URL,");
    println!("SECRET_KEY_BASE, and so on — set them before `rush dev`, same as `cargo run`.");
}

/// The event loop. See the module docs for the pieces and the overall policy.
async fn run(
    root: PathBuf,
    package: Option<String>,
    cargo_flags: Vec<String>,
) -> Result<(), String> {
    let mut watcher = SourceWatcher::start(&root)
        .map_err(|e| format!("could not watch {}: {e}", root.display()))?;
    let mut keyboard = Keyboard::start();
    let http = reqwest::Client::new();

    // Read the bind address the same way the app itself will (PORT/RUSH_PORT/
    // BIND_IP, via the same `Config::from_env`) — `rush dev` doesn't set or
    // override any of them, so whatever the developer exported before running
    // it reaches the app exactly as a plain `cargo run` would pass it through.
    let config = onrush_core::Config::from_env_for_local_dev().map_err(|e| e.to_string())?;
    let bind_url = format!("http://{}", config.bind_addr);

    // Hold the listening socket here, across every restart, and lend it to each app process
    // (see `listener`). Without it each rebuild closes the port for the moment between
    // killing the old process and the new one binding, and anything that connects in that
    // window is refused rather than queued. `None` means the address could not be bound —
    // most often because something else is already serving it — in which case the app binds
    // for itself and behaves exactly as it did before.
    let dev_listener = listener::DevListener::bind();

    println!("rush dev — watching {}", root.display());
    if let Some(l) = dev_listener.as_ref() {
        println!(
            "holding {} across restarts (no refused connections)",
            l.addr()
        );
    }
    println!("watching for file changes...");
    if keyboard.is_listening() {
        println!("press r + Enter to rebuild manually");
    }
    println!();

    let mut build: Option<BuildTask> = Some(BuildTask::spawn(
        root.clone(),
        package.clone(),
        cargo_flags.clone(),
    ));
    let mut app: Option<AppProcess> = None;
    println!("building...");

    // Where the app renders templates from, answered by the app itself once it
    // is up (`meta::templates_dir`). The watcher starts on the scaffold's
    // `templates/`; this corrects it for an app that chose otherwise, so a
    // template edit there takes the fast no-rebuild path instead of replacing
    // the process. Delivered through a channel rather than awaited inline: the
    // probe retries across the app's startup, and blocking the loop on it would
    // stall every other branch — including the shutdown signal — for as long as
    // a slow or never-listening app takes.
    let (meta_tx, mut meta_rx) = tokio::sync::mpsc::channel::<PathBuf>(1);

    loop {
        // `select!` evaluates every branch's initializer even when its `if`
        // guard is false (it just never polls the resulting future), so the
        // `unwrap()`s below sit inside lazy `async` blocks that are only ever
        // polled — and so only ever reached — under their matching guard.
        tokio::select! {
            _ = shutdown_signal() => {
                println!("\nshutting down...");
                if let Some(b) = build.take() {
                    b.cancel().await;
                }
                if let Some(a) = app.take() {
                    a.shutdown().await;
                }
                return Ok(());
            }

            result = async { build.as_mut().unwrap().finished().await }, if build.is_some() => {
                build = None;
                match result {
                    Ok(exe) => {
                        if let Some(old) = app.take() {
                            old.shutdown().await;
                        }
                        match AppProcess::spawn_with_listener(&exe, &root, dev_listener.as_ref()) {
                            Ok(new_app) => {
                                app = Some(new_app);
                                println!("ready — {}", config.host);
                                // Re-asked on every restart, not just the first:
                                // the answer can move (an edit to the
                                // `.templates(…)` call is itself a rebuild), and
                                // a fresh process is the only thing that can
                                // report the new one.
                                spawn_meta_probe(&http, &bind_url, meta_tx.clone());
                                // No `spawn_notify` here: this new process's own
                                // `/__rush/dev/reload` endpoint delivers the
                                // missed reload the moment a browser tab
                                // reconnects to it (its `Last-Event-ID` won't
                                // match this fresh process's epoch) — see
                                // `onrush_web::dev_reload`'s module doc. Posting
                                // from here too would just race that: the app
                                // only just started accepting connections, so
                                // nothing guarantees a tab has resubscribed by
                                // the time a POST from here could land.
                            }
                            Err(e) => {
                                eprintln!("failed to start the app: {e}");
                                println!("waiting for changes...");
                            }
                        }
                    }
                    Err(BuildFailed) => {
                        // Cargo's own diagnostics already streamed to stderr as
                        // they arrived (see `build::run`); nothing more to show.
                        println!(
                            "{}",
                            if app.is_some() {
                                "build failed; the previous build is still running — waiting for changes..."
                            } else {
                                "build failed — waiting for changes..."
                            }
                        );
                    }
                }
            }

            status = async { app.as_mut().unwrap().exited().await }, if app.is_some() => {
                app = None;
                match status {
                    Ok(status) => eprintln!("app exited ({status}); waiting for changes..."),
                    Err(e) => eprintln!("lost track of the app process ({e}); waiting for changes..."),
                }
            }

            Some(dir) = meta_rx.recv() => {
                // Reported once, and only when it actually moves the watcher off
                // what it was using — otherwise every restart would reprint a
                // line saying nothing changed.
                if watcher.set_templates_dir(dir) {
                    println!("templates: {}", watcher.templates_dir().display());
                }
            }

            change = watcher.changed() => {
                match change {
                    Change::Source => rebuild(&mut build, &root, package.clone(), &cargo_flags).await,
                    Change::TemplateOnly => {
                        println!("template changed — reloading (no rebuild)");
                        spawn_notify(&http, &bind_url);
                    }
                }
            }

            () = keyboard.rebuild_requested() => {
                rebuild(&mut build, &root, package.clone(), &cargo_flags).await;
            }
        }
    }
}

/// Start a rebuild, replacing any build already in flight.
///
/// A build still running when a new change arrives is compiling sources that
/// just changed again anyway, so it's cancelled rather than left to finish:
/// [`BuildTask::cancel`] kills the underlying `cargo` process (via `build::run`'s
/// own `select!` cancel branch, which kills and reaps it explicitly —
/// `kill_on_drop` is only the `Drop`-path safety net for a panic or an abort
/// that skips `cancel`) and is *awaited* here before the replacement is
/// spawned — not just dropped — so a rebuild triggered mid-build never has two
/// `cargo build`s running at once, even briefly, and never leaves a stale one
/// still compiling after its result stops mattering. The previously running
/// app, if any, is left untouched here: it keeps serving until the new build is
/// ready (see `run`'s `Ok(exe)` arm).
async fn rebuild(
    build: &mut Option<BuildTask>,
    root: &Path,
    package: Option<String>,
    cargo_flags: &[String],
) {
    if let Some(old) = build.take() {
        old.cancel().await;
    }
    *build = Some(BuildTask::spawn(
        root.to_path_buf(),
        package,
        cargo_flags.to_vec(),
    ));
    println!("building...");
}

/// Fire off [`reload::notify`] without blocking the event loop on it — the
/// retries it does internally take up to ~700ms (see its module docs), and
/// nothing in `run`'s loop needs to wait for a browser tab to actually reload.
fn spawn_notify(http: &reqwest::Client, bind_url: &str) {
    let http = http.clone();
    let bind_url = bind_url.to_string();
    tokio::spawn(async move { reload::notify(&http, &bind_url).await });
}

/// Ask the freshly started app where its templates live, off the event loop, and
/// hand the answer back through `tx` for `run` to apply.
///
/// Detached like [`spawn_notify`] and for the same reason: the probe retries
/// across the app's startup, and none of that may hold up the `select!`. A
/// `None` answer is dropped here rather than sent — there is nothing for `run`
/// to do with "no change", and every reason it happens is unremarkable (see
/// [`meta`]'s module doc). Sending on a full channel is likewise ignored: the
/// only way that happens is an answer still unread from a restart moments ago,
/// which the next probe supersedes anyway.
fn spawn_meta_probe(
    http: &reqwest::Client,
    bind_url: &str,
    tx: tokio::sync::mpsc::Sender<PathBuf>,
) {
    let http = http.clone();
    let bind_url = bind_url.to_string();
    tokio::spawn(async move {
        if let Some(dir) = meta::templates_dir(&http, &bind_url).await {
            let _ = tx.try_send(dir);
        }
    });
}

/// Resolve on Ctrl-C **or** SIGTERM — the same two signals
/// `onrush_web::Onrush::serve` treats as "stop", so `rush dev` shuts the app
/// down the same way a real deployment's orchestrator would.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
