//! Invitations (ADR 0031): a privileged user mails a single-use link, and the link creates an
//! account.
//!
//! Use it with [`Registration::InviteOnly`](crate::router::Registration::InviteOnly), which
//! closes `/register`. It also works beside an open registration, for an account that starts
//! with a role.
//!
//! # What the app declares
//!
//! An **invite model** (a table of your own, like the recovery-code table) and one action on the
//! user model. `rush gen auth --registration invite` writes all of it.
//!
//! ```ignore
//! use onrush::auth::{actions as auth, input, invite::InviteRecord};
//!
//! /// An invitation to create an account.
//! #[onrush::resource]
//! #[rush(operations(list, show))] // only the actions write a row (see "Security notes")
//! pub struct Invite {
//!     #[key] #[auto] id: Uuid,
//!     #[rush(required, email)] email: String,
//!     /// The role of the new account.
//!     #[rush(required, one_of = ["cashier", "manager"])] role: String,
//!     #[rush(actor)] invited_by: Uuid,
//!     #[rush(readonly)] expires_at: i64,
//!     #[rush(readonly)] accepted_at: Option<i64>,
//!     #[rush(readonly)] revoked_at: Option<i64>,
//!     #[rush(private)] token_digest: Option<String>,
//! }
//!
//! impl InviteRecord for Invite {
//!     type User = User;
//!     fn email(&self) -> &str { &self.email }
//!     fn expires_at(&self) -> i64 { self.expires_at }
//!     fn accepted_at(&self) -> Option<i64> { self.accepted_at }
//!     fn revoked_at(&self) -> Option<i64> { self.revoked_at }
//!     fn token_digest(&self) -> Option<&str> { self.token_digest.as_deref() }
//!     // What the invitation grants: the role goes onto the new account.
//!     fn grant(&self, user: Changeset<User>) -> Changeset<User> { user.put(User::ROLE, self.role.clone()) }
//! }
//!
//! #[onrush::actions]
//! impl Invite {
//!     /// Invite a person.
//!     #[action(edges(none), args(Invite::EMAIL, Invite::ROLE))]
//!     async fn invite(ctx: &ActionContext) -> Result<Changeset<Self>> {
//!         auth::invite(ctx, auth::INVITE_TTL)
//!     }
//!
//!     /// Withdraw an invitation.
//!     #[action]
//!     async fn revoke(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
//!         auth::revoke_invite(self, ctx)
//!     }
//!
//!     /// Who may invite: write your own rule.
//!     #[policy(action = invite)]
//!     fn may_invite(actor: &Actor) -> Access {
//!         if actor.has_role("manager") { Access::allow() } else { Access::deny() }
//!     }
//!
//!     /// Which role a sender may grant: the new row decides. Only an owner grants `manager`.
//!     #[policy(create)]
//!     fn may_grant(actor: &Actor, invite: &Invite) -> Access {
//!         if invite.role == "cashier" || actor.has_role("owner") { Access::allow() } else { Access::deny() }
//!     }
//! }
//!
//! #[onrush::actions]
//! impl User {
//!     /// Create an account from an invitation.
//!     #[action(edges(none), prepare = auth::hash_new_password)]
//!     async fn accept_invite(input: &input::AcceptInvite, ctx: &ActionContext) -> Result<Changeset<Self>> {
//!         let _ = input;
//!         auth::accept_invite::<Invite>(ctx).await
//!     }
//! }
//! ```
//!
//! # The flow
//!
//! 1. A user with the right role opens `GET /invite`, fills the form (the writable columns of
//!    the invite model; a writable `belongs_to` column is a `<select>` of the rows that the
//!    sender may read, `#[rush(choices = ..)]` respected) and posts it. The router runs the `invite` action **as that user**, so
//!    the `#[policy(action = invite)]` of the app decides. It then issues a signed token for the
//!    row, stores its digest on the row and mails the link `/invite/{token}` (the template
//!    `auth/invite_email.html`, else the built-in one).
//! 2. The invited person opens the link. `GET /invite/{token}` shows a form and writes nothing,
//!    so a mail scanner cannot use the link up. A used, expired or withdrawn invitation gets an
//!    error page.
//! 3. `POST /invite/accept` (CSRF-protected, rate-limited) runs `accept_invite` as `System`. In
//!    one transaction it locks the invitation, checks it, marks it used and creates the user
//!    with the **invited email** (a posted `email` is ignored), the invited columns
//!    ([`InviteRecord::grant`]) and a confirmed address. The router then signs the person in.
//!
//! The token is a normal onrush signed token ([`tokens`], purpose
//! `{model}.invite`). The single use and the revocation live on the row: `accepted_at`,
//! `revoked_at`, `expires_at` and the digest of the newest token.
//!
//! # Who can see and revoke invitations
//!
//! The invite model is a resource, so the usual tools apply. Derive the pages
//! (`resources "/invites" => derived Invite { actions revoke; }`) to list and revoke. The default
//! rule of an actor-aware model shows a user the invitations that **they** sent. Write
//! `#[policy(read)]` and `#[policy(action = revoke)]` rules (for example a manager sees all) to
//! widen it.
//!
//! # Security notes
//!
//! * **Write the `#[policy(action = invite)]` rule.** A model with no rule lets any signed-in
//!   user invite (the create rule of an actor-aware model). `rush gen auth --registration invite`
//!   writes a rule that refuses everybody until you edit it.
//! * **Judge what the invitation grants.** The sender picks the role, so a rule must judge the
//!   role against the sender: a cashier must not invite a manager. The `invite` policy sees only
//!   the actor. Write a `#[policy(create)] fn(&Actor, &Invite) -> Access`: it runs on the new
//!   row, inside the transaction, and a refusal is a `403` with no row and no mail. A `validate`
//!   hook cannot do it, because it does not see the actor.
//! * **Only the actions write the row.** Declare `#[rush(operations(list, show))]`.
//!   [`invite_routes_with`] panics at boot when an edge can `create` or `update` the model: an
//!   edit after the send could change the email or the role that the rules judged.
//! * The link is a credential: the pages of the link send no `Referer`, and only the digest is
//!   stored.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Router;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::response::Response;
use axum::routing::{get, post};
use onrush_core::error::ValidationErrors;
use onrush_core::{Error, Result};
use onrush_mailer::{Email, Mailer};
use onrush_orm::{Actions, Changeset, CollectionActionRef, Edges, FieldRef, Resource};
use onrush_view::SafeHtml;
use onrush_view::form::{Field, Form};
use onrush_view::minijinja::context;
use onrush_web::extract::Conn;
use onrush_web::ratelimit::{ClientKey, rate_limit_layer};
use onrush_web::response::redirect_with_flash;
use onrush_web::{AppState, Flash, Params, Session};

