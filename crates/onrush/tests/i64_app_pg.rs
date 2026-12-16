//! K12: the i64 canaries. An app that keeps `#[key] #[auto] id: i64` keeps working, on
//! PostgreSQL and (since toasty 0.12, which stores the key in 8 bytes) on SQLite.
//!
//! An i64 `User` and `Post` go through HTML, JSON and MCP CRUD, a login and a bearer token. The
//! user's id is set to 42 so the live values behind the 0.17 goldens can be read back: the
//! session's `"42"`, a signed token's subject (`password_reset:42:…`), the OAuth `sub` `"42"` (and with it the MRTR principal `user:42`, which is
//! `format!("user:{id}")` of that text), and a bearer token that names user 42.
//!
//! The SQLite run is a plain test. The PostgreSQL run is `#[ignore]`d: `TEST_DATABASE_URL=postgres://… cargo test -p onrush
//! --features postgres --test i64_app_pg -- --ignored`. Assertions on error responses are on
//! status and structure, never on the English text.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use onrush::auth::api_token::{ApiTokenRecord, ApiTokenVerifier, generate_token};
use onrush::auth::{
    AuthUser, SessionAuth, SessionRevocationVerifier, authenticate, current_user,
    hash_password_async,
};
use onrush::json::JsonApi;
use onrush::mcp::{Mcp, OAuth, ToolDef, ToolResult, ToolScope};
use onrush::prelude::*;
use onrush::web::authz::SharedBearerVerifier;
use onrush::web::session::{USER_ID_KEY, cookie_name};
use onrush_test::TestClient;
use serde_json::Value;
use sha2::{Digest, Sha256};

const PASSWORD: &str = "correct horse battery staple";
const OAUTH_CLIENT: &str = "k12-i64-client";
const OAUTH_REDIRECT: &str = "https://app.example/callback";
const PKCE_VERIFIER: &str = "k12-pkce-verifier-0123456789-abcdefghijklmnop";
/// The id the user is moved to, so the goldens' `42` can be read back.
const USER_ID: i64 = 42;

#[derive(Clone, toasty::Model, Resource)]
#[table = "k12i_users"]
struct User {
    #[key]
    #[auto]
    id: i64,
    #[unique]
    #[rush(required)]
    email: String,
    #[rush(private)]
    password_hash: String,
    #[rush(private)]
    auth_version: Option<i64>,
}

impl AuthUser for User {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "k12i_posts"]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required, min_length = 3, max_length = 140)]
    title: String,
    #[rush(required)]
    body: String,
    #[rush(actor)]
    author_id: i64,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "k12i_api_tokens"]
struct ApiToken {
    #[key]
    #[auto]
    id: i64,
    #[rush(private)]
    user_id: i64,
    #[unique]
    #[rush(private)]
    token_digest: String,
    #[rush(private)]
    revoked_at: Option<i64>,
}

impl ApiTokenRecord for ApiToken {
    fn user_id(&self) -> i64 {
        self.user_id
    }
    fn token_digest(&self) -> &str {
        &self.token_digest
    }
    fn revoked_at(&self) -> Option<i64> {
        self.revoked_at
    }
}

const TABLES: &[&str] = &["k12i_api_tokens", "k12i_posts", "k12i_users"];

fn builder() -> onrush::orm::RepoBuilder {
    Repo::builder()
        .register::<User>()
        .register::<Post>()
        .register::<ApiToken>()
}

/// The same app on SQLite: Toasty 0.12 stores an `#[auto] i64` key in 8 bytes there.
#[tokio::test(flavor = "multi_thread")]
async fn i64_app_end_to_end_on_sqlite() {
    run("sqlite::memory:").await;
}

// --- the app --------------------------------------------------------------------------------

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
        // `conn.id()` is still the i64 reader, and a uuid segment is a 404 there.
        let post = conn
            .repo()
            .as_actor(actor)
            .fetch_or_404::<Post>(conn.id()?)
            .await?;
        Ok(form_page(
            conn.session(),
            &format!("{}|{}", post.title, post.author_id),
        ))
    }

    async fn update(conn: Conn) -> Result<Response> {
        let actor = actor_from_session_checked(conn.session(), conn.state()).await;
        let post = conn
            .repo()
            .as_actor(actor)
            .update::<Post>(conn.id()?, conn.params())
            .await?;
        Ok(conn.redirect_flash(&format!("/posts/{}", post.id), Flash::Success, "updated"))
    }

    async fn destroy(conn: Conn) -> Result<Response> {
        let actor = actor_from_session_checked(conn.session(), conn.state()).await;
        if !conn
            .repo()
            .as_actor(actor)
            .destroy::<Post>(conn.id()?)
            .await?
        {
            return Err(Error::not_found("no such post"));
        }
        Ok(conn.redirect_flash("/", Flash::Success, "deleted"))
    }
}

