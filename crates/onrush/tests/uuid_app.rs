//! K12: one end-to-end **uuid app** (the 0.18 default), run on SQLite and, `#[ignore]`d, on
//! PostgreSQL (`TEST_DATABASE_URL`, CI's `postgres` job).
//!
//! The app is the generated shape: a uuid `User`, a `Post` owned through `#[rush(actor)]
//! author_id: Uuid`, a `Comment` keyed by a plain `Uuid` with `belongs_to` Post, API-token,
//! recovery-code and passkey rows, HTML routes, `JsonApi`, MCP CRUD with the built-in OAuth
//! server, a live view under a `user:{id}` `TopicPolicy`, and a channel under a `ChannelPolicy`.
//!
//! The flow is one function per surface over one booted app, and each step reuses the crates'
//! own helpers (`onrush-test`'s `TestClient`, the MCP `standard_headers`/`request_meta`, the
//! auth crate's token and MFA functions) rather than re-deriving them:
//!
//! 1. sign up and log in;
//! 2. create a post, which stamps the owner;
//! 3. read, update and delete one through HTML, JSON and MCP, each time with a second user
//!    who gets a 404;
//! 4. a bearer token;
//! 5. a live view and a channel, each with a join that is allowed and one that is refused;
//! 6. revoke: both sockets close, the cookie is anonymous and the token is dead;
//! 7. an MFA challenge, then (with `--features auth-passkeys`) `remove_unless_last_factor`;
//! 8. OAuth authorize and token, after which the MCP tools see the user.
//!
//! Assertions on error responses are on status and structure, never on the English text.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, KeyInit, Mac};
use onrush::auth::api_token::{
    ApiTokenRecord, ApiTokenVerifier, generate_token, revoke_credentials,
};
use onrush::auth::mfa::{
    ConfirmOutcome, MfaUser, RecoveryCodeRecord, RequireMfa, TotpUser, begin_enrollment,
    confirm_enrollment, consume_recovery_code, elevate_session, verify_and_consume_totp_code,
};
#[cfg(feature = "auth-passkeys")]
use onrush::auth::passkey::{PasskeyRecord, remove_unless_last_factor};
use onrush::auth::{
    AuthUser, SessionAuth, SessionRevocationVerifier, authenticate, current_user,
    hash_password_async,
};
use onrush::channels::policy::{ChannelAction, ChannelPolicy};
use onrush::json::JsonApi;
use onrush::mcp::{Mcp, OAuth, ToolDef, ToolResult};
use onrush::prelude::*;
use onrush::web::authz::SharedBearerVerifier;
use onrush::web::session::cookie_name;
use onrush_test::{TestClient, TestResponse};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Another user's id, for the topics a connection must be refused.
const FOREIGN: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f99";
const PASSWORD: &str = "correct horse battery staple";
const OAUTH_CLIENT: &str = "k12-client";
const OAUTH_REDIRECT: &str = "https://app.example/callback";
const PKCE_VERIFIER: &str = "k12-pkce-verifier-0123456789-abcdefghijklmnop";

// --- the app's models --------------------------------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "k12_users"]
struct User {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
    email: String,
    #[rush(private)]
    password_hash: String,
    #[rush(private)]
    auth_version: Option<i64>,
    #[rush(private)]
    totp_secret_encrypted: Option<String>,
    #[rush(private)]
    totp_pending_secret_encrypted: Option<String>,
    #[rush(private)]
    totp_verified_at: Option<i64>,
    #[rush(private)]
    totp_last_used_step: Option<i64>,
}

impl AuthUser for User {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

impl MfaUser for User {}

impl TotpUser for User {
    fn totp_secret_encrypted(&self) -> Option<&str> {
        self.totp_secret_encrypted.as_deref()
    }
    fn totp_pending_secret_encrypted(&self) -> Option<&str> {
        self.totp_pending_secret_encrypted.as_deref()
    }
    fn totp_verified_at(&self) -> Option<i64> {
        self.totp_verified_at
    }
    fn totp_last_used_step(&self) -> Option<i64> {
        self.totp_last_used_step
    }
}

/// Owned through `author_id`, which is stamped from the request's actor and never writable.
#[derive(Clone, toasty::Model, Resource)]
#[table = "k12_posts"]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required)]
    body: String,
    #[rush(actor)]
    author_id: Uuid,
}

/// Keyed by a plain `Uuid` (K10, the id newtype, is parked).
#[derive(Clone, toasty::Model, Resource)]
#[table = "k12_comments"]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: toasty::Deferred<Post>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "k12_api_tokens"]
struct ApiToken {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(private)]
    user_id: Uuid,
    #[unique]
    #[rush(private)]
    token_digest: String,
    #[rush(private)]
    revoked_at: Option<i64>,
}

impl ApiTokenRecord for ApiToken {
    fn user_id(&self) -> Uuid {
        self.user_id
    }
    fn token_digest(&self) -> &str {
        &self.token_digest
    }
    fn revoked_at(&self) -> Option<i64> {
        self.revoked_at
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "k12_recovery_codes"]
struct RecoveryCode {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(private)]
    user_id: Uuid,
    #[rush(private)]
    code_hash: String,
    #[rush(private)]
    used_at: Option<i64>,
}