use crate::actions::{INVITE, run_accept_invite, run_invite};
use crate::router::{AuthConfig, banner, no_referrer, page, template};
use crate::{ConfirmableUser, CurrentUser, SessionAuth, tokens};

/// The row of one invitation: the invite model of the app.
///
/// The model needs these columns, by name: `email` (text), `expires_at` (`i64`),
/// `accepted_at` and `revoked_at` (`Option<i64>`), and `token_digest` (`Option<String>`, a
/// `#[rush(private)]` column). It also needs `#[rush(actor)]` on the column of the sender, so
/// that the `invite` action runs under the scope and the policy of the sender. Any other column
/// is yours: the form shows the writable ones, and [`grant`](Self::grant) can copy them onto the
/// new account.
pub trait InviteRecord: Resource {
    /// The user model that an invitation creates.
    type User: ConfirmableUser + Actions;

    /// The address that was invited (the `email` column).
    fn email(&self) -> &str;

    /// When the invitation stops working (unix seconds; the `expires_at` column).
    fn expires_at(&self) -> i64;

    /// When the invitation was used (the `accepted_at` column), or `None`.
    fn accepted_at(&self) -> Option<i64>;

    /// When the invitation was withdrawn (the `revoked_at` column), or `None`.
    fn revoked_at(&self) -> Option<i64>;

    /// The digest of the newest link (the `token_digest` column), or `None` before the mail.
    fn token_digest(&self) -> Option<&str>;

