//! The library auth router (ADR 0003, slice 3): `onrush::auth::routes::<User>()`.
//!
//! One call mounts the browser flows of password authentication. The router owns everything that
//! is not a row write (the session, the flash, the rate limits, the mail and the token gate). The
//! row writes are the actions that the app declares on its `User` (see [`actions`](crate::actions)).
//! A fix to a flow ships with `cargo update`: the app has no handler code for these paths.
//! To own the handlers, run `rush eject auth --controller`. It copies them into the app as plain
//! code that calls the public API. The copy does not get later fixes of this file.
//!
//! | Method and path                  | What it does                                              |
//! |----------------------------------|-----------------------------------------------------------|
//! | `GET`, `POST /register`          | create the account, send the confirmation mail, log in (only with [`Registration::Open`]) |
//! | `GET`, `POST /login`             | check the credentials (rate-limited), log in              |
//! | `POST`, `DELETE /logout`         | sign out (the session cycles)                             |
//! | `GET`, `POST /password/reset`    | mail a single-use reset link (the reply is always the same) |
//! | `GET`, `POST /password/reset/{token}` | choose a new password with the link                  |
//! | `GET /confirm/{token}`           | page with a button. It writes nothing                     |
//! | `POST /confirm`                  | confirm the address (the token is in the body)            |
//! | `GET`, `POST /password/change`   | change the password of the signed-in user (rate-limited) |
//! | `POST /sessions/revoke`          | sign out on every other device                            |
//!
//! # Registration modes
//!
//! [`AuthConfig::registration`] picks who may create an account. With [`Registration::Open`] (the
//! default) the router mounts `/register`. With `Closed` or `InviteOnly` it does not: the paths
//! answer `404`, and the login page has no link to them. An invite-only app mounts
//! [`invite_routes_with`](crate::invite_routes_with) beside this router. See the
//! [`invite`](crate::invite) module for the flow (`GET,POST /invite`, `GET /invite/{token}`,
//! `POST /invite/accept`).
//!
//! The two-factor routes (TOTP, recovery codes and passkeys, ADR 0003 slice 5) are a second mount,
//! [`mfa_routes_with`](crate::mfa_routes_with) or `passkey_routes_with` (feature `passkeys`). They
//! use no actions: a second factor is a ceremony with secrets. See `router_mfa` for the routes, the
//! gate and the session cycle. [`AuthConfig::mfa_limiter`] and [`AuthConfig::mfa_issuer`] set them.
//!
//! Mount it **inside the browser pipeline** (`PolicyRouter::browser`): the forms need the session
//! and the CSRF check.
//!
//! ```ignore
//! let browser = routes().merge(onrush::auth::routes::<User>());
//! let router = PolicyRouter::browser(browser, state.clone());
//! ```
//!
//! # What the app declares
//!
//! The model implements [`ConfirmableUser`] and declares the actions `register`, `confirm_email`,
//! `reset_password`, `change_password` and `revoke_sessions`. `rush gen auth` writes all of it.
//!
//! # The gate in front of each action
//!
//! The token actions and `register` run as `System` (ADR 0003, F5), so the router is their gate:
//!
//! * the **peer** limit comes first, for every route (`AuthConfig::peer_limit`);
//! * `login` is limited by peer and identity ([`AuthConfig::login_limiter`]);
//! * `register` is limited by peer and identity ([`AuthConfig::register_limiter`]);
//! * the reset **request** goes through [`ResetWork`]: a bounded, detached job that answers the
//!   same for every input;
//! * `change_password` is limited by the **user id** ([`AuthConfig::password_limiter`]), because
//!   it checks the current password with Argon2 and so is a password oracle for a stolen session;
//! * a reset or confirmation link must carry a **signed** token (signature, purpose, expiry).
//!   The router reads the user id from the token and never from the request. A bad token never
//!   reaches the database. A forged, expired, used or replaced link all get the same reply.
//!
//! # Sessions after a credential change
//!
//! After `register`, `login`, a reset, a password change and "log out everywhere" the router calls
//! `session.log_in_revocable(id, version)`. That cycles the session (no fixation, no carried CSRF
//! token, no carried MFA elevation) and stamps the new `auth_version`. A reset, a password change
//! and "log out everywhere" also call
//! [`notify_credential_revoked`](onrush_web::authz::notify_credential_revoked), so open sockets of
//! the account re-verify now. This device stays signed in. Every other device is out.
//!
//! # Templates
//!
//! The pages are `onrush:auth/{register,login,forgot,reset,confirm,change_password}.html`, for
//! invitations `invite.html`, `invite_send.html` and the mail `invite_email.html`, and for
//! two-factor `mfa_{enroll,confirm,challenge,enroll_confirm,recovery_codes}.html`, `passkeys.html`
//! and `passkey_register.html`. A
//! template of the app named `auth/{name}.html` wins, as for the derived resource pages. A page
//! gets `title` and `form` (the finished form, with the CSRF token and the errors). Write your own
//! `auth/login.html` to change the look. `rush eject auth` copies the built-in ones.
//!
//! # Mail
//!
//! The router looks for a [`Mailer`] as an axum `Extension`, then on the app state
//! (`.manage(mailer)`), then falls back to a logger. With the fallback in development, and only
//! when the external origin (`RUSH_HOST`) is `localhost` or a loopback address, the link is also
//! printed to the server output. Outside development and test the fallback sends nothing and
//! logs an error. The router mails the identity value, so `IDENTITY_FIELD` must hold an address.
//! Delivery is best effort: a transport failure is logged and never changes a reply.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use axum::Router;
use axum::extract::{Extension, Path, State};
use axum::http::header::REFERRER_POLICY;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::response::Response;
use axum::routing::{get, post};
use onrush_core::error::ValidationErrors;
use onrush_core::{Actor, Error, Result};
use onrush_mailer::{Email, LoggerAdapter, Mailer};
use onrush_orm::{Actions, Changeset, FieldRef, Resource};
use onrush_view::SafeHtml;
use onrush_view::form::{Field, Form};
use onrush_view::minijinja::context;
use onrush_web::ratelimit::{ClientKey, RateLimit, rate_limit_layer};
use onrush_web::response::{page_template, page_template_status, redirect_with_flash};
use onrush_web::{AppState, Flash, Params, Session};

