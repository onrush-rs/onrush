//! Per-ticket entry accounting for `POST /live/uploads`.
//!
//! A slot ticket grants exactly `max_entries` files (see
//! [`UploadConfig`](crate::socket::UploadConfig)), but the upload route and
//! the live connection that minted the ticket are different tasks with no
//! shared state: the route can't ask that connection's `Socket` how many
//! entries it has already recorded. So the cap used to be checked *only* when
//! the completion ticket came back over the socket — after the bytes had
//! already been persisted through the app's `SharedStorage`. A client that
//! simply never relayed a completion could POST the same slot ticket over and
//! over with a fresh `entry_ref` each time and leave an unbounded number of
//! stored objects behind, none of them attached to anything.
//!
//! This is the missing half: a small tally of how much of each ticket's
//! granted budget has been spent, owned by the router
//! ([`routes`](crate::server::routes) layers it in as an `Extension`), so the
//! route can refuse the file that would exceed the grant *before* storing it.
//!
//! What it deliberately does **not** promise:
//!
//! * **It's per process.** Two replicas behind a load balancer each keep
//!   their own tally, so one ticket is worth `max_entries` files *per
//!   replica*. The ticket's session binding and short expiry are unchanged;
//!   what goes away is the unbounded case.
//! * **Bounded memory, and it degrades rather than denying.** At most
//!   [`MAX_TRACKED_TICKETS`] tickets are tracked at once; if a flood ever
//!   fills that with unexpired tickets, the tallies closest to retiring are
//!   dropped (those tickets get a fresh budget) instead of uploads being
//!   refused app-wide — a defence that can be turned into an outage for
//!   everyone else is worse than the problem it fixes.
//!
//! Tickets are tallied by SHA-256 fingerprint, so this map never holds a
//! usable bearer credential of its own.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

use crate::upload_grant::{SLOT_TTL_SECS, now_secs};

/// How many distinct slot tickets are tallied at once. Each entry is a
/// fingerprint plus two integers (~100 bytes), so this is well under a
/// megabyte — big enough that ordinary traffic never reaches it, small enough
/// that a flood can't grow the map without bound.
const MAX_TRACKED_TICKETS: usize = 8192;

/// What one ticket has spent so far, and when the tally can be forgotten.
struct Tally {
    spent: usize,
    /// A slot ticket stops verifying at its own expiry, so a tally kept
    /// `SLOT_TTL_SECS` past its first charge outlives every request that
    /// could still add to it — dropping it earlier would hand the ticket a
    /// second budget.
    retire_at: u64,
}

/// The router-wide tally of slot-ticket entry budgets — see the [module
/// docs](self).
#[derive(Default)]
pub(crate) struct UploadBudget {
    tallies: Mutex<HashMap<String, Tally>>,
}

impl UploadBudget {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Charge one entry against `ticket`'s granted `max_entries`: `true` if
    /// the grant had room (the caller may store the file), `false` if this
    /// ticket has already spent everything it was granted.
    pub(crate) fn try_spend(&self, ticket: &str, max_entries: usize) -> bool {
        self.try_spend_at(ticket, max_entries, now_secs())
    }

    /// Hand back an entry charged by [`try_spend`](Self::try_spend) that never
    /// actually became a stored object (the storage backend failed), so a
    /// transient backend error doesn't quietly cost a visitor part of a budget
    /// they never got to use.
    pub(crate) fn refund(&self, ticket: &str) {
        let mut tallies = self.lock();
        if let Some(tally) = tallies.get_mut(&fingerprint(ticket)) {
            tally.spent = tally.spent.saturating_sub(1);
        }
    }

    /// [`try_spend`](Self::try_spend) with the clock injected, so the expiry
    /// and eviction behaviour is testable without waiting ten minutes.
    fn try_spend_at(&self, ticket: &str, max_entries: usize, now: u64) -> bool {
        if max_entries == 0 {
            return false;
        }
        let key = fingerprint(ticket);
        let mut tallies = self.lock();
        if let Some(tally) = tallies.get_mut(&key)
            && tally.retire_at > now
        {
            if tally.spent >= max_entries {
                return false;
            }
            tally.spent += 1;
            return true;
        }
        // First charge for this ticket (or a stale tally whose ticket can no
        // longer verify anyway) — start a fresh one.
        if tallies.len() >= MAX_TRACKED_TICKETS {
            make_room(&mut tallies, now);
        }
        tallies.insert(
            key,
            Tally {
                spent: 1,
                retire_at: now.saturating_add(SLOT_TTL_SECS),
            },
        );
        true
    }

