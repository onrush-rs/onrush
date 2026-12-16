//! The two-factor routes of the library auth router (ADR 0003, slice 5):
//! `onrush::auth::mfa_routes::<User, RecoveryCode>()`, and with the `passkeys` feature
//! `onrush::auth::passkey_routes::<User, RecoveryCode, Passkey>()`.
//!
//! These flows are **not actions**. A row write that a credential check causes is a ceremony: it
//! writes the session (elevation) and must answer the same for every wrong input. So the routes
//! call the checked functions of [`mfa`](crate::mfa) and [`passkey`](crate::passkey) directly, as
//! the scaffolded controller of 0.24 did. The app declares the models and the trait impls that
//! `rush gen auth` writes, and keeps no handler code.
//!
//! | Method and path                       | What it does                                         |
//! |---------------------------------------|------------------------------------------------------|
//! | `GET`, `POST /mfa/enroll`             | check the password (rate-limited), show the pending secret |
//! | `POST /mfa/enroll/confirm`            | confirm with a first code (rate-limited), show the recovery codes once |
//! | `GET`, `POST /mfa/challenge`          | check a code or a recovery code (rate-limited), elevate the session |
//! | `GET`, `POST /mfa/disable`            | check the password (rate-limited), turn TOTP off, sign out the other devices |
//! | `GET /mfa/passkeys`                   | **`passkeys`**: list the passkeys of the account     |
//! | `GET /mfa/passkeys/register`          | **`passkeys`**: password and nickname form           |
//! | `POST /mfa/passkeys/register/begin`   | **`passkeys`**: check the password, start the ceremony (JSON) |
//! | `POST /mfa/passkeys/register/finish`  | **`passkeys`**: check the browser's answer, store the credential (JSON) |
//! | `POST /mfa/passkeys/{id}/rename`      | **`passkeys`**: relabel a passkey                    |
//! | `POST /mfa/passkeys/{id}/remove`      | **`passkeys`**: remove a passkey, never the last factor |
//! | `POST /mfa/challenge/passkey/begin`   | **`passkeys`**: start a challenge ceremony (JSON)    |
//! | `POST /mfa/challenge/passkey/finish`  | **`passkeys`**: check the assertion, elevate the session (JSON) |
//!
//! Mount the routes **inside the browser pipeline**, next to [`routes`](crate::routes):
//!
//! ```ignore
//! let config = AuthConfig::new().mfa_issuer("My App");
//! let browser = routes()
//!     .merge(onrush::auth::routes_with::<User>(config.clone()))
//!     .merge(onrush::auth::mfa_routes_with::<User, UserRecoveryCode>(config));
//! ```
//!
//! Two-factor authentication is **opt in for each user**: nothing requires it, and no setting
//! forces an account to enrol. Guard a sensitive
//! route with [`RequireMfa`](crate::mfa::RequireMfa), which redirects to `/mfa/challenge`.
//!
//! # The gate
//!
//! An account that has a confirmed factor must hold an **elevated** session before any route
//! below can enrol, confirm, add or remove a factor. The password alone must not be enough to
//! replace a working second factor. An account with no confirmed factor is exempt (a first
//! enrolment needs no elevation, or the flow would deadlock).
//!
//! The snapshot of the user that a request loads decides only the early reply. The two writes
//! that can add a first factor decide again on the stored row. [`mfa::confirm_enrollment`]
//! and [`passkey::finish_registration`](crate::passkey::finish_registration) each
//! lock the user row in the write transaction, count the factors there, and refuse (the challenge
//! redirect, with no write) when a factor exists and the session is not elevated. So a parallel
//! request that confirms a factor between the snapshot and the write cannot let a password-only
//! session add a second one. Only a true first factor elevates the session. The lock order is
//! always the user row, then the passkey rows.
//!
//! "Has a confirmed factor" asks every factor at once: the TOTP secret and, with
//! `passkey_routes`, the passkeys. A passkey-only account is therefore never mistaken for an
//! account with no factor. Read ["The cross-factor gate"](crate::passkey) before you change this.
//!
//! # Turning TOTP off
//!
//! `POST /mfa/disable` needs an elevated session **and** the current password. It clears the
//! secret and deletes the recovery codes ([`mfa::disable_totp`]). It adds one to `auth_version`,
//! so every other device is signed out, and it re-issues this session at the new version. The
//! elevation ends with it. The route may leave the account with no factor. The passkeys of the
//! account stay. With [`AuthConfig::keep_last_factor`], the route refuses (`403`) when no passkey
//! is left to keep, and it changes nothing. The check and the write run in one transaction that
//! locks the user row first. A passkey removal locks the same row, so the two run one after the
//! other. A parallel removal of the last passkey cannot leave the account with no factor.
//!
//! # The session after a second factor
//!
//! A successful challenge, and the confirmation of a first enrolment, **cycle the session**
//! before they elevate it (the same `log_in_revocable` that a login uses). The first passkey of
//! an account with no factor does the same when it registers. The session id, the
//! CSRF token and any value that was planted before the second factor do not carry over.
//!
//! # Rate limits
//!
//! The enrolment password check, the confirmation code, the challenge code, the password check
//! of `/mfa/disable` and both passkey `begin` calls each have a budget for each user id ([`AuthConfig::mfa_limiter`]). A right
//! challenge code, recovery code or passkey assertion clears the challenge budget, so only
//! failures stay counted. The peer limit ([`AuthConfig::peer_limit`]) comes first. A blank or malformed code costs no
//! verification work: only a six-digit code and a recovery-code-shaped value reach a verifier.
//!
//! # Secrets
//!
//! The TOTP secret is shown once (page of the pending enrolment). The recovery codes are shown
//! once, from the return value of the confirmation. Nothing here logs a code, a secret or a
//! password. A failure of the confirmation is logged with the user id and the error only.
//!
//! # Templates
//!
//! The pages are `onrush:auth/{mfa_enroll,mfa_enroll_confirm,mfa_confirm,mfa_recovery_codes,
//! mfa_challenge,mfa_disable,passkeys,passkey_register}.html`. An app template named
//! `auth/{name}.html` wins. `rush eject auth` copies them. Every page gets `title`. Then:
//!
//! * `mfa_enroll`, `mfa_confirm`, `mfa_challenge`, `mfa_disable`: `form`;
//! * `mfa_enroll_confirm`: `secret`, `uri` and `form`;
//! * `mfa_recovery_codes`: `codes` (a list of text) and `continue_url`;
//! * `passkeys`: `passkeys` (each has `nickname`, `created_at`, `last_used_at`, `rename_form`
//!   and `remove_form`), `register_url` and `continue_url`;
//! * `passkey_register`: `form` and `script` (the ceremony script, safe HTML, with the CSP nonce
//!   of the request when the app manages a `CspPolicy`).

