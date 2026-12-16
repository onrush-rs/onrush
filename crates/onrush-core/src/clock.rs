//! The clock of the app.
//!
//! Every place that the framework stamps or decides by time asks one [`Clock`]: the managed
//! columns (`created_at`, `updated_at`, `soft_delete`), the audit rows, `state.today()`, and
//! the scheduling of jobs. In production the clock is the system clock. A test can use a clock
//! that it sets and advances, so a test can backdate a sale or check a "yesterday" report.
//!
//! Get the clock from [`Config::clock`](crate::Config::clock), `AppState::clock()` or
//! `Repo::clock()`. All clones of a [`Clock`] share one state.
//!
//! # What the clock does not cover
//!
//! Security expiry reads the system clock on purpose: sessions, signed tokens (password reset,
//! email confirmation, API and MCP tokens), upload grants, rate limits and idempotency keys.
//! A test clock that moves back must not make an expired token valid again. A test that needs
//! an expired token signs one with a past `exp`.
//!
//! # Production
//!
//! A production config refuses a clock that tests can set ([`Config::validate`](crate::Config::validate)).

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// No frozen time: the clock follows the system clock.
const FOLLOW_SYSTEM: i64 = i64::MIN;

#[derive(Debug)]
struct Inner {
    /// `true` for a clock that a test can set.
    settable: bool,
    /// The frozen time in epoch milliseconds, or `FOLLOW_SYSTEM`.
    frozen_ms: AtomicI64,
}

/// A source of the current time. Cheap to clone: all clones share one state.
#[derive(Clone, Debug)]
pub struct Clock(Arc<Inner>);

fn system_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

impl Default for Clock {
    fn default() -> Self {
        Self::system()
    }
}

impl Clock {
    /// The system clock. It cannot be set.
    pub fn system() -> Self {
        Clock(Arc::new(Inner {
            settable: false,
            frozen_ms: AtomicI64::new(FOLLOW_SYSTEM),
        }))
    }

    /// A clock that tests can set. It follows the system clock until the first
    /// [`set`](Self::set) or [`advance`](Self::advance), then it stays at the time you gave
    /// until you move it again. A production config refuses it.
    pub fn for_test() -> Self {
        Clock(Arc::new(Inner {
            settable: true,
            frozen_ms: AtomicI64::new(FOLLOW_SYSTEM),
        }))
    }

    /// `true` when tests can set this clock.
    pub fn is_settable(&self) -> bool {
        self.0.settable
    }

    fn now_ms(&self) -> i64 {
        match self.0.frozen_ms.load(Ordering::SeqCst) {
            FOLLOW_SYSTEM => system_ms(),
            frozen => frozen,
        }
    }

    /// Whole Unix seconds now.
    pub fn now_secs(&self) -> i64 {
        self.now_ms().div_euclid(1000)
    }

    /// Now as a `jiff::Timestamp`.
    pub fn timestamp(&self) -> jiff::Timestamp {
        jiff::Timestamp::from_millisecond(self.now_ms()).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
    }

    fn require_settable(&self) {
        assert!(
            self.0.settable,
            "this clock is the system clock. Only a clock from `Clock::for_test()` (the default \
             of `Config::for_test()`) can be set"
        );
    }

    /// Freeze the clock at `epoch_secs`.
    ///
    /// # Panics
    ///
    /// Panics on the system clock.
    pub fn set(&self, epoch_secs: i64) {
        self.require_settable();
        self.0
            .frozen_ms
            .store(epoch_secs.saturating_mul(1000), Ordering::SeqCst);
    }

    /// Move the clock forward by `secs` (back for a negative number). A clock that still
    /// follows the system clock freezes at its current time first.
    ///
    /// # Panics
    ///
    /// Panics on the system clock.
    pub fn advance(&self, secs: i64) {
        self.require_settable();
        let delta = secs.saturating_mul(1000);
        let mut cur = self.0.frozen_ms.load(Ordering::SeqCst);
        loop {
            let base = if cur == FOLLOW_SYSTEM {
                system_ms()
            } else {
                cur
            };
            match self.0.frozen_ms.compare_exchange(
                cur,
                base.saturating_add(delta),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_clock_follows_the_system_until_it_is_set() {
        let c = Clock::for_test();
        let real = crate::now_secs_i64();
        assert!((c.now_secs() - real).abs() <= 2);
        c.set(1_000_000);
        assert_eq!(c.now_secs(), 1_000_000);
        c.advance(86_400);
        assert_eq!(c.now_secs(), 1_086_400);
        c.advance(-86_400);
        assert_eq!(c.now_secs(), 1_000_000);
        assert_eq!(c.timestamp().as_second(), 1_000_000);
    }

    #[test]
    fn clones_share_one_state() {
        let a = Clock::for_test();
        let b = a.clone();
        a.set(42);
        assert_eq!(b.now_secs(), 42);
    }

    #[test]
    #[should_panic(expected = "system clock")]
    fn the_system_clock_cannot_be_set() {
        Clock::system().set(1);
    }

    #[test]
    fn advance_from_the_system_clock_freezes_there() {
        let c = Clock::for_test();
        c.advance(3600);
        let real = crate::now_secs_i64();
        assert!((c.now_secs() - (real + 3600)).abs() <= 2);
    }
}
