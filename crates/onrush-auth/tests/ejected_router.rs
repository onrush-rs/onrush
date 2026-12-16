//! The flows of `router.rs`, run against the handlers that `rush eject auth --controller` writes.
//!
//! `ejected/r_user_auth.rs` is the CLI template `crates/onrush-cli/templates/auth_handlers.rs.in`,
//! rendered for the test model `RUser` (a snapshot test of the CLI keeps it equal to the
//! template). It compiles here as app code (`onrush::prelude`, public API only), and every flow of
//! the library router must pass against it: the same replies, limits, token gate and session
//! cycles. A fix to `src/router.rs` that the template lacks fails here, by the name of the flow.

#[allow(dead_code)]
#[path = "ejected/r_user_auth.rs"]
mod r_user_auth;
mod router_app;
mod router_flows;

/// The knobs of the ejected handlers. The flows build them with the `AuthConfig` setters.
use r_user_auth::AuthSettings as AuthConfig;

async fn harness_with(settings: AuthConfig) -> router_app::Harness {
    router_app::harness_mounting(r_user_auth::RUserAuth::routes_with(settings)).await
}

async fn harness() -> router_app::Harness {
    harness_with(AuthConfig::new()).await
}
