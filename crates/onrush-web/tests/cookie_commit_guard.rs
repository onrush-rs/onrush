//! `Committed<T>`/`RemovedCookie` are dropped without ever having `apply_to`
//! called: `#[must_use]` alone is satisfied by *any* use of the value (even a
//! harmless `committed.value()` read to render the new state into a template),
//! so it never actually catches a handler that commits and forgets to attach
//! the pending `Set-Cookie`. The drop-time guard (`cookie::ApplyGuard`, private)
//! backs that promise for real: dropping a commit/removal that never had
//! `apply_to`/`rollback` called logs a `tracing::error!`, in development *and*
//! production alike — never a panic.
//!
//! It's deliberately not a panic in either environment: a `?` bailing out on
//! some later fallible step, after a perfectly legitimate `commit()`/`remove()`,
//! drops the pending value on exactly the same code path a truly forgotten
//! `apply_to` does, and nothing about the drop itself can tell the two apart.
//! An earlier version of this guard panicked in development and, as a result,
//! could destroy a handler's real error whenever it bailed out with `?` after a
//! legitimate `commit()` — see `commit_then_a_later_bail_out_preserves_the_real_error`
//! below, which pins exactly that scenario.
//!
//! Lives in its own integration binary because `dev_mode` is a process-global
//! flag — each test owns it under a lock, like `pipeline_coverage.rs`.

// Holding the serialization guard across awaits is the point: the one test that
// awaits anything (the end-to-end handler test) owns the process-global flag for
// its whole body, same as `pipeline_coverage.rs`. Every such test runs on its own
// current-thread runtime and takes the lock exactly once, so it cannot deadlock.
#![allow(clippy::await_holding_lock)]

use axum::http::StatusCode;
use axum::routing::get;
use onrush_web::cookie::cookie_store;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use tower::ServiceExt;

#[derive(Default, Clone, Serialize, Deserialize)]
struct Cart {
    items: Vec<String>,
}

/// Serialize the tests: they all depend on the process-global dev-mode flag.
fn flags_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).to_string()
    }
}

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Install a capturing subscriber on this test's thread (WARN captures ERROR too).
fn capture_logs() -> (LogBuffer, tracing::subscriber::DefaultGuard) {
    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (buffer, guard)
}

// ---------------------------------------------------------------------------
// A forgotten commit/removal is logged — in development and production alike.
// ---------------------------------------------------------------------------

#[test]
fn a_forgotten_commit_is_logged_in_dev() {
    let _lock = flags_lock();
    onrush_core::error::set_dev_mode(true);
    let (logs, _guard) = capture_logs();

    // A handler that commits, reads the value back for a template, and forgets
    // to `apply_to` — the exact scenario `#[must_use]` alone waves through.
    let committed = cookie_store::<Cart>("cart", None)
        .parse_or_default()
        .update(|c| c.items.push("widget".to_string()))
        .commit()
        .unwrap();
    let _ = committed.value(); // "used" — and yet nothing was ever sent
    drop(committed); // must not panic — just logs

    let logs = logs.contents();
    assert!(
        logs.contains("was dropped without .apply_to"),
        "expected the forgotten-write error log, got: {logs}"
    );
}

#[test]
fn a_forgotten_removal_is_logged_in_dev() {
    let _lock = flags_lock();
    onrush_core::error::set_dev_mode(true);
    let (logs, _guard) = capture_logs();

    let removed = cookie_store::<Cart>("cart", None)
        .parse_or_default()
        .remove()
        .unwrap();
    drop(removed); // must not panic — just logs

    assert!(
        logs.contents().contains("was dropped without .apply_to"),
        "{}",
        logs.contents()
    );
}

#[test]
fn calling_apply_to_silences_the_log() {
    let _lock = flags_lock();
    onrush_core::error::set_dev_mode(true);
    let (logs, _guard) = capture_logs();

    let committed = cookie_store::<Cart>("cart", None)
        .parse_or_default()
        .update(|c| c.items.push("widget".to_string()))
        .commit()
        .unwrap();
    let mut resp = axum::response::Response::new(axum::body::Body::empty());
    committed.apply_to(&mut resp);
    drop(committed); // apply_to satisfied the guard — no log

    assert!(logs.contents().is_empty(), "{}", logs.contents());
}

#[test]
fn calling_rollback_silences_the_log() {
    let _lock = flags_lock();
    onrush_core::error::set_dev_mode(true);
    let (logs, _guard) = capture_logs();

    let committed = cookie_store::<Cart>("cart", None)
        .parse_or_default()
        .update(|c| c.items.push("widget".to_string()))
        .commit()
        .unwrap();
    committed.rollback(); // consumes self; no log

    assert!(logs.contents().is_empty(), "{}", logs.contents());
}