impl RecoveryCodeRecord for RecoveryCode {
    fn code_id(&self) -> Uuid {
        self.id
    }
    fn user_id(&self) -> Uuid {
        self.user_id
    }
    fn code_hash(&self) -> &str {
        &self.code_hash
    }
    fn used_at(&self) -> Option<i64> {
        self.used_at
    }
}

#[cfg(feature = "auth-passkeys")]
#[derive(Clone, toasty::Model, Resource)]
#[table = "k12_passkeys"]
struct Passkey {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(private)]
    user_id: Uuid,
    #[unique]
    #[rush(private)]
    credential_id: String,
    #[rush(private)]
    credential_state: String,
    #[rush(private)]
    sign_count: Option<i64>,
    #[rush(private)]
    backup_eligible: Option<bool>,
    #[rush(private)]
    backup_state: Option<bool>,
    nickname: String,
    #[rush(private)]
    created_at: i64,
    #[rush(private)]
    last_used_at: Option<i64>,
}

#[cfg(feature = "auth-passkeys")]
impl PasskeyRecord for Passkey {
    fn record_id(&self) -> Uuid {
        self.id
    }
    fn user_id(&self) -> Uuid {
        self.user_id
    }
    fn credential_id(&self) -> &str {
        &self.credential_id
    }
    fn credential_state(&self) -> &str {
        &self.credential_state
    }
    fn sign_count(&self) -> Option<i64> {
        self.sign_count
    }
    fn backup_eligible(&self) -> Option<bool> {
        self.backup_eligible
    }
    fn backup_state(&self) -> Option<bool> {
        self.backup_state
    }
    fn nickname(&self) -> &str {
        &self.nickname
    }
    fn created_at(&self) -> i64 {
        self.created_at
    }
    fn last_used_at(&self) -> Option<i64> {
        self.last_used_at
    }
}

const TABLES: &[&str] = &[
    #[cfg(feature = "auth-passkeys")]
    "k12_passkeys",
    "k12_recovery_codes",
    "k12_api_tokens",
    "k12_comments",
    "k12_posts",
    "k12_users",
];

// --- HTML: auth handlers and the posts controller ------------------------------------------

/// A page that carries the CSRF token, which is where `TestClient` reads it from.
fn form_page(session: &Session, body: &str) -> Response {
    Html(format!(
        "<p>{body}</p><form method=\"post\"><input type=\"hidden\" name=\"_csrf_token\" value=\"{}\"></form>",
        session.csrf_token()
    ))
    .into_response()
}

async fn home(session: Session) -> Response {
    form_page(&session, "home")
}

async fn me(State(state): State<AppState>, session: Session) -> Result<Response> {
    let who = match current_user::<User>(state.repo(), &session).await? {
        Some(user) => user.id.to_string(),
        None => "anonymous".to_string(),
    };
    Ok(Html(who).into_response())
}

async fn register(
    State(state): State<AppState>,
    session: Session,
    Params(params): Params,
) -> Result<Response> {
    let password = params.get("password").cloned().unwrap_or_default();
    let changeset = Changeset::new()
        .cast(&params, User::EMAIL)
        .validate_required(User::EMAIL)
        .put(User::PASSWORD_HASH, hash_password_async(&password).await?);
    let user = state.repo().create_with::<User>(changeset).await?;
    session.log_in_revocable(user.id, user.auth_version());
    Ok(redirect_with_flash(
        &session,
        "/me",
        Flash::Success,
        "welcome",
    ))
}

async fn login(
    State(state): State<AppState>,
    session: Session,
    Params(params): Params,
) -> Result<Response> {
    let email = params.get("email").cloned().unwrap_or_default();
    let password = params.get("password").cloned().unwrap_or_default();
    match authenticate::<User>(state.repo(), &email, &password).await? {
        Some(user) => {
            session.log_in_revocable(user.id, user.auth_version());
            Ok(redirect_with_flash(
                &session,
                "/me",
                Flash::Success,
                "welcome back",
            ))
        }
        None => Err(Error::unauthorized("invalid credentials")),
    }
}

/// Behind `RequireMfa<User>`: a logged-in session that has not cleared the challenge is sent to
/// `/mfa/challenge` with a 303.
async fn secure(RequireMfa(user): RequireMfa<User>) -> String {
    user.id.to_string()
}

/// The challenge: a TOTP code for the request's own user elevates the request's own session.
async fn mfa_challenge(
    State(state): State<AppState>,
    session: Session,
    Params(params): Params,
) -> Result<Response> {
    let code = params.get("code").cloned().unwrap_or_default();
    let Some(user) = current_user::<User>(state.repo(), &session).await? else {
        return Err(Error::unauthorized("log in first"));
    };
    let secret = Config::for_test().secret_key_base;
    if verify_and_consume_totp_code::<User>(state.repo(), &[&secret], user.id, &code).await? {
        let user = state.repo().fetch_or_404::<User>(user.id).await?;
        elevate_session(&session, &user);
        Ok(redirect_with_flash(
            &session,
            "/secure",
            Flash::Success,
            "verified",
        ))
    } else {
        Err(Error::unauthorized("wrong code"))
    }
}

async fn logout(session: Session) -> Response {
    session.log_out();
    redirect_with_flash(&session, "/", Flash::Success, "bye")
}

struct PostsController;

