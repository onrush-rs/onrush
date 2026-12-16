//! The account handlers of `RUser`. `rush eject auth --controller` wrote this file.
//!
//! It is a copy of the router `onrush::auth::routes::<RUser>()`, as plain app code.
//! The app owns it now: a fix in the library router does not reach this file. Read the release
//! notes of onrush when you update, and compare with `crates/onrush-auth/src/router.rs`.
//!
//! The handlers own everything that is not a row write: the session, the flash, the rate limits,
//! the mail and the token gate. The row writes are the actions that `RUser` declares
//! (`crate::router_app::RUser`). The handlers call them through `onrush::auth::actions`.
//!
//! | Method and path                       | What it does                                          |
//! |---------------------------------------|-------------------------------------------------------|
//! | `GET`, `POST /register`               | create the account, send the confirmation mail, log in (only when `OPEN_REGISTRATION` is `true`) |
//! | `GET`, `POST /login`                  | check the credentials (rate-limited), log in          |
//! | `POST`, `DELETE /logout`              | sign out (the session cycles)                         |
//! | `GET`, `POST /password/reset`         | mail a single-use reset link (the reply is always the same) |
//! | `GET`, `POST /password/reset/{token}` | choose a new password with the link                   |
//! | `GET /confirm/{token}`                | page with a button. It writes nothing                 |
//! | `POST /confirm`                       | confirm the address (the token is in the body)        |
//! | `GET`, `POST /password/change`        | change the password of the signed-in user (rate-limited) |
//! | `POST /sessions/revoke`               | sign out on every other device                        |
//!
//! The two-factor routes (TOTP, recovery codes, passkeys) stay in the library. They handle
//! secrets, so `RUserAuthController` (`r_user_auth_controller.rs`) keeps mounting them.
//!
//! # Rules that every handler keeps
//!
//! Keep these when you edit. Each one closes a real attack.
//!
//! * The **peer** limit runs first, for every route.
//! * `login` and `register` have a limit for each peer and identity. A wrong password and an
//!   unknown account get the same reply.
//! * `change_password` has a limit for each **user id**. It checks the old password with Argon2,
//!   so it is a password oracle for a stolen session.
//! * The reset request goes through [`ResetWork`]. It answers the same for every input.
//! * A reset or confirmation link needs a **signed** token. The handler reads the user id from
//!   the token and never from the request. The actions run as `System`, so this check is the gate.
//! * After `register`, `login`, a reset, a password change and "log out everywhere", the handler
//!   calls `session.log_in_revocable`. That cycles the session and stamps the new `auth_version`.
//!   A reset, a password change and "log out everywhere" also call `notify_credential_revoked`.
//! * Pages that hold a token send `Referrer-Policy: no-referrer`.
//! * The dev link goes to the server output only with no mailer, in development, and on a
//!   loopback origin.
//!
//! Mount it **inside the browser pipeline**, in place of `onrush::auth::routes`:
//! `browser.merge(crate::controllers::r_user_auth::RUserAuth::routes())`.
//!
//! # Pages
//!
//! The pages are `auth/{register,login,forgot,reset,confirm,change_password}.html`. The app
//! template wins over the built-in `onrush:auth/…` one (`rush eject auth` copies them). A page
//! gets `title` and `form`.

use crate::router_app::RUser;
use onrush::auth::actions::{
    run_change_password, run_confirm_email, run_register, run_reset_password,
};
use onrush::auth::router::{
    CONFIRM_TOKEN_TTL, LOCKOUT_MESSAGE, LOGIN_FAILED_MESSAGE, LOGIN_LOCKOUT_WINDOW,
    MAX_LOGIN_ATTEMPTS, RESET_TOKEN_TTL,
};
use onrush::auth::{
    AuthUser, ConfirmableUser, CurrentUser, RateLimiter, ResetWork, SessionAuth, authenticate,
    require_confirmed, revoke_sessions_and_notify, tokens,
};
use onrush::mailer::{Email, LoggerAdapter, Mailer};
use onrush::prelude::*;
use onrush::web::axum::http::HeaderValue;
use onrush::web::axum::http::header::REFERRER_POLICY;
use onrush::web::ratelimit::{ClientKey, rate_limit_layer};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

