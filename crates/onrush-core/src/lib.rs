// This `#![doc = include_str!(...)]` must be the crate's *only* doc source — no
// `//!` lines before or after it. rustdoc only maps a doctest's reported
// file/line back to the included `.md` file when the whole module doc comes from
// one `include_str!`; mixing in native `//!` comments makes rustdoc attribute
// every doctest in the merged block to this file's (wrong) line instead.
#![doc = include_str!("../docs/core-concepts.md")]

pub mod action;
pub mod actor;
pub mod clock;
pub mod config;
pub mod crypto;
pub mod error;
pub mod form_draft;
pub mod id;
pub mod logging;
pub mod reserved;
pub mod secret;
pub mod service;
pub mod strict_json;
pub mod time;

pub use action::Action;
pub use actor::{Actor, ClaimKey, ClaimValue, Claims};
pub use clock::Clock;
pub use config::{Config, Environment, ManagedOverrides};
pub use crypto::{
    b64_decode, b64_encode, constant_time_eq, now_secs, now_secs_i64, sign_hmac_sha256,
};
pub use error::{Context, Error, Result, exit_on_refusal};
pub use id::{AnyId, IdKind, IdKindMismatch, ParseAnyIdError, RecordId};
/// Re-exported so an app can name the exact decimal field type (`onrush::Decimal`).
/// `RoundingStrategy` comes with it: `Decimal::round_dp` rounds half to even, and VAT usually
/// needs `round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)`.
pub use rust_decimal::{Decimal, RoundingStrategy};
pub use secret::Secret;
/// Re-exported so an app depending only on `onrush` can name `Uuid` (toasty re-exports nothing).
pub use uuid;

/// The prelude re-exports the handful of items you reach for constantly.
pub mod prelude {
    pub use crate::action::Action;
    pub use crate::actor::{Actor, ClaimKey, ClaimValue, Claims};
    pub use crate::config::{Config, Environment};
    pub use crate::error::{Context, Error, MessageKey, Result};
    pub use crate::id::{AnyId, IdKind, RecordId};
    pub use crate::secret::Secret;
    pub use rust_decimal::{Decimal, RoundingStrategy};
    pub use uuid::Uuid;
}