impl Controller for PostsController {
    fn base_path() -> &'static str {
        "/posts"
    }

    async fn create(conn: Conn) -> Result<Response> {
        let actor = actor_from_session_checked(conn.session(), conn.state()).await;
        let post = conn
            .repo()
            .as_actor(actor)
            .create::<Post>(conn.params())
            .await?;
        Ok(conn.redirect_flash(&format!("/posts/{}", post.id), Flash::Success, "created"))
    }

    async fn show(conn: Conn) -> Result<Response> {
        let actor = actor_from_session_checked(conn.session(), conn.state()).await;
        let post = conn
            .repo()
            .as_actor(actor)
            .fetch_or_404::<Post>(conn.id_for::<Post>()?)
            .await?;
        let comments = conn
            .repo()
            .query::<Comment>()
            .filter(Comment::POST_ID.eq(post.id))
            .all()
            .await?;
        Ok(form_page(
            conn.session(),
            &format!(
                "{}|{}|comments={}",
                post.title,
                post.author_id,
                comments.len()
            ),
        ))
    }

    async fn update(conn: Conn) -> Result<Response> {
        let actor = actor_from_session_checked(conn.session(), conn.state()).await;
        let post = conn
            .repo()
            .as_actor(actor)
            .update::<Post>(conn.id_for::<Post>()?, conn.params())
            .await?;
        Ok(conn.redirect_flash(&format!("/posts/{}", post.id), Flash::Success, "updated"))
    }

    async fn destroy(conn: Conn) -> Result<Response> {
        let actor = actor_from_session_checked(conn.session(), conn.state()).await;
        if !conn
            .repo()
            .as_actor(actor)
            .destroy::<Post>(conn.id_for::<Post>()?)
            .await?
        {
            return Err(Error::not_found("no such post"));
        }
        Ok(conn.redirect_flash("/", Flash::Success, "deleted"))
    }
}

/// `POST /posts/{id}/comments`: a comment on a post the caller can see.
async fn add_comment(conn: Conn) -> Result<Response> {
    let actor = actor_from_session_checked(conn.session(), conn.state()).await;
    let post = conn
        .repo()
        .as_actor(actor)
        .fetch_or_404::<Post>(conn.id_for::<Post>()?)
        .await?;
    let body = conn.params().get("body").unwrap_or_default().to_string();
    conn.repo()
        .create_with::<Comment>(
            Changeset::new()
                .put(Comment::BODY, body)
                .put(Comment::POST_ID, post.id),
        )
        .await?;
    Ok(conn.redirect_flash(&format!("/posts/{}", post.id), Flash::Success, "commented"))
}

// --- live view and channel, both under the `user:{id}` rule ------------------------------

/// `user:{id}` is only for the user it names; every other topic is public.
fn own_user_topics_only(actor: &Actor, topic: &str) -> bool {
    match topic.strip_prefix("user:") {
        Some(id) => matches!(actor.user_any_id(), Some(me) if id.parse::<AnyId>() == Ok(me)),
        None => true,
    }
}

struct Channels;

impl ChannelPolicy for Channels {
    fn authorize(&self, actor: &Actor, topic: &str, _action: ChannelAction) -> bool {
        own_user_topics_only(actor, topic)
    }
}

/// Subscribes to the viewer's own `user:{id}` topic and to somebody else's, and renders how
/// many subscriptions the policy let through.
#[derive(Default)]
struct Feed {
    subscribed: usize,
}

#[onrush::live::async_trait]
impl LiveView for Feed {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        if let Some(me) = socket.actor().user_any_id() {
            socket.subscribe(&format!("user:{me}"));
        }
        socket.subscribe(&format!("user:{FOREIGN}"));
        self.subscribed = socket.subscription_count();
    }
    fn render(&self) -> String {
        format!("<div>subscribed={}</div>", self.subscribed)
    }
}

// --- booting the app ------------------------------------------------------------------------

struct App {
    state: AppState,
    router: Router,
    addr: SocketAddr,
}

impl App {
    fn client(&self) -> TestClient {
        TestClient::from_final(self.router.clone(), self.state.clone())
    }
}

fn whoami_tool() -> ToolDef {
    ToolDef::from_handler(
        "whoami",
        "Report the caller",
        json!({ "type": "object" }),
        |ctx, _args| async move {
            Ok(ToolResult::json(json!({
                "user": ctx.actor().user_any_id().map(|id| id.to_string()),
            })))
        },
    )
}

