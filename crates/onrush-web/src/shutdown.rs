//! The shutdown token: one process-wide "we are stopping" signal that long-lived
//! handlers can wait on.
//!
//! `axum::serve(..).with_graceful_shutdown(..)` stops *accepting* and then waits for
//! every open connection to finish. A connection that never finishes on its own (a
//! server-sent-events stream, a WebSocket, an MCP subscription) would hold that wait
//! open forever. [`Shutdown`] is how those handlers learn the drain began so they can
//! end themselves; [`Onrush::serve`](crate::Onrush::serve) then bounds whatever is
//! left with a grace period (see [`Onrush::shutdown_grace`](crate::Onrush::shutdown_grace)).
//!
//! Reach it with [`AppState::shutdown`](crate::AppState::shutdown):
//!
//! ```ignore
//! let shutdown = state.shutdown();
//! let events = shutdown.take_stream(stream);
//! ```

use std::time::Duration;

use tokio::sync::watch;
use tokio_stream::{Stream, StreamExt};

/// The default drain budget once shutdown is requested.
pub(crate) const DEFAULT_GRACE: Duration = Duration::from_secs(10);

/// The environment variable read for the drain budget when
/// [`Onrush::shutdown_grace`](crate::Onrush::shutdown_grace) was not called.
pub(crate) const GRACE_ENV: &str = "RUSH_SHUTDOWN_GRACE";

/// A cloneable view of the shutdown flag. Cheap to clone and to hold.
#[derive(Clone, Debug)]
pub struct Shutdown {
    rx: watch::Receiver<bool>,
}

impl Shutdown {
    pub(crate) fn new(rx: watch::Receiver<bool>) -> Self {
        Shutdown { rx }
    }

    /// Whether shutdown has been requested yet.
    pub fn is_requested(&self) -> bool {
        *self.rx.borrow()
    }