use crate::actions::{run_change_password, run_confirm_email, run_register, run_reset_password};
use crate::{
    ConfirmableUser, CurrentUser, RateLimiter, ResetWork, SessionAuth, authenticate, tokens,
};

/// Failed logins allowed for one peer and identity inside [`LOGIN_LOCKOUT_WINDOW`].
pub const MAX_LOGIN_ATTEMPTS: u32 = 10;
/// How long a login lockout lasts.
pub const LOGIN_LOCKOUT_WINDOW: Duration = Duration::from_secs(15 * 60);
/// The one message of a failed login. It never says whether the account exists.
pub const LOGIN_FAILED_MESSAGE: &str = "Invalid email or password.";
/// The message of a login lockout.
pub const LOCKOUT_MESSAGE: &str = "Too many login attempts. Please try again later.";
/// How long a reset link stays valid.
pub const RESET_TOKEN_TTL: Duration = Duration::from_secs(60 * 60);
/// How long a confirmation link stays valid.
pub const CONFIRM_TOKEN_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Invitations that one user may send inside [`INVITE_WINDOW`].
pub const MAX_INVITES: u32 = 20;
/// The window of the invitation limit.
pub const INVITE_WINDOW: Duration = Duration::from_secs(60 * 60);

/// Failed two-factor attempts allowed for one account and action inside [`MFA_LOCKOUT_WINDOW`].
pub const MAX_MFA_ATTEMPTS: u32 = 10;
/// How long a two-factor lockout lasts.
pub const MFA_LOCKOUT_WINDOW: Duration = Duration::from_secs(15 * 60);
/// The message of a two-factor lockout. It never says whether anything exists.
pub const MFA_LOCKOUT_MESSAGE: &str = "Too many attempts. Please wait and try again.";

/// Who may create an account (ADR 0031). Set it with [`AuthConfig::registration`].
///
/// The router mounts `GET` and `POST /register` only for [`Open`](Self::Open). With any other
/// value those paths do not exist (`404`) and the login page does not link to them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Registration {
    /// Anyone may sign up at `/register` (the default).
    #[default]
    Open,
    /// Nobody signs up through the router. Accounts come from code (a seed, a console, an admin
    /// tool).
    Closed,
    /// An account starts from an invitation: a signed, single-use, expiring link that a
    /// privileged user mails (see [`invite_routes_with`](crate::invite_routes_with)). `/register`
    /// does not exist.
    InviteOnly,
}

/// The knobs of the auth router. Every default is safe. Start from [`AuthConfig::default`].
///
/// The limiters keep their state in the config, so build one config for each app (never a global).
/// A [`RateLimiter`] is a shared handle: a test keeps a clone and shortens the window.
#[derive(Clone)]
pub struct AuthConfig {
    login: RateLimiter,
    pub(crate) register: RateLimiter,
    password: RateLimiter,
    pub(crate) mfa: RateLimiter,
    pub(crate) mfa_issuer: String,
    reset: ResetWork,
    pub(crate) peer: RateLimit,
    pub(crate) after_login: String,
    after_logout: String,
    reset_ttl: Duration,
    confirm_ttl: Duration,
    reset_purpose: Option<String>,
    confirm_purpose: Option<String>,
    sender: (String, String),
    require_confirmed: bool,
    pub(crate) keep_last_factor: bool,
    pub(crate) registration: Registration,
    pub(crate) invite: RateLimiter,
    pub(crate) invite_purpose: Option<String>,
    pub(crate) after_invite: String,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            login: RateLimiter::new(MAX_LOGIN_ATTEMPTS, LOGIN_LOCKOUT_WINDOW),
            register: RateLimiter::new(MAX_LOGIN_ATTEMPTS, LOGIN_LOCKOUT_WINDOW),
            password: RateLimiter::new(MAX_LOGIN_ATTEMPTS, LOGIN_LOCKOUT_WINDOW),
            mfa: RateLimiter::new(MAX_MFA_ATTEMPTS, MFA_LOCKOUT_WINDOW),
            mfa_issuer: "Onrush".into(),
            reset: ResetWork::default(),
            peer: RateLimit::new(100, Duration::from_secs(60)),
            after_login: "/dashboard".into(),
            after_logout: "/login".into(),
            reset_ttl: RESET_TOKEN_TTL,
            confirm_ttl: CONFIRM_TOKEN_TTL,
            reset_purpose: None,
            confirm_purpose: None,
            sender: ("Accounts".into(), "no-reply@localhost".into()),
            require_confirmed: false,
            keep_last_factor: false,
            registration: Registration::Open,
            invite: RateLimiter::new(MAX_INVITES, INVITE_WINDOW),
            invite_purpose: None,
            after_invite: "/invite".into(),
        }
    }
}

impl AuthConfig {
    /// A config with the defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// The limiter of failed logins. The key is `{peer}|{identity}`.
    #[must_use]
    pub fn login_limiter(mut self, limiter: RateLimiter) -> Self {
        self.login = limiter;
        self
    }

    /// The limiter of sign-ups. The key is `{peer}|{identity}`.
    #[must_use]
    pub fn register_limiter(mut self, limiter: RateLimiter) -> Self {
        self.register = limiter;
        self
    }

    /// The limiter of password changes. The key is the **user id**: `change_password` checks the
    /// current password with Argon2, so a stolen session could use it to guess the password.
    #[must_use]
    pub fn password_limiter(mut self, limiter: RateLimiter) -> Self {
        self.password = limiter;
        self
    }