/// Connects, drops the app's tables so the run starts empty, creates them, and serves the app
/// on an ephemeral port (the sockets need a real listener; HTTP goes through `oneshot`).
async fn boot(url: &str) -> App {
    let repo = Repo::builder()
        .register::<User>()
        .register::<Post>()
        .register::<Comment>()
        .register::<ApiToken>()
        .register::<RecoveryCode>();
    #[cfg(feature = "auth-passkeys")]
    let repo = repo.register::<Passkey>();
    let repo = repo.connect(url).await.unwrap_or_else(|e| {
        panic!("could not connect to {url} (PostgreSQL needs `--features postgres`): {e}")
    });
    for table in TABLES {
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement(format!("DROP TABLE IF EXISTS {table}"))
            .exec(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("DROP TABLE {table}: {e}"));
    }
    repo.sync_schema().await.unwrap();

    let state = AppState::new(&Config::for_test(), repo, PubSub::new())
        .manage(SessionRevocationVerifier::<User>::shared())
        .manage(Arc::new(ApiTokenVerifier::<ApiToken>::new()) as SharedBearerVerifier);

    let registry = LiveRegistry::new()
        .topic_policy(
            |actor: &Actor, topic: &str, _action: onrush::live::TopicAction| {
                own_user_topics_only(actor, topic)
            },
        )
        .register::<Feed>("feed");

    let html = Router::new()
        .route("/", get(home))
        .route("/me", get(me))
        .route("/register", post(register))
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/secure", get(secure))
        .route("/mfa/challenge", post(mfa_challenge))
        .route("/posts/{id}/comments", post(add_comment))
        .resources::<PostsController>()
        .merge(onrush::live::server::routes(registry))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let api = JsonApi::new()
        .resource::<Post>("/api/posts")
        .into_router()
        .layer(from_fn_with_state(state.clone(), api_pipeline));
    let mcp = Mcp::new("k12").resource::<Post>().routes("/mcp");
    let mcp_oauth = Mcp::new("k12-oauth")
        .add_tool(whoami_tool())
        .resource::<Post>()
        .oauth(
            OAuth::builtin()
                .require_scope("mcp:read")
                .client(OAUTH_CLIENT, [OAUTH_REDIRECT]),
        )
        .routes("/mcp/oauth");
    let channels = onrush::channels::routes("/channels/websocket")
        .layer(Extension(onrush::channels::policy::shared(Channels)));

    let router = html
        .merge(api)
        .merge(mcp)
        .merge(mcp_oauth)
        .merge(channels)
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn({
        let router = router.clone();
        async move {
            onrush::web::axum::serve(listener, router).await.unwrap();
        }
    });
    App {
        state,
        router,
        addr,
    }
}

// --- helpers ----------------------------------------------------------------------------------

/// Visits `/` so the client holds a CSRF token for its current session.
async fn refresh_csrf(client: &TestClient) -> String {
    client.get("/").await.assert_ok();
    client
        .csrf_token()
        .expect("the home page carries the CSRF token")
}

fn id_in(location: &str) -> Uuid {
    location
        .rsplit('/')
        .next()
        .unwrap()
        .parse()
        .expect("a uuid path segment")
}

async fn sign_up(client: &TestClient, email: &str) -> Uuid {
    let resp = client
        .post_form("/register", &[("email", email), ("password", PASSWORD)])
        .await;
    assert_eq!(resp.status(), 303, "{}", resp.text());
    let me = client.get("/me").await;
    me.text()
        .parse()
        .expect("signed up, so /me is the user's uuid")
}

async fn log_in(client: &TestClient, email: &str) {
    let resp = client
        .post_form("/login", &[("email", email), ("password", PASSWORD)])
        .await;
    assert_eq!(resp.status(), 303, "{}", resp.text());
}