use axum::Router;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::response::Response;
use axum::routing::{get, post};
use onrush_core::{Error, Result};
use onrush_orm::Resource;
use onrush_view::SafeHtml;
use onrush_view::form::{Field, Form};
use onrush_view::minijinja::context;
use onrush_web::ratelimit::rate_limit_layer;
use onrush_web::response::{page_template, redirect_with_flash};
use onrush_web::{AppState, Flash, Params, Session};

use crate::mfa::{self, RecoveryCodeRecord, TotpUser};
use crate::router::{AuthConfig, MFA_LOCKOUT_MESSAGE, banner, page};
use crate::{CurrentUser, SessionAuth};

/// A page that shows a secret (the TOTP secret, the recovery codes) must not sit in a cache or
/// in the history of a shared browser.
fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

/// What "this account has a confirmed factor" means for one mount: TOTP alone, or TOTP and the
/// passkeys. One predicate for every enrol, confirm, add and remove route, so the two factor
/// kinds can never disagree.
#[async_trait::async_trait]
trait FactorGate<U: TotpUser>: Send + Sync + 'static {
    async fn has_factor(state: &AppState, user: &U) -> Result<bool>;

    /// Whether this mount offers a factor other than TOTP (the passkey routes). The refusal of
    /// `AuthConfig::keep_last_factor` tells the user to add one only when it can.
    const OFFERS_PASSKEYS: bool;

    /// Whether the account holds a confirmed factor that is **not** TOTP: a passkey. `/mfa/disable`
    /// asks it to know what is left after TOTP goes.
    async fn has_other_factor(state: &AppState, user: &U) -> Result<bool>;

    /// Turn TOTP off. With `keep_last`, the call refuses (`LastFactor`) when no other factor is
    /// left. It locks the user row first and reads the other factor under that lock, so it cannot
    /// race a passkey removal.
    async fn disable_totp<R: RecoveryCodeRecord + Resource<Id = U::Id>>(
        state: &AppState,
        user: &U,
        keep_last: bool,
    ) -> Result<mfa::DisableOutcome>;

    /// Confirm the pending TOTP secret. The write step locks the user row and decides the
    /// factor gate again on the stored row, so a stale snapshot cannot skip the elevation.
    async fn confirm_totp<R: RecoveryCodeRecord + Resource<Id = U::Id>>(
        state: &AppState,
        id: U::Id,
        code: &str,
        elevated: bool,
    ) -> Result<mfa::ConfirmOutcome>;
}

/// TOTP only: no passkey table exists.
struct TotpOnly;

#[async_trait::async_trait]
impl<U: TotpUser> FactorGate<U> for TotpOnly {
    const OFFERS_PASSKEYS: bool = false;

    async fn has_factor(_state: &AppState, user: &U) -> Result<bool> {
        Ok(user.totp_verified_at().is_some())
    }

    async fn has_other_factor(_state: &AppState, _user: &U) -> Result<bool> {
        Ok(false)
    }

    async fn disable_totp<R: RecoveryCodeRecord + Resource<Id = U::Id>>(
        state: &AppState,
        user: &U,
        keep_last: bool,
    ) -> Result<mfa::DisableOutcome> {
        if keep_last {
            return Ok(mfa::DisableOutcome::LastFactor);
        }
        Ok(match mfa::disable_totp::<U, R>(state.repo(), user).await? {
            Some(version) => mfa::DisableOutcome::Disabled(version),
            None => mfa::DisableOutcome::Changed,
        })
    }

    async fn confirm_totp<R: RecoveryCodeRecord + Resource<Id = U::Id>>(
        state: &AppState,
        id: U::Id,
        code: &str,
        elevated: bool,
    ) -> Result<mfa::ConfirmOutcome> {
        mfa::confirm_enrollment::<U, R, _>(
            state.repo(),
            &state.secrets(),
            id,
            code,
            elevated,
            async |_tx| Ok(false),
        )
        .await
    }
}

/// TOTP and the passkeys of the account.
#[cfg(feature = "passkeys")]
struct WithPasskeys<P>(std::marker::PhantomData<fn() -> P>);

#[cfg(feature = "passkeys")]
#[async_trait::async_trait]
impl<U, P> FactorGate<U> for WithPasskeys<P>
where
    U: TotpUser,
    P: crate::passkey::PasskeyRecord + Resource<Id = U::Id>,
{
    const OFFERS_PASSKEYS: bool = true;

    async fn has_factor(state: &AppState, user: &U) -> Result<bool> {
        let id = user_id(user)?;
        crate::passkey::has_confirmed_factor::<P>(
            state.repo(),
            id,
            user.totp_verified_at().is_some(),
            None,
        )
        .await
    }

    async fn has_other_factor(state: &AppState, user: &U) -> Result<bool> {
        crate::passkey::has_confirmed_factor::<P>(state.repo(), user_id(user)?, false, None).await
    }

    async fn disable_totp<R: RecoveryCodeRecord + Resource<Id = U::Id>>(
        state: &AppState,
        user: &U,
        keep_last: bool,
    ) -> Result<mfa::DisableOutcome> {
        if !keep_last {
            return Ok(match mfa::disable_totp::<U, R>(state.repo(), user).await? {
                Some(version) => mfa::DisableOutcome::Disabled(version),
                None => mfa::DisableOutcome::Changed,
            });
        }
        let id = user_id(user)?;
        mfa::disable_totp_keeping_factor::<U, R, _>(state.repo(), user, async |tx| {
            crate::passkey::has_passkey_in_tx::<P>(tx, id).await
        })
        .await
    }

    async fn confirm_totp<R: RecoveryCodeRecord + Resource<Id = U::Id>>(
        state: &AppState,
        id: U::Id,
        code: &str,
        elevated: bool,
    ) -> Result<mfa::ConfirmOutcome> {
        mfa::confirm_enrollment::<U, R, _>(
            state.repo(),
            &state.secrets(),
            id,
            code,
            elevated,
            async |tx| crate::passkey::has_passkey_in_tx::<P>(tx, id).await,
        )
        .await
    }
}

fn user_id<U: Resource>(user: &U) -> Result<U::Id> {
    user.rush_key()
        .ok_or_else(|| Error::internal("the signed-in user row has no key"))
}