    /// The limiter of the two-factor routes (`mfa_routes`). The key is the **user id** and the
    /// action, so a mistyped password on `/mfa/enroll` and a wrong code on `/mfa/challenge` use
    /// separate budgets. These routes run after login, so the login limiter never sees them.
    #[must_use]
    pub fn mfa_limiter(mut self, limiter: RateLimiter) -> Self {
        self.mfa = limiter;
        self
    }

    /// The name that an authenticator app shows next to the account (default `Onrush`). Set it
    /// to the real name of the app. The passkey ceremony uses the name that you give to
    /// `passkey::build_webauthn`.
    #[must_use]
    pub fn mfa_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.mfa_issuer = issuer.into();
        self
    }

    /// The bounded worker of reset requests. It also limits each peer and identity (3 for each
    /// hour). The key holds the peer, so nobody can spend the budget of another peer.
    #[must_use]
    pub fn reset_work(mut self, work: ResetWork) -> Self {
        self.reset = work;
        self
    }

    /// The per-peer limit that every auth request passes first (default: 100 for each minute).
    /// Forwarded headers are untrusted unless the limit says otherwise: see [`RateLimit`].
    #[must_use]
    pub fn peer_limit(mut self, peer: RateLimit) -> Self {
        self.peer = peer;
        self
    }

    /// Where a login, a sign-up, a reset and a password change redirect (default `/dashboard`).
    #[must_use]
    pub fn after_login(mut self, path: impl Into<String>) -> Self {
        self.after_login = path.into();
        self
    }

    /// Where a logout redirects (default `/login`).
    #[must_use]
    pub fn after_logout(mut self, path: impl Into<String>) -> Self {
        self.after_logout = path.into();
        self
    }

    /// How long a reset link stays valid (default one hour). The action body also enforces it.
    #[must_use]
    pub fn reset_ttl(mut self, ttl: Duration) -> Self {
        self.reset_ttl = ttl;
        self
    }

    /// How long a confirmation link stays valid (default seven days).
    #[must_use]
    pub fn confirm_ttl(mut self, ttl: Duration) -> Self {
        self.confirm_ttl = ttl;
        self
    }

    /// Use another token purpose for reset links. The default is `{model}.password_reset`
    /// (`user.password_reset`). Keep the value of an app that moves from a hand-written
    /// controller: links that are already in an inbox keep working.
    #[must_use]
    pub fn reset_purpose(mut self, purpose: impl Into<String>) -> Self {
        self.reset_purpose = Some(purpose.into());
        self
    }

    /// Use another token purpose for confirmation links. The default is `{model}.email_confirm`.
    #[must_use]
    pub fn confirm_purpose(mut self, purpose: impl Into<String>) -> Self {
        self.confirm_purpose = Some(purpose.into());
        self
    }

    /// The sender of the fallback mailer (a name and an address). A mailer that you manage on the
    /// app state keeps its own sender.
    #[must_use]
    pub fn fallback_sender(mut self, name: impl Into<String>, address: impl Into<String>) -> Self {
        self.sender = (name.into(), address.into());
        self
    }

    /// Refuse a login until the account has confirmed its email (default `false`: confirmation
    /// is informational, as in phx.gen.auth). With `true`, a right password on an unconfirmed
    /// account gets [`require_confirmed`](crate::require_confirmed)'s redirect and no session.
    #[must_use]
    pub fn require_confirmed(mut self, require: bool) -> Self {
        self.require_confirmed = require;
        self
    }

    /// Refuse to remove the last confirmed second factor of an account (default `false`).
    ///
    /// With `true`, `POST /mfa/disable` refuses when the account has no confirmed passkey, so
    /// turning TOTP off would leave it with no factor. It answers `403`, changes nothing and
    /// signs out no device. A passkey removal already refuses to remove the last factor. On the
    /// TOTP-only mount (`mfa_routes_with`), TOTP then always stays on.
    ///
    /// This does **not** force enrolment. An account that has no factor stays free to have none.
    ///
    /// The check is atomic. `/mfa/disable` and a passkey removal each lock the user row, read the
    /// other factor under that lock, and then write. So a parallel removal of the last passkey
    /// cannot leave the account with no factor.
    #[must_use]
    pub fn keep_last_factor(mut self, keep: bool) -> Self {
        self.keep_last_factor = keep;
        self
    }

    /// Who may create an account (default [`Registration::Open`]).
    ///
    /// With [`Closed`](Registration::Closed) or [`InviteOnly`](Registration::InviteOnly) the
    /// router does not mount `/register` (a `404`), and the login page has no link to it. Mount
    /// [`invite_routes_with`](crate::invite_routes_with) beside the router for invitations.
    #[must_use]
    pub fn registration(mut self, registration: Registration) -> Self {
        self.registration = registration;
        self
    }

    /// The mode set with [`registration`](Self::registration).
    pub fn registration_mode(&self) -> Registration {
        self.registration
    }

    /// The limiter of invitations. The key is the **user id** of the sender, so one account
    /// cannot use the mailer to flood addresses. The default is 20 for each hour.
    #[must_use]
    pub fn invite_limiter(mut self, limiter: RateLimiter) -> Self {
        self.invite = limiter;
        self
    }

    /// Use another token purpose for invitation links. The default is `{model}.invite`.
    #[must_use]
    pub fn invite_purpose(mut self, purpose: impl Into<String>) -> Self {
        self.invite_purpose = Some(purpose.into());
        self
    }

    /// Where the invitation page redirects after it sends a mail (default `/invite`).
    #[must_use]
    pub fn after_invite(mut self, path: impl Into<String>) -> Self {
        self.after_invite = path.into();
        self
    }

    pub(crate) fn invite_purpose_for<U: Resource>(&self) -> String {
        self.invite_purpose
            .clone()
            .unwrap_or_else(invite_token_purpose::<U>)
    }

    fn reset_purpose_for<U: Resource>(&self) -> String {
        self.reset_purpose
            .clone()
            .unwrap_or_else(reset_token_purpose::<U>)
    }

    fn confirm_purpose_for<U: Resource>(&self) -> String {
        self.confirm_purpose
            .clone()
            .unwrap_or_else(confirm_token_purpose::<U>)
    }
}