/// Reports the caller's id as the framework's kind-agnostic text, and as the i64 reader sees it.
fn whoami_tool() -> ToolDef {
    ToolDef::from_handler(
        "whoami",
        "Report the caller",
        json!({ "type": "object" }),
        |ctx, _args| async move {
            let actor = ctx.actor();
            // The MRTR principal is observable: a minted requestState carries it in the clear.
            let state = ctx.mint_request_state(json!({})).expect("mint");
            Ok(ToolResult::json(json!({
                "any": actor.user_any_id().map(|id| id.to_string()),
                "i64": actor.user_id_as::<i64>(),
                "state": state,
            })))
        },
    )
    // A read: a token with only `mcp:read` calls it.
    .with_scope(ToolScope::Read)
}

struct App {
    state: AppState,
    router: Router,
}

impl App {
    fn client(&self) -> TestClient {
        TestClient::from_final(self.router.clone(), self.state.clone())
    }
}

async fn boot(url: &str) -> App {
    let repo = builder().connect(url).await.unwrap_or_else(|e| {
        panic!("could not connect to {url} (needs `--features postgres`): {e}")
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
    let html = Router::new()
        .route("/", get(home))
        .route("/me", get(me))
        .route("/login", post(login))
        .resources::<PostsController>()
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let api = JsonApi::new()
        .resource::<Post>("/api/posts")
        .into_router()
        .layer(from_fn_with_state(state.clone(), api_pipeline));
    let mcp = Mcp::new("k12-i64").resource::<Post>().routes("/mcp");
    let mcp_oauth = Mcp::new("k12-i64-oauth")
        .add_tool(whoami_tool())
        .oauth(
            OAuth::builtin()
                .require_scope("mcp:read")
                .client(OAUTH_CLIENT, [OAUTH_REDIRECT]),
        )
        .routes("/mcp/oauth");
    let router = html
        .merge(api)
        .merge(mcp)
        .merge(mcp_oauth)
        .with_state(state.clone());
    App { state, router }
}

async fn exec(app: &App, sql: &str) {
    let mut conn = app.state.repo().db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// A user, moved to id 42 so the goldens' `"42"` can be read back.
async fn make_user(app: &App, email: &str, id: i64) {
    let user = app
        .state
        .repo()
        .create_with::<User>(Changeset::new().put(User::EMAIL, email).put(
            User::PASSWORD_HASH,
            hash_password_async(PASSWORD).await.unwrap(),
        ))
        .await
        .unwrap();
    exec(
        app,
        &format!("UPDATE k12i_users SET id = {id} WHERE id = {}", user.id),
    )
    .await;
}

async fn refresh_csrf(client: &TestClient) -> String {
    client.get("/").await.assert_ok();
    client
        .csrf_token()
        .expect("the home page carries the CSRF token")
}

async fn log_in(client: &TestClient, email: &str) {
    refresh_csrf(client).await;
    let resp = client
        .post_form("/login", &[("email", email), ("password", PASSWORD)])
        .await;
    assert_eq!(resp.status(), 303, "{}", resp.text());
}

async fn send_json(
    client: &TestClient,
    method: &str,
    path: &str,
    extra: &[(&str, String)],
    body: Option<Value>,
) -> onrush_test::TestResponse {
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

async fn tool(
    client: &TestClient,
    path: &str,
    extra: &[(&str, String)],
    name: &str,
    args: Value,
) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": name, "arguments": args, "_meta": onrush::mcp::request_meta() } });
    let std_headers = onrush::mcp::standard_headers(&body);
    let mut headers: Vec<(&str, &str)> = vec![("content-type", "application/json")];
    headers.extend(std_headers.iter().map(|(k, v)| (*k, v.as_str())));
    headers.extend(extra.iter().map(|(k, v)| (*k, v.as_str())));
    let resp = client
        .request("POST", path, &headers, body.to_string())
        .await;
    assert_eq!(resp.status(), 200, "{}", resp.text());
    resp.json()["result"].clone()
}

fn claims_of(credential: &str) -> Value {
    let payload = credential.split_once('.').unwrap().0;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap()
}

fn query_param(location: &str, key: &str) -> Option<String> {
    let query = location.split_once('?')?.1;
    serde_urlencoded::from_str::<Vec<(String, String)>>(query)
        .ok()?
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

async fn run(url: &str) {
    let app = boot(url).await;
    make_user(&app, "alice@example.test", USER_ID).await;
    make_user(&app, "bob@example.test", 43).await;
    let (a, b) = (app.client(), app.client());
    log_in(&a, "alice@example.test").await;
    log_in(&b, "bob@example.test").await;
    assert_eq!(a.get("/me").await.text(), "42");

    // The session cookie holds the decimal text, as v0.17 wrote it.
    let secret = Config::for_test().secret_key_base;
    let cookie = a.cookie(cookie_name(false)).expect("a session cookie");
    assert_eq!(
        Session::verify(&cookie, &secret)
            .get(USER_ID_KEY)
            .as_deref(),
        Some("42")
    );

    // The signed-token subject: a token issued for the PostgreSQL user 42 carries the decimal
    // text in its payload (`purpose:{id}:{exp}:{nonce}`, the 0.17 golden), and reads back as the
    // same i64 and the same row.
    let user = app
        .state
        .repo()
        .fetch::<User>(USER_ID)
        .await
        .unwrap()
        .expect("user 42");
    assert_eq!(user.id, USER_ID);
    let signed =
        onrush::auth::tokens::issue(&secret, "password_reset", user.id, Duration::from_secs(600));
    let payload = signed.split_once('.').unwrap().0;
    let payload = String::from_utf8(URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
    assert!(payload.starts_with("password_reset:42:"), "{payload}");
    let subject = onrush::auth::tokens::verify_as::<i64>(&secret, "password_reset", &signed);
    assert_eq!(subject, Some(42));
    let again = app
        .state
        .repo()
        .fetch::<User>(subject.unwrap())
        .await
        .unwrap()
        .expect("the token names the same user");
    assert_eq!(again.email, user.email);

    // HTML CRUD.
    let csrf = refresh_csrf(&a).await;
    let created = a
        .post_form("/posts", &[("title", "Hello"), ("body", "World")])
        .await;
    assert_eq!(created.status(), 303, "{}", created.text());
    let location = created.redirect_target().unwrap().to_string();
    let id: i64 = location
        .rsplit('/')
        .next()
        .unwrap()
        .parse()
        .expect("an integer path segment");
    let row = app.state.repo().fetch::<Post>(id).await.unwrap().unwrap();
    assert_eq!(
        row.author_id, USER_ID,
        "the owner column is stamped from the session"
    );
    a.get(&location)
        .await
        .assert_ok()
        .assert_text_contains("Hello");
    refresh_csrf(&b).await;
    b.get(&location).await.assert_status(404);
    b.submit("delete", &location, &[]).await.assert_status(404);
    let updated = a.submit("put", &location, &[("title", "Renamed")]).await;
    assert_eq!(updated.status(), 303, "{}", updated.text());
    a.get(&location).await.assert_text_contains("Renamed");
    // A uuid in an integer app is a 404, never a wrong match.
    a.get("/posts/0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60")
        .await
        .assert_status(404);
    let deleted = a.submit("delete", &location, &[]).await;
    assert_eq!(deleted.status(), 303, "{}", deleted.text());
    a.get(&location).await.assert_status(404);

    // JSON CRUD, with integer ids on the wire.
    let hdr = [("x-csrf-token", csrf.clone())];
    let created = send_json(
        &a,
        "POST",
        "/api/posts",
        &hdr,
        Some(json!({"title": "From JSON", "body": "b"})),
    )
    .await;
    assert_eq!(created.status(), 201, "{}", created.text());
    let post = created.json();
    assert_eq!(post["author_id"], USER_ID);
    let jid = post["id"].as_i64().expect("the id is a JSON number");
    let shown = send_json(&a, "GET", &format!("/api/posts/{jid}"), &[], None).await;
    assert_eq!(shown.json()["title"], "From JSON");
    let hdr_b = [("x-csrf-token", b.csrf_token().unwrap())];
    assert_eq!(
        send_json(&b, "GET", &format!("/api/posts/{jid}"), &hdr_b, None)
            .await
            .status(),
        404
    );
    let patched = send_json(
        &a,
        "PATCH",
        &format!("/api/posts/{jid}"),
        &hdr,
        Some(json!({"title": "Patched"})),
    )
    .await;
    assert_eq!(patched.json()["title"], "Patched");

    // MCP CRUD: an integer id is a JSON number, a string is a tool error.
    let created = tool(
        &a,
        "/mcp",
        &[],
        "post_create",
        json!({"title": "From MCP", "body": "b"}),
    )
    .await;
    assert_eq!(created["isError"], false, "{created}");
    assert_eq!(created["structuredContent"]["author_id"], USER_ID);
    let mid = created["structuredContent"]["id"]
        .as_i64()
        .expect("the id is a number");
    assert_eq!(
        tool(&a, "/mcp", &[], "post_show", json!({"id": mid})).await["structuredContent"]["title"],
        "From MCP"
    );
    assert_eq!(
        tool(&b, "/mcp", &[], "post_show", json!({"id": mid})).await["isError"],
        true
    );
    assert_eq!(
        tool(
            &a,
            "/mcp",
            &[],
            "post_show",
            json!({"id": "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60"})
        )
        .await["isError"],
        true
    );
    let updated = tool(
        &a,
        "/mcp",
        &[],
        "post_update",
        json!({"id": mid, "title": "Updated"}),
    )
    .await;
    assert_eq!(updated["isError"], false, "{updated}");
    assert_eq!(updated["structuredContent"]["title"], "Updated");
    assert_eq!(
        tool(&a, "/mcp", &[], "post_destroy", json!({"id": mid})).await["isError"],
        false
    );

    // A bearer token names user 42, and a revoked session leaves it alone (a separate lifecycle).
    let (token, digest) = generate_token();
    app.state
        .repo()
        .create_with::<ApiToken>(
            Changeset::new()
                .put(ApiToken::USER_ID, USER_ID)
                .put(ApiToken::TOKEN_DIGEST, digest),
        )
        .await
        .unwrap();
    let anon = app.client();
    let bearer = format!("Bearer {token}");
    let by_token = anon
        .request(
            "GET",
            &format!("/api/posts/{jid}"),
            &[("authorization", &bearer)],
            "",
        )
        .await;
    assert_eq!(by_token.status(), 200, "{}", by_token.text());
    assert_eq!(by_token.json()["author_id"], USER_ID);
    onrush::auth::revoke_sessions::<User>(app.state.repo(), USER_ID)
        .await
        .unwrap();
    assert_eq!(a.get("/me").await.text(), "anonymous");
    assert_eq!(
        anon.request(
            "GET",
            &format!("/api/posts/{jid}"),
            &[("authorization", &bearer)],
            ""
        )
        .await
        .status(),
        200
    );
    // JSON DELETE by bearer, then the integer id is gone.
    let deleted = anon
        .request(
            "DELETE",
            &format!("/api/posts/{jid}"),
            &[("authorization", &bearer)],
            "",
        )
        .await;
    assert!(
        matches!(deleted.status().as_u16(), 200 | 204),
        "{}",
        deleted.text()
    );
    assert_eq!(
        anon.request(
            "GET",
            &format!("/api/posts/{jid}"),
            &[("authorization", &bearer)],
            ""
        )
        .await
        .status(),
        404
    );

    // OAuth: the `sub` is the decimal text in the code and the access token, and the tool sees
    // user 42 as an integer.
    log_in(&a, "alice@example.test").await;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(PKCE_VERIFIER.as_bytes()));
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", OAUTH_CLIENT),
        ("redirect_uri", OAUTH_REDIRECT),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "mcp:read"),
    ])
    .unwrap();
    let authorized = a.get(&format!("/authorize?{query}")).await;
    assert_eq!(authorized.status(), 302);
    let code = query_param(authorized.redirect_target().unwrap(), "code").expect("a code");
    assert_eq!(claims_of(&code)["sub"], "42");
    let form = serde_urlencoded::to_string([
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", OAUTH_REDIRECT),
        ("client_id", OAUTH_CLIENT),
        ("code_verifier", PKCE_VERIFIER),
    ])
    .unwrap();
    let tokens = anon
        .request(
            "POST",
            "/token",
            &[("content-type", "application/x-www-form-urlencoded")],
            form,
        )
        .await;
    assert_eq!(tokens.status(), 200, "{}", tokens.text());
    let access = tokens.json()["access_token"].as_str().unwrap().to_string();
    assert_eq!(claims_of(&access)["sub"], "42");
    let who = tool(
        &anon,
        "/mcp/oauth",
        &[("authorization", format!("Bearer {access}"))],
        "whoami",
        json!({}),
    )
    .await;
    assert_eq!(who["structuredContent"]["any"], "42");
    assert_eq!(who["structuredContent"]["i64"], 42);
    let state = who["structuredContent"]["state"].as_str().unwrap();
    assert_eq!(claims_of(state)["principal"], "user:42");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: set TEST_DATABASE_URL and build with --features postgres"]
async fn i64_app_end_to_end_on_postgres() {
    let url =
        std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL names a PostgreSQL database");
    assert!(url.starts_with("postgres"), "not a PostgreSQL url: {url}");
    run(&url).await;
}