/// The label that an authenticator app shows: [`MfaUser::account_label`], else the key.
fn account_label<U: TotpUser>(user: &U) -> String {
    user.account_label()
        .filter(|label| !label.is_empty())
        .or_else(|| user.rush_key().map(|id| id.to_string()))
        .unwrap_or_default()
}

/// The key of one limited action of one account. A namespace per action keeps a fumbled password
/// on `/mfa/enroll` apart from a mistyped code on `/mfa/challenge`.
fn limit_key<U: Resource>(action: &str, id: U::Id) -> String {
    format!("{action}:{id}")
}

/// Cycle the session, then mark it as elevated. A second factor is a change of privilege, so no
/// session value that was planted before it carries over (the same rule as a login).
fn elevate<U: TotpUser>(session: &Session, user: &U) -> Result<()> {
    let id = user_id(user)?;
    session.log_in_revocable(id, user.auth_version());
    mfa::elevate_session(session, user);
    Ok(())
}

/// The reply for an account that holds a factor and a session that is not elevated: the
/// challenge page. `None` when the session may touch the factors.
async fn require_elevated<U: TotpUser, G: FactorGate<U>>(
    state: &AppState,
    session: &Session,
    user: &U,
) -> Result<Option<Response>> {
    if G::has_factor(state, user).await? && !session.mfa_elevated(user.auth_version()) {
        Ok(Some(mfa::mfa_challenge_redirect::<U>(session)))
    } else {
        Ok(None)
    }
}

// --- Mounting ------------------------------------------------------------------

/// The TOTP routes with the default [`AuthConfig`]. See the module docs.
pub fn mfa_routes<U, R>() -> Router<AppState>
where
    U: TotpUser,
    R: RecoveryCodeRecord + Resource<Id = U::Id>,
{
    mfa_routes_with::<U, R>(AuthConfig::default())
}

/// The TOTP routes with your own [`AuthConfig`] (the issuer, the limiter, the peer limit and the
#[cfg_attr(
    feature = "passkeys",
    doc = " redirect after a challenge). For an app with passkeys use [`passkey_routes_with`], which"
)]
#[cfg_attr(
    not(feature = "passkeys"),
    doc = " redirect after a challenge). For an app with passkeys use `passkey_routes_with`, which"
)]
/// mounts these routes too. Mounting both would panic at boot with an overlapping route.
pub fn mfa_routes_with<U, R>(config: AuthConfig) -> Router<AppState>
where
    U: TotpUser,
    R: RecoveryCodeRecord + Resource<Id = U::Id>,
{
    register_totp_routes();
    totp_router::<U, R, TotpOnly>(config)
}

fn register_totp_routes() {
    use onrush_web::routes::register as reg;
    reg(
        "GET,POST",
        "/mfa/enroll",
        "auth",
        "two-factor enrollment (rate-limited)",
    );
    reg(
        "POST",
        "/mfa/enroll/confirm",
        "auth",
        "confirm two-factor enrollment (rate-limited)",
    );
    reg(
        "GET,POST",
        "/mfa/challenge",
        "auth",
        "two-factor challenge (rate-limited)",
    );
    reg(
        "GET,POST",
        "/mfa/disable",
        "auth",
        "turn two-factor authentication off (elevated, password, rate-limited)",
    );
}

fn totp_router<U, R, G>(config: AuthConfig) -> Router<AppState>
where
    U: TotpUser,
    R: RecoveryCodeRecord + Resource<Id = U::Id>,
    G: FactorGate<U>,
{
    let peer = config.peer.clone();
    Router::new()
        .route("/mfa/enroll", get(enroll_form::<U, G>).post(enroll::<U, G>))
        .route("/mfa/enroll/confirm", post(enroll_confirm::<U, R, G>))
        .route(
            "/mfa/challenge",
            get(challenge_form::<U, G>).post(challenge::<U, R>),
        )
        .route(
            "/mfa/disable",
            get(disable_form::<U, G>).post(disable::<U, R, G>),
        )
        .layer(Extension(config))
        .layer(from_fn_with_state(peer, rate_limit_layer))
}

// --- Forms ---------------------------------------------------------------------

fn enroll_form_markup(session: &Session, already_enrolled: bool, error: Option<&str>) -> SafeHtml {
    let mut form = Form::new("/mfa/enroll").csrf(session.csrf_token());
    if let Some(message) = error {
        form = form.html(banner(message));
    }
    // A user who reconfigures working two-factor gets a sharper note. Starting does not replace
    // anything: the old factor and its recovery codes stay live until a code of the new one
    // confirms it.
    let intro = if already_enrolled {
        "<p><strong>Two-factor authentication is already set up on this account.</strong> \
         Your current authenticator and recovery codes keep working until you finish setting up \
         the new one. Nothing is replaced until you confirm a code from the new authenticator. \
         Enter your password to continue.</p>"
    } else {
        "<p>Enter your password to set up two-factor authentication.</p>"
    };
    form.html(SafeHtml::from_trusted(intro))
        .field(Field::password("password").label("Current password"))
        .submit("Continue")
}

fn confirm_form_markup(session: &Session, error: Option<&str>) -> SafeHtml {
    let mut form = Form::new("/mfa/enroll/confirm").csrf(session.csrf_token());
    if let Some(message) = error {
        form = form.html(banner(message));
    }
    form.field(Field::text("code").label("6-digit code"))
        .submit("Confirm")
}

fn challenge_form_markup(
    session: &Session,
    error: Option<&str>,
    extra: Option<SafeHtml>,
) -> SafeHtml {
    let mut form = Form::new("/mfa/challenge").csrf(session.csrf_token());
    if let Some(message) = error {
        form = form.html(banner(message));
    }
    form = form.field(
        Field::text("code")
            .label("Authentication code")
            .placeholder("6-digit code, or a recovery code"),
    );
    if let Some(extra) = extra {
        form = form.html(extra);
    }
    form.submit("Verify")
}

/// The passkey option on the challenge page. Empty without the `passkeys` feature.
#[cfg(feature = "passkeys")]
fn challenge_extra(session: &Session, passkeys: bool) -> Option<SafeHtml> {
    if !passkeys {
        return None;
    }
    let csrf = onrush_view::escape_html(&session.csrf_token());
    // Plain concatenation: the scripts are full of `{` and `}` that no format string may parse.
    let mut html = String::new();
    html.push_str("<p><button type=\"button\" id=\"passkey-challenge-btn\" data-csrf=\"");
    html.push_str(&csrf);
    html.push_str(
        "\">Use a passkey instead</button></p>\n\
         <p id=\"passkey-challenge-status\" role=\"status\"></p>\n",
    );
    html.push_str(&script_open(session));
    html.push_str(PASSKEY_HELPERS);
    html.push('\n');
    html.push_str(PASSKEY_CHALLENGE_SCRIPT);
    html.push_str("\n</script>");
    Some(SafeHtml::from_trusted(html))
}

