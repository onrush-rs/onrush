# Authentication (onrush-auth)

onrush ships password authentication as a library router and one generator.
The router `onrush::auth::routes::<User>()` is the default path. It serves the whole flow:

- register, log in and log out,
- **password reset** and **email confirmation** (signed, single-use, expiring tokens, sent
  through onrush-mailer),
- a **change password** page,
- "**log out everywhere**",
- a rate limit on every route that spends a password check or sends mail,
- a **registration mode**: open, closed, or by invitation (a signed link that a user mails).

Your `User` model declares the typed account actions (`register`, `confirm_email`,
`reset_password`, `change_password`, `revoke_sessions`). The router runs them. No handler of
these flows lives in your app, so a fix in the library ships with `cargo update`.

`rush gen auth` is the phx.gen.auth of rush. It writes the `User` model with its actions, mounts
the router and the two-factor routes (TOTP, recovery codes and passkeys), adds a protected
sample page and end-to-end tests.

This chapter starts with the router and the generator. The second half documents the building
blocks of `onrush-auth`. Use them to change a flow or to write your own.

## One command

```sh
rush gen auth          # default resource name: User
rush gen auth Account  # or pick your own
```

```text
Generated password authentication for User:
  + src/resources/user.rs
  + src/controllers/user_auth_controller.rs
  + tests/user_auth.rs
  ~ src/resources/mod.rs, src/controllers/mod.rs (registered modules)
  ~ Cargo.toml (enabled onrush's `auth` feature)
  ~ Cargo.toml (enabled onrush's `mailer` feature)
```

The generator wires the app itself. It uses crate-rooted paths, so you import nothing:

- the `declare` list at `rush:routes`,
- the router `onrush::auth::routes::<User>()` and the small controller (the two-factor mount and
  two sample pages) in the browser pipeline at `rush:browser`,
- the session-revocation verifier at `rush:manage`.

Do not paste those lines again. The repo builder needs no edit. Both generated models (the user
and its own recovery-codes table) register themselves. If an anchor is missing (an app that you
generated before 0.18), the generator prints that step as a recipe:

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# impl onrush::auth::ConfirmableUser for User {
#     fn confirmed_at(&self) -> Option<i64> { self.confirmed_at }
# }
# use onrush::auth::{actions as auth, input};
# #[onrush::actions]
# impl User {
#     #[action(edges(none), args(User::EMAIL), prepare = auth::hash_new_password)]
#     async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
#         let _ = input;
#         auth::register(ctx)
#     }
#     #[action(edges(none), prepare = auth::hash_new_password)]
#     async fn reset_password(&self, input: &input::ResetPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
#         let _ = input;
#         auth::reset_password(self, ctx, onrush::auth::router::RESET_TOKEN_TTL).await
#     }
#     #[action(edges(none))]
#     async fn confirm_email(&self, input: &input::ConfirmEmail, ctx: &ActionContext) -> Result<Changeset<Self>> {
#         let _ = input;
#         auth::confirm_email(self, ctx)
#     }
#     #[action(edges(none), prepare = auth::verify_current_password::<User>)]
#     async fn change_password(&self, input: &input::ChangePassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
#         let _ = input;
#         auth::change_password(self, ctx)
#     }
#     #[action(edges(html))]
#     fn revoke_sessions(&self, input: &input::RevokeSessions) -> Result<Changeset<Self>> {
#         auth::revoke_sessions(self, input)
#     }
# }
# mod resources { pub mod user { pub use crate::User; } }
# mod controllers { pub mod user_auth_controller {
#     use onrush::prelude::*;
#     pub struct UserAuthController;
#     impl UserAuthController { pub fn routes() -> Router<AppState> { Router::new() } }
# } }
# fn main() {
# let router = Router::new()
// only when printed — otherwise the generator already added the equivalent:
.merge(onrush::auth::routes::<crate::resources::user::User>())
.merge(crate::controllers::user_auth_controller::UserAuthController::routes())
# ;
# let _: Router<AppState> = router;
# }
```

Then `cargo test` runs the generated end-to-end suite. `cargo run` serves these routes:

| Method & path                    | Purpose                                          |
|----------------------------------|--------------------------------------------------|
| `GET  /register`                 | sign-up form                                     |
| `POST /register`                 | create the account, send the confirmation link, log in |
| `GET  /login`                    | log-in form                                      |
| `POST /login`                    | verify credentials (rate-limited), log in        |
| `POST\|DELETE /logout`           | sign out (the form posts a `_method=DELETE`)     |
| `GET  /password/reset`           | forgot-password form                             |
| `POST /password/reset`           | send a single-use reset link (same reply whether the account exists) |
| `GET  /password/reset/{token}`   | choose-a-new-password form (tokened link)        |
| `POST /password/reset/{token}`   | set the new password, log in                     |
| `GET  /confirm/{token}`          | page with a "Confirm my email" button (writes nothing) |
| `POST /confirm`                  | confirm the email address (token in the body)    |
| `GET  /password/change`          | change-password form (needs a login)             |
| `POST /password/change`          | check the current password, set the new one, sign out the other devices |
| `POST /sessions/revoke`          | "log out everywhere" (needs a login)             |
| `GET  /dashboard`                | a protected sample page — copy the guard, delete the page |
| `GET  /settings/security`        | a second sample page: needs a passed second factor |

The first fourteen rows are the router. The two sample pages come from the generated controller.
The two-factor routes are in [Two-factor routes](#two-factor-routes).

### The router

`onrush::auth::routes::<U>()` needs a user model with `AuthUser`, `ConfirmableUser` and the
declared actions. Mount it inside the browser pipeline. The pipeline gives it the session and
the CSRF check.

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# impl onrush::auth::ConfirmableUser for User {
#     fn confirmed_at(&self) -> Option<i64> { self.confirmed_at }
# }
# use onrush::auth::{actions as auth, input};
# #[onrush::actions]
# impl User {
#     #[action(edges(none), args(User::EMAIL), prepare = auth::hash_new_password)]
#     async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
#         let _ = input;
#         auth::register(ctx)
#     }
#     #[action(edges(none), prepare = auth::hash_new_password)]
#     async fn reset_password(&self, input: &input::ResetPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
#         let _ = input;
#         auth::reset_password(self, ctx, onrush::auth::router::RESET_TOKEN_TTL).await
#     }
#     #[action(edges(none))]
#     async fn confirm_email(&self, input: &input::ConfirmEmail, ctx: &ActionContext) -> Result<Changeset<Self>> {
#         let _ = input;
#         auth::confirm_email(self, ctx)
#     }
#     #[action(edges(none), prepare = auth::verify_current_password::<User>)]
#     async fn change_password(&self, input: &input::ChangePassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
#         let _ = input;
#         auth::change_password(self, ctx)
#     }
#     #[action(edges(html))]
#     fn revoke_sessions(&self, input: &input::RevokeSessions) -> Result<Changeset<Self>> {
#         auth::revoke_sessions(self, input)
#     }
# }
# async fn home() -> &'static str { "home" }
# onrush::routes! { get "/" => home; }
# fn main() {
let browser = routes()
    .merge(onrush::auth::routes::<User>());
# let _: Router<AppState> = browser;
# }
```

`routes_with::<U>(config)` takes an `AuthConfig`. Each setter changes one thing:

| Setter | Default | What it changes |
|---|---|---|
| `login_limiter` | 10 attempts in 15 minutes | the budget of one peer and one identity at `/login` |
| `register_limiter` | like the login limiter | the budget at `/register` |
| `password_limiter` | like the login limiter | the budget of one user at `/password/change` |
| `reset_work` | 3 mails an hour for each peer and identity | the bounded mail work of `/password/reset` |
| `peer_limit` | 100 requests a minute | the admission limit for each peer |
| `after_login`, `after_logout` | `/dashboard`, `/login` | where the router redirects |
| `reset_ttl`, `confirm_ttl` | 1 hour, 7 days | the life of a link |
| `reset_purpose`, `confirm_purpose` | `{model}.password_reset`, `{model}.email_confirm` | the purpose string of the signed token |
| `fallback_sender` | `no-reply@localhost` | the sender when no mailer sets one |
| `require_confirmed` | `false` | `true` refuses a login until the email is confirmed |

The router makes these promises:

- **Uniform replies.** A wrong password and an unknown email give one message. A reset request
  gives the same redirect and flash for a known and an unknown address. A used email at
  `/register` re-renders the form with the validation error "has already been taken" on the email
  field.
- **CSRF on every write.** The browser pipeline checks the token. The router adds nothing.
- **A token gate.** The actions `reset_password` and `confirm_email` run as `System`, so the
  token is the only credential. The router checks the signature, the purpose, the expiry, and for
  a reset the stored digest, before it runs the action. A reset link works once.
- **The session cycle.** A login, a reset, a password change and "log out everywhere" call
  `log_in_revocable`. It issues a new session id and stamps the new `auth_version`. The other
  devices fail the next check. A reset, a password change and "log out everywhere" also call
  `notify_credential_revoked`, so the open sockets of the account check the session again.
- **`Referrer-Policy: no-referrer`** on the token pages (the reset form, its error re-render and
  the confirm page). A link in the page cannot leak the token in a `Referer` header.
- **The password rules live in the input structs.** A password has 12 to 128 characters. The
  message is the one of the engine: "should be at least 12 character(s)".

The router mails the value of `AuthUser::IDENTITY_FIELD` (`email` by default). Keep an email
address in that column. The router does not redirect a signed-in user away from `/register` and
`/login`. A new login or a sign-up there cycles the session to the new account.

### Two-factor routes

