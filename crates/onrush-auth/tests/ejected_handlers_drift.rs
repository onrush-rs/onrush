//! Drift guard between the library router and the handlers that `rush eject auth --controller`
//! writes (`crates/onrush-cli/templates/auth_handlers.rs.in`).
//!
//! The ejected file is a copy, so a fix to `router.rs` that is not copied would leave every
//! ejected app with the old behaviour. This test counts the security-relevant calls in the code
//! of both files (comment lines do not count). A count that differs means one file changed and
//! the other did not.
//!
//! `ejected_router.rs` proves the behaviour: it runs the flow tests of the router against the
//! template. This test also names a call that no flow covers (the dev-link rule, for example).

use std::path::Path;

fn code(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    let src = std::fs::read_to_string(&full)
        .unwrap_or_else(|e| panic!("could not read {}: {e}", full.display()));
    // Stop at the unit tests of the router, which the template does not carry.
    let src = src.split("#[cfg(test)]").next().unwrap().to_string();
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_ejected_handlers_keep_every_security_call_of_the_router() {
    let router = code("src/router.rs");
    let ejected = code("../onrush-cli/templates/auth_handlers.rs.in");
    let markers = [
        // The gates and the budgets.
        "try_attempt(",
        ".clear(",
        "rate_limit_layer",
        "TOO_MANY_REQUESTS",
        "reset.submit(",
        // The session after a credential change.
        "log_in_revocable(",
        "log_out()",
        "notify_credential_revoked(",
        // The token gate in front of the System actions.
        "tokens::verify_any_as",
        "tokens::issue(",
        "tokens::digest(",
        "update_all_skipping_hook",
        "live_reset_id",
        "confirmable",
        // Same replies for wrong inputs; no leaks through the referrer; the dev link rule.
        "LOGIN_FAILED_MESSAGE",
        "Some(LOCKOUT_MESSAGE)",
        "no_referrer(",
        "REFERRER_POLICY",
        "may_print_link(",
        "is_loopback_origin(",
        "require_confirmed(&user",
        // The actions.
        "run_register",
        "run_reset_password",
        "run_confirm_email",
        "run_change_password",
        // Every route.
        ".route(",
    ];
    // Generic in the router, concrete in the ejected file: assert the call is there.
    let needle = "revoke_sessions_and_notify::<";
    assert!(
        router.contains(needle) && ejected.contains(needle),
        "{needle}"
    );
    let mut drift = Vec::new();
    for marker in markers {
        let (a, b) = (
            router.matches(marker).count(),
            ejected.matches(marker).count(),
        );
        if a != b {
            drift.push(format!("{marker:?}: router {a}, ejected {b}"));
        }
    }
    assert!(
        drift.is_empty(),
        "router.rs and auth_handlers.rs.in drifted apart:\n  {}\nChange both, or explain the \
         difference in this test",
        drift.join("\n  ")
    );
}