/// The CSRF header a cookie-authenticated API request carries.
fn csrf_header(csrf: &str) -> [(&'static str, String); 1] {
    [("x-csrf-token", csrf.to_string())]
}

async fn send_json(
    client: &TestClient,
    method: &str,
    path: &str,
    extra: &[(&str, String)],
    body: Option<Value>,
) -> TestResponse {
    let mut headers: Vec<(&str, &str)> = vec![("content-type", "application/json")];
    headers.extend(extra.iter().map(|(k, v)| (*k, v.as_str())));
    client
        .request(
            method,
            path,
            &headers,
            body.map(|b| b.to_string()).unwrap_or_default(),
        )
        .await
}

/// One MCP JSON-RPC call over the app's router. `extra` carries the cookie jar's sibling, an
/// `Authorization` header.
async fn mcp_call(
    client: &TestClient,
    path: &str,
    extra: &[(&str, String)],
    method: &str,
    mut params: Value,
) -> Value {
    params["_meta"] = onrush::mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let mut headers: Vec<(&str, String)> = onrush::mcp::standard_headers(&body);
    headers.extend(extra.iter().map(|(k, v)| (*k, v.clone())));
    let mut refs: Vec<(&str, &str)> = vec![("content-type", "application/json")];
    refs.extend(headers.iter().map(|(k, v)| (*k, v.as_str())));
    let resp = client.request("POST", path, &refs, body.to_string()).await;
    assert_eq!(resp.status(), 200, "{}", resp.text());
    resp.json()["result"].clone()
}

async fn tool(
    client: &TestClient,
    path: &str,
    extra: &[(&str, String)],
    name: &str,
    args: Value,
) -> Value {
    mcp_call(
        client,
        path,
        extra,
        "tools/call",
        json!({ "name": name, "arguments": args }),
    )
    .await
}

// --- the surfaces ---------------------------------------------------------------------------

/// Step 2 and the HTML half of step 3.
async fn html_surface(app: &App, a: &TestClient, b: &TestClient, alice: Uuid) -> Uuid {
    refresh_csrf(a).await;
    let created = a
        .post_form("/posts", &[("title", "Hello"), ("body", "World")])
        .await;
    assert_eq!(created.status(), 303, "{}", created.text());
    let id = id_in(created.redirect_target().unwrap());

    // The owner column was stamped from the session, not from the form.
    let row = app.state.repo().fetch::<Post>(id).await.unwrap().unwrap();
    assert_eq!(row.author_id, alice);
    let forged = a
        .post_form(
            "/posts",
            &[("title", "Forged"), ("body", "x"), ("author_id", FOREIGN)],
        )
        .await;
    let forged_id = id_in(forged.redirect_target().unwrap());
    assert_eq!(
        app.state
            .repo()
            .fetch::<Post>(forged_id)
            .await
            .unwrap()
            .unwrap()
            .author_id,
        alice
    );

    let shown = a.get(&format!("/posts/{id}")).await;
    shown.assert_ok().assert_text_contains("Hello");
    assert!(shown.text().contains(&alice.to_string()));

    // A comment, keyed by a plain Uuid, belonging to the post.
    let commented = a
        .post_form(&format!("/posts/{id}/comments"), &[("body", "first")])
        .await;
    assert_eq!(commented.status(), 303, "{}", commented.text());
    a.get(&format!("/posts/{id}"))
        .await
        .assert_text_contains("comments=1");

    // The second user gets a 404 for every verb.
    refresh_csrf(b).await;
    b.get(&format!("/posts/{id}")).await.assert_status(404);
    for method in ["put", "delete"] {
        let r = b
            .submit(method, &format!("/posts/{id}"), &[("title", "Mine now")])
            .await;
        r.assert_status(404);
    }
    b.post_form(&format!("/posts/{id}/comments"), &[("body", "nope")])
        .await
        .assert_status(404);
    // None of that touched the row: the title is still the owner's, and the post is still there.
    let intact = app.state.repo().fetch::<Post>(id).await.unwrap().unwrap();
    assert_eq!(intact.title, "Hello");
    let reread = a.get(&format!("/posts/{id}")).await;
    reread.assert_ok().assert_text_contains("Hello");
    assert!(!reread.text().contains("Mine now"));

    let updated = a
        .submit("put", &format!("/posts/{id}"), &[("title", "Renamed")])
        .await;
    assert_eq!(updated.status(), 303, "{}", updated.text());
    a.get(&format!("/posts/{id}"))
        .await
        .assert_text_contains("Renamed");

    let doomed = id_in(
        a.post_form("/posts", &[("title", "Doomed"), ("body", "x")])
            .await
            .redirect_target()
            .unwrap(),
    );
    let deleted = a.submit("delete", &format!("/posts/{doomed}"), &[]).await;
    assert_eq!(deleted.status(), 303, "{}", deleted.text());
    a.get(&format!("/posts/{doomed}")).await.assert_status(404);
    id
}

/// The JSON half of step 3: a session cookie, the CSRF header, and a 404 for the other user.
async fn json_surface(a: &TestClient, b: &TestClient, alice: Uuid) {
    let csrf_a = refresh_csrf(a).await;
    let csrf_b = refresh_csrf(b).await;
    let (auth_a, auth_b) = (csrf_header(&csrf_a), csrf_header(&csrf_b));

    let created = send_json(
        a,
        "POST",
        "/api/posts",
        &auth_a,
        Some(json!({"title": "From JSON", "body": "b"})),
    )
    .await;
    assert_eq!(created.status(), 201, "{}", created.text());
    let body = created.json();
    assert_eq!(body["author_id"], alice.to_string());
    let id = body["id"].as_str().unwrap().to_string();
    id.parse::<Uuid>().expect("the id is a uuid string");

    let shown = send_json(a, "GET", &format!("/api/posts/{id}"), &[], None).await;
    assert_eq!(shown.status(), 200);
    assert_eq!(shown.json()["title"], "From JSON");

    for (method, payload) in [
        ("GET", None),
        ("PATCH", Some(json!({"title": "Stolen"}))),
        ("DELETE", None),
    ] {
        let r = send_json(b, method, &format!("/api/posts/{id}"), &auth_b, payload).await;
        assert_eq!(r.status(), 404, "{method} as the second user");
    }
    // The refused PATCH and DELETE left the row unchanged.
    let intact = send_json(a, "GET", &format!("/api/posts/{id}"), &[], None).await;
    assert_eq!(intact.status(), 200, "{}", intact.text());
    assert_eq!(intact.json()["title"], "From JSON");

    let patched = send_json(
        a,
        "PATCH",
        &format!("/api/posts/{id}"),
        &auth_a,
        Some(json!({"title": "Patched"})),
    )
    .await;
    assert_eq!(patched.status(), 200, "{}", patched.text());
    assert_eq!(patched.json()["title"], "Patched");

    let deleted = send_json(a, "DELETE", &format!("/api/posts/{id}"), &auth_a, None).await;
    assert!(
        matches!(deleted.status().as_u16(), 200 | 204),
        "{}",
        deleted.text()
    );
    assert_eq!(
        send_json(a, "GET", &format!("/api/posts/{id}"), &[], None)
            .await
            .status(),
        404
    );
}

/// The MCP half of step 3: the CRUD tools, run as the session's actor.
async fn mcp_surface(a: &TestClient, b: &TestClient, alice: Uuid) {
    let created = tool(
        a,
        "/mcp",
        &[],
        "post_create",
        json!({"title": "From MCP", "body": "b"}),
    )
    .await;
    assert_eq!(created["isError"], false, "{created}");
    assert_eq!(created["structuredContent"]["author_id"], alice.to_string());
    let id = created["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    id.parse::<Uuid>().expect("the id is a uuid string");

    let shown = tool(a, "/mcp", &[], "post_show", json!({"id": id})).await;
    assert_eq!(shown["structuredContent"]["title"], "From MCP");

    for (name, args) in [
        ("post_show", json!({"id": id})),
        ("post_update", json!({"id": id, "title": "Stolen"})),
        ("post_destroy", json!({"id": id})),
    ] {
        let r = tool(b, "/mcp", &[], name, args).await;
        assert_eq!(r["isError"], true, "{name} as the second user: {r}");
    }
    // The refused update and destroy left the row unchanged.
    let intact = tool(a, "/mcp", &[], "post_show", json!({"id": id})).await;
    assert_eq!(intact["isError"], false, "{intact}");
    assert_eq!(intact["structuredContent"]["title"], "From MCP");

    let updated = tool(
        a,
        "/mcp",
        &[],
        "post_update",
        json!({"id": id, "title": "Updated"}),
    )
    .await;
    assert_eq!(updated["structuredContent"]["title"], "Updated");
    let gone = tool(a, "/mcp", &[], "post_destroy", json!({"id": id})).await;
    assert_eq!(gone["isError"], false, "{gone}");
    let after = tool(a, "/mcp", &[], "post_show", json!({"id": id})).await;
    assert_eq!(after["isError"], true);
}

/// Step 4: an API token authenticates JSON as its user, and is nobody else's key.
async fn bearer_surface(app: &App, alice: Uuid, bob: Uuid, post: Uuid) -> String {
    let token_for = |user: Uuid| {
        let repo = app.state.repo().clone();
        async move {
            let (token, digest) = generate_token();
            repo.create_with::<ApiToken>(
                Changeset::new()
                    .put(ApiToken::USER_ID, user)
                    .put(ApiToken::TOKEN_DIGEST, digest),
            )
            .await
            .unwrap();
            token
        }
    };
    let (alice_token, bob_token) = (token_for(alice).await, token_for(bob).await);
    let anon = app.client();
    let get = |token: String| {
        let anon = &anon;
        async move {
            anon.request(
                "GET",
                &format!("/api/posts/{post}"),
                &[("authorization", &format!("Bearer {token}"))],
                "",
            )
            .await
        }
    };
    let ok = get(alice_token.clone()).await;
    assert_eq!(ok.status(), 200, "{}", ok.text());
    assert_eq!(ok.json()["author_id"], alice.to_string());
    assert_eq!(
        get(bob_token).await.status(),
        404,
        "another user's token cannot see it"
    );
    // An unknown token and no token at all are both anonymous, which an actor-aware resource
    // answers as it answers a stranger: not found.
    assert_eq!(get("rush_not_a_token".into()).await.status(), 404);
    assert_eq!(
        anon.request("GET", &format!("/api/posts/{post}"), &[], "")
            .await
            .status(),
        404
    );
    alice_token
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn ws_connect(app: &App, path: &str, client: &TestClient) -> Ws {
    let mut request = format!("ws://{}{path}", app.addr)
        .into_client_request()
        .unwrap();
    let name = cookie_name(false);
    let cookie = format!("{name}={}", client.cookie(name).expect("a session cookie"));
    request
        .headers_mut()
        .insert("Cookie", cookie.parse().unwrap());
    tokio_tungstenite::connect_async(request)
        .await
        .expect("ws upgrade")
        .0
}

async fn ws_json(ws: &mut Ws) -> Value {
    loop {
        let msg = timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("a frame within the timeout")
            .expect("the stream is open")
            .expect("a good frame");
        match msg {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

async fn ws_close_code(ws: &mut Ws) -> Option<u16> {
    loop {
        let next = timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("the socket should have been closed by now");
        match next {
            Some(Ok(Message::Close(frame))) => return frame.map(|f| u16::from(f.code)),
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return None,
        }
    }
}

async fn ws_send(ws: &mut Ws, frame: Value) {
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

/// Steps 5 and 6: a channel and a live view under the `user:{id}` rule, each with a join that is
/// allowed and one that is refused; then a revocation that closes both and kills the cookie and
/// the token.
async fn sockets_and_revocation(app: &App, a: &TestClient, alice: Uuid, alice_token: &str) {
    let csrf = refresh_csrf(a).await;

    let mut channel = ws_connect(app, "/channels/websocket", a).await;
    ws_send(
        &mut channel,
        json!({"type": "join", "ref": "1", "topic": format!("user:{alice}"), "csrf": csrf}),
    )
    .await;
    assert_eq!(ws_json(&mut channel).await["type"], "joined");
    ws_send(
        &mut channel,
        json!({"type": "join", "ref": "2", "topic": format!("user:{FOREIGN}"), "csrf": csrf}),
    )
    .await;
    assert_eq!(ws_json(&mut channel).await["type"], "error");

    let mut live = ws_connect(app, "/live/websocket", a).await;
    ws_send(
        &mut live,
        json!({"t": "join", "ref": "1", "view": "feed", "csrf": csrf}),
    )
    .await;
    let frame = ws_json(&mut live).await;
    assert_eq!(frame["t"], "render", "{frame}");
    // Two subscriptions were attempted; the policy let only the viewer's own through.
    assert!(
        frame["html"].as_str().unwrap().contains("subscribed=1"),
        "{frame}"
    );

    // The token is a separate credential from the session.
    let anon = app.client();
    let bearer = format!("Bearer {alice_token}");
    assert_eq!(
        anon.request("GET", "/api/posts", &[("authorization", &bearer)], "")
            .await
            .status(),
        200
    );

    revoke_credentials::<User, ApiToken>(&app.state, alice)
        .await
        .unwrap();

    assert_eq!(ws_close_code(&mut channel).await, Some(4401));
    assert_eq!(ws_close_code(&mut live).await, Some(4401));
    assert_eq!(
        a.get("/me").await.text(),
        "anonymous",
        "the cookie is revoked"
    );
    assert_eq!(
        anon.request("GET", "/api/posts", &[("authorization", &bearer)], "")
            .await
            .status(),
        401
    );
}

fn totp_code(secret_base32: &str, step: u64) -> String {
    let key = data_encoding::BASE32_NOPAD
        .decode(secret_base32.as_bytes())
        .unwrap();
    let mut mac = <Hmac<sha1::Sha1> as KeyInit>::new_from_slice(&key).unwrap();
    mac.update(&step.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = (hash[hash.len() - 1] & 0x0f) as usize;
    let bin = ((u32::from(hash[offset]) & 0x7f) << 24)
        | (u32::from(hash[offset + 1]) << 16)
        | (u32::from(hash[offset + 2]) << 8)
        | u32::from(hash[offset + 3]);
    format!("{:06}", bin % 1_000_000)
}

fn now_step() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / 30
}

/// Step 7: TOTP enrollment and a challenge on a uuid user, then (with passkeys) the last-factor
/// guard on its passkeys.
async fn mfa_and_passkeys(app: &App, a: &TestClient, alice: Uuid) {
    let repo = app.state.repo();
    let secret = Config::for_test().secret_key_base;
    let enrollment =
        begin_enrollment::<User>(repo, &secret, alice, PASSWORD, "k12", "alice@example.test")
            .await
            .unwrap();
    let step = now_step();
    // The first factor of the account: no elevation is needed. An app with passkeys passes
    // `passkey::has_passkey_in_tx` as the other factor.
    let codes = match confirm_enrollment::<User, RecoveryCode, _>(
        repo,
        &[&secret],
        alice,
        &totp_code(&enrollment.secret_base32, step),
        false,
        async |_| Ok(false),
    )
    .await
    .unwrap()
    {
        ConfirmOutcome::Confirmed {
            codes,
            first_factor: true,
        } => codes,
        other => panic!("the first code confirms the factor: {other:?}"),
    };
    assert!(!codes.is_empty());

    // The challenge, over HTTP: logged in but not elevated is a 303 to the challenge page; a wrong
    // code is refused; the right one elevates this session, and `RequireMfa<User>` then lets it in.
    let before = a.get("/secure").await;
    assert_eq!(before.status(), 303, "{}", before.text());
    assert_eq!(before.redirect_target(), Some("/mfa/challenge"));
    let wrong = a.post_form("/mfa/challenge", &[("code", "000000")]).await;
    assert_eq!(wrong.status(), 401, "{}", wrong.text());
    assert_eq!(a.get("/secure").await.status(), 303);
    let code = totp_code(&enrollment.secret_base32, step + 1);
    let passed = a.post_form("/mfa/challenge", &[("code", &code)]).await;
    assert_eq!(passed.status(), 303, "{}", passed.text());
    let after = a.get("/secure").await;
    assert_eq!(after.status(), 200, "{}", after.text());
    assert_eq!(after.text(), alice.to_string());
    assert!(
        !verify_and_consume_totp_code::<User>(repo, &[&secret], alice, &code)
            .await
            .unwrap(),
        "a code is single-use"
    );
    // A recovery code is the fallback factor, also single-use.
    assert!(
        consume_recovery_code::<RecoveryCode>(repo, alice, &codes[0])
            .await
            .unwrap()
    );
    assert!(
        !consume_recovery_code::<RecoveryCode>(repo, alice, &codes[0])
            .await
            .unwrap()
    );

    #[cfg(feature = "auth-passkeys")]
    passkeys(app, alice).await;
}

/// Step 7b (only with `--features auth-passkeys`, CI's passkeys lane): the guard refuses to
/// remove the last factor, unless TOTP is confirmed on the locked user row.
#[cfg(feature = "auth-passkeys")]
async fn passkeys(app: &App, alice: Uuid) {
    let repo = app.state.repo();
    let user = repo.fetch_or_404::<User>(alice).await.unwrap();
    let confirmed = user.totp_verified_at();
    assert!(confirmed.is_some());
    let set_totp = |verified_at: Option<i64>| {
        let repo = repo.clone();
        let secret = user.totp_secret_encrypted.clone();
        async move {
            repo.update_with::<User>(
                alice,
                Changeset::new()
                    .put(User::TOTP_SECRET_ENCRYPTED, verified_at.and(secret))
                    .put(User::TOTP_VERIFIED_AT, verified_at),
            )
            .await
            .unwrap();
        }
    };
    let seed = |credential: &'static str| {
        let repo = repo.clone();
        async move {
            repo.create_with::<Passkey>(
                Changeset::new()
                    .put(Passkey::USER_ID, alice)
                    .put(Passkey::CREDENTIAL_ID, credential)
                    .put(Passkey::CREDENTIAL_STATE, "{}")
                    .put(Passkey::NICKNAME, "key")
                    .put(Passkey::CREATED_AT, 0i64),
            )
            .await
            .unwrap()
        }
    };
    let (first, second) = (seed("k12-cred-1").await, seed("k12-cred-2").await);
    // Without TOTP, the passkeys are the only factors.
    set_totp(None).await;
    assert!(
        remove_unless_last_factor::<User, Passkey>(repo, alice, first.id)
            .await
            .unwrap()
    );
    assert!(
        !remove_unless_last_factor::<User, Passkey>(repo, alice, second.id)
            .await
            .unwrap(),
        "the last passkey stays when it is the only factor"
    );
    assert!(repo.fetch::<Passkey>(second.id).await.unwrap().is_some());
    set_totp(confirmed).await;
    assert!(
        remove_unless_last_factor::<User, Passkey>(repo, alice, second.id)
            .await
            .unwrap()
    );
}

fn query_param(location: &str, key: &str) -> Option<String> {
    let query = location.split_once('?')?.1;
    serde_urlencoded::from_str::<Vec<(String, String)>>(query)
        .ok()?
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

/// Step 8: the built-in authorization server, then the MCP tools as the token's user.
async fn oauth(app: &App, a: &TestClient, alice: Uuid) {
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(PKCE_VERIFIER.as_bytes()));
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", OAUTH_CLIENT),
        ("redirect_uri", OAUTH_REDIRECT),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "mcp:read mcp:write"),
        ("state", "xyz"),
    ])
    .unwrap();

    // Anonymous: sent to log in. Logged in: a code comes back on the redirect.
    app.client()
        .get(&format!("/authorize?{query}"))
        .await
        .assert_status(302);
    let authorized = a.get(&format!("/authorize?{query}")).await;
    assert_eq!(authorized.status(), 302);
    let code =
        query_param(authorized.redirect_target().unwrap(), "code").expect("a code on the redirect");

    let form = serde_urlencoded::to_string([
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", OAUTH_REDIRECT),
        ("client_id", OAUTH_CLIENT),
        ("code_verifier", PKCE_VERIFIER),
    ])
    .unwrap();
    let anon = app.client();
    let token = anon
        .request(
            "POST",
            "/token",
            &[("content-type", "application/x-www-form-urlencoded")],
            form.clone(),
        )
        .await;
    assert_eq!(token.status(), 200, "{}", token.text());
    let access = token.json()["access_token"].as_str().unwrap().to_string();
    // A code is single-use.
    let replay = anon
        .request(
            "POST",
            "/token",
            &[("content-type", "application/x-www-form-urlencoded")],
            form,
        )
        .await;
    assert!(replay.status().is_client_error(), "{}", replay.status());

    let bearer = [("authorization", format!("Bearer {access}"))];
    let who = tool(&anon, "/mcp/oauth", &bearer, "whoami", json!({})).await;
    assert_eq!(who["structuredContent"]["user"], alice.to_string());
    // The CRUD tools run as that user too: the owner is stamped from the token.
    let created = tool(
        &anon,
        "/mcp/oauth",
        &bearer,
        "post_create",
        json!({"title": "Via OAuth", "body": "b"}),
    )
    .await;
    assert_eq!(created["isError"], false, "{created}");
    assert_eq!(created["structuredContent"]["author_id"], alice.to_string());
    // No token, no tools.
    let denied = anon
        .request(
            "POST",
            "/mcp/oauth",
            &[("content-type", "application/json")],
            "{}",
        )
        .await;
    assert_eq!(denied.status(), 401);
}

/// The whole flow against `url`.
async fn run(url: &str) {
    let app = boot(url).await;
    let (a, b) = (app.client(), app.client());

    // 1. sign up and log in.
    refresh_csrf(&a).await;
    refresh_csrf(&b).await;
    let alice = sign_up(&a, "alice@example.test").await;
    let bob = sign_up(&b, "bob@example.test").await;
    assert_ne!(alice, bob);
    a.post_form("/logout", &[]).await;
    assert_eq!(a.get("/me").await.text(), "anonymous");
    let wrong = a
        .post_form(
            "/login",
            &[("email", "alice@example.test"), ("password", "wrong")],
        )
        .await;
    assert_eq!(wrong.status(), 401);
    log_in(&a, "alice@example.test").await;
    assert_eq!(a.get("/me").await.text(), alice.to_string());

    // 2 and 3.
    let post = html_surface(&app, &a, &b, alice).await;
    json_surface(&a, &b, alice).await;
    mcp_surface(&a, &b, alice).await;

    // 4 to 6.
    let token = bearer_surface(&app, alice, bob, post).await;
    sockets_and_revocation(&app, &a, alice, &token).await;

    // After a revocation the user logs in again and gets a working session at the new version.
    log_in(&a, "alice@example.test").await;
    assert_eq!(a.get("/me").await.text(), alice.to_string());

    // 7 and 8.
    mfa_and_passkeys(&app, &a, alice).await;
    oauth(&app, &a, alice).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn uuid_app_end_to_end_on_sqlite() {
    run("sqlite::memory:").await;
}

/// The same flow on PostgreSQL: `TEST_DATABASE_URL=postgres://… cargo test -p onrush --features
/// postgres --test uuid_app -- --ignored`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: set TEST_DATABASE_URL and build with --features postgres"]
async fn uuid_app_end_to_end_on_postgres() {
    let url =
        std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL names a PostgreSQL database");
    assert!(url.starts_with("postgres"), "not a PostgreSQL url: {url}");
    run(&url).await;
}