Two-factor authentication is **opt in for each user**. The library serves the routes. The
`#[onrush::actions]` block does not run them, because a second factor is a ceremony with a
secret that must not pass through an action.

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
#     #[rush(private)] pub webauthn_reg_state: Option<String>,
#     #[rush(private)] pub webauthn_reg_state_expires_at: Option<i64>,
#     #[rush(private)] pub webauthn_auth_state: Option<String>,
#     #[rush(private)] pub webauthn_auth_state_expires_at: Option<i64>,
#     #[rush(private)] pub totp_secret_encrypted: Option<String>,
#     #[rush(private)] pub totp_pending_secret_encrypted: Option<String>,
#     #[rush(private)] pub totp_verified_at: Option<i64>,
#     #[rush(private)] pub totp_last_used_step: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
# }
# impl onrush::auth::mfa::MfaUser for User {}
# impl onrush::auth::mfa::TotpUser for User {
#     fn totp_secret_encrypted(&self) -> Option<&str> { self.totp_secret_encrypted.as_deref() }
#     fn totp_pending_secret_encrypted(&self) -> Option<&str> { self.totp_pending_secret_encrypted.as_deref() }
#     fn totp_verified_at(&self) -> Option<i64> { self.totp_verified_at }
#     fn totp_last_used_step(&self) -> Option<i64> { self.totp_last_used_step }
# }
# impl onrush::auth::passkey::WebauthnUser for User {
#     fn webauthn_reg_state(&self) -> Option<&str> { self.webauthn_reg_state.as_deref() }
#     fn webauthn_reg_state_expires_at(&self) -> Option<i64> { self.webauthn_reg_state_expires_at }
#     fn webauthn_auth_state(&self) -> Option<&str> { self.webauthn_auth_state.as_deref() }
#     fn webauthn_auth_state_expires_at(&self) -> Option<i64> { self.webauthn_auth_state_expires_at }
# }
# #[onrush::resource]
# pub struct UserRecoveryCode {
#     #[key] #[auto] pub id: Uuid,
#     #[rush(private)] pub user_id: Uuid,
#     #[rush(private)] pub code_hash: String,
#     #[rush(private)] pub used_at: Option<i64>,
# }
# impl onrush::auth::mfa::RecoveryCodeRecord for UserRecoveryCode {
#     fn code_id(&self) -> Uuid { self.id }
#     fn user_id(&self) -> Uuid { self.user_id }
#     fn code_hash(&self) -> &str { &self.code_hash }
#     fn used_at(&self) -> Option<i64> { self.used_at }
# }
# #[onrush::resource]
# pub struct UserPasskey {
#     #[key] #[auto] pub id: Uuid,
#     #[rush(private)] pub user_id: Uuid,
#     #[unique] #[rush(private)] pub credential_id: String,
#     #[rush(private)] pub credential_state: String,
#     #[rush(private)] pub sign_count: Option<i64>,
#     #[rush(private)] pub backup_eligible: Option<bool>,
#     #[rush(private)] pub backup_state: Option<bool>,
#     pub nickname: String,
#     #[rush(private)] pub created_at: i64,
#     #[rush(private)] pub last_used_at: Option<i64>,
# }
# impl onrush::auth::passkey::PasskeyRecord for UserPasskey {
#     fn record_id(&self) -> Uuid { self.id }
#     fn user_id(&self) -> Uuid { self.user_id }
#     fn credential_id(&self) -> &str { &self.credential_id }
#     fn credential_state(&self) -> &str { &self.credential_state }
#     fn sign_count(&self) -> Option<i64> { self.sign_count }
#     fn backup_eligible(&self) -> Option<bool> { self.backup_eligible }
#     fn backup_state(&self) -> Option<bool> { self.backup_state }
#     fn nickname(&self) -> &str { &self.nickname }
#     fn created_at(&self) -> i64 { self.created_at }
#     fn last_used_at(&self) -> Option<i64> { self.last_used_at }
# }
use onrush::auth::AuthConfig;
# fn mount() {
# let router = Router::new()
// TOTP and recovery codes only:
.merge(onrush::auth::mfa_routes_with::<User, UserRecoveryCode>(AuthConfig::new()))
// TOTP, recovery codes and passkeys (cargo feature `passkeys`). Never mount both:
.merge(onrush::auth::passkey_routes_with::<User, UserRecoveryCode, UserPasskey>(AuthConfig::new()))
# ;
# let _: Router<AppState> = router;
# }
# fn main() {}
```

`mfa_routes::<U, R>()` and `passkey_routes::<U, R, P>()` use the default `AuthConfig`. The
generated controller mounts the right one. `AuthConfig::mfa_limiter` sets the budget of the code
steps (10 tries in 15 minutes for each account and action). A passed challenge clears the budget
of that challenge, so there only failures count. `AuthConfig::mfa_issuer` sets the
name that an authenticator app shows. `AuthConfig::keep_last_factor(true)` keeps the last factor
(see "TOTP can be turned off"). It is `false` by default.

| Method & path | Purpose |
|---|---|
| `GET\|POST /mfa/enroll` | check the password, start a TOTP enrolment |
| `POST /mfa/enroll/confirm` | check the first code, activate the factor, show ten recovery codes once |
| `GET\|POST /mfa/challenge` | the step-up check: a TOTP code or a recovery code elevates the session |
| `GET\|POST /mfa/disable` | check the password, turn TOTP off, delete the recovery codes, sign out the other devices |
| `GET /mfa/passkeys`, `GET /mfa/passkeys/register` | manage passkeys, and the registration page |
| `POST /mfa/passkeys/register/begin`, `.../finish` | the registration ceremony (JSON) |
| `POST /mfa/passkeys/{id}/rename`, `.../remove` | rename or remove one passkey |
| `POST /mfa/challenge/passkey/begin`, `.../finish` | the passkey challenge (JSON) |

The routes keep these promises:

- **One gate for every factor.** An account with any confirmed factor, TOTP or passkey, needs an
  elevated session before it can enrol, confirm, add or remove a factor. A password alone cannot
  hijack a passkey-only account. A first enrolment needs no elevation. Nothing forces an account
  to enrol. The write that confirms TOTP or stores a passkey locks the user row and counts the
  factors again. A parallel request that confirmed a factor first makes a password-only session
  fail: it gets the challenge redirect and nothing is written. Only a true first factor
  elevates the session.
- **The session cycles.** A passed second factor, and the first enrolment of a TOTP device or a
  passkey, call
  `log_in_revocable` and then `mfa::elevate_session`. The session id changes, so a planted id
  does not survive.
- **Uniform replies and rate limits.** A wrong code gives one message. Wrong codes, blank
  submits, the password check and the passkey `begin` calls spend the budget of the account. A
  right code, recovery code or passkey assertion clears the challenge budget, as a login does.
  An input that is neither a TOTP code nor a recovery code gets no verification work.
- **A used TOTP code fails.** The step of the last accepted code is stored and never goes back.
  A recovery code works once.
- **The last passkey stays.** A passkey removal that would leave the account with no confirmed
  factor is refused, even from an elevated session.
- **TOTP can be turned off.** `POST /mfa/disable` needs an elevated session **and** the current
  password, and it has its own rate limit. It clears the secret, deletes the recovery codes and
  adds one to `auth_version`. Every other device is signed out, and this session is re-issued
  without the elevation. By default the account can end with no factor. The passkeys stay. With
  `AuthConfig::keep_last_factor(true)`, the route answers `403` when no passkey exists. It changes
  nothing and signs out no device. On a mount without passkeys, TOTP then always stays on. This setting does not force enrolment. The check is atomic:
  the route and a passkey removal each lock the user row, read the other factor under that lock,
  and then write. A parallel removal of the last passkey cannot leave the account with no factor.
  The refusal page shows no password field.
- **Secrets stay out.** The TOTP secret and the recovery codes appear once, in the page that
  shows them. They are in no log, change notice, error page or `Debug` output. The enrol page,
  the recovery page, the disable page and the passkey list send `Cache-Control: no-store`.
- **A strict CSP works.** The passkey pages carry their script inline. With a managed
  `CspPolicy`, the script tag carries the nonce of the request.
- **Crypto runs outside transactions.** The routes verify, hash and derive before they open one.

The passkey routes read one `Arc<Webauthn>` from the app state. Build it once at boot with
`onrush::auth::passkey::build_webauthn`. A missing handle is a loud `500`.

#### Passkeys: turn the feature on

Passkeys are off by default. `rush gen auth` adds an optional cargo feature `passkeys`
(`passkeys = ["onrush/auth-passkeys"]`) and a `serde` dependency. With the feature off, the app has
no passkey routes, no `UserPasskey` table and no `webauthn-rs` dependency.

To turn passkeys on, build one `Webauthn` at boot from configuration, never from a request
header, and manage it. Put it right after `Onrush::new(config, repo)` in `build_app`:

```rust,ignore
// `ignore`: a fragment of the app's `build_app`, which needs the app's own crate and its feature.
#[cfg(feature = "passkeys")]
let app = {
    let rp_id = std::env::var("WEBAUTHN_RP_ID")
        .map_err(|_| onrush::Error::internal("WEBAUTHN_RP_ID must be set to enable passkeys"))?;
    let rp_origin = std::env::var("WEBAUTHN_RP_ORIGIN")
        .map_err(|_| onrush::Error::internal("WEBAUTHN_RP_ORIGIN must be set to enable passkeys"))?;
    let rp_origin = onrush::auth::passkey::Url::parse(&rp_origin)
        .map_err(|e| onrush::Error::internal(format!("WEBAUTHN_RP_ORIGIN is not a valid URL: {e}")))?;
    let webauthn = onrush::auth::passkey::build_webauthn(&rp_id, &rp_origin, MFA_ISSUER)?;
    app.manage(std::sync::Arc::new(webauthn))
};
```

A missing or invalid `WEBAUTHN_RP_ID` or `WEBAUTHN_RP_ORIGIN` fails `build_app` at startup. A
skipped step fails every passkey route on its first use.

**Turning the feature off again is not safe on a database that holds passkeys.** The rows stay in
the database. The code that reads them is compiled out, so an account whose only factor is a
passkey then reads as having no confirmed factor. A password-only attacker can then enrol their own
TOTP unchallenged. Before you disable `passkeys` on a database that has ever had it on, make sure
no account has a passkey as its only confirmed factor. Migrate or delete those rows first.

The generated tests of a fresh app cover each route above with a TOTP device. The tests of this
repository (`tests/router_mfa.rs`, `tests/router_passkeys.rs`) add a software passkey authenticator.

### Page templates

Each page has a built-in template. It extends `onrush:layout` and prints `{{ title }}` and
`{{ form }}`. The router builds the form (fields, CSRF token, errors). The template only frames
it.

| Name | Page |
|---|---|
| `auth/register.html` | `GET /register` and its error re-render |
| `auth/login.html` | `GET /login` and its error re-render |
| `auth/forgot.html` | `GET /password/reset` |
| `auth/reset.html` | `GET /password/reset/{token}` and its error re-render |
| `auth/confirm.html` | `GET /confirm/{token}` |
| `auth/change_password.html` | `GET /password/change` and its error re-render |
| `auth/invite_send.html` | `GET /invite`: the form of the sender (`title`, `form`) |
| `auth/invite.html` | `GET /invite/{token}`, and the error page of a link that does not work (`title`, `form`) |
| `auth/invite_email.html` | the text of the invitation mail (`link`, `email`, `expires_in`). Print the link with `{{ link \| safe }}` |
| `auth/mfa_enroll.html`, `auth/mfa_confirm.html`, `auth/mfa_challenge.html`, `auth/mfa_disable.html` | the password, code, challenge and disable forms (`title`, `form`) |
| `auth/mfa_enroll_confirm.html` | the secret and the `otpauth://` link (`title`, `secret`, `uri`, `form`) |
| `auth/mfa_recovery_codes.html` | the ten recovery codes, shown once (`title`, `codes`, `continue_url`) |
| `auth/passkeys.html` | the passkey list (`title`, `passkeys`, `register_url`, `continue_url`) |
| `auth/passkey_register.html` | the registration page (`title`, `form`, `script`: keep `{{ script }}`, it carries the CSP nonce) |