/// The type of the key of `RUser`.
type Id = <RUser as Resource>::Id;

/// The purpose of a reset token. Keep it: reset links that are in an inbox stay valid.
const RESET_PURPOSE: &str = "ruser.password_reset";
/// The purpose of a confirmation token.
const CONFIRM_PURPOSE: &str = "ruser.email_confirm";
/// The sign-in field of the model (`email` by default).
const IDENTITY: &str = <RUser as AuthUser>::IDENTITY_FIELD;
/// Whether anyone may sign up at `/register`. `rush eject auth --controller` copied it from the
/// `Registration` of the router mount. With `false` the routes have no `/register` (a `404`), and
/// the login page has no link to it.
const OPEN_REGISTRATION: bool = true;

/// The knobs of the handlers. Every default is safe. Start from [`AuthSettings::new`].
///
/// The limiters keep their state here, so build one value for each app, never a global. A
/// [`RateLimiter`] is a shared handle: a test keeps a clone and shortens the window.
#[derive(Clone)]
pub struct AuthSettings {
    /// Failed logins for each peer and identity. The key is `{peer}|{identity}`.
    pub login: RateLimiter,
    /// Sign-ups for each peer and identity. The key is `{peer}|{identity}`.
    pub register: RateLimiter,
    /// Password changes. The key is the **user id**.
    pub password: RateLimiter,
    /// The bounded worker of reset requests. It also limits each peer and identity.
    pub reset: ResetWork,
    /// The limit for each peer that every request passes first.
    pub peer: RateLimit,
    /// Where a login, a sign-up, a reset and a password change redirect.
    pub after_login: String,
    /// Where a logout redirects.
    pub after_logout: String,
    /// How long a reset link stays valid.
    pub reset_ttl: Duration,
    /// How long a confirmation link stays valid.
    pub confirm_ttl: Duration,
    /// Refuse a login until the account has confirmed its email.
    pub require_confirmed: bool,
    /// The sender of the fallback mailer (a name and an address).
    pub sender: (String, String),
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            login: RateLimiter::new(MAX_LOGIN_ATTEMPTS, LOGIN_LOCKOUT_WINDOW),
            register: RateLimiter::new(MAX_LOGIN_ATTEMPTS, LOGIN_LOCKOUT_WINDOW),
            password: RateLimiter::new(MAX_LOGIN_ATTEMPTS, LOGIN_LOCKOUT_WINDOW),
            reset: ResetWork::default(),
            peer: RateLimit::new(100, Duration::from_secs(60)),
            after_login: "/dashboard".into(),
            after_logout: "/login".into(),
            reset_ttl: RESET_TOKEN_TTL,
            confirm_ttl: CONFIRM_TOKEN_TTL,
            require_confirmed: false,
            sender: ("Accounts".into(), "no-reply@localhost".into()),
        }
    }
}

impl AuthSettings {
    /// Settings with the defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Use another limiter for failed logins.
    #[must_use]
    pub fn login_limiter(mut self, limiter: RateLimiter) -> Self {
        self.login = limiter;
        self
    }

    /// Use another limiter for sign-ups.
    #[must_use]
    pub fn register_limiter(mut self, limiter: RateLimiter) -> Self {
        self.register = limiter;
        self
    }

    /// Use another limiter for password changes.
    #[must_use]
    pub fn password_limiter(mut self, limiter: RateLimiter) -> Self {
        self.password = limiter;
        self
    }

    /// Use another worker for reset requests.
    #[must_use]
    pub fn reset_work(mut self, work: ResetWork) -> Self {
        self.reset = work;
        self
    }

    /// Use another per-peer limit. Forwarded headers stay untrusted unless the limit says so.
    #[must_use]
    pub fn peer_limit(mut self, peer: RateLimit) -> Self {
        self.peer = peer;
        self
    }

    /// Set where a login redirects.
    #[must_use]
    pub fn after_login(mut self, path: impl Into<String>) -> Self {
        self.after_login = path.into();
        self
    }