    /// What the invitation grants: add the invited columns to the changeset of the new account
    /// (a role, a team). The default adds nothing. The email, the password hash and the
    /// confirmation time are already in it. Use `put`, so a `readonly` column such as the role
    /// works.
    fn grant(&self, user: Changeset<Self::User>) -> Changeset<Self::User> {
        user
    }
}

/// Why an invitation link does not work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Problem {
    /// Forged, unknown or replaced.
    Invalid,
    /// Already used.
    Used,
    /// Past its expiry.
    Expired,
    /// Withdrawn by the sender.
    Revoked,
    /// Refused inside the transaction of the accept (a parallel use won the row).
    Gone,
}

impl Problem {
    fn status(self) -> StatusCode {
        match self {
            Problem::Invalid => StatusCode::NOT_FOUND,
            _ => StatusCode::GONE,
        }
    }

    fn message(self) -> &'static str {
        match self {
            Problem::Invalid => "That invitation link is not valid.",
            Problem::Used => {
                "That invitation was already used. Log in, or ask for a new invitation."
            }
            Problem::Expired => "That invitation has expired. Ask for a new invitation.",
            Problem::Revoked => "That invitation was withdrawn. Ask for a new invitation.",
            Problem::Gone => {
                "That invitation is no longer valid. Log in, or ask for a new invitation."
            }
        }
    }
}

/// Resolve a link to its invitation. `Err` holds the reason that the link does not work: the
/// signature, the stored digest, the use, the withdrawal and the expiry (the clock of the app).
async fn live_invite<U, I>(
    state: &AppState,
    config: &AuthConfig,
    token: &str,
) -> Result<std::result::Result<I, Problem>>
where
    U: ConfirmableUser,
    I: InviteRecord<User = U>,
{
    let Some(id) =
        tokens::verify_any_as::<I::Id>(&state.secrets(), &config.invite_purpose_for::<U>(), token)
    else {
        return Ok(Err(Problem::Invalid));
    };
    let Some(invite) = state.repo().fetch::<I>(id).await? else {
        return Ok(Err(Problem::Invalid));
    };
    // Only the newest link works: a resend replaces the digest. Compared in constant time, as
    // every stored token digest is.
    let current = invite.token_digest().is_some_and(|stored| {
        onrush_core::crypto::constant_time_eq(stored.as_bytes(), tokens::digest(token).as_bytes())
    });
    if !current {
        return Ok(Err(Problem::Invalid));
    }
    if invite.revoked_at().is_some() {
        return Ok(Err(Problem::Revoked));
    }
    if invite.accepted_at().is_some() {
        return Ok(Err(Problem::Used));
    }
    if invite.expires_at() <= state.now() {
        return Ok(Err(Problem::Expired));
    }
    Ok(Ok(invite))
}

fn problem_page(session: &Session, problem: Problem) -> Response {
    no_referrer(page(
        session,
        problem.status(),
        "invite",
        "Invitation",
        banner(problem.message()),
    ))
}

fn accept_form_markup(
    session: &Session,
    token: &str,
    email: &str,
    errors: &ValidationErrors,
) -> SafeHtml {
    let who = SafeHtml::from_trusted(format!(
        "<p>You are invited as <strong>{}</strong>.</p>",
        onrush_view::escape_html(email)
    ));
    Form::new("/invite/accept")
        .csrf(session.csrf_token())
        .html(who)
        .field(Field::hidden("token").value(token))
        .field(
            Field::password("password")
                .label("Password")
                .errors(errors.get("password")),
        )
        .submit("Create account")
}