#[test]
fn into_value_alone_still_gets_logged() {
    let _lock = flags_lock();
    onrush_core::error::set_dev_mode(true);
    let (logs, _guard) = capture_logs();

    let committed = cookie_store::<Cart>("cart", None)
        .parse_or_default()
        .update(|c| c.items.push("widget".to_string()))
        .commit()
        .unwrap();
    // Moves the value out without ever attaching the cookie anywhere — must
    // still be flagged, exactly like the plain `.value()` case above.
    let _value = committed.into_value();

    assert!(
        logs.contents().contains("was dropped without .apply_to"),
        "into_value() must not silence the drop guard — it moves the value, not the cookie: {}",
        logs.contents()
    );
}

// ---------------------------------------------------------------------------
// The defect a dev-mode *panic* introduced (and this guard must not
// reintroduce): a `?` bailing out on a later, unrelated fallible step after a
// perfectly legitimate `commit()` must not lose that real error. Reproduces
// the exact shape the verifier caught: `let c = store.commit()?;
// later_step()?;`.
// ---------------------------------------------------------------------------

fn later_step_fails() -> Result<(), &'static str> {
    Err("the template failed to render")
}

fn commit_then_bail() -> Result<String, &'static str> {
    let committed = cookie_store::<Cart>("cart", None)
        .parse_or_default()
        .update(|c| c.items.push("widget".to_string()))
        .commit()
        .unwrap();
    later_step_fails()?; // drops `committed` on the way out, unapplied
    Ok(committed.into_value().items.join(","))
}

#[test]
fn commit_then_a_later_bail_out_preserves_the_real_error() {
    let _lock = flags_lock();
    onrush_core::error::set_dev_mode(true);
    let (logs, _guard) = capture_logs();

    // Must not panic: catch_unwind only exists here to prove that, if this
    // regresses back to a dev-mode panic, the test below still fails loudly
    // rather than the panic bubbling up and aborting the harness.
    let result = std::panic::catch_unwind(commit_then_bail);
    assert_eq!(
        result.expect("the drop guard must never panic — only log"),
        Err("the template failed to render"),
        "the ?'s real error must propagate untouched, not be replaced by a message about \
         the abandoned cookie commit"
    );
    // The forgotten-looking drop is still reported — harmlessly — so a
    // genuinely forgotten `apply_to` elsewhere is still visible.
    assert!(
        logs.contents().contains("was dropped without .apply_to"),
        "{}",
        logs.contents()
    );
}

// ---------------------------------------------------------------------------
// Production: identical behavior — logged, never fatal.
// ---------------------------------------------------------------------------

#[test]
fn a_forgotten_commit_is_logged_in_production() {
    let _lock = flags_lock();
    onrush_core::error::set_dev_mode(false);
    let (logs, _guard) = capture_logs();

    let committed = cookie_store::<Cart>("cart", None)
        .parse_or_default()
        .update(|c| c.items.push("widget".to_string()))
        .commit()
        .unwrap();
    drop(committed); // must not panic in production either

    let logs = logs.contents();
    assert!(
        logs.contains("was dropped without .apply_to"),
        "expected the forgotten-write error log, got: {logs}"
    );
}

#[test]
fn a_correctly_applied_commit_logs_nothing_in_production() {
    let _lock = flags_lock();
    onrush_core::error::set_dev_mode(false);
    let (logs, _guard) = capture_logs();

    let committed = cookie_store::<Cart>("cart", None)
        .parse_or_default()
        .update(|c| c.items.push("widget".to_string()))
        .commit()
        .unwrap();
    let mut resp = axum::response::Response::new(axum::body::Body::empty());
    committed.apply_to(&mut resp);
    drop(committed);

    assert!(logs.contents().is_empty(), "{}", logs.contents());
}

// ---------------------------------------------------------------------------
// End-to-end: a real handler that forgets `apply_to` still serves its
// response — the mistake is logged, not turned into a request failure — and
// the server keeps serving the next request either way.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_handler_that_forgets_apply_to_still_serves_the_response_but_logs() {
    let _lock = flags_lock();
    onrush_core::error::set_dev_mode(true);
    let (logs, _guard) = capture_logs();

    async fn forgetful_handler() -> &'static str {
        let committed = cookie_store::<Cart>("cart", None)
            .parse_or_default()
            .update(|c| c.items.push("widget".to_string()))
            .commit()
            .unwrap();
        let _ = committed.value(); // read, but never `apply_to`d
        "did not actually set a cookie"
    }

    let app = onrush_web::Onrush::harden(
        axum::Router::new().route("/forgetful", get(forgetful_handler)),
        4096,
    );

    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/forgetful")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // The forgotten apply_to no longer fails the request — only logs it.
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().get(axum::http::header::SET_COOKIE).is_none(),
        "the forgotten commit must not have produced a Set-Cookie"
    );

    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/forgetful")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert!(
        logs.contents().contains("was dropped without .apply_to"),
        "the forgotten write should still be visible in the logs: {}",
        logs.contents()
    );
}
