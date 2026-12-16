//! The manual rebuild trigger for `rush dev`: type `r` and press Enter.
//!
//! topcoat reads a single raw keypress; onrush-cli has no terminal/raw-mode
//! dependency to spend on that, so this reads whole lines instead — `r` + Enter,
//! not a bare `r`. Portable (`std::io::IsTerminal`, no new crate) and inert under
//! piped input (CI, a script), where it simply never resolves.

use std::io::{self, BufRead, IsTerminal};
use std::thread;

use tokio::sync::mpsc;

/// Listens for a manual rebuild request on stdin.
pub struct Keyboard {
    /// `None` when stdin isn't a terminal — nothing to listen for.
    presses: Option<mpsc::UnboundedReceiver<()>>,
}

impl Keyboard {
    /// Start listening. Reads lines from stdin on a background thread (blocking
    /// reads can't run on the async runtime); the thread exits with the process
    /// (stdin closes, `lines()` ends) — nothing to join or shut down explicitly.
    pub fn start() -> Self {
        if !io::stdin().is_terminal() {
            return Self { presses: None };
        }
        let (tx, presses) = mpsc::unbounded_channel();
        thread::spawn(move || {
            for line in io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if line.trim().eq_ignore_ascii_case("r") && tx.send(()).is_err() {
                    break; // the receiving end is gone — `rush dev` is shutting down
                }
            }
        });
        Self {
            presses: Some(presses),
        }
    }

    /// Whether keypresses are being listened for, and so the shortcut is worth
    /// announcing to the user.
    pub fn is_listening(&self) -> bool {
        self.presses.is_some()
    }

    /// Wait until `r` + Enter is entered. Resolves once per press.
    ///
    /// Never resolves without a terminal, or once the reader thread has stopped
    /// (stdin closed) — the branch then stays quietly pending, so the event loop
    /// it's selected alongside is driven by file changes alone instead of
    /// spinning.
    ///
    /// Cancel-safe: a press arriving before cancellation is queued by the reader
    /// thread (an unbounded channel) and reported by the next call.
    pub async fn rebuild_requested(&mut self) {
        match &mut self.presses {
            Some(presses) => {
                if presses.recv().await.is_none() {
                    // The reader thread is gone (stdin hit EOF, e.g. Ctrl-D was
                    // pressed in the terminal running `rush dev`) and the channel
                    // is closed for good — `recv` would otherwise resolve to
                    // `None` immediately on every future call, spinning the
                    // `select!` this method is awaited in. Latch to `None` so we
                    // fall into the pending branch, here and forever after.
                    self.presses = None;
                    std::future::pending::<()>().await;
                }
            }
            None => std::future::pending::<()>().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without a terminal (this test binary's own stdin, piped by the test
    /// harness), `Keyboard` must be inert — never resolve, never listen — rather
    /// than error or busy-loop.
    #[tokio::test]
    async fn inert_without_a_terminal() {
        let mut keyboard = Keyboard::start();
        assert!(!keyboard.is_listening());
        // If this ever resolved, the surrounding `select!` in `dev::run` would
        // spin; bound the wait so a regression fails the test instead of hanging
        // the suite.
        let resolved = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            keyboard.rebuild_requested(),
        )
        .await;
        assert!(
            resolved.is_err(),
            "rebuild_requested resolved with no terminal"
        );
    }

    /// Once the reader thread's sender is dropped (stdin hit EOF — e.g. Ctrl-D
    /// in the terminal running `rush dev`, or the process feeding it closed its
    /// pipe), `recv` resolves to `None` on every call. `rebuild_requested` must
    /// latch that into a permanently-pending branch rather than returning
    /// immediately forever, which would spin the `select!` loop in `dev::run`
    /// into an unbounded rebuild storm.
    #[tokio::test]
    async fn stays_pending_forever_after_the_reader_thread_is_gone() {
        let (tx, presses) = mpsc::unbounded_channel();
        drop(tx); // simulate the reader thread having exited on EOF
        let mut keyboard = Keyboard {
            presses: Some(presses),
        };

        // First call observes the closed channel and must latch to `None`
        // instead of returning immediately.
        let first = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            keyboard.rebuild_requested(),
        )
        .await;
        assert!(
            first.is_err(),
            "rebuild_requested resolved immediately on a closed channel"
        );
        assert!(
            keyboard.presses.is_none(),
            "the dead receiver should have been latched to None"
        );

        // A second call must stay pending too — this is the regression this
        // test exists to catch: a bare `presses.recv().await;` that discards
        // the result would resolve here (and on every subsequent call)
        // immediately, spinning the caller's select! loop.
        let second = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            keyboard.rebuild_requested(),
        )
        .await;
        assert!(
            second.is_err(),
            "rebuild_requested resolved again after latching to None"
        );
    }
}