/// The invitation routes: the page of the sender, the page of the link and the accept.
///
/// | Method and path        | What it does                                                        |
/// |------------------------|---------------------------------------------------------------------|
/// | `GET`, `POST /invite`  | the sender: a form, then the `invite` action as the signed-in user, then the mail |
/// | `GET /invite/{token}`  | the page of the link. It writes nothing                               |
/// | `POST /invite/accept`  | create the account, mark the invitation used, sign in (rate-limited) |
///
/// Mount it **inside the browser pipeline**, beside [`routes_with`](crate::routes_with) with the
/// same [`AuthConfig`]. The sender must be signed in (an anonymous browser goes to the login
/// page). The router sends the mail through the `Mailer` of the app (an `Extension`, else the
/// managed one, else a logger).
///
/// # Panics
///
/// When an edge can `create` or `update` the invite model. Declare
/// `#[rush(operations(list, show))]` on it (see [Security notes](self#security-notes)).
///
/// ```ignore
/// let auth = AuthConfig::new().registration(Registration::InviteOnly);
/// let browser = routes().merge(onrush::auth::routes_with::<User>(auth.clone()))
///     .merge(onrush::auth::invite_routes_with::<User, Invite>(auth));
/// ```
pub fn invite_routes_with<U, I>(config: AuthConfig) -> Router<AppState>
where
    U: ConfirmableUser + Actions,
    I: InviteRecord<User = U> + Actions + serde::Serialize,
{
    assert_no_edge_writes::<I>();
    use onrush_web::routes::register as reg;
    reg("GET,POST", "/invite", "auth", "send an invitation");
    reg(
        "GET",
        "/invite/{token}",
        "auth",
        "invitation page (writes nothing)",
    );
    reg(
        "POST",
        "/invite/accept",
        "auth",
        "accept an invitation (rate-limited)",
    );
    let peer = config.peer.clone();
    Router::new()
        .route("/invite", get(send_form::<U, I>).post(send::<U, I>))
        .route("/invite/{token}", get(accept_page::<U, I>))
        .route("/invite/accept", post(accept::<U, I>))
        .layer(Extension(config))
        .layer(from_fn_with_state(peer, rate_limit_layer))
}

/// Refuse (panic at boot) an invite model whose `create` or `update` an edge can reach.
///
/// A sent invitation is a grant: its email and its columns (a role) go onto the new account. An
/// `update` on an edge lets the sender change them after the rules judged the row: a cashier
/// invites a cashier, then edits the role to `manager`, or moves the link to another address. A
/// plain `create` skips the `invite` action and its policy. So only the `invite` and `revoke`
/// actions write the row.
fn assert_no_edge_writes<I: Resource>() {
    use onrush_orm::Edges;
    let schema = I::resource_schema();
    let open: Vec<&str> = ["create", "update"]
        .into_iter()
        .filter(|op| {
            [Edges::HTML, Edges::JSON, Edges::MCP]
                .into_iter()
                .any(|edge| schema.exposes(op, edge))
        })
        .collect();
    assert!(
        open.is_empty(),
        "invite_routes_with: an edge can `{}` the invite model `{}`. A sender could then change \
         the email or the role of an invitation after the rules judged it. Declare \
         `#[rush(operations(list, show))]` on the model: the `invite` and `revoke` actions write it",
        open.join("` and `"),
        schema.name,
    );
}

/// Issue the link of `invite`, store its digest and mail it. The link works until the
/// `expires_at` of the row. A second call replaces the link (the older one stops working).
///
/// [`invite_routes_with`] calls this after the `invite` action. Call it yourself to send an
/// invitation from code (a seed, a console, a job). It mails through the `Mailer` that the app
/// manages. Delivery is best effort: a transport failure is logged and never returned.
///
/// # Errors
///
/// `500` for a row that has no key or is already expired. A database error.
pub async fn send_invite<I>(state: &AppState, config: &AuthConfig, invite: &I) -> Result<()>
where
    I: InviteRecord,
{
    send_invite_with(state, config, None, invite).await
}