#[cfg(not(feature = "passkeys"))]
fn challenge_extra(_session: &Session, _passkeys: bool) -> Option<SafeHtml> {
    None
}

/// The opening tag of an inline ceremony script. With a managed `CspPolicy`, the browser pipeline
/// puts the nonce of the request on the session, and `page_template` sends the header that names
/// it. The tag must carry the same nonce, or a strict `script-src` blocks the script.
#[cfg(feature = "passkeys")]
fn script_open(session: &Session) -> String {
    match session.csp_nonce() {
        Some(nonce) => format!("<script nonce=\"{}\">\n", onrush_view::escape_html(&nonce)),
        None => "<script>\n".to_string(),
    }
}

#[cfg(feature = "passkeys")]
const PASSKEY_HELPERS: &str = include_str!("../assets/passkey_helpers.js");
#[cfg(feature = "passkeys")]
const PASSKEY_CHALLENGE_SCRIPT: &str = include_str!("../assets/passkey_challenge.js");
#[cfg(feature = "passkeys")]
const PASSKEY_REGISTER_SCRIPT: &str = include_str!("../assets/passkey_register.js");

/// Whether the passkey option shows on the challenge page: a router that mounts the passkey
/// routes says so with this marker.
#[derive(Clone, Copy)]
struct PasskeysMounted(bool);

// --- TOTP handlers ---------------------------------------------------------------

async fn enroll_form<U: TotpUser, G: FactorGate<U>>(
    State(state): State<AppState>,
    session: Session,
    CurrentUser(user): CurrentUser<U>,
) -> Result<Response> {
    if let Some(redirect) = require_elevated::<U, G>(&state, &session, &user).await? {
        return Ok(redirect);
    }
    let form = enroll_form_markup(&session, user.totp_verified_at().is_some(), None);
    Ok(page(
        &session,
        StatusCode::OK,
        "mfa_enroll",
        "Set up two-factor authentication",
        form,
    ))
}

async fn enroll<U: TotpUser, G: FactorGate<U>>(
    State(state): State<AppState>,
    session: Session,
    CurrentUser(user): CurrentUser<U>,
    Extension(config): Extension<AuthConfig>,
    Params(params): Params,
) -> Result<Response> {
    if let Some(redirect) = require_elevated::<U, G>(&state, &session, &user).await? {
        return Ok(redirect);
    }
    let already_enrolled = user.totp_verified_at().is_some();
    let id = user_id(&user)?;
    let password = params.get("password").cloned().unwrap_or_default();
    // The limit comes before the Argon2 work of the password check.
    if !config.mfa.try_attempt(&limit_key::<U>("enroll", id)) {
        let form = enroll_form_markup(&session, already_enrolled, Some(MFA_LOCKOUT_MESSAGE));
        return Ok(page(
            &session,
            StatusCode::TOO_MANY_REQUESTS,
            "mfa_enroll",
            "Set up two-factor authentication",
            form,
        ));
    }
    match mfa::begin_enrollment::<U>(
        state.repo(),
        state.secret(),
        id,
        &password,
        &config.mfa_issuer,
        &account_label(&user),
    )
    .await
    {
        Ok(enrollment) => {
            let form = confirm_form_markup(&session, None);
            Ok(no_store(page_template(
                &session,
                &crate::router::template("mfa_enroll_confirm"),
                context! {
                    title => "Scan this code",
                    secret => enrollment.secret_base32,
                    uri => enrollment.provisioning_uri,
                    form => form,
                },
            )))
        }
        // `begin_enrollment` answers a wrong password with `Unauthorized`.
        Err(Error::Unauthorized(_)) => {
            let form = enroll_form_markup(
                &session,
                already_enrolled,
                Some("That wasn't your current password."),
            );
            Ok(page(
                &session,
                StatusCode::OK,
                "mfa_enroll",
                "Set up two-factor authentication",
                form,
            ))
        }
        Err(other) => Err(other),
    }
}

async fn enroll_confirm<
    U: TotpUser,
    R: RecoveryCodeRecord + Resource<Id = U::Id>,
    G: FactorGate<U>,
>(
    State(state): State<AppState>,
    session: Session,
    CurrentUser(user): CurrentUser<U>,
    Extension(config): Extension<AuthConfig>,
    Params(params): Params,
) -> Result<Response> {
    if let Some(redirect) = require_elevated::<U, G>(&state, &session, &user).await? {
        return Ok(redirect);
    }
    let id = user_id(&user)?;
    let code = params.get("code").cloned().unwrap_or_default();
    // `confirm_enrollment` is a 10^6-guess oracle, so it has its own budget.
    if !config.mfa.try_attempt(&limit_key::<U>("confirm", id)) {
        let form = confirm_form_markup(&session, Some(MFA_LOCKOUT_MESSAGE));
        return Ok(page(
            &session,
            StatusCode::TOO_MANY_REQUESTS,
            "mfa_confirm",
            "Confirm two-factor authentication",
            form,
        ));
    }
    let elevated = session.mfa_elevated(user.auth_version());
    match G::confirm_totp::<R>(&state, id, &code, elevated).await {
        Ok(mfa::ConfirmOutcome::NeedsElevation) => {
            // A factor appeared after the snapshot of this request, and the session is not
            // elevated. The same reply as `require_elevated`.
            Ok(mfa::mfa_challenge_redirect::<U>(&session))
        }
        Ok(mfa::ConfirmOutcome::Confirmed { codes, .. }) => {
            // The user just typed the code that the authenticator shows. Elevate now, or the
            // first guarded page would ask for a code again. The step is claimed, so it cannot
            // be replayed on the challenge. The write step refused every session that was
            // neither elevated nor the first factor, so this elevates only a true first factor
            // or a session that already was elevated.
            elevate(&session, &user)?;
            Ok(no_store(page_template(
                &session,
                &crate::router::template("mfa_recovery_codes"),
                context! {
                    title => "Save your recovery codes",
                    codes => codes,
                    continue_url => &config.after_login,
                },
            )))
        }
        Ok(mfa::ConfirmOutcome::Invalid) => {
            let form = confirm_form_markup(
                &session,
                Some("That code didn't match — check your authenticator and try again."),
            );
            Ok(page(
                &session,
                StatusCode::OK,
                "mfa_confirm",
                "Confirm two-factor authentication",
                form,
            ))
        }
        Err(other) => {
            // An error here can still mean that the step was claimed (the factor is active)
            // and the recovery codes were lost after it. Log the error, never the code.
            tracing::error!(
                user_id = %id,
                error = %other,
                "two-factor confirmation failed"
            );
            Ok(redirect_with_flash(
                &session,
                &config.after_login,
                Flash::Error,
                "Something went wrong finishing setup. Two-factor authentication may already be \
                 active on your account without visible recovery codes. Start again from the \
                 two-factor setup page, or contact support.",
            ))
        }
    }
}

