//! The claim table under churn: many distinct per-user claim sets (a big tenant app, or a user
//! who changes a claim source again and again) never take the roles or the claims of another
//! user. Its own test binary, because it fills the process-wide table.

use onrush_core::actor::track_unresolved_reads;
use onrush_core::{Actor, ClaimKey, Claims};

const SHOP: ClaimKey<i64> = ClaimKey::new("shop_id");

/// What a claims source returns for user `n`: the role and the shops of that user.
fn resolve(n: i64) -> Claims {
    Claims::roles(["manager"]).with_all(SHOP, [n, n + 1])
}

#[test]
fn churn_past_the_table_size_keeps_roles_and_claims_of_active_users() {
    let max = Claims::MAX_CLAIM_SETS as i64;
    // A user whose request started before the churn and is still running.
    let stale = Actor::user(1).with_claims(resolve(-10));
    // Store three times the table size of distinct sets. A user who resolves again (each
    // request does) keeps its claims; the churn never empties the claims of a new user.
    let mut active = Actor::user(2).with_claims(resolve(-20));
    for n in 0..3 * max {
        let user = Actor::user(3).with_claims(resolve(n * 10));
        if n % 1000 == 0 {
            assert!(user.has_role("manager"), "set {n} lost its role");
            assert_eq!(user.claims_of(SHOP), [n * 10, n * 10 + 1], "set {n}");
            active = Actor::user(2).with_claims(resolve(-20));
        }
    }
    assert!(active.has_role("manager"));
    assert_eq!(active.claims_of(SHOP), [-20, -19]);
    let late = Actor::user(4).with_claims(resolve(-30));
    assert!(late.has_role("manager"));
    assert_eq!(late.claims_of(SHOP), [-30, -29]);
    assert!(late.has_claim(SHOP, -29));

    // The request that never resolved again lost its claims: it reads none, and a rule that
    // reads them fails loud (the probe trips), never with another user's set. Its roles stay.
    assert!(stale.has_role("manager"));
    let (shops, tripped) = track_unresolved_reads(|| stale.claims_of(SHOP));
    assert!(shops.is_empty() && tripped);
    let (held, tripped) = track_unresolved_reads(|| stale.has_claim(SHOP, -10));
    assert!(!held && tripped);
}