pub(crate) async fn send_invite_with<I>(
    state: &AppState,
    config: &AuthConfig,
    installed: Option<Extension<Mailer>>,
    invite: &I,
) -> Result<()>
where
    I: InviteRecord,
{
    let id = invite
        .rush_key()
        .ok_or_else(|| Error::internal("the invitation row has no key"))?;
    let now = state.now();
    let left = invite.expires_at().saturating_sub(now);
    if left <= 0 {
        return Err(Error::internal("the invitation has already expired"));
    }
    let ttl = Duration::from_secs(u64::try_from(left).unwrap_or(0));
    let token = tokens::issue(
        state.secret(),
        &config.invite_purpose_for::<I::User>(),
        id,
        ttl,
    );
    // Only the digest goes on the row: it makes the newest link the only link, and a leak of
    // the table shows no usable token. The write is a deliberate server write, so the hook of
    // the app does not judge it.
    state
        .repo()
        .query::<I>()
        .filter(FieldRef::<I, I::Id>::new("id").eq(id))
        .update_all_skipping_hook(Changeset::new().put(
            FieldRef::<I, Option<String>>::new("token_digest"),
            tokens::digest(&token),
        ))
        .await?;
    let link = format!("{}/invite/{token}", state.host());
    let body = onrush_view::templating::render_global(
        &template("invite_email"),
        context! { link => link.as_str(), email => invite.email(), expires_in => expires_in(left) },
    )
    .unwrap_or_else(|err| {
        tracing::warn!(error = %err, "the invitation mail template did not render");
        format!("You are invited to create an account. Open this link: {link}")
    });
    let mail = Email::new()
        .to(invite.email().to_string())
        .subject("You are invited")
        .text(body);
    crate::router::send_or_log(
        state,
        crate::router::mailer(state, config, installed),
        mail,
        &link,
    )
    .await;
    Ok(())
}

/// A short text for a span in seconds (`7 days`, `5 hours`).
fn expires_in(seconds: i64) -> String {
    let hours = (seconds + 3599) / 3600;
    if hours >= 48 {
        format!("{} days", (hours + 23) / 24)
    } else if hours >= 2 {
        format!("{hours} hours")
    } else {
        "1 hour".to_string()
    }
}

// --- The sender -----------------------------------------------------------------

/// The send form: the writable columns of the invite model. A writable `belongs_to` key is a
/// `<select>` of the rows that the sender may read (the picker of the derived pages, with
/// `#[rush(choices = ..)]`), and a column with a read rule shows to a sender who may read it.
async fn send_form_markup<I>(conn: &Conn, errors: &ValidationErrors) -> Result<SafeHtml>
where
    I: InviteRecord + Actions + serde::Serialize,
{
    let choices = conn.choices_for::<I>().await?;
    let actor = conn.actor().await;
    Ok(conn
        .form_for_as::<I>("/invite", &choices, &actor)
        .errors(errors)
        .submit("Send invitation"))
}

async fn send_form<U, I>(CurrentUser(_user): CurrentUser<U>, conn: Conn) -> Result<Response>
where
    U: ConfirmableUser + Actions,
    I: InviteRecord<User = U> + Actions + serde::Serialize,
{
    let actor = conn.actor().await;
    // Cosmetic, like the buttons of the derived pages: `POST /invite` checks again.
    if !conn
        .repo()
        .as_actor(actor)
        .may_run_collection(CollectionActionRef::<I, I>::with_edges(INVITE, Edges::NONE))
    {
        return Err(Error::forbidden("you may not send invitations"));
    }
    let form = send_form_markup::<I>(&conn, &ValidationErrors::new()).await?;
    Ok(page(
        conn.session(),
        StatusCode::OK,
        "invite_send",
        "Invite someone",
        form,
    ))
}