async fn challenge_form<U: TotpUser, G: FactorGate<U>>(
    State(state): State<AppState>,
    session: Session,
    CurrentUser(user): CurrentUser<U>,
    mounted: Option<Extension<PasskeysMounted>>,
) -> Result<Response> {
    if !G::has_factor(&state, &user).await? {
        // Nothing to challenge: no code, recovery code or passkey could succeed.
        return Ok(redirect_with_flash(
            &session,
            "/mfa/enroll",
            Flash::Info,
            "Two-factor authentication isn't set up on your account yet.",
        ));
    }
    let passkeys = mounted.is_some_and(|Extension(m)| m.0);
    let form = challenge_form_markup(&session, None, challenge_extra(&session, passkeys));
    Ok(page(
        &session,
        StatusCode::OK,
        "mfa_challenge",
        "Two-factor authentication",
        form,
    ))
}

async fn challenge<U: TotpUser, R: RecoveryCodeRecord + Resource<Id = U::Id>>(
    State(state): State<AppState>,
    session: Session,
    CurrentUser(user): CurrentUser<U>,
    Extension(config): Extension<AuthConfig>,
    mounted: Option<Extension<PasskeysMounted>>,
    Params(params): Params,
) -> Result<Response> {
    let id = user_id(&user)?;
    let passkeys = mounted.is_some_and(|Extension(m)| m.0);
    let submitted = params.get("code").cloned().unwrap_or_default();
    if !config.mfa.try_attempt(&limit_key::<U>("challenge", id)) {
        let form = challenge_form_markup(
            &session,
            Some(MFA_LOCKOUT_MESSAGE),
            challenge_extra(&session, passkeys),
        );
        return Ok(page(
            &session,
            StatusCode::TOO_MANY_REQUESTS,
            "mfa_challenge",
            "Two-factor authentication",
            form,
        ));
    }
    // Classify before any verification work. Normalize like both verifiers do (drop whitespace
    // and hyphens, uppercase). Exactly six ASCII digits is a TOTP code. Exactly
    // `RECOVERY_CODE_LEN` characters of the recovery alphabet is a recovery code. Anything else
    // (an empty submit, say) costs no verification and gets the same reply as a wrong code. The
    // branch depends only on the shape of the caller's own input, so its timing shows nothing
    // about the server.
    let normalized: String = submitted
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let is_totp = normalized.len() == 6 && normalized.bytes().all(|b| b.is_ascii_digit());
    let is_recovery = normalized.len() == mfa::RECOVERY_CODE_LEN
        && normalized
            .bytes()
            .all(|b| mfa::RECOVERY_CODE_ALPHABET.contains(&b));
    let ok = if is_totp {
        mfa::verify_and_consume_totp_code::<U>(state.repo(), &state.secrets(), id, &normalized)
            .await?
    } else if is_recovery && user.totp_verified_at().is_some() {
        // A recovery code belongs to the TOTP factor. Without a confirmed TOTP secret no code
        // may count, even one that a race with `/mfa/disable` left behind.
        mfa::consume_recovery_code::<R>(state.repo(), id, &normalized).await?
    } else {
        false
    };
    if ok {
        // A right code ends the run of failures, as a login does. Only failures count toward the
        // lockout, so a user who passes the step often is never locked out by it.
        config.mfa.clear(&limit_key::<U>("challenge", id));
        elevate(&session, &user)?;
        Ok(redirect_with_flash(
            &session,
            &config.after_login,
            Flash::Success,
            "Verified.",
        ))
    } else {
        let form = challenge_form_markup(
            &session,
            Some("Invalid code."),
            challenge_extra(&session, passkeys),
        );
        Ok(page(
            &session,
            StatusCode::OK,
            "mfa_challenge",
            "Two-factor authentication",
            form,
        ))
    }
}

// --- Turning TOTP off ------------------------------------------------------------

const DISABLE_TITLE: &str = "Turn off two-factor authentication";

fn disable_form_markup(session: &Session, error: Option<&str>) -> SafeHtml {
    let mut form = Form::new("/mfa/disable").csrf(session.csrf_token());
    if let Some(message) = error {
        form = form.html(banner(message));
    }
    form.html(SafeHtml::from_trusted(
        "<p>This removes the authenticator app and every recovery code from your account. \
         Every other device is signed out. Your passkeys stay. Enter your password to \
         continue.</p>",
    ))
    .field(Field::password("password").label("Current password"))
    .submit("Turn off")
}

/// The reply for an account without a confirmed TOTP factor: there is nothing to turn off.
fn nothing_to_disable(session: &Session) -> Response {
    redirect_with_flash(
        session,
        "/mfa/enroll",
        Flash::Info,
        "Two-factor authentication with an authenticator app isn't set up on your account.",
    )
}

/// The reply of `AuthConfig::keep_last_factor`: TOTP is the last factor, so it stays. The page
/// shows no password field, because no password can change the answer.
fn refuse_last_factor(session: &Session, offers_passkeys: bool) -> Response {
    let message = if offers_passkeys {
        "Your authenticator app is your only two-factor method. Add a passkey before you turn \
         it off."
    } else {
        "Your authenticator app is your only two-factor method, so it must stay on."
    };
    page(
        session,
        StatusCode::FORBIDDEN,
        "mfa_disable",
        DISABLE_TITLE,
        banner(message),
    )
}

