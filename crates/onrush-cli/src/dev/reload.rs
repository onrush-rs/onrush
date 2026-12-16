//! Telling the running app's browser tabs to reload — `rush dev`'s client for
//! the dev-only endpoint `onrush_web::Onrush::serve` mounts at
//! `POST /__rush/dev/reload` (see `onrush-web`'s `dev_reload` module).
//!
//! Only one of `rush dev`'s two paths ends here: a template-only change (the
//! fast path — no rebuild, minijinja's `AutoReloader` already re-reads the
//! file) posts once, straight away, to nudge whatever tab is already connected.
//!
//! **A fresh build's freshly-started app is deliberately *not* posted to from
//! here.** That process's own `/__rush/dev/reload` endpoint already delivers
//! the reload the moment a browser tab's `EventSource` reconnects to it — its
//! `Last-Event-ID` (resent automatically, no client code needed) won't match
//! the new process's freshly-chosen epoch, which the endpoint reads as "this
//! tab may have missed a reload" and answers immediately. A `POST` from here
//! after the restart would only race that: the new process has *just* started
//! accepting connections, so nothing guarantees a tab has resubscribed by the
//! time a POST from here could land — that race was the actual bug behind
//! "rebuilds never reload the browser" (see `onrush_web::dev_reload`'s module
//! doc for the full story). Fixing it lives entirely in that endpoint, not
//! here, so this module only ever needs to handle the case where nothing
//! restarted at all.
//!
//! The POST can still race the app not being listening yet at all (a
//! template-only edit made before the very first build finished), so
//! [`notify()`] retries a few times over a short window rather than firing once
//! and hoping — but stops at the first attempt that actually reaches the app:
//! the retries exist only to cover "not listening yet", never to nudge an
//! already-open tab twice. Every open `EventSource` gets exactly one `reload`
//! event out of one [`notify()`] call — anything else is `location.reload()`
//! firing more than once for a single save, which reads as the page
//! stuttering.

use std::time::Duration;

/// Delays between [`notify()`]'s attempts, each relative to the previous one — not
/// wall-clock offsets from the call. Covers the gap between the freshly
/// restarted app accepting this very connection and a browser tab's own
/// `EventSource` reconnecting to it, without holding up the event loop: the
/// caller doesn't await this (see `dev::run`), so the delay costs nothing there.
const ATTEMPTS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(200),
    Duration::from_millis(500),
];

/// POST to `base_url`'s dev-reload trigger, retrying on failure up to
/// [`ATTEMPTS`]'s schedule and stopping the moment one attempt succeeds — a
/// connection refused (no app up yet — a template edit before the first
/// successful build) or any other error is unremarkable and simply tried
/// again; there is nothing actionable to tell the user about a local dev
/// nudge that missed. Stopping on success (rather than always exhausting
/// every attempt) is what keeps one save from firing more than one `reload`
/// event at connected browser tabs — see the module doc.
pub async fn notify(client: &reqwest::Client, base_url: &str) {
    let url = format!("{base_url}/__rush/dev/reload");
    for delay in ATTEMPTS {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if let Ok(resp) = client.post(&url).send().await
            && resp.status().is_success()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A stand-in for the dev-reload endpoint: accepts connections on
    /// `listener` forever, replying `204 No Content` to every request and
    /// counting how many it has seen.
    async fn count_requests(listener: TcpListener, count: Arc<AtomicUsize>) {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            count.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await; // drain the request; contents don't matter
            let _ = socket
                .write_all(b"HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n")
                .await;
        }
    }

    /// The reload-storm blocker this guards: the first (zero-delay) attempt
    /// reaches a live app immediately, so the two follow-up attempts — meant
    /// only to cover a not-yet-listening app — must never fire. Before this
    /// fix, `notify` unconditionally ran all three, and one save fanned out
    /// three `reload` events to every open browser tab.
    #[tokio::test]
    async fn stops_after_the_first_successful_post() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        tokio::spawn(count_requests(listener, count.clone()));

        let client = reqwest::Client::new();
        notify(&client, &format!("http://{addr}")).await;

        // `notify` only returns once it has seen a successful response, and
        // the server increments `count` before writing that response — so by
        // the time `notify` returns, `count` already reflects every request it
        // made. No extra synchronization needed.
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    /// When nothing ever answers (no app up yet — a template edit before the
    /// first successful build), `notify` must still return once its attempts
    /// are exhausted rather than hanging the caller forever.
    #[tokio::test]
    async fn returns_once_every_attempt_is_exhausted_when_nothing_answers() {
        // Reserve a port, then drop the listener immediately so every
        // connection attempt is refused.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let client = reqwest::Client::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            notify(&client, &format!("http://{addr}")),
        )
        .await
        .expect("notify must return even when every attempt fails, not hang");
    }
}
