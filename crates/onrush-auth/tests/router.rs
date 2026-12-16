//! ADR 0003, slice 3: the library auth router, end to end through `onrush_test::TestClient`.
//!
//! The user below declares the five actions and has **no handler code**. Each flow runs the real
//! router inside the real browser pipeline (session, CSRF, origin check), over SQLite:
//!
//! * register, login, logout, reset (request, link, new password), confirmation, change password
//!   and "log out everywhere";
//! * one reply for a known and an unknown account, for a limit and for a mail failure;
//! * CSRF on every `POST`; the peer, login, sign-up and password-change limits;
//! * the session cycles on login, a reset, a password change and "log out everywhere", and a
//!   revoked cookie is refused;
//! * `Referrer-Policy: no-referrer` on the pages whose URL or body holds a token;
//! * a forged, expired, used and replaced token all get the same reply;
//! * the default token purposes;
//! * `AuthConfig::require_confirmed`.
//!
//! A test that needs an app template is in `router_templates.rs`: the template engine is global.
//!
//! The flows themselves are in `router_flows/mod.rs`. `ejected_router.rs` runs the same flows
//! against the handlers that `rush eject auth --controller` writes.

use onrush_auth::router::AuthConfig;

mod router_app;
mod router_flows;
use router_app::{harness, harness_with};
