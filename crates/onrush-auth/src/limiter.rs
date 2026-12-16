//! Request admission uses [`RateLimiter::try_attempt`]: reserve before credential
//! work and count admitted attempts. Generated login keys combine trusted peer
//! and identity; successful authentication clears that bucket. Full tables evict
//! under the bounded policy below instead of refusing every new identity.
//!
//! [`RateLimiter`] is an in-memory login throttle with a lockout window.
//!
//! It counts admitted attempts per key. The submitted identity (for example the
//! email) is the right key, because an online-guessing attack must fix it. After
//! `max_failures` attempts, the key is **locked** until the window that started at
//! its first attempt passes. A successful login clears the key.
//!
//! ## Where the state lives
//!
//! `RateLimiter` is `Clone` (an `Arc` inside) and deliberately **not** a global:
//! construct one where the app is built and share that handle — the generated
//! controller installs it as an axum `Extension` on its own routes, so every test
//! app gets fresh state and production gets exactly one. Memory is bounded: the
//! table holds at most `max_entries` keys (default [`DEFAULT_MAX_ENTRIES`]) — an
//! attacker spraying identities can churn the table, but can't grow it.
//!
//! ## Spraying can't hand a lockout back
//!
//! Making room for a new key must never be a way to *clear* someone's lockout, so
//! eviction works to two rules:
//!
//! 1. **Locked buckets keep to a quota** — at most half the table. A full table
//!    therefore always holds an unlocked bucket to reuse, so while locks are
//!    within quota not one of them is dropped to make room. Past the quota the
//!    surplus locks pay for the newcomer out of their own group — and that
//!    surplus is precisely what an attacker has to manufacture and keep alive.
//!    The quota cuts both ways: it also keeps half the table available for
//!    *counting*, so an attacker can't lock up the whole key space and leave a
//!    victim's in-progress count as the only thing left to evict.
//! 2. **The victim is drawn at random** from whichever group is paying (expired
//!    buckets first, of course — those carry no live lockout). The draw isn't
//!    observable from outside, so an attacker cannot *steer* eviction onto a
//!    chosen identity; every candidate is equally likely.
//!
//! The insert itself is never skipped: a new identity's attempts are always
//! counted, so the table can't be pushed into a state where it stops throttling.
//!
//! The table is finite, so this is a cost, not an impossibility — and it's about
//! as high as a fixed-size table allows: *something* must be dropped to admit a
//! new key, and a uniform draw is the best any policy can do for the key you'd
//! rather keep. Two strategies survive, both expensive and loud (every one of
//! these requests also buys an Argon2 hash on the login route):
//!
//! * **Outspend the counting half** — about `max_entries / 2` sprayed identities
//!   *per guess* (~5 000 requests at the defaults) keeps churning a victim's
//!   in-progress count so it never reaches the limit.
//! * **Buy back a lockout** — hold more than `max_entries / 2` identities locked
//!   at once (≥ `max_entries / 2 × max_failures` failed logins inside the window),
//!   then land a `1 / locked` draw, re-locking a fresh identity after each miss:
//!   order 10⁵ requests per lockout cleared at the defaults.
//!
//! One sprayed request used to do either. Lowering `max_entries` lowers the price
//! proportionally, so pair this with an IP-based
//! [`onrush_web::ratelimit::RateLimit`] layer if you expect spray traffic.
//!
//! ## No enumeration
//!
//! Lockout is keyed by the *submitted* identity whether or not an account exists —
//! unknown emails lock out exactly like real ones — so the lockout response
//! reveals nothing about which accounts exist. Keep the lockout message generic.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// If no cap is given, the failure table holds at most this many keys.
pub const DEFAULT_MAX_ENTRIES: usize = 10_000;

/// One key's failure tally inside the current window.
struct Bucket {
    failures: u32,
    window_started: Instant,
}

/// An in-memory attempt limiter with a lockout window. See the
/// module docs for semantics and wiring.
///
/// ```
/// use std::time::Duration;
/// use onrush_auth::RateLimiter;
///
/// let limiter = RateLimiter::new(3, Duration::from_secs(60));
/// for _ in 0..3 {
///     assert!(limiter.try_attempt("ada@example.com"));
/// }
/// assert!(!limiter.try_attempt("ada@example.com")); // …until the window passes
/// limiter.clear("ada@example.com");                 // e.g. after a successful login
/// assert!(limiter.try_attempt("ada@example.com"));
/// ```
#[derive(Clone)]
pub struct RateLimiter {
    inner: Arc<Mutex<HashMap<String, Bucket>>>,
    max_failures: u32,
    window: Duration,
    max_entries: usize,
}

