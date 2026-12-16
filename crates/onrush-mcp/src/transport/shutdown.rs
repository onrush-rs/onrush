//! Process-shutdown detection for `subscriptions/listen`'s **graceful closure** (spec: "When the
//! server ends a subscription on its own initiative (for example, during shutdown), it **SHOULD**
//! respond to the original `subscriptions/listen` request with an empty result before closing the
//! stream" —
//! <https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/subscriptions#graceful-closure>).
//!
//! **Fallback.** Streams also end when the app's own shutdown token fires
//! (`AppState::shutdown`, see `subscriptions::either_shutdown`), which is what `Onrush::serve`
//! flips; the OS-signal listener below remains for routers served some other way.
//!
//! `Mcp::routes` spawns [`wait_for_shutdown_signal`] once per built server, feeding the
//! per-[`McpServer`](crate::server::McpServer) shutdown watch channel that every open
//! `subscriptions/listen` stream (see [`super::subscriptions`]) selects against: the moment this
//! resolves, each stream emits its graceful-closure response and ends — which is also what lets
//! `axum::serve(..).with_graceful_shutdown(..)`'s own drain (in `onrush_web::Onrush::serve`)
//! actually complete, instead of hanging forever on a stream this revision otherwise never closes
//! on its own.
//!
//! **Why this duplicates `onrush_web::app::shutdown_signal` instead of sharing it:** that listener
//! is private to `Onrush::serve`, which owns the `TcpListener` and has no notion of "the app also
//! mounted an MCP router" — onrush-mcp only ever hands `Onrush::serve` a `Router`, never a handle
//! back. Watching for the same OS signal a second time, independently, is the only way onrush-mcp
//! can know shutdown started without onrush-web growing MCP-specific plumbing. Tokio supports any
//! number of independent listeners for the same signal (`ctrl_c`/`unix::signal` both fan out to
//! every caller), so the duplication costs nothing beyond the two listeners themselves.
//!
//! **Side effect: process-wide signal disposition.** `tokio::signal::unix::signal` replaces
//! SIGINT/SIGTERM's default disposition with tokio's own handler the first time it's installed
//! anywhere in the process — this is a one-time, process-wide change, not something scoped to
//! this listener alone. Harmless under `Onrush::serve` (which installs the same handlers for its
//! own graceful shutdown), but a consumer that calls [`crate::builder::Mcp::routes`] outside that
//! path and serves the resulting `Router` some other way installs this disposition too, and each
//! `.routes(..)` call adds one more independent listener for the same signal.

/// Resolve when the process receives Ctrl-C **or** SIGTERM — whichever comes first. Every
/// container orchestrator (Docker, Kubernetes, systemd, Fly, Render) stops a process with
/// SIGTERM, not Ctrl-C's SIGINT, so both are watched (mirrors
/// `onrush_web::app::shutdown_signal`'s identical reasoning).
pub(crate) async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use super::wait_for_shutdown_signal;

    /// Proves `wait_for_shutdown_signal` actually reacts to a real SIGTERM, not just to a
    /// hand-rolled `watch::channel` — mirrors `onrush_web::app`'s own
    /// `resolves_on_sigterm_not_just_ctrl_c` test (same crate family, same technique). Without
    /// this, deleting the `terminate`/`select!` machinery entirely and leaving only the `ctrl_c`
    /// branch would still pass every other test in the crate — every `subscriptions/listen` test
    /// drives its own `watch::channel` directly and never calls this function at all.
    #[tokio::test]
    async fn resolves_on_sigterm_not_just_ctrl_c() {
        let handle = tokio::spawn(wait_for_shutdown_signal());
        // Give the spawned task a moment to install the signal listener before raising —
        // tokio's listener takes over SIGTERM's disposition once installed, so this does not
        // kill the test process.
        tokio::time::sleep(Duration::from_millis(50)).await;
        // SAFETY: raising a signal at our own process is not memory-unsafe; it's exactly what a
        // container orchestrator's `kill` does from outside.
        unsafe {
            libc::raise(libc::SIGTERM);
        }
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("wait_for_shutdown_signal did not resolve on SIGTERM")
            .unwrap();
    }
}
