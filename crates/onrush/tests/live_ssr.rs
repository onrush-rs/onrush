//! `conn.live(..)`: a page that embeds a live view carries the view's first paint in the
//! HTTP response (no blank container, no JavaScript needed), read through the repo of the app.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use onrush::prelude::*;
use onrush::web::authz::{SessionAuthVerifier, SharedSessionAuthVerifier};
use onrush::web::session::cookie_name;
use onrush_test::TestClient;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// A row the view reads.
#[onrush::resource]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

/// Shows the number of notes. Reads the repo in `mount`, as the connected mount does.
#[derive(Default)]
struct NoteCount {
    count: usize,
    connected: bool,
}

#[async_trait]
impl LiveView for NoteCount {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        self.connected = socket.connected();
        if let Some(repo) = socket.repo() {
            self.count = repo.list::<Note>().await.map_or(0, |rows| rows.len());
        }
    }

    fn render(&self) -> String {
        format!("<p>notes: {} connected: {}</p>", self.count, self.connected)
    }
}

/// Shows who the mount runs as, and the params it got.
#[derive(Default)]
struct Who {
    who: String,
    params: String,
    connected: bool,
}

#[async_trait]
impl LiveView for Who {
    async fn mount(&mut self, params: &Value, socket: &mut Socket) {
        self.connected = socket.connected();
        self.params = params.to_string();
        self.who = match socket.actor().user_any_id() {
            Some(id) => format!("user {id}"),
            None => "anonymous".to_string(),
        };
    }

    fn render(&self) -> String {
        escape_html(&format!(
            "who={} params={} connected={}",
            self.who, self.params, self.connected
        ))
    }
}

/// Rejects the session of one user id: a stand-in for a revoked session.
struct Revoked(i64);

#[async_trait]
impl SessionAuthVerifier for Revoked {
    async fn verify(&self, _repo: &Repo, user_id: AnyId, _session: &Session) -> bool {
        user_id != self.0
    }
}

const REVOKED: i64 = 7;

async fn who(conn: Conn) -> Result<Response> {
    let live = conn.live("who", &json!({"room": 1})).await?;
    Ok(Html(format!("<main>{live}</main>")).into_response())
}

async fn page(conn: Conn) -> Result<Response> {
    let live = conn.live("note_count", &Value::Null).await?;
    Ok(Html(format!("<main>{live}</main>")).into_response())
}

async fn typo(conn: Conn) -> Result<Response> {
    let live = conn.live("note_cont", &Value::Null).await?;
    Ok(Html(live.to_string()).into_response())
}

async fn app(manage_registry: bool) -> (TestClient, Repo) {
    let (client, repo, _) = app_with(manage_registry).await;
    (client, repo)
}

/// The app, and its final router (to serve it on a real socket).
async fn app_with(manage_registry: bool) -> (TestClient, Repo, Router) {
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let registry = Arc::new(
        LiveRegistry::new()
            .register::<NoteCount>("note_count")
            .register::<Who>("who"),
    );
    let verifier: SharedSessionAuthVerifier = Arc::new(Revoked(REVOKED));
    let mut app = Onrush::new(Config::for_test(), repo.clone()).manage(verifier);
    if manage_registry {
        app = app.manage(registry.clone());
    }
    let app = app.startup().await.unwrap();
    let state = app.state().clone();
    let raw = Router::new()
        .route("/", get(page))
        .route("/typo", get(typo))
        .route("/who", get(who))
        .merge(onrush::live::server::routes(registry));
    let router = PolicyRouter::browser(raw, state.clone());
    let router = app.final_router(router).await.unwrap();
    (TestClient::from_final(router.clone(), state), repo, router)
}

/// The value of the attribute `name` in `html` (no escaped quotes inside).
fn attr(html: &str, name: &str) -> Option<String> {
    let start = html.find(&format!("{name}=\""))? + name.len() + 2;
    let len = html[start..].find('"')?;
    Some(
        html[start..start + len]
            .replace("&quot;", "\"")
            .replace("&#x27;", "'")
            .replace("&amp;", "&"),
    )
}

#[tokio::test]
async fn the_page_carries_the_first_paint_of_the_view() {
    let (client, repo) = app(true).await;
    repo.create_with::<Note>(Changeset::new().put(Note::TITLE, "a"))
        .await
        .unwrap();
    let resp = client.get("/").await;
    resp.assert_ok();
    let html = resp.text();
    assert!(html.contains(r#"data-rush-live="note_count""#), "{html}");
    // The content is inside the container, read from the database, on the disconnected mount.
    assert!(html.contains("<p>notes: 1 connected: false</p>"), "{html}");
}

#[tokio::test]
async fn a_misspelled_view_is_a_404_and_an_unmanaged_registry_names_the_fix() {
    let (client, _) = app(true).await;
    client.get("/typo").await.assert_status(404);
    let (client, _) = app(false).await;
    let resp = client.get("/").await;
    resp.assert_status(500);
    // The fix goes to the log; the page shows no internals.
    assert!(!resp.text().contains("LiveRegistry"), "{}", resp.text());
}

#[tokio::test]
async fn a_revoked_session_gets_the_first_paint_of_an_anonymous_visitor() {
    let (client, _) = app(true).await;
    client.log_in(8_i64);
    let html = client.get("/who").await.text().to_string();
    assert!(html.contains("who=user 8"), "{html}");
    // The socket upgrade strips a revoked identity, so the first paint does too.
    client.log_in(REVOKED);
    let html = client.get("/who").await.text().to_string();
    assert!(html.contains("who=anonymous"), "{html}");
    assert!(!html.contains("user 7"), "{html}");
}

/// The page that `conn.live` renders carries what the socket join needs: the session cookie
/// holds the CSRF token, and the params verify. Edited params are refused.
#[tokio::test]
async fn the_socket_joins_the_view_that_conn_live_rendered() {
    let (client, _, router) = app_with(true).await;
    client.log_in(8_i64);
    let html = client.get("/who").await.text().to_string();
    assert!(html.contains("connected=false"), "{html}");
    let csrf = attr(&html, "data-rush-csrf").expect("a CSRF token");
    let params = attr(&html, "data-rush-params").expect("the params");
    let sig = attr(&html, "data-rush-params-sig");
    // `conn.live` signs the locale of the request with the params; the client echoes it.
    let locale = attr(&html, "data-rush-locale");
    assert_eq!(params, r#"{"room":1}"#);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        onrush::web::axum::serve(listener, router).await.unwrap();
    });
    let mut request = format!("ws://{addr}/live/websocket")
        .into_client_request()
        .unwrap();
    let name = cookie_name(false);
    let cookie = format!("{name}={}", client.cookie(name).expect("a session cookie"));
    request
        .headers_mut()
        .insert("Cookie", cookie.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();

    let join = |r: &str, params: &str| json!({"t": "join", "ref": r, "view": "who", "csrf": csrf, "params": params, "params_sig": sig, "locale": locale});
    ws.send(Message::Text(join("1", &params).to_string().into()))
        .await
        .unwrap();
    let frame = next_json(&mut ws).await;
    assert_eq!(frame["t"], "render", "{frame}");
    let rendered = frame["html"].as_str().unwrap();
    assert!(
        rendered.contains("who=user 8") && rendered.contains("connected=true"),
        "{frame}"
    );
    assert!(rendered.contains("room"), "{frame}");

    // The client cannot edit the params the server rendered.
    ws.send(Message::Text(join("2", r#"{"room":2}"#).to_string().into()))
        .await
        .unwrap();
    let frame = next_json(&mut ws).await;
    assert_ne!(frame["t"], "render", "{frame}");
}

async fn next_json(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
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
