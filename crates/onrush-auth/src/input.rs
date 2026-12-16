//! The input structs of the auth actions (ADR 0003 and ADR 0004, way A).
//!
//! Each struct is a `#[derive(ActionInput)]` whose fields are `Secret`. The library ships them,
//! so a fix to a bound ships with `cargo update`. An app that needs other bounds writes its own
//! struct with the same field names: the library functions read `ctx.secret("password")` and
//! `ctx.secret("token")` by name, so they work with any struct that has these fields.
//!
//! A `Secret` has no `Display` and no `Serialize`, prints `[secret]` in `Debug` and zeroes its
//! memory on drop. A `Secret` input together with the `mcp` edge does not compile.
//!
//! ```ignore
//! use onrush::auth::{actions as auth, input};
//!
//! #[onrush::actions]
//! impl User {
//!     /// Set a new password with a reset link.
//!     #[action(edges(none), prepare = auth::hash_new_password)]
//!     async fn reset_password(&self, input: &input::ResetPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
//!         auth::reset_password(self, ctx, RESET_TOKEN_TTL).await
//!     }
//! }
//! ```

use onrush_core::Secret;
use onrush_orm::ActionInput;

/// A new password.
#[derive(ActionInput)]
pub struct NewPassword {
    /// The new password.
    #[rush(min_length = 12, max_length = 128)]
    pub password: Secret,
}

/// A token from a reset link and a new password.
#[derive(ActionInput)]
pub struct ResetPassword {
    /// The token from the reset link.
    #[rush(max_length = 256)]
    pub token: Secret,
    /// The new password.
    #[rush(min_length = 12, max_length = 128)]
    pub password: Secret,
}

/// The token from an invitation link and the password of the new account. For `accept_invite`.
#[derive(ActionInput)]
pub struct AcceptInvite {
    /// The token from the invitation link.
    #[rush(max_length = 256)]
    pub token: Secret,
    /// The password of the new account.
    #[rush(min_length = 12, max_length = 128)]
    pub password: Secret,
}

/// The token from a confirmation link.
#[derive(ActionInput)]
pub struct ConfirmEmail {
    /// The token from the confirmation link.
    #[rush(max_length = 256)]
    pub token: Secret,
}

/// The current password and a new one. For `change_password`.
#[derive(ActionInput)]
pub struct ChangePassword {
    /// The password that the account has now.
    #[rush(max_length = 128)]
    pub current_password: Secret,
    /// The new password.
    #[rush(min_length = 12, max_length = 128)]
    pub password: Secret,
}

/// The input of `revoke_sessions`: it has no fields. App code cannot build one; the engine reads
/// it from the request.
///
/// The library flags its schema, so the engine skips the app's `#[rush(validate)]` hook for
/// this write when an authorized actor runs it (the admin button runs it as the acting user).
/// An app rule must not stop the revocation of a user whose stored row breaks it.
pub struct RevokeSessions {
    _private: (),
}

impl std::fmt::Debug for RevokeSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RevokeSessions")
    }
}

impl ActionInput for RevokeSessions {
    const SCHEMA: onrush_orm::InputSchema = {
        fn build(
            cs: &onrush_orm::RawChangeset,
        ) -> std::sync::Arc<dyn onrush_orm::input::ErasedInput> {
            std::sync::Arc::new(<RevokeSessions as ActionInput>::from_changeset(cs))
        }
        onrush_orm::InputSchema::new("RevokeSessions", &[], build)
            .with_description("No input: the action signs the account out on every device.")
            .library_owned()
    };

    fn from_changeset(_cs: &onrush_orm::RawChangeset) -> Self {
        Self { _private: () }
    }

    fn secret(&self, _name: &str) -> Option<&Secret> {
        None
    }

    fn to_params(&self) -> std::collections::BTreeMap<String, String> {
        std::collections::BTreeMap::new()
    }
}