A file `templates/auth/<name>.html` in your app wins over the built-in page of the same name,
as with the derived resource pages. A page that you do not override stays built in.
`rush eject auth` copies all the built-in pages to `templates/auth/` (`--missing` writes only the
absent ones, `--dry-run` writes nothing). It refuses to overwrite a file. Keep `{{ form }}` in a
copy: the router builds the fields, the CSRF token and the errors.

### Own the handlers

To change what a flow does, not only how it looks, take the handlers into the app:

```sh
rush eject auth --controller
```

The command reads the model from the mount `onrush::auth::routes::<User>()` in `src/lib.rs`. It
writes `src/controllers/user_auth.rs` and registers the module. It replaces that mount with
`crate::controllers::user_auth::UserAuth::routes()`. The `declare` list stays valid, because the
paths do not change. The command never overwrites a file. `--dry-run` writes nothing and prints
the JSON report.

The file holds register, log in, log out, forgot and reset, confirm (the page and the `POST`),
change password and "log out everywhere". It is plain code that calls only the public API:
`onrush::auth::actions::run_*`, `tokens`, `RateLimiter`, `ResetWork`, `SessionAuth` and
`notify_credential_revoked`. It renders the same `auth/*.html` pages with the same `title` and
`form`, so `rush eject auth` (the pages) and `--controller` work together.

The handlers keep every rule of the router:

- The peer limit runs first. Login and sign-up are limited for each peer and identity. A password
  change is limited for each user id.
- A wrong password and an unknown account get the same reply.
- A reset or confirmation link needs a signed token. The actions run as `System`, so this check
  is the gate.
- A credential change cycles the session. A reset, a password change and "log out everywhere"
  also call `notify_credential_revoked`.
- A page that holds a token sends `Referrer-Policy: no-referrer`.
- The dev link goes to the server output only with no mailer, in development, on a loopback
  origin.

The `AuthSettings` struct in the file holds the knobs of `AuthConfig`: the limiters, the
redirects, `require_confirmed` and the fallback sender. Pass it with
`UserAuth::routes_with(AuthSettings::new()…)`. The reset and confirmation purposes are constants
at the top of the file. Keep their values, so links that are already in an inbox keep working.

Two things change when you eject:

- The file is yours. A fix to a flow in `onrush::auth::routes` ships with `cargo update` for an
  app that uses the router. It does **not** reach an ejected file. Read the release notes and
  compare with `crates/onrush-auth/src/router.rs`.
- The two-factor and passkey routes stay in the library (`mfa_routes_with`,
  `passkey_routes_with`). They handle secrets, so no command copies them.

If the app mounts `routes_with::<User>(config)`, the command writes the file and prints the mount
line, because the config does not carry over. If `src/lib.rs` has no router mount, or more than
one, the command writes nothing and says why.

`rush gen auth --upgrade` reads an ejected app as mounted: it does not ask for the router mount
again.

### Email

The router uses the `Mailer` that you `.manage()` on the app. `rush gen mailer` installs one
at `// rush:manage`. An axum `Extension<Mailer>` that you layer on the router also works, and it
takes precedence.

With neither, a `LoggerAdapter` fallback logs each message and does not send it. **In
development, the tokened links are printed to the server output.** The router prints a link only
with the fallback, only in development, and only when the external origin (`RUSH_HOST`) is
`localhost` or a loopback address. Request a reset, copy the link from the output of
`cargo run`, and follow it. The flow works before any mail transport
exists. Outside development and test, the fallback sends **nothing** and logs an error for each
message. A production deploy without a managed mailer is therefore loud. It does not drop reset
mail in silence. To send real mail, manage a configured `Mailer` on the app (the
[Mailers chapter](mailers.md) covers transports):

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# fn main() -> Result<()> {
# ::tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let config = Config::for_test();
# let repo = Repo::builder().connect("sqlite::memory:").await?;
use onrush::mailer::{LoggerAdapter, Mailer};

let mailer = Mailer::new(LoggerAdapter::new()) // dev: log, don't send
    .with_default_from(("My App", "no-reply@example.com"));
// prod: onrush feature "mailer-smtp", then Mailer::new(SmtpAdapter::…)
let app = Onrush::new(config, repo).manage(mailer);
# let _ = app;
# Ok(())
# })
# }
```

Generate one auth resource per app. The generator refuses to overwrite existing files.
Run `rush gen auth --upgrade` to print the steps for using the auth router with
an existing app. The command leaves the files untouched.

### Closed registration and invitations

By default anyone can sign up at `/register`. A shop, a back office or an internal tool needs the
opposite: nobody signs up, and an account starts when someone with the right to do so invites a
person. `AuthConfig::registration` sets the mode:

```rust
use onrush::auth::{AuthConfig, Registration};

// Registration::Open (the default): GET and POST /register exist.
// Registration::Closed: no sign-up route. Create accounts in code.
// Registration::InviteOnly: no sign-up route. A link that a user mails creates the account.
let auth = AuthConfig::new().registration(Registration::InviteOnly);
# let _ = auth;
```

With `Closed` or `InviteOnly`, the router does not mount `/register`. The route answers `404`.
The login page does not link to it. `rush gen auth --registration closed|invite` writes the
mount for you. A closed app has no first account: create it in code (`src/bin/seed.rs`) with
`onrush::auth::actions::run_register::<User>`.

#### How an invitation works

1. A signed-in user opens `GET /invite`. The form shows the writable columns of your invite model
   (the email, and any column that you add, such as a role). A writable `belongs_to` column is a
   `<select>` of the rows that the sender may read, as on the derived pages (`#[rush(label)]`
   names the options and `#[rush(choices = ..)]` narrows them). A key that the sender may not
   read is the 422 `is not a valid choice`.
2. `POST /invite` runs the `invite` action **as that user**. Your `#[policy(action = invite)]`
   decides who may invite. The action creates one row. The router then signs a token for the row
   and mails the link `/invite/{token}`. The mail comes from the managed `Mailer`. The template
   is `auth/invite_email.html` in your app, else the built-in `onrush:auth/invite_email.html`.
3. The invited person opens the link. `GET /invite/{token}` shows the email and a password field.
   It writes nothing, so a mail scanner cannot use the link up.
4. `POST /invite/accept` (with the CSRF token, and rate-limited like a sign-up) runs the
   `accept_invite` action of the user as `System`. In **one transaction** it locks the
   invitation, checks it, marks it used and creates the user. The email of the new account is the
   email of the invitation: a posted `email` changes nothing. The new account is confirmed (the
   link proved the address). Then the router signs the person in.

An invitation that is used, expired or withdrawn gets a clear error page (`410`). A forged
link gets `404`. Two parallel accepts of one link make one account.