    /// Set where a logout redirects.
    #[must_use]
    pub fn after_logout(mut self, path: impl Into<String>) -> Self {
        self.after_logout = path.into();
        self
    }

    /// Refuse a login until the account has confirmed its email.
    #[must_use]
    pub fn require_confirmed(mut self, require: bool) -> Self {
        self.require_confirmed = require;
        self
    }

    /// Set the sender of the fallback mailer. A mailer on the app state keeps its own sender.
    #[must_use]
    pub fn fallback_sender(mut self, name: impl Into<String>, address: impl Into<String>) -> Self {
        self.sender = (name.into(), address.into());
        self
    }
}

pub struct RUserAuth;

impl RUserAuth {
    /// The routes, with the default [`AuthSettings`]. Also records them in the route registry.
    pub fn routes() -> Router<AppState> {
        Self::routes_with(AuthSettings::new())
    }

    /// The routes with your own [`AuthSettings`].
    pub fn routes_with(settings: AuthSettings) -> Router<AppState> {
        use onrush::web::routes::register as reg;
        if OPEN_REGISTRATION {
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
        let peer = settings.peer.clone();
        let router = Router::new();
        // Only an open registration has a sign-up route.
        let router = if OPEN_REGISTRATION {
            router.route("/register", get(register_form).post(register))
        } else {
            router
        };
        router
            .route("/login", get(login_form).post(login))
            // Forms cannot send DELETE, so the logout form posts with a `_method=DELETE`
            // override (which lands on `post`). The real verb works for htmx and API clients.
            .route("/logout", post(logout).delete(logout))
            .route("/password/reset", get(forgot_form).post(forgot))
            .route("/password/reset/{token}", get(reset_form).post(reset))
            .route("/confirm/{token}", get(confirm_page))
            .route("/confirm", post(confirm))
            .route("/password/change", get(change_form).post(change))
            .route("/sessions/revoke", post(revoke))
            .layer(Extension(settings))
            .layer(from_fn_with_state(peer, rate_limit_layer))
    }
}

// --- Pages ------------------------------------------------------------------

/// The template of page `name`: the app's `auth/{name}.html` when it exists, else the built-in.
fn template(name: &str) -> String {
    let own = format!("auth/{name}.html");
    if templating::has_template(&own) {
        own
    } else {
        format!("onrush:auth/{name}.html")
    }
}

fn page(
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
fn no_referrer(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

fn banner(message: &str) -> SafeHtml {
    SafeHtml::from_trusted(format!(
        "<p class=\"field field--error\">{}</p>",
        escape_html(message)
    ))
}

fn identity_field(values: &BTreeMap<String, String>, errors: &ValidationErrors) -> Field {
    let field = if IDENTITY == "email" {
        Field::email(IDENTITY)
    } else {
        Field::text(IDENTITY)
    };
    let label = if IDENTITY == "email" {
        "Email".to_string()
    } else {
        IDENTITY.to_string()
    };
    field
        .label(label)
        .value_from(values)
        .errors(errors.get(IDENTITY))
}

fn register_form_markup(
    session: &Session,
    values: &BTreeMap<String, String>,
    errors: &ValidationErrors,
) -> SafeHtml {
    Form::new("/register")
        .csrf(session.csrf_token())
        .field(identity_field(values, errors))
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

fn login_form_markup(
    session: &Session,
    values: &BTreeMap<String, String>,
    error: Option<&str>,
) -> SafeHtml {
    // One generic banner on failure, never a per-field hint that would show whether the
    // account exists.
    let mut form = Form::new("/login").csrf(session.csrf_token());
    if let Some(message) = error {
        form = form.html(banner(message));
    }
    form.field(identity_field(values, &ValidationErrors::new()))
        .field(Field::password("password").label("Password"))
        .actions(|row| {
            let row = row.submit("Log in");
            let row = if OPEN_REGISTRATION {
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
struct Outbox {
    mailer: Mailer,
    fallback: bool,
}

/// The mailer: an `Extension` on the router, else the one managed on the state (a test replaces
/// it with `Config::manage_override`), else a process-wide logger fallback.
fn mailer(
    state: &AppState,
    settings: &AuthSettings,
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
                .with_default_from((settings.sender.0.as_str(), settings.sender.1.as_str()))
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

/// Deliver `mail`. In local development with no mailer, also print the `link`.
///
/// A transport failure is **logged, not returned**. The reset reply must not differ between "the
/// account exists but the mail failed" and "no such account", and a sign-up must not fail
/// because the confirmation mail bounced.
async fn send_or_log(state: &AppState, outbox: Outbox, mail: Email, link: &str) {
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

async fn send_confirmation(
    state: &AppState,
    settings: &AuthSettings,
    installed: Option<Extension<Mailer>>,
    user: &RUser,
    to: &str,
) {
    let token = tokens::issue(
        state.secret(),
        CONFIRM_PURPOSE,
        user.id,
        settings.confirm_ttl,
    );
    let link = format!("{}/confirm/{token}", state.host());
    let days = settings.confirm_ttl.as_secs() / 86_400;
    let mail = Email::new()
        .to(to.to_string())
        .subject("Confirm your email")
        .text(format!(
            "Welcome! Confirm your email address by visiting:\n\n{link}\n\n\
             This link expires in {days} days. If you didn't create this account, ignore this email."
        ));
    send_or_log(state, mailer(state, settings, installed), mail, &link).await;
}

// --- Sign-up, log-in, log-out -------------------------------------------------

async fn register_form(session: Session) -> Result<Response> {
    let form = register_form_markup(&session, &BTreeMap::new(), &ValidationErrors::new());
    Ok(page(&session, StatusCode::OK, "register", "Register", form))
}

async fn register(
    State(state): State<AppState>,
    session: Session,
    Extension(settings): Extension<AuthSettings>,
    Extension(peer): Extension<ClientKey>,
    installed: Option<Extension<Mailer>>,
    Params(params): Params,
) -> Result<Response> {
    let identity = params.get(IDENTITY).cloned().unwrap_or_default();
    let password = params.get("password").cloned().unwrap_or_default();
    if !settings
        .register
        .try_attempt(&format!("{}|{identity}", peer.0))
    {
        let mut errors = ValidationErrors::new();
        errors.add(IDENTITY, "has too many sign-up attempts, try again later");
        let form = register_form_markup(&session, &params, &errors);
        return Ok(page(
            &session,
            StatusCode::TOO_MANY_REQUESTS,
            "register",
            "Register",
            form,
        ));
    }
    // The action checks the identity and the password bounds, hashes only a valid input (before
    // the transaction) and creates the row. A used identity is a keyed `422`.
    match run_register::<RUser>(state.repo(), &identity, &password).await {
        Ok(user) => {
            // Best effort: a failed mail never fails the sign-up.
            send_confirmation(&state, &settings, installed, &user, &identity).await;
            // Cycles the session against fixation and stamps the version, so a later
            // revocation ends this cookie.
            session.log_in_revocable(user.id, user.auth_version());
            Ok(redirect_with_flash(
                &session,
                &settings.after_login,
                Flash::Success,
                "Welcome! We've emailed you a link to confirm your address.",
            ))
        }
        Err(Error::Validation(errors)) => {
            let form = register_form_markup(&session, &params, &errors);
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

async fn login_form(session: Session) -> Result<Response> {
    let form = login_form_markup(&session, &BTreeMap::new(), None);
    Ok(page(&session, StatusCode::OK, "login", "Log in", form))
}

async fn login(
    State(state): State<AppState>,
    session: Session,
    Extension(settings): Extension<AuthSettings>,
    Extension(peer): Extension<ClientKey>,
    Params(params): Params,
) -> Result<Response> {
    let identity = params.get(IDENTITY).cloned().unwrap_or_default();
    let password = params.get("password").cloned().unwrap_or_default();
    // Locked out? Refuse before any verification work. The key uses the submitted identity
    // whether or not an account exists, so the lockout shows nothing.
    let key = format!("{}|{identity}", peer.0);
    if !settings.login.try_attempt(&key) {
        let form = login_form_markup(&session, &params, Some(LOCKOUT_MESSAGE));
        return Ok(page(&session, StatusCode::OK, "login", "Log in", form));
    }
    match authenticate::<RUser>(state.repo(), &identity, &password).await? {
        Some(user) => {
            settings.login.clear(&key);
            if settings.require_confirmed
                && let Some(denied) = require_confirmed(&user, &session)
            {
                return Ok(denied);
            }
            session.log_in_revocable(user.id, user.auth_version());
            Ok(redirect_with_flash(
                &session,
                &settings.after_login,
                Flash::Success,
                "Welcome back!",
            ))
        }
        // An unknown identity and a wrong password share one message. `authenticate` spends
        // the same work and a common timing floor for both.
        None => {
            let form = login_form_markup(&session, &params, Some(LOGIN_FAILED_MESSAGE));
            Ok(page(&session, StatusCode::OK, "login", "Log in", form))
        }
    }
}

async fn logout(
    session: Session,
    Extension(settings): Extension<AuthSettings>,
) -> Result<Response> {
    session.log_out();
    Ok(redirect_with_flash(
        &session,
        &settings.after_logout,
        Flash::Success,
        "Logged out. See you soon!",
    ))
}

// --- Forgot password -----------------------------------------------------------

async fn forgot_form(session: Session) -> Result<Response> {
    let form = Form::new("/password/reset")
        .csrf(session.csrf_token())
        .field(identity_field(&BTreeMap::new(), &ValidationErrors::new()))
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

async fn forgot(
    State(state): State<AppState>,
    session: Session,
    Extension(settings): Extension<AuthSettings>,
    Extension(peer): Extension<ClientKey>,
    installed: Option<Extension<Mailer>>,
    Params(params): Params,
) -> Result<Response> {
    let identity = params.get(IDENTITY).cloned().unwrap_or_default();
    let key = format!("{}|{identity}", peer.0);
    let work_settings = settings.clone();
    let work_state = state.clone();
    let mailer = mailer(&state, &settings, installed);
    settings.reset.submit(&key, async move {
        let state = work_state;
        let settings = work_settings;
        let Some(user) = state
            .repo()
            .find_by_column::<RUser>(IDENTITY, &identity)
            .await?
        else {
            return Ok(());
        };
        // A fresh signed token. Only its **digest** and the time go on the row: the digest makes
        // the link single-use, a newer link replaces an older one, and a database leak shows no
        // usable token. The write skips the validate hook, as the reset itself does.
        let token = tokens::issue(state.secret(), RESET_PURPOSE, user.id, settings.reset_ttl);
        state
            .repo()
            .query::<RUser>()
            .filter(RUser::ID.eq(user.id))
            .update_all_skipping_hook(
                Changeset::new()
                    .put(
                        RUser::PASSWORD_RESET_TOKEN_DIGEST,
                        tokens::digest(&token),
                    )
                    .put(RUser::PASSWORD_RESET_SENT_AT, tokens::now_secs()),
            )
            .await?;
        let link = format!("{}/password/reset/{token}", state.host());
        let minutes = settings.reset_ttl.as_secs() / 60;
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
        &settings.after_logout,
        Flash::Info,
        "If that email exists, we sent a password reset link.",
    ))
}

/// The user id of a reset link whose **signed** half is good and whose **single-use** half is
/// still good (the stored digest matches and `sent_at` is fresh by the server clock). `None` for
/// anything else: forged, expired, used, or replaced by a newer link.
async fn live_reset_id(
    state: &AppState,
    settings: &AuthSettings,
    token: &str,
) -> Result<Option<Id>> {
    let Some(id) = tokens::verify_any_as::<Id>(&state.secrets(), RESET_PURPOSE, token) else {
        return Ok(None);
    };
    let now = tokens::now_secs();
    let oldest =
        now.saturating_sub(i64::try_from(settings.reset_ttl.as_secs()).unwrap_or(i64::MAX));
    let sent = RUser::PASSWORD_RESET_SENT_AT;
    let live = state
        .repo()
        .query::<RUser>()
        .filter(RUser::ID.eq(id))
        .filter(RUser::PASSWORD_RESET_TOKEN_DIGEST.eq(tokens::digest(token).as_str()))
        .filter(sent.gt(oldest))
        .filter(sent.le(now))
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

async fn reset_form(
    State(state): State<AppState>,
    session: Session,
    Extension(settings): Extension<AuthSettings>,
    Path(token): Path<String>,
) -> Result<Response> {
    if live_reset_id(&state, &settings, &token).await?.is_none() {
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

async fn reset(
    State(state): State<AppState>,
    session: Session,
    Extension(settings): Extension<AuthSettings>,
    Path(token): Path<String>,
    Params(params): Params,
) -> Result<Response> {
    // The token gate. The action runs as `System`, so the id comes from the signed token and
    // nowhere else.
    let Some(id) = live_reset_id(&state, &settings, &token).await? else {
        return Ok(invalid_reset_link(&session));
    };
    let password = params.get("password").cloned().unwrap_or_default();
    match run_reset_password::<RUser>(state.repo(), id, &token, &password).await {
        Ok(Some(version)) => {
            // Open sockets of this account re-verify now. This device is re-issued below at
            // the new version and stays connected. Every other device drops.
            notify_credential_revoked(&state, id);
            session.log_in_revocable(id, version);
            Ok(redirect_with_flash(
                &session,
                &settings.after_login,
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
async fn confirmable(
    state: &AppState,
    session: &Session,
    token: &str,
) -> Result<std::result::Result<Id, Response>> {
    let invalid = || {
        redirect_with_flash(
            session,
            "/login",
            Flash::Error,
            "That confirmation link is invalid or has expired.",
        )
    };
    let Some(id) = tokens::verify_any_as::<Id>(&state.secrets(), CONFIRM_PURPOSE, token) else {
        return Ok(Err(invalid()));
    };
    let Some(user) = state.repo().fetch::<RUser>(id).await? else {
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
async fn confirm_page(
    State(state): State<AppState>,
    session: Session,
    Path(token): Path<String>,
) -> Result<Response> {
    if let Err(reply) = confirmable(&state, &session, &token).await? {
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
async fn confirm(
    State(state): State<AppState>,
    session: Session,
    Params(params): Params,
) -> Result<Response> {
    let token = params.get("token").cloned().unwrap_or_default();
    let id = match confirmable(&state, &session, &token).await? {
        Ok(id) => id,
        Err(reply) => return Ok(reply),
    };
    // The signature check above is the whole token check: the action never reads the token.
    run_confirm_email::<RUser>(state.repo(), id, &token).await?;
    Ok(redirect_with_flash(
        &session,
        "/login",
        Flash::Success,
        "Email confirmed — thanks!",
    ))
}

// --- Signed-in account pages -----------------------------------------------------

async fn change_form(_user: CurrentUser<RUser>, session: Session) -> Result<Response> {
    let form = change_form_markup(&session, &ValidationErrors::new());
    Ok(page(
        &session,
        StatusCode::OK,
        "change_password",
        "Change your password",
        form,
    ))
}

async fn change(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser<RUser>,
    session: Session,
    Extension(settings): Extension<AuthSettings>,
    Params(params): Params,
) -> Result<Response> {
    let id = user.id;
    // The limit comes before the Argon2 work and uses the user id, not the peer: a stolen
    // session on many addresses still has one budget.
    let key = format!("change_password:{id}");
    if !settings.password.try_attempt(&key) {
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
    let actor = Actor::user(id);
    let changed = run_change_password::<RUser>(state.repo(), &actor, id, &current, &next);
    match changed.await {
        Ok(version) => {
            settings.password.clear(&key);
            notify_credential_revoked(&state, id);
            // This device stays signed in at the new version. Every other session is out.
            session.log_in_revocable(id, version);
            Ok(redirect_with_flash(
                &session,
                &settings.after_login,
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

async fn revoke(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser<RUser>,
    session: Session,
    Extension(settings): Extension<AuthSettings>,
) -> Result<Response> {
    // Adds one to the version (through the action) and tells open sockets. This device is
    // re-issued at the new version.
    let version = revoke_sessions_and_notify::<RUser>(&state, user.id).await?;
    session.log_in_revocable(user.id, version);
    Ok(redirect_with_flash(
        &session,
        &settings.after_login,
        Flash::Success,
        "Signed out on every other device.",
    ))
}