async fn disable_form<U: TotpUser, G: FactorGate<U>>(
    State(state): State<AppState>,
    session: Session,
    CurrentUser(user): CurrentUser<U>,
    Extension(config): Extension<AuthConfig>,
) -> Result<Response> {
    if user.totp_verified_at().is_none() {
        return Ok(nothing_to_disable(&session));
    }
    if let Some(redirect) = require_elevated::<U, G>(&state, &session, &user).await? {
        return Ok(redirect);
    }
    if config.keep_last_factor && !G::has_other_factor(&state, &user).await? {
        return Ok(no_store(refuse_last_factor(&session, G::OFFERS_PASSKEYS)));
    }
    let form = disable_form_markup(&session, None);
    Ok(no_store(page(
        &session,
        StatusCode::OK,
        "mfa_disable",
        DISABLE_TITLE,
        form,
    )))
}

async fn disable<U: TotpUser, R: RecoveryCodeRecord + Resource<Id = U::Id>, G: FactorGate<U>>(
    State(state): State<AppState>,
    session: Session,
    CurrentUser(user): CurrentUser<U>,
    Extension(config): Extension<AuthConfig>,
    Params(params): Params,
) -> Result<Response> {
    if user.totp_verified_at().is_none() {
        return Ok(nothing_to_disable(&session));
    }
    // The password alone is what a second factor distrusts: the session must be elevated too.
    if let Some(redirect) = require_elevated::<U, G>(&state, &session, &user).await? {
        return Ok(redirect);
    }
    // Refuse before any password work: the session is elevated, so the reply shows nothing new.
    if config.keep_last_factor && !G::has_other_factor(&state, &user).await? {
        return Ok(no_store(refuse_last_factor(&session, G::OFFERS_PASSKEYS)));
    }
    let id = user_id(&user)?;
    // The limit comes before the Argon2 work of the password check.
    if !config.mfa.try_attempt(&limit_key::<U>("disable", id)) {
        let form = disable_form_markup(&session, Some(MFA_LOCKOUT_MESSAGE));
        return Ok(no_store(page(
            &session,
            StatusCode::TOO_MANY_REQUESTS,
            "mfa_disable",
            DISABLE_TITLE,
            form,
        )));
    }
    let password = params.get("password").cloned().unwrap_or_default();
    if !crate::verify_password_async(&password, user.password_hash()).await? {
        let form = disable_form_markup(&session, Some("That wasn't your current password."));
        return Ok(no_store(page(
            &session,
            StatusCode::OK,
            "mfa_disable",
            DISABLE_TITLE,
            form,
        )));
    }
    match G::disable_totp::<R>(&state, &user, config.keep_last_factor).await? {
        mfa::DisableOutcome::Disabled(version) => {
            onrush_web::authz::notify_credential_revoked(&state, id);
            // This device stays signed in at the new version, not elevated. Every other session
            // is out.
            session.log_in_revocable(id, version);
            Ok(redirect_with_flash(
                &session,
                &config.after_login,
                Flash::Success,
                "Two-factor authentication is off. Every other device is signed out.",
            ))
        }
        // Another request removed the last other factor after the first check, under the lock.
        mfa::DisableOutcome::LastFactor => {
            Ok(no_store(refuse_last_factor(&session, G::OFFERS_PASSKEYS)))
        }
        // The factor changed in another window (a new enrolment, or another disable).
        mfa::DisableOutcome::Changed => Ok(redirect_with_flash(
            &session,
            "/mfa/disable",
            Flash::Error,
            "Your two-factor settings changed in another window. Try again.",
        )),
    }
}

// --- Passkeys ----------------------------------------------------------------------

#[cfg(feature = "passkeys")]
pub use passkey_routes_impl::{passkey_routes, passkey_routes_with};

#[cfg(feature = "passkeys")]
mod passkey_routes_impl {
    use super::*;
    use crate::passkey::{self, PasskeyRecord, WebauthnUser};
    use axum::Json;
    use axum::extract::Path;
    use axum::response::IntoResponse;
    use onrush_orm::Changeset;
    use serde::{Deserialize, Serialize};