async fn send<U, I>(
    State(state): State<AppState>,
    Extension(config): Extension<AuthConfig>,
    installed: Option<Extension<Mailer>>,
    CurrentUser(user): CurrentUser<U>,
    conn: Conn,
) -> Result<Response>
where
    U: ConfirmableUser + Actions,
    I: InviteRecord<User = U> + Actions + serde::Serialize,
{
    let sender = user
        .rush_key()
        .ok_or_else(|| Error::internal("the signed-in user row has no key"))?;
    // One budget for each sender, so a stolen session on many addresses cannot flood the mailer.
    if !config.invite.try_attempt(&format!("invite:{sender}")) {
        let mut errors = ValidationErrors::new();
        errors.add_base("You sent too many invitations. Try again later.");
        let form = send_form_markup::<I>(&conn, &errors).await?;
        return Ok(page(
            conn.session(),
            StatusCode::TOO_MANY_REQUESTS,
            "invite_send",
            "Invite someone",
            form,
        ));
    }
    let actor = conn.actor().await;
    let params: BTreeMap<String, String> = conn.params().0.clone();
    match run_invite::<I>(state.repo(), &actor, &params).await {
        Ok(invite) => {
            send_invite_with(&state, &config, installed, &invite).await?;
            Ok(redirect_with_flash(
                conn.session(),
                &config.after_invite,
                Flash::Success,
                &format!("Invitation sent to {}.", invite.email()),
            ))
        }
        Err(Error::Validation(errors)) => {
            let form = send_form_markup::<I>(&conn, &errors).await?;
            Ok(page(
                conn.session(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "invite_send",
                "Invite someone",
                form,
            ))
        }
        Err(other) => Err(other),
    }
}

// --- The link ---------------------------------------------------------------------

/// The page that the mail links to. It writes nothing and keeps the token: mail scanners fetch
/// links with `GET`, so only the CSRF-protected `POST /invite/accept` uses the invitation.
async fn accept_page<U, I>(
    State(state): State<AppState>,
    session: Session,
    Extension(config): Extension<AuthConfig>,
    Path(token): Path<String>,
) -> Result<Response>
where
    U: ConfirmableUser + Actions,
    I: InviteRecord<User = U> + Actions + serde::Serialize,
{
    match live_invite::<U, I>(&state, &config, &token).await? {
        Ok(invite) => {
            let form =
                accept_form_markup(&session, &token, invite.email(), &ValidationErrors::new());
            Ok(no_referrer(page(
                &session,
                StatusCode::OK,
                "invite",
                "Accept your invitation",
                form,
            )))
        }
        Err(problem) => Ok(problem_page(&session, problem)),
    }
}

async fn accept<U, I>(
    State(state): State<AppState>,
    session: Session,
    Extension(config): Extension<AuthConfig>,
    Extension(peer): Extension<ClientKey>,
    Params(params): Params,
) -> Result<Response>
where
    U: ConfirmableUser + Actions,
    I: InviteRecord<User = U> + Actions + serde::Serialize,
{
    let token = params.get("token").cloned().unwrap_or_default();
    let password = params.get("password").cloned().unwrap_or_default();
    // The limit comes before the Argon2 work, as for a sign-up. The key holds the peer.
    if !config.register.try_attempt(&format!("{}|invite", peer.0)) {
        let mut errors = ValidationErrors::new();
        errors.add("password", "has too many attempts, try again later");
        let form = accept_form_markup(&session, &token, "", &errors);
        return Ok(no_referrer(page(
            &session,
            StatusCode::TOO_MANY_REQUESTS,
            "invite",
            "Accept your invitation",
            form,
        )));
    }
    let invite = match live_invite::<U, I>(&state, &config, &token).await? {
        Ok(invite) => invite,
        Err(problem) => return Ok(problem_page(&session, problem)),
    };
    match run_accept_invite::<I>(state.repo(), &token, &password).await {
        Ok(user) => {
            let id = user
                .rush_key()
                .ok_or_else(|| Error::internal("the new user row has no key"))?;
            // Cycles the session (no fixation) and stamps the version for later revocation.
            session.log_in_revocable(id, user.auth_version());
            Ok(redirect_with_flash(
                &session,
                &config.after_login,
                Flash::Success,
                "Welcome! Your account is ready.",
            ))
        }
        Err(Error::Validation(errors)) => {
            if crate::actions::is_invalid_token(&errors_as_error(&errors)) {
                return Ok(problem_page(&session, Problem::Gone));
            }
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            // A taken address names an account that exists: tell the holder of the link, who
            // proved that the address is theirs, to log in.
            if errors.get(<U as crate::AuthUser>::IDENTITY_FIELD).is_some() {
                let page = page(
                    &session,
                    status,
                    "invite",
                    "Invitation",
                    banner("An account with this address already exists. Log in instead."),
                );
                return Ok(no_referrer(page));
            }
            let form = accept_form_markup(&session, &token, invite.email(), &errors);
            Ok(no_referrer(page(
                &session,
                status,
                "invite",
                "Accept your invitation",
                form,
            )))
        }
        Err(other) => Err(other),
    }
}

fn errors_as_error(errors: &ValidationErrors) -> Error {
    Error::Validation(errors.clone())
}