    /// A poisoned lock only means some other request panicked while holding
    /// it; the tallies are still coherent, and refusing every upload from then
    /// on would be a self-inflicted outage.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Tally>> {
        self.tallies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Keep the tally map bounded: drop everything already retired and, if that
/// wasn't enough, the half closest to retiring. See the [module docs](self)
/// for why this degrades (those tickets regain a budget) instead of refusing
/// to track — and therefore refusing to serve — anything further.
fn make_room(tallies: &mut HashMap<String, Tally>, now: u64) {
    tallies.retain(|_, tally| tally.retire_at > now);
    if tallies.len() < MAX_TRACKED_TICKETS {
        return;
    }
    let drop_count = tallies.len() / 2;
    let mut by_retirement: Vec<(u64, String)> = tallies
        .iter()
        .map(|(key, tally)| (tally.retire_at, key.clone()))
        .collect();
    by_retirement.sort_unstable();
    for (_, key) in by_retirement.into_iter().take(drop_count) {
        tallies.remove(&key);
    }
}

/// The map key for a ticket: a digest, never the ticket itself, so the tally
/// map isn't a store of live upload credentials.
fn fingerprint(ticket: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(ticket.as_bytes());
    URL_SAFE_NO_PAD.encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spends_exactly_the_granted_entries_then_refuses() {
        let budget = UploadBudget::new();
        assert!(budget.try_spend("ticket-a", 2));
        assert!(budget.try_spend("ticket-a", 2));
        // The third file is the one the socket would have refused to record
        // *after* storing it — now it's refused before anything is written.
        assert!(!budget.try_spend("ticket-a", 2));
        assert!(!budget.try_spend("ticket-a", 2));
    }

    #[test]
    fn each_ticket_has_its_own_budget() {
        let budget = UploadBudget::new();
        assert!(budget.try_spend("ticket-a", 1));
        assert!(!budget.try_spend("ticket-a", 1));
        // A different slot/connection/session's ticket is unaffected — one
        // visitor exhausting their grant must not spend anyone else's.
        assert!(budget.try_spend("ticket-b", 1));
    }

    #[test]
    fn a_grant_of_zero_entries_stores_nothing() {
        let budget = UploadBudget::new();
        assert!(!budget.try_spend("ticket-a", 0));
    }

    #[test]
    fn a_refund_returns_the_entry_a_failed_store_never_used() {
        let budget = UploadBudget::new();
        assert!(budget.try_spend("ticket-a", 1));
        assert!(!budget.try_spend("ticket-a", 1));
        budget.refund("ticket-a");
        assert!(budget.try_spend("ticket-a", 1));
        // Refunding more than was spent can't manufacture extra budget.
        budget.refund("ticket-a");
        budget.refund("ticket-a");
        budget.refund("ticket-a");
        assert!(budget.try_spend("ticket-a", 1));
        assert!(!budget.try_spend("ticket-a", 1));
    }

    #[test]
    fn a_tally_outlives_every_request_its_ticket_could_still_make() {
        let budget = UploadBudget::new();
        let now = 1_000_000;
        assert!(budget.try_spend_at("ticket-a", 1, now));
        // Still within the ticket's own lifetime: the tally must hold.
        assert!(!budget.try_spend_at("ticket-a", 1, now + SLOT_TTL_SECS - 1));
        // Past it, the ticket itself no longer verifies, so forgetting the
        // tally costs nothing.
        assert!(budget.try_spend_at("ticket-a", 1, now + SLOT_TTL_SECS + 1));
    }

    #[test]
    fn the_tally_map_stays_bounded_under_a_flood_of_tickets() {
        let budget = UploadBudget::new();
        let now = 1_000_000;
        for i in 0..(MAX_TRACKED_TICKETS * 2) {
            assert!(budget.try_spend_at(&format!("ticket-{i}"), 1, now));
        }
        assert!(budget.lock().len() <= MAX_TRACKED_TICKETS);
    }

    #[test]
    fn retired_tallies_are_reclaimed_before_live_ones_are_dropped() {
        let budget = UploadBudget::new();
        let now = 1_000_000;
        for i in 0..MAX_TRACKED_TICKETS {
            assert!(budget.try_spend_at(&format!("stale-{i}"), 1, now));
        }
        // Every tally above has retired by now, so the next charge sweeps them
        // out rather than evicting anything still live.
        let later = now + SLOT_TTL_SECS + 1;
        assert!(budget.try_spend_at("fresh", 1, later));
        assert_eq!(budget.lock().len(), 1);
        assert!(!budget.try_spend_at("fresh", 1, later));
    }
}