    /// Resolve once shutdown is requested (immediately, if it already was). If
    /// every [`AppState`](crate::AppState) clone is dropped without a request, this
    /// stays pending forever: shutdown was never asked for (a router consumed by a
    /// one-shot test call, for instance, must not read as "stop now").
    /// Cancel-safe: usable as a `select!` arm.
    pub async fn requested(&self) {
        let mut rx = self.rx.clone();
        if rx.wait_for(|requested| *requested).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Shutdown {
    /// End `stream` when shutdown is requested: the returned stream yields what
    /// `stream` yields, then finishes early, dropping the rest, once
    /// [`requested`](Self::requested) resolves. For SSE and other open-ended
    /// responses, which would otherwise hold the graceful drain open.
    pub fn take_stream<S>(&self, stream: S) -> impl Stream<Item = S::Item> + use<S>
    where
        S: Stream,
    {
        let shutdown = self.clone();
        let end = tokio_stream::once(()).then(move |()| {
            let shutdown = shutdown.clone();
            async move {
                shutdown.requested().await;
                None
            }
        });
        // The `None` sentinel after the inner stream ends the merged stream as soon as
        // the inner one is done, not only at shutdown.
        stream
            .map(Some)
            .chain(tokio_stream::once(None))
            .merge(end)
            .take_while(Option::is_some)
            .filter_map(|item| item)
    }
}

/// Parse a [`GRACE_ENV`] value: a non-negative number with an optional `ms`, `s`
/// (default) or `m` suffix, e.g. `30`, `30s`, `1.5s`, `500ms`, `2m`. Pure so it can
/// be tested without touching the environment.
pub(crate) fn parse_grace(raw: &str) -> Result<Duration, String> {
    let raw = raw.trim();
    let (number, unit) = if let Some(n) = raw.strip_suffix("ms") {
        (n, 0.001)
    } else if let Some(n) = raw.strip_suffix('s') {
        (n, 1.0)
    } else if let Some(n) = raw.strip_suffix('m') {
        (n, 60.0)
    } else {
        (raw, 1.0)
    };
    let value: f64 = number
        .trim()
        .parse()
        .map_err(|_| format!("`{raw}` is not a duration (try `10`, `500ms` or `2m`)"))?;
    if !value.is_finite() || value < 0.0 {
        return Err(format!("`{raw}` must be a non-negative duration"));
    }
    Duration::try_from_secs_f64(value * unit).map_err(|_| format!("`{raw}` is too large"))
}

/// Resolve the grace period: the builder's value wins, then the environment value
/// (empty counts as unset), then [`DEFAULT_GRACE`]. An invalid environment value is a
/// boot error, like `PORT` and `MAX_BODY_BYTES`.
pub(crate) fn resolve_grace(
    explicit: Option<Duration>,
    env: Option<&std::ffi::OsStr>,
) -> Result<Duration, String> {
    if let Some(d) = explicit {
        return Ok(d);
    }
    // Bytes that are not UTF-8 are an invalid value, not an absent one.
    let env = match env {
        None => None,
        Some(raw) => Some(
            raw.to_str()
                .ok_or_else(|| format!("invalid {GRACE_ENV}: value is not valid UTF-8"))?,
        ),
    };
    match env.map(str::trim).filter(|v| !v.is_empty()) {
        Some(raw) => parse_grace(raw).map_err(|e| format!("invalid {GRACE_ENV}: {e}")),
        None => Ok(DEFAULT_GRACE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_units() {
        assert_eq!(parse_grace("30").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_grace(" 30s ").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_grace("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_grace("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_grace("1.5").unwrap(), Duration::from_millis(1500));
        assert_eq!(parse_grace("0").unwrap(), Duration::ZERO);
    }

    #[test]
    fn rejects_garbage() {
        for bad in ["", "abc", "-1", "1h", "NaN", "inf", "1e400s"] {
            assert!(parse_grace(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn builder_beats_env_beats_default() {
        use std::ffi::OsStr;
        let five = Duration::from_secs(5);
        let os = |s: &'static str| Some(OsStr::new(s));
        assert_eq!(resolve_grace(Some(five), os("30")), Ok(five));
        assert_eq!(resolve_grace(None, os("30")), Ok(Duration::from_secs(30)));
        assert_eq!(resolve_grace(None, None), Ok(DEFAULT_GRACE));
        assert_eq!(resolve_grace(None, os("  ")), Ok(DEFAULT_GRACE));
        // A builder value hides a bad env value, like every other builder override.
        assert_eq!(resolve_grace(Some(five), os("soon")), Ok(five));
        let err = resolve_grace(None, os("30sec")).unwrap_err();
        assert!(err.starts_with("invalid RUSH_SHUTDOWN_GRACE"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_env_value_is_invalid_not_unset() {
        use std::os::unix::ffi::OsStrExt;
        let bad = std::ffi::OsStr::from_bytes(b"1\xff0");
        let err = resolve_grace(None, Some(bad)).unwrap_err();
        assert!(err.starts_with("invalid RUSH_SHUTDOWN_GRACE"), "{err}");
        // The builder still wins over it.
        let five = Duration::from_secs(5);
        assert_eq!(resolve_grace(Some(five), Some(bad)), Ok(five));
    }

    #[tokio::test]
    async fn take_stream_ends_when_the_inner_stream_ends() {
        let (_tx, rx) = watch::channel(false);
        let s = Shutdown::new(rx);
        let all = tokio::time::timeout(
            Duration::from_millis(500),
            s.take_stream(tokio_stream::iter([1, 2]))
                .collect::<Vec<_>>(),
        )
        .await
        .expect("a finite stream must end without a shutdown");
        assert_eq!(all, vec![1, 2]);
    }

    #[tokio::test]
    async fn take_stream_ends_the_stream_at_shutdown() {
        let (tx, rx) = watch::channel(false);
        let s = Shutdown::new(rx);
        let mut stream =
            Box::pin(s.take_stream(tokio_stream::iter([1, 2]).chain(tokio_stream::pending())));
        assert_eq!(stream.next().await, Some(1));
        assert_eq!(stream.next().await, Some(2));
        tx.send(true).unwrap();
        assert_eq!(stream.next().await, None);
    }

    #[tokio::test]
    async fn requested_resolves_after_the_flag_flips() {
        let (tx, rx) = watch::channel(false);
        let s = Shutdown::new(rx);
        assert!(!s.is_requested());
        let waiter = tokio::spawn({
            let s = s.clone();
            async move { s.requested().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        tx.send(true).unwrap();
        waiter.await.unwrap();
        assert!(s.is_requested());
        // Late subscribers see it immediately.
        s.requested().await;
    }

    #[tokio::test]
    async fn a_dropped_owner_is_not_a_shutdown_request() {
        let (tx, rx) = watch::channel(false);
        let s = Shutdown::new(rx);
        drop(tx);
        assert!(!s.is_requested());
        let pending = tokio::time::timeout(Duration::from_millis(50), s.requested()).await;
        assert!(pending.is_err(), "resolved without a request");
    }
}