    /// The TOTP and passkey routes with the default [`AuthConfig`]. See the module docs.
    pub fn passkey_routes<U, R, P>() -> Router<AppState>
    where
        U: TotpUser + WebauthnUser,
        R: RecoveryCodeRecord + Resource<Id = U::Id>,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        passkey_routes_with::<U, R, P>(AuthConfig::default())
    }

    /// The TOTP **and** passkey routes with your own [`AuthConfig`]. It mounts everything that
    /// [`mfa_routes_with`](super::mfa_routes_with) does, with a gate that counts passkeys, so do
    /// not mount both. It reads the shared [`Webauthn`](crate::passkey::Webauthn) handle from the
    /// app state (`.manage(std::sync::Arc::new(build_webauthn(..)))`): a missing handle is a
    /// loud `500`, never a silent fallback.
    pub fn passkey_routes_with<U, R, P>(config: AuthConfig) -> Router<AppState>
    where
        U: TotpUser + WebauthnUser,
        R: RecoveryCodeRecord + Resource<Id = U::Id>,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        use onrush_web::routes::register as reg;
        register_totp_routes();
        reg(
            "GET",
            "/mfa/passkeys",
            "auth",
            "list and manage the passkeys",
        );
        reg(
            "GET",
            "/mfa/passkeys/register",
            "auth",
            "passkey enrollment: password and nickname form",
        );
        reg(
            "POST",
            "/mfa/passkeys/register/begin",
            "auth",
            "start a passkey registration (rate-limited, JSON)",
        );
        reg(
            "POST",
            "/mfa/passkeys/register/finish",
            "auth",
            "finish a passkey registration (JSON)",
        );
        reg(
            "POST",
            "/mfa/passkeys/{id}/rename",
            "auth",
            "rename a passkey",
        );
        reg(
            "POST",
            "/mfa/passkeys/{id}/remove",
            "auth",
            "remove a passkey (never the last factor)",
        );
        reg(
            "POST",
            "/mfa/challenge/passkey/begin",
            "auth",
            "start a passkey challenge (rate-limited, JSON)",
        );
        reg(
            "POST",
            "/mfa/challenge/passkey/finish",
            "auth",
            "finish a passkey challenge and elevate the session (JSON)",
        );
        let peer = config.peer.clone();
        let passkeys = Router::new()
            .route("/mfa/passkeys", get(manage::<U, P>))
            .route("/mfa/passkeys/register", get(register_form::<U, P>))
            .route("/mfa/passkeys/register/begin", post(register_begin::<U, P>))
            .route(
                "/mfa/passkeys/register/finish",
                post(register_finish::<U, P>),
            )
            .route("/mfa/passkeys/{id}/rename", post(rename::<U, P>))
            .route("/mfa/passkeys/{id}/remove", post(remove::<U, P>))
            .route(
                "/mfa/challenge/passkey/begin",
                post(challenge_begin::<U, P>),
            )
            .route(
                "/mfa/challenge/passkey/finish",
                post(challenge_finish::<U, P>),
            )
            .layer(Extension(config.clone()))
            .layer(from_fn_with_state(peer, rate_limit_layer));
        totp_router::<U, R, WithPasskeys<P>>(config)
            .layer(Extension(PasskeysMounted(true)))
            .merge(passkeys)
    }

    /// The body of `POST /mfa/passkeys/register/begin`.
    #[derive(Deserialize)]
    struct RegisterBegin {
        password: String,
    }

    /// The body of `POST /mfa/passkeys/register/finish`: the nickname from the form and the
    /// browser's `navigator.credentials.create()` answer.
    #[derive(Deserialize)]
    struct RegisterFinish {
        nickname: String,
        credential: passkey::RegisterPublicKeyCredential,
    }

    #[derive(Serialize)]
    struct Done {
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        redirect: Option<String>,
    }

    #[derive(Serialize)]
    struct Fail {
        error: String,
    }

    fn fail(status: StatusCode, message: &str) -> Response {
        (
            status,
            Json(Fail {
                error: message.to_string(),
            }),
        )
            .into_response()
    }

    fn webauthn(state: &AppState) -> Result<&std::sync::Arc<passkey::Webauthn>> {
        state
            .get::<std::sync::Arc<passkey::Webauthn>>()
            .ok_or_else(|| {
                Error::internal(
                    "no onrush::auth::passkey::Webauthn is managed on AppState: \
                     `passkey_routes` needs `.manage(std::sync::Arc::new(\
                     onrush::auth::passkey::build_webauthn(..)))` in build_app",
                )
            })
    }

    /// Clip a nickname to a sane length. A blank one gets a generic label.
    fn nickname(raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            "Passkey".to_string()
        } else {
            trimmed.chars().take(60).collect()
        }
    }

    type Gate<P> = WithPasskeys<P>;

    async fn manage<U, P>(
        State(state): State<AppState>,
        session: Session,
        CurrentUser(user): CurrentUser<U>,
        Extension(config): Extension<AuthConfig>,
    ) -> Result<Response>
    where
        U: TotpUser + WebauthnUser,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        let id = user_id(&user)?;
        let mut rows: Vec<P> = state
            .repo()
            .query::<P>()
            .filter(P::USER_ID_FIELD.eq(id))
            .all()
            .await?;
        rows.sort_by_key(|row| row.created_at());
        let passkeys: Vec<_> = rows
            .iter()
            .map(|row| {
                let key = row.record_id();
                let rename = Form::new(format!("/mfa/passkeys/{key}/rename"))
                    .csrf(session.csrf_token())
                    .field(
                        Field::text("nickname")
                            .label("Nickname")
                            .value(row.nickname().to_string()),
                    )
                    .submit("Rename");
                let remove = Form::new(format!("/mfa/passkeys/{key}/remove"))
                    .csrf(session.csrf_token())
                    .submit("Remove");
                context! {
                    nickname => row.nickname(),
                    created_at => row.created_at(),
                    last_used_at => row.last_used_at(),
                    rename_form => rename,
                    remove_form => remove,
                }
            })
            .collect();
        // The list is a security state: keep it out of shared caches and the history.
        Ok(no_store(page_template(
            &session,
            &crate::router::template("passkeys"),
            context! {
                title => "Passkeys",
                passkeys => passkeys,
                register_url => "/mfa/passkeys/register",
                continue_url => &config.after_login,
            },
        )))
    }

    async fn register_form<U, P>(
        State(state): State<AppState>,
        session: Session,
        CurrentUser(user): CurrentUser<U>,
    ) -> Result<Response>
    where
        U: TotpUser + WebauthnUser,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        if let Some(redirect) = require_elevated::<U, Gate<P>>(&state, &session, &user).await? {
            return Ok(redirect);
        }
        let form = Form::new("/mfa/passkeys/register/begin")
            .csrf(session.csrf_token())
            .field(Field::password("password").label("Current password"))
            .field(
                Field::text("nickname")
                    .label("Nickname for this passkey")
                    .placeholder(r#"e.g. "YubiKey", "iPhone""#),
            )
            .submit("Continue");
        let mut script = script_open(&session);
        script.push_str(PASSKEY_HELPERS);
        script.push('\n');
        script.push_str(PASSKEY_REGISTER_SCRIPT);
        script.push_str("\n</script>");
        Ok(page_template(
            &session,
            &crate::router::template("passkey_register"),
            context! {
                title => "Add a passkey",
                form => form,
                script => SafeHtml::from_trusted(script),
            },
        ))
    }

    async fn register_begin<U, P>(
        State(state): State<AppState>,
        session: Session,
        CurrentUser(user): CurrentUser<U>,
        Extension(config): Extension<AuthConfig>,
        Json(body): Json<RegisterBegin>,
    ) -> Result<Response>
    where
        U: TotpUser + WebauthnUser,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        if let Some(redirect) = require_elevated::<U, Gate<P>>(&state, &session, &user).await? {
            return Ok(redirect);
        }
        let webauthn = webauthn(&state)?;
        let id = user_id(&user)?;
        // The password check spends Argon2 work like `/mfa/enroll`, so it has its own budget.
        if !config
            .mfa
            .try_attempt(&limit_key::<U>("passkey_register", id))
        {
            return Ok(fail(StatusCode::TOO_MANY_REQUESTS, MFA_LOCKOUT_MESSAGE));
        }
        match passkey::begin_registration::<U, P>(
            state.repo(),
            state.secret(),
            webauthn,
            id,
            &body.password,
            &account_label(&user),
        )
        .await
        {
            Ok(options) => Ok(Json(options).into_response()),
            Err(Error::Unauthorized(_)) => Ok(fail(
                StatusCode::UNAUTHORIZED,
                "That wasn't your current password.",
            )),
            Err(other) => Err(other),
        }
    }

    async fn register_finish<U, P>(
        State(state): State<AppState>,
        session: Session,
        CurrentUser(user): CurrentUser<U>,
        Extension(_config): Extension<AuthConfig>,
        Json(body): Json<RegisterFinish>,
    ) -> Result<Response>
    where
        U: TotpUser + WebauthnUser,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        // A stolen password must not finish the registration of an attacker's device over a
        // victim's factor, any more than it may start one.
        if let Some(redirect) = require_elevated::<U, Gate<P>>(&state, &session, &user).await? {
            return Ok(redirect);
        }
        let webauthn = webauthn(&state)?;
        let id = user_id(&user)?;
        // An account with no factor needs no elevation to register. The snapshot above only
        // gates the early reply. The write step locks the user row and decides again, so a
        // factor that a parallel request confirmed after the snapshot still needs elevation.
        // Its first factor is a proof of possession, so it elevates this session, as the first
        // TOTP confirmation does.
        let elevated = session.mfa_elevated(user.auth_version());
        match passkey::finish_registration::<U, P>(
            state.repo(),
            webauthn,
            id,
            &nickname(&body.nickname),
            &body.credential,
            elevated,
        )
        .await?
        {
            passkey::RegisterOutcome::NeedsElevation => {
                Ok(mfa::mfa_challenge_redirect::<U>(&session))
            }
            passkey::RegisterOutcome::Registered { first_factor, .. } => {
                if first_factor {
                    elevate(&session, &user)?;
                }
                Ok(Json(Done {
                    ok: true,
                    redirect: Some("/mfa/passkeys".to_string()),
                })
                .into_response())
            }
            passkey::RegisterOutcome::Invalid => Ok(fail(
                StatusCode::BAD_REQUEST,
                "That passkey could not be registered. Please try again.",
            )),
        }
    }

    /// The passkey of this user, or the reply for a missing or foreign id. A foreign id reads
    /// back like a stale one, never as a distinguishable "forbidden".
    async fn own_passkey<U, P>(
        state: &AppState,
        session: &Session,
        user: &U,
        key: U::Id,
    ) -> Result<std::result::Result<P, Response>>
    where
        U: TotpUser + WebauthnUser,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        let gone = || {
            redirect_with_flash(
                session,
                "/mfa/passkeys",
                Flash::Error,
                "That passkey no longer exists.",
            )
        };
        let Some(record) = state.repo().fetch::<P>(key).await? else {
            return Ok(Err(gone()));
        };
        if record.user_id() != user_id(user)? {
            return Ok(Err(gone()));
        }
        Ok(Ok(record))
    }

    async fn rename<U, P>(
        State(state): State<AppState>,
        session: Session,
        CurrentUser(user): CurrentUser<U>,
        Path(key): Path<U::Id>,
        Params(params): Params,
    ) -> Result<Response>
    where
        U: TotpUser + WebauthnUser,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        // A nickname carries no authentication weight, so a rename needs no elevation.
        if let Err(reply) = own_passkey::<U, P>(&state, &session, &user, key).await? {
            return Ok(reply);
        }
        let name = nickname(&params.get("nickname").cloned().unwrap_or_default());
        state
            .repo()
            .update_with::<P>(key, Changeset::new().put(P::NICKNAME_FIELD, name))
            .await?;
        Ok(redirect_with_flash(
            &session,
            "/mfa/passkeys",
            Flash::Success,
            "Passkey renamed.",
        ))
    }

    async fn remove<U, P>(
        State(state): State<AppState>,
        session: Session,
        CurrentUser(user): CurrentUser<U>,
        Path(key): Path<U::Id>,
    ) -> Result<Response>
    where
        U: TotpUser + WebauthnUser,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        if let Some(redirect) = require_elevated::<U, Gate<P>>(&state, &session, &user).await? {
            return Ok(redirect);
        }
        if let Err(reply) = own_passkey::<U, P>(&state, &session, &user, key).await? {
            return Ok(reply);
        }
        // The last-factor check and the delete run in one transaction that locks the user row.
        // A read followed by a delete is not safe: two removals of two different passkeys, or a
        // removal and `/mfa/disable`, could each see the other factor as the survivor.
        let removed =
            passkey::remove_unless_last_factor::<U, P>(state.repo(), user_id(&user)?, key).await?;
        if !removed {
            return Ok(redirect_with_flash(
                &session,
                "/mfa/passkeys",
                Flash::Error,
                "You can't remove your last remaining two-factor credential — set up another one first.",
            ));
        }
        Ok(redirect_with_flash(
            &session,
            "/mfa/passkeys",
            Flash::Success,
            "Passkey removed.",
        ))
    }

    async fn challenge_begin<U, P>(
        State(state): State<AppState>,
        CurrentUser(user): CurrentUser<U>,
        Extension(config): Extension<AuthConfig>,
    ) -> Result<Response>
    where
        U: TotpUser + WebauthnUser,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        // This route and `challenge_finish` establish the elevation, so they cannot require it.
        // The budget is not against a guessed secret (there is none). It is against churn:
        // `begin_authentication` overwrites the pending ceremony of the whole account, so a
        // hostile second session could otherwise poll this route and cancel the challenge that
        // the real user answers.
        let id = user_id(&user)?;
        if !config
            .mfa
            .try_attempt(&limit_key::<U>("passkey_challenge", id))
        {
            return Ok(fail(StatusCode::TOO_MANY_REQUESTS, MFA_LOCKOUT_MESSAGE));
        }
        let webauthn = webauthn(&state)?;
        match passkey::begin_authentication::<U, P>(state.repo(), webauthn, id).await? {
            Some(options) => Ok(Json(options).into_response()),
            None => Ok(fail(
                StatusCode::NOT_FOUND,
                "No passkey is registered for this account.",
            )),
        }
    }

    async fn challenge_finish<U, P>(
        State(state): State<AppState>,
        session: Session,
        CurrentUser(user): CurrentUser<U>,
        Extension(config): Extension<AuthConfig>,
        Json(credential): Json<passkey::PublicKeyCredential>,
    ) -> Result<Response>
    where
        U: TotpUser + WebauthnUser,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        let webauthn = webauthn(&state)?;
        // The server trusts only this `bool`, never a claim of the client.
        let ok = passkey::finish_authentication::<U, P>(
            state.repo(),
            webauthn,
            user_id(&user)?,
            &credential,
        )
        .await?;
        if ok {
            // A right assertion ends the run of `begin` calls, so only failures stay counted.
            let id = user_id(&user)?;
            config.mfa.clear(&limit_key::<U>("passkey_challenge", id));
            elevate(&session, &user)?;
            Ok(Json(Done {
                ok: true,
                redirect: Some(config.after_login.clone()),
            })
            .into_response())
        } else {
            Ok((
                StatusCode::UNAUTHORIZED,
                Json(Done {
                    ok: false,
                    redirect: None,
                }),
            )
                .into_response())
        }
    }
}