The token is a normal onrush signed token (purpose `{model}.invite`, see
[`tokens`](#tokens--signed-expiring-single-use-tokens)). The single use, the expiry and the
withdrawal live on the row. The three times on the row (`expires_at`, `accepted_at`, `revoked_at`)
are read from the **clock of the app** (`ctx.now()`, `state.now()`), so a test that sets the clock
(`client.set_time(..)`, `client.advance(..)`) moves the expiry. This is on purpose: an invitation is
data, like `created_at`. A signed token keeps the **system clock** (see
[The clock of the app](testing.md#the-clock-of-the-app)): the signed link of an invitation is
issued with the time that is left on the row, and the row decides first. Only the digest of the
newest link is stored. Sending an invitation
again replaces the link: the older link stops working.

#### What the app declares

The invite model is a table of your own, like the recovery-code table. `rush gen auth
--registration invite` writes it in `src/resources/invite.rs`. The columns `email`, `expires_at`,
`accepted_at`, `revoked_at` and `token_digest` have fixed names. `#[rush(actor)]` marks the
sender.

```rust,ignore
// Reason: needs your user model, `Invite` and an app. The generator writes all of this.
use onrush::auth::{InviteRecord, actions as auth, input};

#[onrush::resource]
#[rush(operations(list, show))] // only the actions write a row
pub struct Invite {
    #[key] #[auto] pub id: Uuid,
    #[rush(required, email)] pub email: String,
    /// The role of the new account: a column of your own.
    #[rush(required, one_of = ["cashier", "manager"])] pub role: String,
    #[rush(actor)] pub invited_by: Uuid,
    #[rush(readonly)] pub expires_at: i64,
    #[rush(readonly)] pub accepted_at: Option<i64>,
    #[rush(readonly)] pub revoked_at: Option<i64>,
    #[rush(private)] pub token_digest: Option<String>,
}

impl InviteRecord for Invite {
    type User = User;
    fn email(&self) -> &str { &self.email }
    fn expires_at(&self) -> i64 { self.expires_at }
    fn accepted_at(&self) -> Option<i64> { self.accepted_at }
    fn revoked_at(&self) -> Option<i64> { self.revoked_at }
    fn token_digest(&self) -> Option<&str> { self.token_digest.as_deref() }
    // What the invitation grants: copy your own columns onto the new account.
    fn grant(&self, user: Changeset<User>) -> Changeset<User> {
        user.put(User::ROLE, self.role.clone())
    }
}

#[onrush::actions]
impl Invite {
    /// Invite a person. `edges(none)`: the router sends the mail after the row exists.
    #[action(edges(none), args(Invite::EMAIL, Invite::ROLE))]
    async fn invite(ctx: &ActionContext) -> Result<Changeset<Self>> { auth::invite(ctx, auth::INVITE_TTL) }

    /// Withdraw an invitation that nobody has used.
    #[action]
    async fn revoke(&self, ctx: &ActionContext) -> Result<Changeset<Self>> { auth::revoke_invite(self, ctx) }

    /// Only a manager or an owner invites.
    #[policy(action = invite)]
    fn may_invite(actor: &Actor) -> Access {
        if actor.has_role("manager") || actor.has_role("owner") { Access::allow() } else { Access::deny() }
    }

    /// The new row decides which role a sender may grant: only an owner grants `manager`.
    #[policy(create)]
    fn may_grant(actor: &Actor, invite: &Invite) -> Access {
        if invite.role == "cashier" || actor.has_role("owner") { Access::allow() } else { Access::deny() }
    }
}

#[onrush::actions]
impl User {
    /// Create an account from an invitation.
    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn accept_invite(input: &input::AcceptInvite, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = input;
        auth::accept_invite::<Invite>(ctx).await
    }
}
```

Mount `onrush::auth::invite_routes_with::<User, Invite>(auth)` beside `routes_with` with the
same `AuthConfig`, inside the browser pipeline.

**Write the invite policy.** A model with no `#[policy(action = invite)]` lets every signed-in
user invite. The generated policy refuses every user until you edit it. The role pattern is
`actor.has_role("manager")`. It needs `.claims_from::<User>(..)` in `connect_repo` of `src/lib.rs` (see the
[authorization chapter](authorization-actors.md)).

**Judge what the invitation grants.** The sender picks the role. So a rule must judge the role
against the sender: a cashier must not invite a manager. The `invite` policy sees only the actor.
Write a `#[policy(create)] fn(&Actor, &Invite) -> Access`, as above. It runs on the new row
inside the transaction. A refusal is a `403` with no row and no mail. A `validate` hook cannot do
this, because it does not see the actor.

**Only the actions write the row.** Declare `#[rush(operations(list, show))]` on the invite model.
An edit after the send could change the email or the role that the rules judged.
`invite_routes_with` panics at boot when an edge (the derived pages, JSON or MCP) can `create` or
`update` the model. The `invite` action casts only its declared `args(..)`: a posted
`invited_by`, `expires_at` or `token_digest` changes nothing.

**List and withdraw invitations.** The invite model is a resource. Derive its pages:
`resources "/invites" => derived Invite { actions revoke; };`. An actor-aware model shows a
user the invitations that they sent. Write `#[policy(read)]` and `#[policy(action = revoke)]`
to let a manager see and withdraw all of them. A used invitation cannot be withdrawn. A
withdrawn one stays on the row.

**Send from code.** `onrush::auth::actions::run_invite::<Invite>(repo, &actor, &params)` runs the
action as `actor`, with its policies. `onrush::auth::send_invite(&state, &config, &invite)` mails
the link of a row through the managed `Mailer`. Code that has the `AppState` (a handler, a job, a
test) can use them.

**Knobs.** `AuthConfig::invite_limiter` limits the invitations that one user sends (default 20
for each hour). `after_invite` sets where the form redirects (default `/invite`).
`invite_purpose` renames the token purpose. How long a link lives is the `ttl` that your
`invite` action passes (`auth::INVITE_TTL` is seven days).

### CLI reference: `rush gen auth [Name]`

- **`Name`** (optional, default `User`) follows the same inflection as `gen resource`.
  `AdminUser` gives the module `admin_user`, the struct `AdminUser`, the controller
  `AdminUserAuthController` and the tests `tests/admin_user_auth.rs`. The generator refuses
  Rust keywords and `onrush::prelude` collisions at the start.
- **No field specs.** The six columns are the contract that the flows rest on: `email`,
  `password_hash`, `confirmed_at`, `password_reset_token_digest`,
  `password_reset_sent_at` and `auth_version`. Add more fields to the generated resource
  afterwards.
- **`--registration open|closed|invite`** (default `open`) picks who may create an account.
  `closed` mounts no sign-up route. `invite` also writes `src/resources/invite.rs`, the
  `accept_invite` action of the user, the pages `/invite` and `/invite/{token}`, and
  `tests/<name>_invites.rs`. See [Closed registration and invitations](#closed-registration-and-invitations).
  The generated `tests/<name>_auth.rs` of a closed app creates its accounts in code and leaves
  out the tests of the sign-up form.
- **No `--controller`.** The generator writes no handler for the basic flows. To change a flow,
  override a template, set an `AuthConfig` value, or replace the body of an action.
- **`--upgrade [Name]`** prints the steps that move an app from an older `rush gen auth` to the
  router: the actions block, the router mount, the `declare` list and the handlers to delete.
  It writes nothing.
- **Project detection.** The generator runs only inside an onrush app (a `Cargo.toml` that
  depends on `onrush`). It writes relative to the app root.
- **Dependency wiring.** The generator turns on the `auth` and `mailer` features of your
  existing `onrush` dependency. If the generator cannot edit the manifest safely, the printed
  recipe includes the line.
- **Idempotence.** A re-run that finds all three files refuses with one message. A partial
  collision (for example, your own `src/resources/user.rs`) is refused by the pre-flight check
  before the generator writes anything.

## What was generated, piece by piece

### The resource: six columns, two invariants

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
#[onrush::resource]
pub struct User {
    #[key]
    #[auto]
    pub id: Uuid,
    #[unique]
    #[rush(required, email)]
    pub email: String,
    #[rush(private)]
    pub password_hash: String,
    #[rush(private)]
    pub confirmed_at: Option<i64>,                       // set by the confirm_email action
    #[rush(private)]
    pub password_reset_token_digest: Option<String>,     // SHA-256 of the live reset token
    #[rush(private)]
    pub password_reset_sent_at: Option<i64>,             // server-side expiry clock
    #[rush(private)]
    pub auth_version: Option<i64>,                        // session-revocation counter
}

impl onrush::auth::AuthUser for User {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    // Revocation opt-in: a bump logs every older session out. See "Session revocation".
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
    // Defaults: IDENTITY_FIELD = "email", LOGIN_PATH = "/login".
}

impl onrush::auth::ConfirmableUser for User {
    fn confirmed_at(&self) -> Option<i64> {
        self.confirmed_at
    }
}
# fn main() {}
```

Two invariants carry the whole design:

- **`#[unique]` on `email`** backs the login lookup (`Repo::find_by`). It also backs the
  duplicate check at registration. It is a database constraint, so racing sign-ups cannot slip
  past it. The model declares the *format* of the email (`#[rush(required, email)]`).
- **`#[rush(private)]` on `password_hash`**, and on the three other new columns, has two
  effects. They are never mass-assignable: a `cast` from request params drops them. They are
  never serialized into a response. You can set them only with a deliberate, server-side
  `Changeset::put`.

### The account actions

The generated model has one `#[onrush::actions]` block. Each body is one line into
`onrush::auth::actions`. The router runs the actions. You can run them from a job or a seed.

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# impl onrush::auth::ConfirmableUser for User {
#     fn confirmed_at(&self) -> Option<i64> { self.confirmed_at }
# }
use onrush::auth::{actions as auth, input};

#[onrush::actions]
impl User {
    /// Create an account.
    #[action(edges(none), args(User::EMAIL), prepare = auth::hash_new_password)]
    async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = input;
        auth::register(ctx)
    }

    /// Set a new password with a reset link.
    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn reset_password(&self, input: &input::ResetPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = input;
        auth::reset_password(self, ctx, onrush::auth::router::RESET_TOKEN_TTL).await
    }
    // … confirm_email, change_password and revoke_sessions look the same.
}
# fn main() {}
```

`edges(none)` keeps the actions off the JSON edge, the MCP edge and the derived pages. The
password is a `Secret` input. It never reaches a log, a changeset or a response. The action
engine runs each write once, in one transaction, on the locked row. Two resets with one link
give one winner. To change a rule, replace the body of an action. To change the password
bounds, write your own `#[derive(ActionInput)]` struct with the same field names.

[The account writes as actions](#the-account-writes-as-actions) below covers each action and its
Rust entry point.

### The protected route: `CurrentUser`

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# impl onrush::auth::ConfirmableUser for User {
#     fn confirmed_at(&self) -> Option<i64> { self.confirmed_at }
# }
use onrush::auth::CurrentUser;
pub async fn dashboard(
    CurrentUser(user): CurrentUser<User>,
    session: Session,
) -> Result<Response> {
    Ok(page_template(&session, "dashboard.html", context! {
        title => "Dashboard",
        email => user.email,
    }))
}
# fn main() {}
```

`CurrentUser<User>` is an axum extractor from `onrush-auth`. It reads the user id of the
session. It loads the full record (one `Repo::fetch`). For anonymous visitors, the handler
never runs. They get a `303 See Other` to `User::LOGIN_PATH` (default `/login`) with a flash
that explains why. If the user row of a session no longer exists (a deleted account), the app
logs the session out and redirects in the same way. A stale cookie therefore cannot loop. To
guard any hand-wired route, take the extractor. `/dashboard` exists to be copied from and then
deleted.

The [derived pages](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#derived-pages) can send an anonymous **browser** to
the same page. Manage the login page of the app at boot:
`.manage(onrush::auth::login_page::<User>())`. `rush gen auth` adds this line at `// rush:manage`.

`rush gen auth` also adds `.actor_model::<User>()` to the repo builder (`connect_repo`, at `// rush:repo`). It does not add `#[rush(label)]` to the `email` column. The generated User has no read policy, so every signed-in user may read every user row. A label on `email` would show the email of each user to each signed-in viewer: in an `#[rush(actor)]` owner column, in the History of an `audited` resource, in the CSV export, in the admin and in the `<select>` of a form that picks a user. So these places print the user id. To print a name, add a public column (`display_name`, say) with `#[rush(label)]`. To label a private column, first limit who reads a user row with a `#[policy(read)]`.
A derived page of an actor-aware resource then answers an anonymous browser with the same `303`
and flash, where it answered `401` (or `404` for a row). An htmx request and a JSON request keep
their status. Mounting the auth router alone changes nothing: the value belongs to one app. If
your login page is not the auth router, manage `onrush::crud::LoginPage::at("/sign-in")`.

### Guarding a `Controller` action

The actions of the `Controller` trait (what `rush gen resource --controller` emits) have a
**fixed signature**: one `Conn`. They cannot get a `CurrentUser` parameter (E0050). You also
cannot route again over `resources::<C>()`. Guard those actions in the body, with the same
semantics:

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
use onrush::auth::{current_user, login_redirect};

async fn create(conn: Conn) -> Result<Response> {
    let Some(user) = current_user::<User>(conn.repo(), conn.session()).await? else {
        return Ok(login_redirect::<User>(conn.session()));
    };
#    let _ = user;
#    return Ok(Response::default());
    // … user is the full logged-in record; proceed exactly as before …
}
# fn main() {}
```

`login_redirect::<User>` is the own rejection of the extractor (303 + flash). Both paths
therefore behave identically. For a cheap check of the id only, use
`session.current_user_id_as::<Uuid>()`. `current_user_id_as::<i64>()` is the read for a
PostgreSQL `--id i64` app.

For **API** routes that must fail with a status code instead of a redirect, use `RequireUser`.
It gives a bare `401`, has the id only, and makes no database call. See below.

### The generated tests

`tests/user_auth.rs` drives the real `build_app` through `onrush_test::TestClient`. Cookies
persist. The client scrapes and injects CSRF tokens automatically. The tests cover these cases:

- register gives `303` to `/dashboard`, and the session carries the login;
- an invalid email or a short password re-renders the form with both errors and keeps the typed
  email;
- a duplicate email gives "has already been taken";
- a wrong password and an unknown email give the *same* generic message, and nobody is logged in;
- logout gives `303` to `/login`, and `/dashboard` redirects again;
- the full round trip: register, logout, login.

The email flows boot the app with a `MemoryAdapter`-backed `Mailer`. The tests layer it on as an
outer `Extension`, which wins over the `.manage`d production mailer. The tests then scrape the
tokened links out of the captured messages:

- the **reset round trip**: request, link from the captured email, new password, logged in. The
  *old* password is dead and the new one works;
- the reset token is **single-use**, and an **expired** token is rejected;
- **no enumeration**: known and unknown emails get the same reply, and only the real account
  received mail;
- the **confirmation round trip**: a `GET` of the link shows the page and writes nothing. The
  `POST` of its form sets `confirmed_at`. A second `POST` reports "already confirmed", and a
  `POST` with no CSRF token gets 403;
- **change password**: a wrong current password changes nothing, a right one signs out the other
  devices and keeps this one;
- **log out everywhere**: the other device gets a `303` to the login page;
- the **rate limiter**: after `MAX_LOGIN_ATTEMPTS` wrong passwords, even the correct one is
  refused. The tests build a limiter with a tiny window to see the lockout end;
- the two-factor tests, which use `routes_with_limiter` of the generated controller. That
  function builds the library routes with your limiter.

## The building blocks (hand-rolled or customized)

Everything above is plain `onrush-auth` API. You reach it as `onrush::auth`. Enable the `auth`
feature and use the pieces directly:

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["auth"] }
```

### `AuthUser`

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
impl onrush::auth::AuthUser for User {
    fn password_hash(&self) -> &str { &self.password_hash }
    // Optional overrides:
    // const IDENTITY_FIELD: &'static str = "username"; // the #[unique] lookup column
    // const LOGIN_PATH: &'static str = "/sign-in";     // where CurrentUser redirects
}
# fn main() {}
```

`IDENTITY_FIELD` (default `"email"`) must be a `#[unique]` text field on the model.
`authenticate` looks up users with `Repo::find_by`, which uses the generated
`filter_by_<field>` of Toasty. The `password_hash` field must be `#[rush(private)]`. Set it
with `Changeset::put` (never `cast`).

### Password hashing

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# fn main() -> Result<()> {
# ::tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {

use onrush::auth::{hash_password, verify_password};

let hash = hash_password("my-password")?; // Argon2id, random salt, PHC string
assert!(verify_password("my-password", &hash));
assert!(!verify_password("wrong", &hash));
# Ok(())
# })
# }
```

Each call to `hash_password` produces a distinct hash (random salt). `verify_password` is
constant-time for well-formed hashes. It returns `false` for malformed ones and never panics.
That edge involves a value that the server controls, so its early return leaks nothing about
user input.

### `authenticate`

```rust
# use onrush::prelude::*;
use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# async fn run(state: &AppState, session: &Session, email: String, password: String) -> Result<()> {
match onrush::auth::authenticate::<User>(state.repo(), &email, &password).await? {
    Some(user) => session.log_in(user.id),
    None => { /* wrong email OR wrong password — indistinguishable, by design */ }
}
# Ok(())
# }
# fn main() {}
```

`Ok(None)` covers both failure cases. A missing user still burns an Argon2 verification
against a static dummy hash, so the two cases cannot be told apart by timing. Do not "improve"
the message for each case. That would re-open user enumeration.

### `SessionAuth` — login state on the `Session`

| Method | Purpose |
|---|---|
| `session.log_in(user_id)` | Cycle the session (anti-fixation), then store the id (an `i64`, a `Uuid` or any id type: `impl Into<AnyId>`) |
| `session.log_in_revocable(user_id, auth_version)` | Like `log_in`, but also records the login's auth version so [revocation](#session-revocation-log-out-everywhere) can invalidate this cookie. What `rush gen auth` generates |
| `session.log_out()` | Cycle the session again — the id, the CSRF token, and every app-stashed key are dropped, and a fresh cookie ships (renew-on-logout, mirroring the login hygiene). Anything that must survive logout (a theme preference, say) needs re-stashing after the call |
| `session.current_user_id_as::<K>()` | → `Option<K>` for `Uuid` (the default), `i64` or an app id type, no DB hit; `None` when the session names a user of another kind (an inherent `Session` method) |
| `session.is_logged_in()` | → `bool`: a user of any kind is stored, no DB hit (an inherent `Session` method) |

The app signs the session cookie with `SECRET_KEY_BASE` (HMAC-SHA256). A stored `user_id` is
therefore tamper-evident. A client cannot forge a different one.

### Session revocation: log out everywhere

A signed cookie is valid until it expires. There is no server-side "session store" to delete
from. A leaked or shared cookie on its own stays good for its whole 14-day life. **Revocation**
closes that gap cheaply. It needs no database session lookup for each request. The app embeds
an `auth_version` counter of the user in the cookie at login. It compares the counter against
the stored value where the app *already* loads the row. These places are the
[`CurrentUser`](#guarding-routes-currentuser-vs-requireuser) extractor and the `current_user`
helper. If you bump the counter, every cookie that the app minted at the old version is logged
out on its next such request.

`rush gen auth` wires this in. The `User` gets an `auth_version` column. Its
`AuthUser::auth_version` override returns it. Login uses `log_in_revocable`. The
password-change path announces the revocation, so live sockets drop immediately. Two things
then trigger a revocation:

- **A password reset** bumps the version automatically. Changing your password logs out every
  *other* device (the classic guarantee). The device that did the reset gets a new cookie at
  the new version.
- **`revoke_sessions`** does it on demand. Use it for a "log out all other sessions" button, or
  for an admin who kills a compromised account:

```rust
# use onrush::prelude::*;
use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# impl onrush::auth::ConfirmableUser for User {
#     fn confirmed_at(&self) -> Option<i64> { self.confirmed_at }
# }
# async fn run(state: &AppState, session: &Session, user: &User) -> Result<()> {
// Revoke every session for this user; keep *this* device signed in.
let next = onrush::auth::revoke_sessions::<User>(state.repo(), user.id).await?;
session.log_in_revocable(user.id, next);
# Ok(())
# }
# fn main() {}
```

With an `AppState` in hand, prefer the variant that also announces the revocation. A
controller action has an `AppState`. This is where a "log out other sessions" button lives.
With the announcement, any live socket on the account drops in the same instant that the user
clicks the button. It does not wait for the re-check interval:

```rust
# use onrush::prelude::*;
use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# impl onrush::auth::ConfirmableUser for User {
#     fn confirmed_at(&self) -> Option<i64> { self.confirmed_at }
# }
# async fn run(state: &AppState, session: &Session, user: &User) -> Result<()> {
let next = onrush::auth::revoke_sessions_and_notify::<User>(state, user.id).await?;
session.log_in_revocable(user.id, next);   // this device stays signed in
# Ok(())
# }
# fn main() {}
```

The default `AuthUser::auth_version` returns `0`. An app that never adds the column pays
nothing. It behaves exactly as before.

**Scope, row-loading callers.** The check above runs wherever the app loads the user row: the
`CurrentUser` extractor and the `current_user` helper. It therefore covers browser pages and
`Controller` actions that you guard with it. The bare `RequireUser` API extractor is **not**
gated in this way. It yields only the id and has no `Repo`, so there is no row to compare
against. Suppose you guard an API route with `RequireUser` and need revocation there. Then load
the user (`current_user`) and let this check run. Or add your own `auth_version` comparison.
The write of `revoke_sessions` is monotonic (a conditional `WHERE auth_version < target`).
Concurrent revocations therefore cannot regress the counter and silently un-revoke a cookie.

**Scope, cookie-only actor resolution (`SessionAuthVerifier`).** A second class of caller
never loads the `User` row. It resolves an [`Actor`](./authorization-actors.md) straight from
the id of the session cookie with `onrush::web::authz::actor_from_session_unchecked`. That function alone
cannot know that someone has since revoked a cookie. To close that gap, you need a hook:
`onrush::web::authz::SessionAuthVerifier`. `onrush::auth::SessionRevocationVerifier<User>` is
its ready-made implementation, backed by `auth_version`. Install it once at boot:

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# fn main() -> Result<()> {
# ::tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let config = Config::for_test();
# let repo = Repo::builder().connect("sqlite::memory:").await?;
let app = Onrush::new(config, repo)
    .manage(onrush::auth::SessionRevocationVerifier::<User>::shared());
# let _ = app;
# Ok(())
# })
# }
```

`::shared()` returns the verifier already typed as `SharedSessionAuthVerifier`. This is the
type that `.manage()` files it under, and the only type that the lookup asks for. You can
write `.manage(std::sync::Arc::new(SessionRevocationVerifier::<User>::new()))` instead. It
compiles just as well. But it files the verifier under `Arc<SessionRevocationVerifier<User>>`
and leaves the check off forever, silently. The constructor exists to avoid this trap. The
explicit `Arc::new(...) as onrush::web::SharedSessionAuthVerifier` cast is the same thing
written by hand. It still works.

**Writing your own verifier.** Both hooks carry the user id as the type-erased `AnyId`. This is
an integer, or a uuid for apps whose user model has a uuid key. The hooks are trait objects and
cannot know the key type of your user model.

- `SessionAuthVerifier::verify(&self, repo, user_id: AnyId, session) -> bool`
- `BearerVerifier::verify(&self, repo, token) -> Option<AnyId>`

An app that keeps `i64` ids converts at the edge. A `SessionAuthVerifier` can also reach the
built-in OAuth tokens of `onrush-mcp`. It then implements `revocation_epoch(&self, session) -> Option<i64>`
and `verify_epoch(&self, repo, user_id, epoch) -> bool` as well. The defaults (`None` and
`false`) refuse every built-in MCP token. The first token that the app mints from such a
verifier logs a `warn` that names the two methods.

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# struct Verifier;
# #[async_trait]
# impl SessionAuthVerifier for Verifier {
async fn verify(&self, repo: &Repo, user_id: AnyId, session: &Session) -> bool {
    let Ok(id) = i64::try_from(user_id) else { return false }; // another kind: not our user
#    true
    /* … */
}
// BearerVerifier: `Some(row.user_id)` becomes `Some(row.user_id.into())`.
# }
# fn main() {}
```

A session value is the text of the user id. `Session::put_user_id` writes it. `Session::user_any_id`
reads it. It is decimal for an integer (byte-identical to earlier versions, so existing cookies
keep working). It is a lowercase hyphenated uuid for a uuid. Anything else in `_rush_user_id`
resolves to `Actor::Anonymous`. Examples are uppercase, simple, braced or urn uuid text, and
garbage. The revocation topic is `rush:credential_revoked:<id>` in the same text.
`credential_revoked_topic` builds it. `notify_credential_revoked` takes either kind.

**The one silent no-op that remains:** you install the verifier for a `User` that does not
override `AuthUser::auth_version`. The check then compares `0 == 0` on every request. This is a
database round trip that can never reject anything, because `revoke_sessions` also has no live
column to move. `rush gen auth` generates the column, the override, and a test that fails if
either goes missing. A hand-written `AuthUser` needs all three. See the rustdoc of
`SessionRevocationVerifier`.

**It is opt-in at the framework level.** An app that does not `.manage()` a verifier gets
exactly the old, unchecked behavior. There is no regression. But `rush gen auth` inserts the
install itself (or prints it, when the `rush:manage` anchor is missing). It also generates
`a_session_is_dead_after_revocation_even_without_loading_the_row`, which fails until the line
is there. A generated app is therefore protected by default. Every other app adds the snippet
above if it calls `revoke_sessions` and also resolves actors from cookie-only surfaces. After
the install, `onrush::web::authz::actor_from_session_checked` consults the verifier. So does
everything that is built on it:

- **Covered:**
  - `actor_from_request`. The generated CRUD of `onrush-json`, and any handler built the same
    way, rejects a revoked cookie on its session-cookie fallback.
  - The WebSocket upgrade of `onrush-channels` resolves its actor through `actor_from_request`
    too. A *new* connection that someone opens after a revocation is refused.
  - The WebSocket upgrade of `onrush-live` checks the cookie in the same way. When the verifier
    rejects the cookie, the upgrade strips the identity before any view sees it. `Socket::actor()`,
    `Socket::allows()` (topic subscribe and broadcast), and a view that reads `Socket::session()`
    directly all see an anonymous visitor.
  - `POST /live/uploads` binds its slot ticket to the CSRF token of the session. A revocation does
    not move that token. The route refuses a rejected session outright.
  - The built-in authorization server of `onrush-mcp`: `/authorize` and `/authorize/consent`. The
    revocation epoch is signed into the tokens that the server mints. So every built-in MCP access
    and refresh token that the app issued before the revocation is covered too.
  - The plain, OAuth-less, session-authenticated `tools/call`, `resources/read` and `prompts/get`
    of `onrush-mcp`. For the full picture, see "the stolen-session-cookie gap, and how it's closed"
    in the MCP chapter.
- **Covered, and for the whole life of the connection:** a WebSocket resolves identity once at
  the upgrade. `onrush-live` and `onrush-channels` connections therefore **verify themselves again
  while they are open**. They do it every `ConnectionRecheckInterval` (30s by default). They also
  do it immediately when a `rush:credential_revoked:<id>` notice arrives. The app closes a
  connection whose session stops verifying, with code `4401`. It does not only downgrade it.
  Identity belongs to the connection, and every view on it was mounted as that user. The browser
  client of `onrush-live` reloads the page on that code. It does not silently join again. The
  surrounding HTML therefore cannot keep showing an account that is gone.

  The periodic re-check is what makes this a guarantee. It asks the database, so it catches a
  revocation *however* it happened: `revoke_sessions`, an own `UPDATE` of the app, another node,
  or a DBA at a psql prompt. The notice is a latency optimization. It carries **no verdict**,
  because each connection still consults the verifier. For this reason the notice cannot log
  anyone out by itself. It is also the reason that the device that just changed its own password
  stays connected. Use `onrush::auth::revoke_sessions_and_notify(state, id)` to get both. Plain
  `revoke_sessions(repo, id)` still evicts, but within the interval and not instantly.

  **The same re-check covers connections that a bearer token authenticated.** It runs against
  the `BearerVerifier`. An `onrush-channels` connection that a token authenticated asks whether
  that token still resolves, and still resolves to the *same* user. The app closes the connection
  when it does not. `onrush::auth::api_token::revoke_token_and_notify(state, user_id, id)` revokes
  and announces in one call. The socket that a revoked token held goes with it. Note the cost of
  this check. To verify a token again, the connection must hold it for its whole lifetime
  (`onrush::web::authz::BearerToken`: a redacting `Debug`, an explicit `expose()`, and a volatile
  scrub on drop). It narrows the window. It does not erase copies that someone made before it
  existed.
- **Not covered:** `onrush::web::authz::AuthzContext::new`. It is a convenience constructor that
  takes only a session. It has no `AppState` through which to consult a verifier.

### Loading the current user

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# fn main() -> Result<()> {
# ::tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let state = Onrush::stateless(Config::for_test()).await?.state().clone();
# let session = Session::empty();
// The id (if any), free:
let uid: Option<Uuid> = session.current_user_id_as::<Uuid>();
// (a PostgreSQL `--id i64` app reads `session.current_user_id_as::<i64>()`)

// The full record (one fetch):
let user: Option<User> = onrush::auth::current_user::<User>(state.repo(), &session).await?;
# let _ = (uid, user);
# Ok(())
# })
# }
```

### Guarding routes: `CurrentUser` vs `RequireUser`

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
use onrush::auth::{CurrentUser, RequireUser};

// Browser pages: the full user, or a 303 redirect to AuthUser::LOGIN_PATH.
async fn dashboard(CurrentUser(user): CurrentUser<User>, session: Session) -> Result<Response> {
    /* … */
#     Ok(Response::default())
}

// APIs: just the id, or a bare 401 Unauthorized.
async fn me(RequireUser(uid): RequireUser) -> Result<Response> {
    /* … */
#     Ok(Response::default())
}
// A uuid-keyed user model: RequireUser<Uuid> (the default RequireUser is the i64 guard).
async fn me_uuid(RequireUser(uid): RequireUser<Uuid>) -> Result<Response> {
    /* … */
#     Ok(Response::default())
}
# fn main() {}
```

`CurrentUser<U>` needs the repo. It therefore extracts on the `Router<AppState>` routers that
rush apps build. `RequireUser` reads only the session. It works under any state. Both rely on
the browser pipeline to decode the signed session.

### `tokens` — signed, expiring, single-use tokens

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# fn run(state: &AppState, user: &User) {
use onrush::auth::tokens;
use std::time::Duration;

// Issue (the link side): sign, then remember the digest so the link is single-use.
let token = tokens::issue(state.secret(), "password_reset", user.id, Duration::from_secs(3600));
let cs = Changeset::new()
    .put(User::PASSWORD_RESET_TOKEN_DIGEST, tokens::digest(&token))
    .put(User::PASSWORD_RESET_SENT_AT, tokens::now_secs());

// Verify (the consume side): signature/purpose/expiry, then the digest dance.
let Some(uid) = tokens::verify_any_as::<Uuid>(&state.secrets(), "password_reset", &token) else {
    return; // a bad signature, another purpose or an expired token: refuse the link
};
let live = tokens::digest_is_current(&token,
    user.password_reset_token_digest.as_deref(),
    user.password_reset_sent_at,
    Duration::from_secs(3600));
// consume: run the reset_password action (auth::run_reset_password) for an atomic claim
# }
# fn main() {}
```

The module is storage-free. Your app owns the two columns (the generator emits them). The module
owns the cryptography. The app signs `purpose` into the token. Different flows can therefore
never accept each other's tokens. The MAC context is distinct from the one of the session layer.
A session cookie can therefore never pass as a token, although both share `secret_key_base`.
`verify_any_as` mirrors the behavior of the session cookie across a `SECRET_KEY_BASE` rotation.

### `RateLimiter` — login throttling

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# fn run(email: String) {
use onrush::auth::RateLimiter;
use std::time::Duration;

let limiter = RateLimiter::new(10, Duration::from_secs(15 * 60));
if !limiter.try_attempt(&email) { /* refuse before credential work */ }
// Call `limiter.clear(&email)` after a successful login.
# }
# fn main() {}
```

The limiter reserves the budget under one lock. It counts all admitted attempts until the window
expires. The table defaults to 10,000 identities. When it is full, the limiter evicts under its
bounded policy. It does not refuse new keys. It refuses oversized keys (over 1024 bytes) before
allocation. Clones share app-owned state. Use real-peer request limits as well.
Replicas need shared admission to impose a fleet-wide budget.

### `api_token` — bearer/API tokens for non-browser clients

Everything above is session-cookie auth. It needs a browser to carry the signed cookie. A
script, a CI job, or a mobile or SPA client that talks to your JSON API needs a **bearer token**
instead. This is a long-lived, revocable credential. The client sends it as
`Authorization: Bearer <token>`. No session is in play at all. `onrush::auth::api_token` provides
it. It is a separate, opt-in module. There is no generator for it yet, so wire it up by hand:

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
use onrush::auth::api_token::RequireApiToken;
# fn main() -> Result<()> {
# ::tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# struct Account { id: Uuid }
# let user = Account { id: Uuid::new_v4() };
# let config = Config::for_test();
# let params = std::collections::BTreeMap::from([("name".to_string(), "laptop".to_string())]);
# let repo = Repo::builder().register::<ApiToken>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
// 1. Declare an ApiToken resource (an owner FK + a unique digest column):
#[onrush::resource]
struct ApiToken {
    #[key] #[auto] id: Uuid,
    #[rush(private)] user_id: Uuid,           // never mass-assigned; set with `put`
    #[unique] #[rush(private)] token_digest: String,
    name: String,                             // a label the user picks: "laptop", "CI"
    #[rush(private)] revoked_at: Option<i64>,
}
impl onrush::auth::api_token::ApiTokenRecord for ApiToken {
    fn user_id(&self) -> Uuid { self.user_id }
    fn token_digest(&self) -> &str { &self.token_digest }
    fn revoked_at(&self) -> Option<i64> { self.revoked_at }
}

// 2. Issue one (e.g. from a "generate token" form action) — show `token` to the
//    caller exactly once; only `digest` is ever stored.
let (token, digest) = onrush::auth::api_token::generate_token();
let cs = Changeset::new()
    .cast(&params, ApiToken::NAME)
    .put(ApiToken::USER_ID, user.id)
    .put(ApiToken::TOKEN_DIGEST, digest);
let record: ApiToken = repo.create_with::<ApiToken>(cs).await?;

// 3. Guard a pure-API route with it directly:
async fn me(RequireApiToken(token): RequireApiToken<ApiToken>) -> Result<Response> {
    /* token.user_id() */
#     let _ = token;
#     Ok(Response::default())
}

// 4. Or accept EITHER a bearer token or a session cookie on the same route (what
//    onrush-json's generated CRUD does) — install a verifier once, in `build_app`,
//    before `startup()`. Tests then get it through `build_app` too:
let app = Onrush::new(config, repo)
    .manage(std::sync::Arc::new(onrush::auth::api_token::ApiTokenVerifier::<ApiToken>::new())
        as onrush::web::SharedBearerVerifier)
    .startup()
    .await?;
# let _state = app.state();
# Ok(())
# })
# }
```

With a verifier managed, `onrush::web::authz::actor_from_request(&headers, &session, &state)`
resolves the [`Actor`](authorization-actors.md) of the request. It tries the token first. It
falls back to the session. The `list`, `show`, `create`, `update` and `destroy` handlers of
`onrush-json` call exactly this function. A resource that `#[rush(actor)]` owns is therefore
reachable by a bearer-token client in the same way as by a logged-in browser. You make no change
for each resource. A **present but invalid** token resolves to anonymous. It does not fall back to
the session. A bad token never borrows the identity of the cookie caller by accident. A request
with no `SharedBearerVerifier` managed behaves the same way for any bearer-token request.

Revoke a token from the settings page of its owner. `revoke_token` is scoped to `user_id`. Pass
the **own** id of the caller. Never pass an id from a request parameter. A token that belongs to
someone else reads back as "not found", as any other owner-scoped resource does:

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# #[onrush::resource]
# struct ApiToken {
#     #[key] #[auto] id: Uuid,
#     #[rush(private)] user_id: Uuid,
#     #[unique] #[rush(private)] token_digest: String,
#     name: String,
#     #[rush(private)] revoked_at: Option<i64>,
# }
# impl onrush::auth::api_token::ApiTokenRecord for ApiToken {
#     fn user_id(&self) -> Uuid { self.user_id }
#     fn token_digest(&self) -> &str { &self.token_digest }
#     fn revoked_at(&self) -> Option<i64> { self.revoked_at }
# }
# async fn run(repo: &Repo, current_user: &User, token_id: Uuid) -> Result<()> {
onrush::auth::api_token::revoke_token::<ApiToken>(repo, current_user.id, token_id).await?;
# Ok(())
# }
# fn main() {}
```

The token model is deliberately not the same shape as the password-reset links of `tokens`. An
API token is meant to live in a config file for months. It must show up in a "your tokens" list
with individual Revoke buttons. It therefore has to be a real row that you can list and delete.
`generate_token` mints 256 random bits. It stores only their SHA-256 digest. It never stores the
token itself. A database leak therefore yields no live tokens. This is the same "digest, not
secret" idea that the reset-link `tokens` module uses. The alternative is a self-contained signed
credential that nobody could look up or revoke individually.

### `oauth` — social login (Google, GitHub, …)

The password flow above and `api_token` cover a browser session and an API credential.
`onrush::auth::oauth` adds a third. It is behind the `oauth` cargo feature. It pulls in the
rustls TLS stack of `reqwest`, so it is opt-in. It lets users sign in with an external
OAuth2/OIDC provider. Once the identity from the provider resolves to a local `User`, it funnels
into the *same* session mechanism. As with `api_token`, there is no generator yet. Wire it up by
hand:

```rust
# use onrush::prelude::*;
use onrush::auth::SessionAuth as _;
use onrush::auth::AuthUser;
# fn google_client_id() -> String { String::new() }
# fn google_client_secret() -> String { String::new() }
# fn redirect_to_dashboard() -> Response { Response::default() }
// 1. A User with a nullable, unique column holding "{provider}:{subject}" —
//    one column serves every provider (Google, GitHub, …).
#[onrush::resource]
struct User {
    #[key] #[auto] id: Uuid,
    #[unique] #[rush(required)] email: String,
    #[rush(private)] password_hash: String,   // from AuthUser, if you also offer password login
    #[unique] oauth_subject: Option<String>,
}
impl onrush::auth::oauth::OAuthUser for User {
    fn row_id(&self) -> Uuid { self.id }
    fn oauth_subject(&self) -> Option<&str> { self.oauth_subject.as_deref() }
}

// 2. The two routes — a "Sign in with Google" link and its callback:
use onrush::auth::oauth::{self, OAuthProvider};

const CALLBACK_URL: &str = "https://myapp.example/auth/google/callback";

async fn google_login(session: Session) -> Response {
    let provider = OAuthProvider::google(google_client_id(), google_client_secret());
    oauth::authorize_redirect(&provider, &session, CALLBACK_URL)
}

async fn google_callback(
    State(state): State<AppState>,
    session: Session,
    Params(p): Params,
) -> Result<Response> {
    let provider = OAuthProvider::google(google_client_id(), google_client_secret());
    // `p["code"]` would panic when the user cancels consent (`?error=access_denied`),
    // so hand the whole query to onrush: it returns a typed `CallbackError` for a
    // cancelled consent, a replayed or double-clicked callback and a rejected code.
    let identity = match oauth::complete_callback_params(&provider, &session, CALLBACK_URL, &p).await {
        Ok(identity) => identity,
        Err(e) if e.is_user_facing() => {
            return Ok(redirect_with_flash(&session, "/login", Flash::Error, &e.user_message()));
        }
        Err(e) => return Err(e.into()), // provider unreachable or misbehaving: a 500
    };
    let user: User = oauth::find_or_create_user(state.repo(), &identity).await?;
    // `auth_version()` is `AuthUser`'s — if your `User` doesn't also implement
    // `AuthUser` for password login, use `session.log_in(user.id)` instead.
    session.log_in_revocable(user.id, user.auth_version());
    Ok(redirect_to_dashboard())
}
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
# }
# fn main() {}
```

`OAuthProvider::github(id, secret)` works the same way. `OAuthProvider::custom(...)` takes the
endpoints of any other OAuth2/OIDC provider. It also takes a function that parses its userinfo
JSON into an `OAuthIdentity`.

**Account linking uses a *verified* email only.** `find_or_create_user` links an OAuth identity to
an existing password-registered account when the provider's email matches *and the provider
attests that it is verified*. It never links on an unverified claim. This is the difference
between safe automatic linking and a real account-takeover bug. Suppose an attacker's OAuth
identity could claim your email address without proof that the attacker controls it. An
unconditional match would then hand the attacker your account. `OAuthProvider::google` and
`github` set `email_verified` correctly out of the box.

- For Google, they use the own OIDC flag of Google.
- For GitHub, the public profile email is always one of the verified addresses of the account.
  This is a guarantee of GitHub. The `/user/emails` fallback applies when the email is private.
  It filters on `verified: true`.

The parser function of a `custom` provider must get this right itself.

**A known v1 limitation:** `oauth_subject` is a single column. A user can therefore have at most
one *currently* linked provider. Suppose a user signs in with a second provider under the same
verified email. The app links again (overwrites) the column. It does not keep both linked at the
same time. Suppose an app needs several concurrently linked providers for each user. It should model
`oauth_subject` as a separate one-to-many table instead. It should then drive the lookup, link and create
logic by hand against that shape. The functions of `oauth` are building blocks. They are not a
closed system. Two parts are worth reusing in either case: the `parse_google_identity`-style
parsing, and the token exchange of `complete_callback_params`.

### `ConfirmableUser` and `require_confirmed`

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# async fn login(user: User, session: Session) -> Result<Response> {
impl onrush::auth::ConfirmableUser for User {
    fn confirmed_at(&self) -> Option<i64> { self.confirmed_at }
}

// The optional gate. The router sets it with `AuthConfig::new().require_confirmed(true)`.
// A hand-written login calls it:
if let Some(denied) = onrush::auth::require_confirmed(&user, &session) {
    return Ok(denied); // 303 → LOGIN_PATH + "please confirm" flash
}
# Ok(Response::default())
# }
# fn main() {}
```

### The account writes as actions

The library ships the bodies of the account writes as typed actions (ADR 0003, slices 1 and 2):
`reset_password`, `confirm_email`, `register`, `change_password` and `revoke_sessions`. The
app declares the action and calls the library in one line. The generated model declares them,
and the router runs them. Use them also in a hand-written flow, in a job, or in the
console. This section starts with the two token flows. The three account actions follow.

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# impl onrush::auth::ConfirmableUser for User {
#     fn confirmed_at(&self) -> Option<i64> { self.confirmed_at }
# }
use onrush::auth::router::RESET_TOKEN_TTL;
use onrush::auth::{actions as auth, input};

#[onrush::actions]
impl User {
    /// Set a new password with a reset link.
    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn reset_password(&self, input: &input::ResetPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
        auth::reset_password(self, ctx, RESET_TOKEN_TTL).await
    }

    /// Confirm the email address.
    #[action(edges(none))]
    async fn confirm_email(&self, input: &input::ConfirmEmail, ctx: &ActionContext) -> Result<Changeset<Self>> {
        auth::confirm_email(self, ctx)
    }
}
# fn main() {}
```

- **The input structs** are `onrush::auth::input::{NewPassword, ResetPassword, ConfirmEmail,
  ChangePassword}`. Their fields are `Secret`: a token (at most 256 characters), a password
  (12 to 128 characters) and a current password (at most 128 characters). A secret never prints, never serializes and is zeroed on drop. An app that needs
  other bounds writes its own struct with the same field names (`token`, `password`,
  `current_password`).
- **Who runs them.** Both actions are `edges(none)`: no JSON route, no MCP tool and no derived
  form. Rust code runs them as `System`, **after its own gate**. The gate verifies the signed
  token and reads the user id from it (`tokens::verify_any_as`). A reset token is a capability,
  not a user, so no policy decides. The bodies refuse every other actor.
- **Run them** with `auth::run_reset_password::<User>(repo, id, &token, &password)` and
  `auth::run_confirm_email::<User>(repo, id, &token)`. A refused token and a missing user give
  one reply: `Ok(None)`.
- **One locked transaction.** The reset runs once, on the locked row. It checks the digest and
  the age of the link, writes the new hash, clears both reset columns and writes
  `auth_version + 1`. Two resets with one token give exactly one success. A used, a replaced
  and an expired token give the same `422` keyed `token`. There is no retry loop.
- **The hash is made before the transaction.** `hash_new_password` is the `prepare` function.
  It runs on the bounded `PasswordWork` pool, so no row lock and no connection waits for
  Argon2. A full pool is a `503` before any transaction opens.
- **The change notice** names the changed columns without the private ones, so it never shows
  the hash, the digest or the version.
- **`confirm_email`** is a latch. The confirmation token has no digest on the row, so the
  signature check of the gate is the whole token check. The body does not check the `token`
  input. **Verify the signed token before you call `run_confirm_email`.** It runs as `System`
  and confirms any user id that you give it.
- **Your validation hook does not judge these writes.** The app's `#[rush(validate)]` hook does
  not run for the reset or the confirmation. The per-field rules and the private guards still
  apply. A stored row that breaks an app rule can still reset its password.

Declare `reset_password` and run it with `auth::run_reset_password`, or use the router.

#### `register`, `change_password` and `revoke_sessions`

```rust
# use onrush::prelude::*;
# use onrush::auth::SessionAuth as _;
# #[onrush::resource]
# pub struct User {
#     #[key] #[auto] pub id: Uuid,
#     #[unique] #[rush(required, email)] pub email: String,
#     #[rush(private)] pub password_hash: String,
#     #[rush(private)] pub confirmed_at: Option<i64>,
#     #[rush(private)] pub password_reset_token_digest: Option<String>,
#     #[rush(private)] pub password_reset_sent_at: Option<i64>,
#     #[rush(private)] pub auth_version: Option<i64>,
# }
# impl onrush::auth::AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
#     fn auth_version(&self) -> i64 { self.auth_version.unwrap_or(0) }
# }
# impl onrush::auth::ConfirmableUser for User {
#     fn confirmed_at(&self) -> Option<i64> { self.confirmed_at }
# }
use onrush::auth::{actions as auth, input};

#[onrush::actions]
impl User {
    /// Create an account.
    #[action(edges(none), args(User::EMAIL), prepare = auth::hash_new_password)]
    async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
        auth::register(ctx)
    }

    /// Change the password of the signed-in user.
    #[action(edges(none), prepare = auth::verify_current_password::<User>)]
    async fn change_password(&self, input: &input::ChangePassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
        auth::change_password(self, ctx)
    }

    /// Sign this account out on every device.
    #[action(edges(html))]
    fn revoke_sessions(&self, input: &input::RevokeSessions) -> Result<Changeset<Self>> {
        auth::revoke_sessions(self, input)
    }
}
# fn main() {}
```

- **`register`** is a collection action. Run it with `auth::run_register::<User>(repo, &email,
  &password)`, after your own gate: the session is anonymous and the rate limits pass. The
  create rule of `User` stays closed, so a plain `create` from an edge makes no user.
  - `prepare` hashes only after the engine checked the email and the password bounds. It
    hashes before the transaction.
  - A used email is a `422` keyed `email` ("has already been taken"). The unique constraint is
    the guarantee, so racing sign-ups give one user. This reply shows that the account exists,
    as the 0.23 scaffold does.
  - Your `#[rush(validate)]` hook **does** judge a new account.
- **`change_password`** is for the signed-in user. Run it with
  `auth::run_change_password::<User>(repo, &actor, id, &current, &new)`. It returns the new
  `auth_version`.
  - The call checks that `actor` is the row. Another user and an anonymous caller get a `404`
    and nothing is written.
  - `verify_current_password` checks the current password before the transaction, then hashes
    the new one. A wrong current password is a `422` keyed `current_password`. It writes
    nothing.
  - The body compares the stored hash on the locked row with the hash that `prepare` checked.
    If another change won first, the reply is a `409`. Of two parallel changes with one current
    password, one wins.
  - The body writes the new hash and `auth_version + 1`, so every other session ends. Cycle
    this session at the returned version, and call `notify_credential_revoked`.
  - The same write clears `password_reset_token_digest` and `password_reset_sent_at` when your
    model has them. A reset link that was sent before the change does not work after it.
  - **Rate-limit this call** with a `RateLimiter` keyed by the user id. It checks a password,
    so it is a guessing oracle for a stolen session. The action layer has no peer address, so
    it applies no limit.
  - The action runs as `System` after the check above. Your validation hook does not judge it,
    so a stored row that breaks an app rule can still change its password. A direct run as
    another actor is refused (`403`).
  - `System` as `actor` passes the check. It still needs the current password, so it gives no
    way around it. Pass the actor of the request, never `System`.
- **`revoke_sessions`** writes `auth_version + 1` on the locked row, so parallel calls never
  lose a bump. `auth::run_revoke_sessions::<User>(repo, id)` runs it as `System` and returns the
  new version. The admin shows it as a button on the show page of a user.
  - Add `#[policy(read)]` and `#[policy(action = revoke_sessions)]` with
    `Filter::is_actor(actor)` to limit the button to the own account, or write a rule for your
    support staff. With no action policy, the `update` policy decides. With neither, the owner
    rule refuses every user (`403`).
  - The admin runs as the acting user, never as `System`. Your policy decides on the locked row.
  - Your validation hook does not judge the write, in the admin too. So you can sign out a user
    whose stored row breaks an app rule. The input `input::RevokeSessions` makes this possible.
    It has no fields, and only the library makes one. The engine skips your hook for a user run
    only for an action that takes this input. Your own action that copies the mark is still
    judged.

**Logs.** At `DEBUG`, a reset logs no secret input and no private value. The `toasty` crate logs
each row that it reads at `TRACE`, the password hash included. The default filter keeps `toasty` at
`info`. If you set `RUST_LOG`, add `toasty=info` (for example `RUST_LOG=trace,toasty=info`).

## UUID user ids

The type of the user id is the key of your user model, `<User as Resource>::Id`. It is `Uuid` (the
default `rush gen auth` output) or `i64`. You declare nothing. `AuthUser`,
`OAuthUser`, `ApiTokenRecord`, `RecoveryCodeRecord` and `PasskeyRecord` are generic over that
key. Every function above takes `U::Id`. A `#[key] #[auto] id: Uuid` user therefore works through
`authenticate`, `CurrentUser`, `RequireMfa`, `revoke_sessions`, the reset flow, API tokens, TOTP,
passkeys and OAuth.

```rust
# use onrush::prelude::*;
use onrush::auth::SessionAuth as _;
use onrush::auth::{AuthUser, RequireUser, tokens};
# fn main() -> Result<()> {
# ::tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# struct Account { id: Uuid }
# impl Account { fn auth_version(&self) -> i64 { 0 } }
# let user = Account { id: Uuid::new_v4() };
# let state = Onrush::stateless(Config::for_test()).await?.state().clone();
# let session = Session::empty();
# let secret = state.secret();
# let ttl = std::time::Duration::from_secs(3600);
#[onrush::resource]
struct User {
    #[key] #[auto] id: Uuid,
    /* … */
#     #[rush(private)] password_hash: String,
}
impl AuthUser for User {
#     fn password_hash(&self) -> &str { &self.password_hash }
    /* unchanged */
}

session.log_in_revocable(user.id, user.auth_version());      // stores the uuid text
let id: Option<Uuid> = session.current_user_id_as::<Uuid>(); // None for an i64 session
async fn me(RequireUser(id): RequireUser<Uuid>) -> Result<Response> {
    /* … */
#     Ok(Response::default())
}
let token = tokens::issue(secret, "password_reset", user.id, ttl);
let uid: Option<Uuid> = tokens::verify_any_as::<Uuid>(&state.secrets(), "password_reset", &token);
# let _ = (id, uid, token);
# Ok(())
# })
# }
```

- **Auth tables share the id type of the user.** The API-token, recovery-code and passkey tables
  use the key type of the user model for their own key *and* for their `user_id` column.
  `ApiTokenRecord::user_id`, `RecoveryCodeRecord::user_id` and `PasskeyRecord::user_id` return
  `<Self as Resource>::Id`. An app with `Uuid` users and an `i64` token table cannot implement the
  record traits. `rush gen auth` emits one type for all of them.
- **The session text** is `_rush_user_id`. It is decimal for an `i64` (byte-identical to earlier
  versions). It is the canonical lowercase hyphenated form for a `Uuid`. Every other spelling of a
  uuid (simple, braced, urn, uppercase) reads as anonymous.
- **Reading it back.** `session.current_user_id_as::<K>()` is the typed read. It gives `None` for
  a session of another kind (it fails closed). `session.is_logged_in()` is a presence check for any
  kind. They are inherent `Session` methods, so the public `SessionAuth` trait has nothing to implement.
- **A session of the wrong kind is not your user.** An example is a stale `"42"` cookie in a uuid
  app. Another example, in development, is a uuid cookie from another onrush app on localhost. Every
  app shares the development secret and the cookie name. Such a session reads as anonymous:
  - `RequireUser<Uuid>` answers `401`.
  - `CurrentUser`, `RequireMfa` and `current_user` clear the session and treat the visitor as
    anonymous.
  - `SessionRevocationVerifier` treats it as revoked. The live socket, channel or MCP request is
    anonymous. It does not clear the cookie.
  - The same holds the other way round.
- **The token subject** is the text of the id in the payload, `purpose:{subject}:{exp}:{nonce}`. The
  MAC context is unchanged. An integer produces exactly the bytes that earlier versions produced, so
  links that the app already sent keep verifying. A token reads back only as the kind that it was
  issued with. A uuid token through `verify` (`i64`) is `None`. An integer token through
  `verify_as::<Uuid>` is `None`.
- **The WebAuthn user handle** hashes the bytes of the id. It uses the 8 big-endian bytes of an
  integer (as before, so registered passkeys keep working) or the 16 raw bytes of a `Uuid`.
- **Logs** name an integer user with `user_id` and a uuid user with `user_uuid`.

## Security notes

- The app hashes passwords with **Argon2id** (default parameters) and a random salt for each hash.
  The stored value is a PHC string.
- Login failures are **generic and timing-uniform**. Neither the message nor the clock allows user
  enumeration. Login is **rate-limited for each peer and identity** with a lockout window. The
  lockout banner is generic too.
- `log_in` **cycles the session**. Nothing that an attacker planted in a pre-login session
  (fixation) survives authentication.
- The hash and the confirmation and reset columns are `#[rush(private)]`. The framework excludes
  them structurally from mass assignment and from every serialized response.
- The **database constraint** enforces duplicate emails (`#[unique]` gives 409). A best-effort
  pre-check does not.
- Reset links are **signed (HMAC-SHA256, purpose-bound, expiring) and single-use** (stored digest,
  cleared on use; newest wins). The database stores only the digest, so a leak yields no live links.
  The forgot-password endpoint answers identically for known and unknown emails. This includes the
  case where mail delivery fails.
- The *timing* of the forgot-password endpoint is not uniform. The known-email path does a database
  write and a mail call. Like phx.gen.auth, v1 accepts this. Only the response content is
  guaranteed identical.
- All the forms run inside the browser pipeline. Every state-changing submission has signed session
  cookies and CSRF.

Request-time password work now uses `hash_password_async` and `verify_password_async`. They use two
CPU jobs and at most 128 queued callers by default. They return 503 on overload. Synchronous
helpers remain for offline use. The auth router and the generated MFA controller use atomic
`RateLimiter::try_attempt` admission. Successful and cancelled attempts also count until the window
expires. If you have custom controllers, use the same atomic check before verifying each attempt.

Password-reset consumption must run the `reset_password` action. Issue a session only with the
committed version that it returns (the router does). The router answers a reset request before the account lookup
and the mail delivery complete. `ResetWork` admits at most 32 workflows, three for each peer and identity
in each hour, with a 15-second deadline and no queue. Delivery is best effort. It can be lost on
overload, transport failure or restart. Use durable jobs for delivery that must survive a restart.
A uniform response code is not a promise of identical timing distributions across real networks.

### Recovery, OAuth linking, and admission boundaries

Generated login and reset admission keys combine the normalized trusted peer with the submitted
email. A successful login clears its bucket. If someone exhausts the bucket of another peer, the
account owner is not locked out. Full identity tables evict under the bounded policy. They do not
refuse all new identities. A worker pool and a timeout still bound reset delivery. Configure the
trusted proxy hops explicitly.

Automatic OAuth linking now requires two things. `OAuthUser::email_confirmed()` must return true
for the local row, and the provider must have verified the email. Implement that hook with your
persisted confirmation timestamp. Its default is false. The app never overwrites an already linked
subject. Existing unconfirmed accounts need explicit recovery or an authenticated linking flow.

Session revocation and password reset do **not** automatically revoke API tokens. The application
defines the token tables, and they have a separate credential lifecycle. For compromise recovery or
"log out everywhere", call
`onrush::auth::api_token::revoke_credentials::<User, ApiToken>(&state, user_id).await?`. After a
successful password reset, use that helper before you report recovery as complete.
`revoke_all_tokens::<ApiToken>(&repo, user_id)` retires only API tokens, in one owner-scoped SQL
update. Supply a trusted user id. Override `USER_ID_FIELD` for models whose owner column is not
named `user_id`. It is a typed handle: `const USER_ID_FIELD: FieldRef<Self, i64> = FieldRef::new("owner_id");`.