impl RateLimiter {
    /// A limiter that locks a key after `max_failures` failures within `window`,
    /// for the remainder of that window. Holds at most [`DEFAULT_MAX_ENTRIES`]
    /// keys; tune with [`with_max_entries`](Self::with_max_entries).
    pub fn new(max_failures: u32, window: Duration) -> Self {
        RateLimiter {
            inner: Arc::new(Mutex::new(HashMap::new())),
            // 0 would lock everyone out before their first try; clamp to 1.
            max_failures: max_failures.max(1),
            window,
            max_entries: DEFAULT_MAX_ENTRIES,
        }
    }

    /// Cap the failure table at `max_entries` keys (minimum 1). On overflow,
    /// expired buckets are dropped first, then one live bucket at random —
    /// locked-out buckets only while they hold more than half the table, so a
    /// lockout is never what pays for a sprayed identity (see the module docs).
    /// The cap doubles as an attacker's price list: dislodging one particular
    /// tracked key costs on the order of `max_entries` sprayed identities inside
    /// the window, so tune it down only behind an IP-based limiter.
    pub fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = max_entries.max(1);
        self
    }

    /// Atomically reserve one attempt before starting authentication work.
    /// Counts admitted attempts (including successes/cancellation) for the window.
    /// Successful authentication may clear
    /// its peer-scoped bucket. A full table evicts using the bounded policy above.
    /// Keys over 1024 bytes are refused before allocation, bounding retained bytes
    /// as well as entry count. Generated email identities fit within this cap.
    pub fn try_attempt(&self, key: &str) -> bool {
        if key.len() > 1024 {
            return false;
        }
        let mut map = self.lock();
        if let Some(bucket) = map.get_mut(key) {
            if bucket.window_started.elapsed() > self.window {
                bucket.failures = 0;
                bucket.window_started = Instant::now();
            }
            if bucket.failures >= self.max_failures {
                return false;
            }
            bucket.failures += 1;
            return true;
        }
        if map.len() >= self.max_entries {
            self.evict(&mut map);
        }
        map.insert(
            key.to_owned(),
            Bucket {
                failures: 1,
                window_started: Instant::now(),
            },
        );
        true
    }

    /// Forget `key` — call on a successful login so a legitimate user's earlier
    /// typos don't linger toward a future lockout.
    pub fn clear(&self, key: &str) {
        self.lock().remove(key);
    }

    /// How many keys the failure table currently holds (for tests/observability).
    pub fn tracked_keys(&self) -> usize {
        self.lock().len()
    }

    /// Is `bucket` locked out as of `now`? (It reached the failure limit and the
    /// window that started at its first counted failure hasn't passed.) One
    /// definition, shared by [`try_attempt`](Self::try_attempt) and [`evict`](Self::evict).
    fn locked(&self, bucket: &Bucket, now: Instant) -> bool {
        bucket.failures >= self.max_failures
            && now.saturating_duration_since(bucket.window_started) <= self.window
    }

    /// How many buckets may be in the locked state at once: half the table
    /// (at least one). See [`evict`](Self::evict) for what the quota buys.
    fn locked_quota(&self) -> usize {
        (self.max_entries / 2).max(1)
    }

    /// Make room for one new key. Expired buckets go first — they carry no live
    /// lockout. If nothing had expired, drop exactly one live bucket, drawn **at
    /// random** from either the locked buckets (only while they are over their
    /// [quota](Self::locked_quota)) or the unlocked ones (otherwise).
    ///
    /// Every part of that is load-bearing:
    ///
    /// * Dropping a locked bucket hands that key a fresh count, so the old
    ///   "evict the oldest live bucket" rule was a gift to an attacker spraying
    ///   throwaway identities: a locked-out victim is *precisely* the oldest live
    ///   bucket, so a single sprayed request cleared the lockout. While locks stay
    ///   within their quota, no lockout is dropped to admit a newcomer at all; past
    ///   the quota the locked group pays out of its own ranks, so it is the surplus
    ///   locks an attacker had to manufacture that fund the newcomer's slot.
    /// * The quota also keeps half the table free for *counting*, so flooding the
    ///   limiter with locked-out throwaways can't leave a victim's in-progress
    ///   count as the only evictable bucket (which would suppress the lockout just
    ///   as effectively as clearing it).
    /// * The draw is random and unobservable from outside, so an attacker can't
    ///   steer eviction onto a chosen identity: with the table full, any one
    ///   candidate is dislodged with probability at most `2 / max_entries` per
    ///   insert.
    /// * It always frees a slot when the table is non-empty, so the insert that
    ///   follows always happens. Refusing it instead would let a saturated table
    ///   stop counting failures altogether — a far worse, attacker-reachable
    ///   failure mode than churn.
    fn evict(&self, map: &mut HashMap<String, Bucket>) {
        use rand::RngExt;

        // One timestamp for the whole pass, so "expired"/"locked" can't flip
        // between the counting and the picking below.
        let now = Instant::now();
        let before = map.len();
        map.retain(|_, b| now.saturating_duration_since(b.window_started) <= self.window);
        if map.len() < before {
            return;
        }
        let locked = map.values().filter(|b| self.locked(b, now)).count();
        // Over quota, the locked buckets pay for the newcomer themselves. The
        // `locked == len` arm only bites for a table so small that the quota
        // can't hold any slot back (`max_entries == 1`); it keeps the promise
        // that a slot is always freed.
        let take_locked = locked > self.locked_quota() || locked == map.len();
        let candidates = if take_locked {
            locked
        } else {
            map.len() - locked
        };
        if candidates == 0 {
            return; // Empty table — the insert alone can't breach the cap.
        }
        let mut nth = rand::rng().random_range(0..candidates);
        let mut chosen = None;
        for (key, bucket) in map.iter() {
            if self.locked(bucket, now) != take_locked {
                continue;
            }
            if nth == 0 {
                chosen = Some(key.clone());
                break;
            }
            nth -= 1;
        }
        if let Some(key) = chosen {
            map.remove(&key);
        }
    }

    /// Lock the table, recovering from a poisoned mutex — a panic elsewhere must
    /// not turn the login route into a permanent 500.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Bucket>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl std::fmt::Debug for RateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimiter")
            .field("max_failures", &self.max_failures)
            .field("window", &self.window)
            .field("max_entries", &self.max_entries)
            .field("tracked_keys", &self.tracked_keys())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Peek at the lock state without reserving an attempt.
    fn is_locked(limiter: &RateLimiter, key: &str) -> bool {
        let map = limiter.lock();
        map.get(key)
            .is_some_and(|b| limiter.locked(b, Instant::now()))
    }

    #[test]
    fn locks_after_max_failures_and_clears_on_success() {
        let limiter = RateLimiter::new(3, Duration::from_secs(60));
        assert!(!is_locked(&limiter, "a@x.com"));
        limiter.try_attempt("a@x.com");
        limiter.try_attempt("a@x.com");
        assert!(!is_locked(&limiter, "a@x.com")); // 2 < 3
        limiter.try_attempt("a@x.com");
        assert!(is_locked(&limiter, "a@x.com"));
        // Other keys are unaffected — per-identity, not global.
        assert!(!is_locked(&limiter, "b@x.com"));
        limiter.clear("a@x.com");
        assert!(!is_locked(&limiter, "a@x.com"));
    }

    #[test]
    fn unlocks_after_the_window_passes() {
        let limiter = RateLimiter::new(2, Duration::from_millis(50));
        limiter.try_attempt("a@x.com");
        limiter.try_attempt("a@x.com");
        assert!(is_locked(&limiter, "a@x.com"));
        std::thread::sleep(Duration::from_millis(70));
        // The window has passed: no longer locked…
        assert!(!is_locked(&limiter, "a@x.com"));
        // …and the next failure starts a fresh window at count 1.
        limiter.try_attempt("a@x.com");
        assert!(!is_locked(&limiter, "a@x.com"));
    }

    #[test]
    fn capped_table_evicts_instead_of_growing() {
        let limiter = RateLimiter::new(5, Duration::from_secs(60)).with_max_entries(3);
        for key in ["a", "b", "c", "d", "e"] {
            limiter.try_attempt(key);
        }
        // Nothing expired, so each overflow evicted one live bucket.
        assert_eq!(limiter.tracked_keys(), 3);
        // Repeat failures on a tracked key don't grow the table either.
        limiter.try_attempt("e");
        assert_eq!(limiter.tracked_keys(), 3);
    }

    #[test]
    fn eviction_prefers_expired_buckets() {
        let limiter = RateLimiter::new(5, Duration::from_millis(10)).with_max_entries(2);
        limiter.try_attempt("old-1");
        limiter.try_attempt("old-2");
        std::thread::sleep(Duration::from_millis(25));
        // Both existing buckets have expired; the insert sweeps them all out.
        limiter.try_attempt("fresh");
        assert_eq!(limiter.tracked_keys(), 1);
        assert!(!is_locked(&limiter, "old-1"));
    }

    #[test]
    fn identity_spray_cannot_evict_a_locked_bucket() {
        // The victim is locked out *and* is the oldest bucket in the table — the
        // exact shape the old "evict the oldest live bucket" rule handed to an
        // attacker for the price of one sprayed request.
        let limiter = RateLimiter::new(2, Duration::from_secs(60)).with_max_entries(4);
        limiter.try_attempt("victim@x.com");
        limiter.try_attempt("victim@x.com");
        assert!(is_locked(&limiter, "victim@x.com"));

        for i in 0..500 {
            limiter.try_attempt(&format!("spray-{i}@x.com"));
        }

        // The table stayed bounded, and the lockout survived the flood: sprayed
        // identities are unlocked buckets, so they only ever displace each other.
        assert_eq!(limiter.tracked_keys(), 4);
        assert!(is_locked(&limiter, "victim@x.com"));
    }

    #[test]
    fn locked_throwaways_cannot_starve_the_counting_half() {
        // The other way to defeat a lockout is to stop it being reached: fill the
        // table with locked-out throwaways so the victim's in-progress count is
        // the only bucket left to evict. The quota says otherwise — over-quota
        // locked buckets are the ones that pay for newcomers.
        let limiter = RateLimiter::new(2, Duration::from_secs(60)).with_max_entries(4);
        for t in ["t1", "t2", "t3", "t4"] {
            limiter.try_attempt(t);
            limiter.try_attempt(t);
        }
        assert_eq!(limiter.tracked_keys(), 4); // full, and every key locked

        // The victim's first failure lands (evicting one over-quota lock)…
        limiter.try_attempt("victim@x.com");
        assert!(!is_locked(&limiter, "victim@x.com"));
        // …and a sprayed identity displaces another lock, not the fresh count.
        limiter.try_attempt("spray@x.com");
        // So the victim's second failure still locks the account out.
        limiter.try_attempt("victim@x.com");
        assert!(is_locked(&limiter, "victim@x.com"));
        assert_eq!(limiter.tracked_keys(), 4);
    }

    #[test]
    fn a_fully_locked_table_still_counts_a_new_key() {
        // max_failures = 1 locks every key the moment it appears, so the table
        // saturates with locked buckets — the state in which refusing the insert
        // would silently stop throttling logins altogether (a global fail-open).
        let limiter = RateLimiter::new(1, Duration::from_secs(60)).with_max_entries(2);
        limiter.try_attempt("a@x.com");
        limiter.try_attempt("b@x.com");
        assert!(is_locked(&limiter, "a@x.com") && is_locked(&limiter, "b@x.com"));

        limiter.try_attempt("c@x.com");

        // The newcomer's failure was counted (so it locks out like any other)…
        assert!(is_locked(&limiter, "c@x.com"));
        // …exactly one earlier lock made way for it, and the cap held.
        assert_eq!(limiter.tracked_keys(), 2);
        assert_eq!(
            ["a@x.com", "b@x.com"]
                .iter()
                .filter(|k| is_locked(&limiter, k))
                .count(),
            1
        );
    }

    #[test]
    fn zero_max_failures_is_clamped_to_one() {
        let limiter = RateLimiter::new(0, Duration::from_secs(60));
        // Not locked before any failure — a 0 limit must not pre-lock everyone.
        assert!(!is_locked(&limiter, "a@x.com"));
        limiter.try_attempt("a@x.com");
        assert!(is_locked(&limiter, "a@x.com"));
    }

    #[test]
    fn clones_share_state() {
        let limiter = RateLimiter::new(1, Duration::from_secs(60));
        let clone = limiter.clone();
        clone.try_attempt("a@x.com");
        assert!(is_locked(&limiter, "a@x.com"));
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    #[test]
    fn oversized_identity_cannot_fill_the_bounded_table_with_unbounded_bytes() {
        let limiter = RateLimiter::new(3, Duration::from_secs(60));
        assert!(!limiter.try_attempt(&"x".repeat(1025)));
        assert_eq!(limiter.tracked_keys(), 0);
        assert!(limiter.try_attempt(&"x".repeat(1024)));
        assert_eq!(limiter.tracked_keys(), 1);
    }

    #[test]
    fn concurrent_attempts_are_reserved_atomically() {
        let limiter = RateLimiter::new(3, Duration::from_secs(60));
        let barrier = Arc::new(std::sync::Barrier::new(32));
        let tasks: Vec<_> = (0..32)
            .map(|_| {
                let (limiter, barrier) = (limiter.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    limiter.try_attempt("same")
                })
            })
            .collect();
        assert_eq!(
            tasks
                .into_iter()
                .map(|t| usize::from(t.join().unwrap()))
                .sum::<usize>(),
            3
        );
        let limiter = RateLimiter::new(3, Duration::from_secs(60)).with_max_entries(1);
        assert!(limiter.try_attempt("first"));
        assert!(limiter.try_attempt("spray"));
        assert_eq!(limiter.tracked_keys(), 1);
    }
}