/// The model name in `snake_case`: `User` is `user`, `AdminUser` is `admin_user`.
fn singular<U: Resource>() -> String {
    snake(U::resource_schema().name)
}

fn snake(name: &str) -> String {
    let mut out = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if c == '-' || c == ' ' {
            out.push('_');
            prev_lower = false;
        } else if c.is_ascii_uppercase() {
            if prev_lower {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else {
            out.push(c);
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        }
    }
    out
}

/// The default purpose of a reset token for the model `U`: `{model}.password_reset`. The 0.24
/// scaffold used the same text, so links in an inbox keep working after a move to the router.
pub fn reset_token_purpose<U: Resource>() -> String {
    format!("{}.password_reset", singular::<U>())
}

/// The default purpose of an invitation token for the user model `U`: `{model}.invite`.
pub fn invite_token_purpose<U: Resource>() -> String {
    format!("{}.invite", singular::<U>())
}

/// The default purpose of a confirmation token for the model `U`: `{model}.email_confirm`.
pub fn confirm_token_purpose<U: Resource>() -> String {
    format!("{}.email_confirm", singular::<U>())
}

/// The auth router with the default [`AuthConfig`]. See the [module docs](self).
pub fn routes<U>() -> Router<AppState>
where
    U: ConfirmableUser + Actions,
{
    routes_with::<U>(AuthConfig::default())
}

/// The auth router with your own [`AuthConfig`]. Also records the routes in the registry, so
/// `rush routes` and the introspection list them.
pub fn routes_with<U>(config: AuthConfig) -> Router<AppState>
where
    U: ConfirmableUser + Actions,
{
    use onrush_web::routes::register as reg;
    let open = config.registration == Registration::Open;
    if open {
        reg("GET,POST", "/register", "auth", "sign-up");
    }
    reg("GET,POST", "/login", "auth", "log-in (rate-limited)");
    reg("POST,DELETE", "/logout", "auth", "log-out");
    reg(
        "GET,POST",
        "/password/reset",
        "auth",
        "request a password-reset link",
    );
    reg(
        "GET,POST",
        "/password/reset/{token}",
        "auth",
        "set a new password (tokened link)",
    );
    reg(
        "GET",
        "/confirm/{token}",
        "auth",
        "confirmation page (writes nothing)",
    );
    reg(
        "POST",
        "/confirm",
        "auth",
        "confirm the email (token in the body)",
    );
    reg(
        "GET,POST",
        "/password/change",
        "auth",
        "change the password (rate-limited)",
    );
    reg(
        "POST",
        "/sessions/revoke",
        "auth",
        "sign out on every other device",
    );
    let peer = config.peer.clone();
    let router = Router::new();
    // Only an open registration has a sign-up route. Any other mode answers `404`.
    let router = if open {
        router.route("/register", get(register_form::<U>).post(register::<U>))
    } else {
        router
    };
    router
        .route("/login", get(login_form::<U>).post(login::<U>))
        // Forms cannot send DELETE, so the logout form posts with a `_method=DELETE` override
        // (which lands on `post`); the real verb works for htmx and API-style clients.
        .route("/logout", post(logout).delete(logout))
        .route("/password/reset", get(forgot_form::<U>).post(forgot::<U>))
        .route(
            "/password/reset/{token}",
            get(reset_form::<U>).post(reset::<U>),
        )
        .route("/confirm/{token}", get(confirm_page::<U>))
        .route("/confirm", post(confirm::<U>))
        .route("/password/change", get(change_form::<U>).post(change::<U>))
        .route("/sessions/revoke", post(revoke::<U>))
        .layer(Extension(config))
        .layer(from_fn_with_state(peer, rate_limit_layer))
}

// --- Pages ------------------------------------------------------------------

/// The template of page `name`: the app's `auth/{name}.html` when it exists, else the built-in.
pub(crate) fn template(name: &str) -> String {
    let own = format!("auth/{name}.html");
    if onrush_view::templating::has_template(&own) {
        own
    } else {
        format!("onrush:auth/{name}.html")
    }
}

pub(crate) fn page(
    session: &Session,
    status: StatusCode,
    name: &str,
    title: &str,
    form: SafeHtml,
) -> Response {
    let template = template(name);
    let ctx = context! { title => title, form => form };
    if status == StatusCode::OK {
        page_template(session, &template, ctx)
    } else {
        page_template_status(session, status, &template, ctx)
    }
}

/// Send no `Referer` from a page whose URL or body holds a token.
pub(crate) fn no_referrer(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

pub(crate) fn banner(message: &str) -> SafeHtml {
    SafeHtml::from_trusted(format!(
        "<p class=\"field field--error\">{}</p>",
        onrush_view::escape_html(message)
    ))
}

fn identity_field<U: ConfirmableUser>(
    values: &BTreeMap<String, String>,
    errors: &ValidationErrors,
) -> Field {
    let field = if U::IDENTITY_FIELD == "email" {
        Field::email(U::IDENTITY_FIELD)
    } else {
        Field::text(U::IDENTITY_FIELD)
    };
    let label = if U::IDENTITY_FIELD == "email" {
        "Email".to_string()
    } else {
        U::IDENTITY_FIELD.to_string()
    };
    field
        .label(label)
        .value_from(values)
        .errors(errors.get(U::IDENTITY_FIELD))
}

fn register_form_markup<U: ConfirmableUser>(
    session: &Session,
    values: &BTreeMap<String, String>,
    errors: &ValidationErrors,
) -> SafeHtml {
    Form::new("/register")
        .csrf(session.csrf_token())
        .field(identity_field::<U>(values, errors))
        .field(
            Field::password("password")
                .label("Password")
                .errors(errors.get("password")),
        )
        .actions(|row| {
            row.submit("Create account")
                .link("/login", "Already registered? Log in")
        })
}

fn login_form_markup<U: ConfirmableUser>(
    session: &Session,
    values: &BTreeMap<String, String>,
    error: Option<&str>,
    registration: Registration,
) -> SafeHtml {
    // One generic banner on failure, never a per-field hint that would show whether the
    // account exists.
    let mut form = Form::new("/login").csrf(session.csrf_token());
    if let Some(message) = error {
        form = form.html(banner(message));
    }
    form.field(identity_field::<U>(values, &ValidationErrors::new()))
        .field(Field::password("password").label("Password"))
        .actions(|row| {
            let row = row.submit("Log in");
            let row = if registration == Registration::Open {
                row.link("/register", "Need an account? Register")
            } else {
                row
            };
            row.link("/password/reset", "Forgot your password?")
        })
}

fn reset_form_markup(session: &Session, token: &str, errors: &ValidationErrors) -> SafeHtml {
    Form::new(format!("/password/reset/{token}"))
        .csrf(session.csrf_token())
        .field(
            Field::password("password")
                .label("New password")
                .errors(errors.get("password")),
        )
        .submit("Set new password")
}

fn change_form_markup(session: &Session, errors: &ValidationErrors) -> SafeHtml {
    let change = Form::new("/password/change")
        .csrf(session.csrf_token())
        .field(
            Field::password("current_password")
                .label("Current password")
                .errors(errors.get("current_password")),
        )
        .field(
            Field::password("password")
                .label("New password")
                .errors(errors.get("password")),
        )
        .submit("Change password");
    let everywhere = Form::new("/sessions/revoke")
        .csrf(session.csrf_token())
        .submit("Log out everywhere else");
    SafeHtml::concat([change, everywhere])
}

// --- Mail -------------------------------------------------------------------

/// The mail of one flow: the mailer, and whether it is the logger fallback.
pub(crate) struct Outbox {
    mailer: Mailer,
    fallback: bool,
}

/// The mailer: an `Extension` on the router (tests capture mail this way), else the one managed
/// on the state, else a process-wide logger fallback.
pub(crate) fn mailer(
    state: &AppState,
    config: &AuthConfig,
    installed: Option<Extension<Mailer>>,
) -> Outbox {
    static FALLBACK: OnceLock<Mailer> = OnceLock::new();
    if let Some(Extension(mailer)) = installed {
        return Outbox {
            mailer,
            fallback: false,
        };
    }
    if let Some(mailer) = state.get::<Mailer>() {
        return Outbox {
            mailer: mailer.clone(),
            fallback: false,
        };
    }
    if !state.is_dev() && !state.is_test() {
        tracing::error!(
            "no Mailer installed: password-reset and confirmation mail is NOT being sent \
             (`.manage(mailer)` in build_app)"
        );
    }
    let mailer = FALLBACK
        .get_or_init(|| {
            Mailer::new(LoggerAdapter::new())
                .with_default_from((config.sender.0.as_str(), config.sender.1.as_str()))
        })
        .clone();
    Outbox {
        mailer,
        fallback: true,
    }
}

/// Whether a tokened link may go to the server output: only in development, only when no mailer
/// is installed (the logger fallback keeps no body), and only when the external origin is this
/// machine. A deploy that forgot `RUSH_ENV=production` but sets `RUSH_HOST` prints nothing.
fn may_print_link(state: &AppState, fallback: bool) -> bool {
    fallback && state.is_dev() && is_loopback_origin(state.host())
}

/// `http(s)://localhost`, `127.0.0.1` or `[::1]`, with or without a port.
fn is_loopback_origin(origin: &str) -> bool {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .unwrap_or(origin);
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Deliver `mail`. In local development with no mailer, also print the `link` (see
/// [`may_print_link`]).
///
/// A transport failure is **logged, not returned**. The reset reply must not differ between "the
/// account exists but the mail failed" and "no such account", and a sign-up must not fail
/// because the confirmation mail bounced.
pub(crate) async fn send_or_log(state: &AppState, outbox: Outbox, mail: Email, link: &str) {
    let subject = mail.subject.clone();
    if may_print_link(state, outbox.fallback) {
        println!("==> [auth] {subject}: {link}");
    }
    let mailer = outbox.mailer;
    if let Err(err) = mailer.deliver(mail).await {
        tracing::warn!(
            adapter = mailer.adapter_name(),
            subject = %subject,
            error = %err,
            "auth mail delivery failed"
        );
    }
}

async fn send_confirmation<U: ConfirmableUser>(
    state: &AppState,
    config: &AuthConfig,
    installed: Option<Extension<Mailer>>,
    user: &U,
    to: &str,
) {
    let Some(id) = user.rush_key() else { return };
    let token = tokens::issue(
        state.secret(),
        &config.confirm_purpose_for::<U>(),
        id,
        config.confirm_ttl,
    );
    let link = format!("{}/confirm/{token}", state.host());
    let days = config.confirm_ttl.as_secs() / 86_400;
    let mail = Email::new()
        .to(to.to_string())
        .subject("Confirm your email")
        .text(format!(
            "Welcome! Confirm your email address by visiting:\n\n{link}\n\n\
             This link expires in {days} days. If you didn't create this account, ignore this email."
        ));
    send_or_log(state, mailer(state, config, installed), mail, &link).await;
}

// --- Sign-up, log-in, log-out -------------------------------------------------

async fn register_form<U: ConfirmableUser + Actions>(session: Session) -> Result<Response> {
    let form = register_form_markup::<U>(&session, &BTreeMap::new(), &ValidationErrors::new());
    Ok(page(&session, StatusCode::OK, "register", "Register", form))
}

async fn register<U: ConfirmableUser + Actions>(
    State(state): State<AppState>,
    session: Session,
    Extension(config): Extension<AuthConfig>,
    Extension(peer): Extension<ClientKey>,
    installed: Option<Extension<Mailer>>,
    Params(params): Params,
) -> Result<Response> {
    let identity = params.get(U::IDENTITY_FIELD).cloned().unwrap_or_default();
    let password = params.get("password").cloned().unwrap_or_default();
    if !config
        .register
        .try_attempt(&format!("{}|{identity}", peer.0))
    {
        let mut errors = ValidationErrors::new();
        errors.add(
            U::IDENTITY_FIELD,
            "has too many sign-up attempts, try again later",
        );
        let form = register_form_markup::<U>(&session, &params, &errors);
        return Ok(page(
            &session,
            StatusCode::TOO_MANY_REQUESTS,
            "register",
            "Register",
            form,
        ));
    }
    // The engine checks the identity and the password bounds, hashes only a valid input (before
    // the transaction) and creates the row. A used identity is a keyed `422`.
    match run_register::<U>(state.repo(), &identity, &password).await {
        Ok(user) => {
            // Best effort: a failed mail never fails the sign-up.
            send_confirmation(&state, &config, installed, &user, &identity).await;
            if let Some(id) = user.rush_key() {
                // Cycles the session against fixation and stamps the version, so a later
                // revocation ends this cookie.
                session.log_in_revocable(id, user.auth_version());
            }
            Ok(redirect_with_flash(
                &session,
                &config.after_login,
                Flash::Success,
                "Welcome! We've emailed you a link to confirm your address.",
            ))
        }
        Err(Error::Validation(errors)) => {
            let form = register_form_markup::<U>(&session, &params, &errors);
            Ok(page(
                &session,
                StatusCode::UNPROCESSABLE_ENTITY,
                "register",
                "Register",
                form,
            ))
        }
        Err(other) => Err(other),
    }
}

async fn login_form<U: ConfirmableUser + Actions>(
    session: Session,
    Extension(config): Extension<AuthConfig>,
) -> Result<Response> {
    let form = login_form_markup::<U>(&session, &BTreeMap::new(), None, config.registration);
    Ok(page(&session, StatusCode::OK, "login", "Log in", form))
}

async fn login<U: ConfirmableUser + Actions>(
    State(state): State<AppState>,
    session: Session,
    Extension(config): Extension<AuthConfig>,
    Extension(peer): Extension<ClientKey>,
    Params(params): Params,
) -> Result<Response> {
    let identity = params.get(U::IDENTITY_FIELD).cloned().unwrap_or_default();
    let password = params.get("password").cloned().unwrap_or_default();
    // Locked out? Refuse before any verification work. The key uses the submitted identity
    // whether or not an account exists, so the lockout shows nothing.
    let key = format!("{}|{identity}", peer.0);
    if !config.login.try_attempt(&key) {
        let form = login_form_markup::<U>(
            &session,
            &params,
            Some(LOCKOUT_MESSAGE),
            config.registration,
        );
        return Ok(page(&session, StatusCode::OK, "login", "Log in", form));
    }
    match authenticate::<U>(state.repo(), &identity, &password).await? {
        Some(user) => {
            config.login.clear(&key);
            if config.require_confirmed
                && let Some(denied) = crate::require_confirmed(&user, &session)
            {
                return Ok(denied);
            }
            let Some(id) = user.rush_key() else {
                return Err(Error::internal("the signed-in user row has no key"));
            };
            session.log_in_revocable(id, user.auth_version());
            Ok(redirect_with_flash(
                &session,
                &config.after_login,
                Flash::Success,
                "Welcome back!",
            ))
        }
        // An unknown identity and a wrong password share one message. `authenticate` spends
        // the same work and a common timing floor for both.
        None => {
            let form = login_form_markup::<U>(
                &session,
                &params,
                Some(LOGIN_FAILED_MESSAGE),
                config.registration,
            );
            Ok(page(&session, StatusCode::OK, "login", "Log in", form))
        }
    }
}

async fn logout(session: Session, Extension(config): Extension<AuthConfig>) -> Result<Response> {
    session.log_out();
    Ok(redirect_with_flash(
        &session,
        &config.after_logout,
        Flash::Success,
        "Logged out. See you soon!",
    ))
}

// --- Forgot password -----------------------------------------------------------

async fn forgot_form<U: ConfirmableUser + Actions>(session: Session) -> Result<Response> {
    let form = Form::new("/password/reset")
        .csrf(session.csrf_token())
        .field(identity_field::<U>(
            &BTreeMap::new(),
            &ValidationErrors::new(),
        ))
        .actions(|row| {
            row.submit("Send reset link")
                .link("/login", "Back to log in")
        });
    Ok(page(
        &session,
        StatusCode::OK,
        "forgot",
        "Reset your password",
        form,
    ))
}

async fn forgot<U: ConfirmableUser + Actions>(
    State(state): State<AppState>,
    session: Session,
    Extension(config): Extension<AuthConfig>,
    Extension(peer): Extension<ClientKey>,
    installed: Option<Extension<Mailer>>,
    Params(params): Params,
) -> Result<Response> {
    let identity = params.get(U::IDENTITY_FIELD).cloned().unwrap_or_default();
    let key = format!("{}|{identity}", peer.0);
    let work_config = config.clone();
    let work_state = state.clone();
    let mailer = mailer(&state, &config, installed);
    config.reset.submit(&key, async move {
        let state = work_state;
        let config = work_config;
        let Some(user) = state.repo().find_by_column::<U>(U::IDENTITY_FIELD, &identity).await? else {
            return Ok(());
        };
        let Some(id) = user.rush_key() else {
            return Ok(());
        };
        // A fresh signed token. Only its **digest** and the time go on the row: the digest makes
        // the link single-use, a newer link replaces an older one, and a database leak shows no
        // usable token. The write skips the app's validate hook, as the reset itself does.
        let token = tokens::issue(
            state.secret(),
            &config.reset_purpose_for::<U>(),
            id,
            config.reset_ttl,
        );
        state
            .repo()
            .query::<U>()
            .filter(FieldRef::<U, U::Id>::new("id").eq(id))
            .update_all_skipping_hook(
                Changeset::new()
                    .put(
                        FieldRef::<U, Option<String>>::new("password_reset_token_digest"),
                        tokens::digest(&token),
                    )
                    .put(
                        FieldRef::<U, Option<i64>>::new("password_reset_sent_at"),
                        tokens::now_secs(),
                    ),
            )
            .await?;
        let link = format!("{}/password/reset/{token}", state.host());
        let minutes = config.reset_ttl.as_secs() / 60;
        let mail = Email::new()
            .to(identity)
            .subject("Reset your password")
            .text(format!(
                "Someone (hopefully you) asked to reset your password. Visit:\n\n{link}\n\n\
                 The link expires in {minutes} minutes and can be used once. If it wasn't you, ignore this email."
            ));
        send_or_log(&state, mailer, mail, &link).await;
        Ok(())
    });
    // The SAME immediate reply for an unknown account, a limit, a full queue and a mail failure.
    Ok(redirect_with_flash(
        &session,
        &config.after_logout,
        Flash::Info,
        "If that email exists, we sent a password reset link.",
    ))
}

/// The user id of a reset link whose **signed** half is good and whose **single-use** half is
/// still good (the stored digest matches and `sent_at` is fresh by the server clock). `None` for
/// anything else: forged, expired, used, or replaced by a newer link.
async fn live_reset_id<U: ConfirmableUser>(
    state: &AppState,
    config: &AuthConfig,
    token: &str,
) -> Result<Option<U::Id>> {
    let Some(id) =
        tokens::verify_any_as::<U::Id>(&state.secrets(), &config.reset_purpose_for::<U>(), token)
    else {
        return Ok(None);
    };
    let now = tokens::now_secs();
    let oldest = now.saturating_sub(i64::try_from(config.reset_ttl.as_secs()).unwrap_or(i64::MAX));
    let sent = || FieldRef::<U, Option<i64>>::new("password_reset_sent_at");
    let live = state
        .repo()
        .query::<U>()
        .filter(FieldRef::<U, U::Id>::new("id").eq(id))
        .filter(
            FieldRef::<U, Option<String>>::new("password_reset_token_digest")
                .eq(tokens::digest(token).as_str()),
        )
        .filter(sent().gt(oldest))
        .filter(sent().le(now))
        .count()
        .await?;
    Ok((live == 1).then_some(id))
}

/// The reply for every invalid, expired or used reset link: one message and a fresh request form.
fn invalid_reset_link(session: &Session) -> Response {
    redirect_with_flash(
        session,
        "/password/reset",
        Flash::Error,
        "That password reset link is invalid or has expired. Request a new one below.",
    )
}

async fn reset_form<U: ConfirmableUser + Actions>(
    State(state): State<AppState>,
    session: Session,
    Extension(config): Extension<AuthConfig>,
    Path(token): Path<String>,
) -> Result<Response> {
    if live_reset_id::<U>(&state, &config, &token).await?.is_none() {
        return Ok(invalid_reset_link(&session));
    }
    let form = reset_form_markup(&session, &token, &ValidationErrors::new());
    Ok(no_referrer(page(
        &session,
        StatusCode::OK,
        "reset",
        "Choose a new password",
        form,
    )))
}

async fn reset<U: ConfirmableUser + Actions>(
    State(state): State<AppState>,
    session: Session,
    Extension(config): Extension<AuthConfig>,
    Path(token): Path<String>,
    Params(params): Params,
) -> Result<Response> {
    // The token gate. The action runs as `System`, so the id comes from the signed token and
    // nowhere else.
    let Some(id) = live_reset_id::<U>(&state, &config, &token).await? else {
        return Ok(invalid_reset_link(&session));
    };
    let password = params.get("password").cloned().unwrap_or_default();
    match run_reset_password::<U>(state.repo(), id, &token, &password).await {
        Ok(Some(version)) => {
            // Open sockets of this account re-verify now. This device is re-issued below at
            // the new version and stays connected; every other device drops.
            onrush_web::authz::notify_credential_revoked(&state, id);
            session.log_in_revocable(id, version);
            Ok(redirect_with_flash(
                &session,
                &config.after_login,
                Flash::Success,
                "Password updated — you're logged in.",
            ))
        }
        Ok(None) => Ok(invalid_reset_link(&session)),
        Err(Error::Validation(errors)) => {
            let form = reset_form_markup(&session, &token, &errors);
            Ok(no_referrer(page(
                &session,
                StatusCode::UNPROCESSABLE_ENTITY,
                "reset",
                "Choose a new password",
                form,
            )))
        }
        Err(other) => Err(other),
    }
}

// --- Email confirmation --------------------------------------------------------

/// Resolve a confirmation token to a still-unconfirmed account. `Err` holds the reply for
/// anything else: one message for a forged, expired or unknown token, and an info note for an
/// account that is already confirmed.
async fn confirmable<U: ConfirmableUser>(
    state: &AppState,
    config: &AuthConfig,
    session: &Session,
    token: &str,
) -> Result<std::result::Result<U::Id, Response>> {
    let invalid = || {
        redirect_with_flash(
            session,
            "/login",
            Flash::Error,
            "That confirmation link is invalid or has expired.",
        )
    };
    let Some(id) =
        tokens::verify_any_as::<U::Id>(&state.secrets(), &config.confirm_purpose_for::<U>(), token)
    else {
        return Ok(Err(invalid()));
    };
    let Some(user) = state.repo().fetch::<U>(id).await? else {
        return Ok(Err(invalid()));
    };
    if user.is_confirmed() {
        return Ok(Err(redirect_with_flash(
            session,
            "/login",
            Flash::Info,
            "Your email is already confirmed.",
        )));
    }
    Ok(Ok(id))
}

/// The page that the confirmation mail links to. It writes nothing and keeps the token. Mail
/// scanners and link previewers fetch links with `GET`, so only the button (a CSRF-protected
/// `POST /confirm`) confirms the address.
async fn confirm_page<U: ConfirmableUser + Actions>(
    State(state): State<AppState>,
    session: Session,
    Extension(config): Extension<AuthConfig>,
    Path(token): Path<String>,
) -> Result<Response> {
    if let Err(reply) = confirmable::<U>(&state, &config, &session, &token).await? {
        return Ok(reply);
    }
    let form = Form::new("/confirm")
        .csrf(session.csrf_token())
        .field(Field::hidden("token").value(token.as_str()))
        .submit("Confirm my email");
    // The token is a credential in the URL: send no `Referer` from this page.
    Ok(no_referrer(page(
        &session,
        StatusCode::OK,
        "confirm",
        "Confirm your email",
        form,
    )))
}

/// Set `confirmed_at` from the `token` field of the form. The token travels in the body, never in
/// the URL. Confirming is a one-way latch, so a second submit reports that the address is
/// already confirmed.
async fn confirm<U: ConfirmableUser + Actions>(
    State(state): State<AppState>,
    session: Session,
    Extension(config): Extension<AuthConfig>,
    Params(params): Params,
) -> Result<Response> {
    let token = params.get("token").cloned().unwrap_or_default();
    let id = match confirmable::<U>(&state, &config, &session, &token).await? {
        Ok(id) => id,
        Err(reply) => return Ok(reply),
    };
    // The signature check above is the whole token check: the action never reads the token.
    run_confirm_email::<U>(state.repo(), id, &token).await?;
    Ok(redirect_with_flash(
        &session,
        "/login",
        Flash::Success,
        "Email confirmed — thanks!",
    ))
}

// --- Signed-in account pages -----------------------------------------------------

async fn change_form<U: ConfirmableUser + Actions>(
    CurrentUser(_user): CurrentUser<U>,
    session: Session,
) -> Result<Response> {
    let form = change_form_markup(&session, &ValidationErrors::new());
    Ok(page(
        &session,
        StatusCode::OK,
        "change_password",
        "Change your password",
        form,
    ))
}

async fn change<U: ConfirmableUser + Actions>(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser<U>,
    session: Session,
    Extension(config): Extension<AuthConfig>,
    Params(params): Params,
) -> Result<Response> {
    let id = user
        .rush_key()
        .ok_or_else(|| Error::internal("the signed-in user row has no key"))?;
    // The limit comes before the Argon2 work and is keyed by the user id, not by the peer: a
    // stolen session on many addresses still has one budget.
    let key = format!("change_password:{id}");
    if !config.password.try_attempt(&key) {
        let mut errors = ValidationErrors::new();
        errors.add("current_password", "has too many attempts, try again later");
        let form = change_form_markup(&session, &errors);
        return Ok(page(
            &session,
            StatusCode::TOO_MANY_REQUESTS,
            "change_password",
            "Change your password",
            form,
        ));
    }
    let current = params.get("current_password").cloned().unwrap_or_default();
    let next = params.get("password").cloned().unwrap_or_default();
    match run_change_password::<U>(state.repo(), &Actor::user(id), id, &current, &next).await {
        Ok(version) => {
            config.password.clear(&key);
            onrush_web::authz::notify_credential_revoked(&state, id);
            // This device stays signed in at the new version; every other session is out.
            session.log_in_revocable(id, version);
            Ok(redirect_with_flash(
                &session,
                &config.after_login,
                Flash::Success,
                "Password updated. Every other device is signed out.",
            ))
        }
        Err(Error::Validation(errors)) => {
            let form = change_form_markup(&session, &errors);
            Ok(page(
                &session,
                StatusCode::UNPROCESSABLE_ENTITY,
                "change_password",
                "Change your password",
                form,
            ))
        }
        // A parallel change won the row. Nothing was written: ask the user to try again.
        Err(Error::Conflict(_)) => Ok(redirect_with_flash(
            &session,
            "/password/change",
            Flash::Error,
            "Your password changed in another window. Try again.",
        )),
        Err(other) => Err(other),
    }
}

async fn revoke<U: ConfirmableUser + Actions>(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser<U>,
    session: Session,
    Extension(config): Extension<AuthConfig>,
) -> Result<Response> {
    let id = user
        .rush_key()
        .ok_or_else(|| Error::internal("the signed-in user row has no key"))?;
    // Adds one to the version (through the action when the model declares it) and tells open
    // sockets. This device is re-issued at the new version.
    let version = crate::revoke_sessions_and_notify::<U>(&state, id).await?;
    session.log_in_revocable(id, version);
    Ok(redirect_with_flash(
        &session,
        &config.after_login,
        Flash::Success,
        "Signed out on every other device.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_loopback_origin_may_print_a_link() {
        for local in [
            "http://localhost:4321",
            "http://LOCALHOST",
            "http://127.0.0.1:4000",
            "https://[::1]:8443/",
        ] {
            assert!(is_loopback_origin(local), "{local}");
        }
        for remote in [
            "https://example.com",
            "https://localhost.example.com",
            "http://10.0.0.5:4321",
            "",
        ] {
            assert!(!is_loopback_origin(remote), "{remote}");
        }
    }

    #[test]
    fn purposes_use_the_snake_case_model_name() {
        // The text must equal the 0.24 scaffold's, so links in an inbox survive the move.
        assert_eq!(snake("User"), "user");
        assert_eq!(snake("AdminUser"), "admin_user");
    }
}
