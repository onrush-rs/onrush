//! After-commit change notices end to end, over a **real** WebSocket: a live list re-reads
//! through its actor's scope when a `LvPost` commits, whichever edge wrote it. A change the
//! viewer cannot read yields an identical render and so no frame; a rolled-back write yields
//! nothing at all; a raw subscribe or broadcast on the reserved `rush:changed:` prefix is
//! refused even though the registry installs no topic policy (allow-all).

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use onrush_core::Config;
use onrush_live::prelude::*;
use onrush_live::server;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Error, Filter, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Readers see published posts; authors also see their drafts.
#[derive(Clone, toasty::Model, Resource)]
struct LvPost {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 40)]
    title: String,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl LvPost {
    /// Publish a draft.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(LvPost::PUBLISHED, true))
    }

    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<LvPost> {
        Filter::owned_by(actor).or(LvPost::PUBLISHED.eq(true))
    }
}

/// A live list that re-reads on every `LvPost` notice: ids in, a scoped re-read out.
#[derive(Default)]
struct PostList {
    titles: Vec<String>,
}

impl PostList {
    async fn reload(&mut self, socket: &Socket) {
        let Some(repo) = socket.actor_repo() else {
            return;
        };
        let rows = repo
            .query::<LvPost>()
            .expect("scoped query")
            .order_by(LvPost::TITLE, onrush_orm::SortDir::Asc)
            .all()
            .await
            .expect("scoped re-read");
        self.titles = rows.into_iter().map(|p| p.title).collect();
    }
}

#[onrush_live::async_trait]
impl LiveView for PostList {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        self.reload(socket).await;
        if socket.connected() {
            socket.subscribe_changes::<LvPost>();
        }
    }
    async fn handle_info(&mut self, topic: &str, message: &[u8], socket: &mut Socket) {
        if Changed::<LvPost>::from_info(topic, message).is_some() {
            self.reload(socket).await;
        }
    }
    fn render(&self) -> String {
        format!(
            "<ul>{}</ul>",
            self.titles
                .iter()
                .map(|t| format!("<li>{}</li>", escape_html(t)))
                .collect::<String>()
        )
    }
}

/// A view whose `handle_info` is slow (a heavy re-read): notices queue behind it, and the
/// connection loop must merge them into one callback instead of one per write.
#[derive(Default)]
struct SlowList {
    callbacks: usize,
    rows: usize,
}

#[onrush_live::async_trait]
impl LiveView for SlowList {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        if socket.connected() {
            socket.subscribe_changes::<LvPost>();
        }
    }
    async fn handle_info(&mut self, topic: &str, message: &[u8], socket: &mut Socket) {
        if Changed::<LvPost>::from_info(topic, message).is_some() {
            self.callbacks += 1;
            tokio::time::sleep(Duration::from_millis(200)).await;
            let repo = socket.actor_repo().expect("repo");
            self.rows = repo.query::<LvPost>().unwrap().count().await.unwrap() as usize;
        }
    }
    fn render(&self) -> String {
        format!("callbacks={} rows={}", self.callbacks, self.rows)
    }
}

/// Tries the raw string spelling of the reserved prefix.
#[derive(Default)]
struct RawSub {
    subscribed: bool,
    broadcast: usize,
    got: usize,
}

const RAW_TOPIC: &str = "rush:changed:lv_posts";

#[onrush_live::async_trait]
impl LiveView for RawSub {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        socket.subscribe(RAW_TOPIC);
        self.subscribed = socket.is_subscribed(RAW_TOPIC);
        self.broadcast = socket.broadcast(RAW_TOPIC, b"forged".to_vec());
    }
    async fn handle_info(&mut self, _topic: &str, _message: &[u8], _socket: &mut Socket) {
        self.got += 1;
    }
    fn render(&self) -> String {
        format!(
            "raw subscribed={} broadcast={} got={}",
            self.subscribed, self.broadcast, self.got
        )
    }
}

async fn serve() -> (std::net::SocketAddr, Config, AppState) {
    let config = Config::for_test();
    let repo = Repo::builder()
        .register::<LvPost>()
        .connect("sqlite::memory:")
        .await
        .expect("in-memory repo");
    repo.sync_schema().await.expect("schema");
    let state = AppState::new(&config, repo, PubSub::new());
    // No `.topic_policy(..)`: the registry is allow-all, which must not expose the prefix.
    let registry = LiveRegistry::new()
        .register::<PostList>("posts")
        .register::<RawSub>("raw")
        .register::<SlowList>("slow");
    let app = server::routes(registry).with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, config, state)
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn session_for(user: i64) -> Session {
    let session = Session::empty();
    session.put_user_id(user);
    session
}

async fn connect(addr: std::net::SocketAddr, session: &Session, config: &Config) -> WsStream {
    let mut request = format!("ws://{addr}/live/websocket")
        .into_client_request()
        .unwrap();
    let cookie = format!(
        "{}={}",
        onrush_web::session::COOKIE_NAME,
        session.sign(&config.secret_key_base)
    );
    request
        .headers_mut()
        .insert("Cookie", cookie.parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("ws upgrade");
    ws
}

async fn next_json(ws: &mut WsStream, wait: Duration) -> Option<Value> {
    loop {
        let msg = timeout(wait, ws.next())
            .await
            .ok()?
            .expect("open")
            .expect("ok");
        match msg {
            Message::Text(text) => return Some(serde_json::from_str(&text).expect("json")),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

async fn render_html(ws: &mut WsStream) -> String {
    let frame = next_json(ws, Duration::from_secs(5))
        .await
        .expect("a frame");
    assert_eq!(frame["t"], "render", "{frame}");
    frame["html"].as_str().expect("html").to_string()
}

async fn join(ws: &mut WsStream, session: &Session, view: &str) {
    let frame = json!({"t": "join", "ref": "r1", "view": view, "csrf": session.csrf_token()});
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .expect("send");
}

fn params(title: &str) -> std::collections::BTreeMap<String, String> {
    [("title".to_string(), title.to_string())].into()
}

#[tokio::test]
async fn a_live_list_re_reads_through_its_actors_scope() {
    let (addr, config, state) = serve().await;
    let repo = state.repo().clone();
    let (alice, bob) = (Actor::user(1), Actor::user(2));

    let session = session_for(1);
    let _ = live_container(&session, "posts", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    join(&mut ws, &session, "posts").await;
    assert_eq!(render_html(&mut ws).await, "<ul></ul>");

    // Bob drafts a post alice cannot read: the notice arrives, the scoped re-read finds
    // nothing new, the render is identical and **no frame is sent**.
    let draft = repo
        .as_actor(bob)
        .create::<LvPost>(&params("bobs draft"))
        .await
        .unwrap();
    assert!(
        next_json(&mut ws, Duration::from_millis(400))
            .await
            .is_none(),
        "a change alice may not read must not produce a frame"
    );

    // Alice's own post, written from another edge (a plain repo create with the owner put):
    // her view re-reads and shows it.
    repo.as_actor(alice)
        .create::<LvPost>(&params("alices post"))
        .await
        .unwrap();
    let html = render_html(&mut ws).await;
    assert!(html.contains("alices post"), "{html}");
    assert!(!html.contains("bobs draft"), "{html}");

    // A rolled-back write notifies nobody.
    let rolled = repo
        .transaction(async |tx| {
            tx.create_with::<LvPost>(
                LvPost::changeset(&params("never")).put(LvPost::OWNER_ID, 1_i64),
            )
            .await?;
            Err::<(), _>(Error::bad_request("nope"))
        })
        .await;
    assert!(rolled.is_err());
    assert!(
        next_json(&mut ws, Duration::from_millis(400))
            .await
            .is_none(),
        "a rolled-back write must not produce a frame"
    );

    // Bob publishes: the draft becomes readable the moment `publish` commits.
    repo.as_actor(bob)
        .run(LvPost::ACTION_PUBLISH, draft.id)
        .await
        .unwrap();
    let html = render_html(&mut ws).await;
    assert!(
        html.contains("bobs draft") && html.contains("alices post"),
        "{html}"
    );
}

#[tokio::test]
async fn the_reserved_prefix_is_refused_to_views_even_with_no_topic_policy() {
    let (addr, config, state) = serve().await;
    let repo = state.repo().clone();
    let session = session_for(1);
    let _ = live_container(&session, "raw", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    join(&mut ws, &session, "raw").await;
    assert_eq!(
        render_html(&mut ws).await,
        "raw subscribed=false broadcast=0 got=0",
        "a raw subscribe and broadcast on `rush:changed:` are refused"
    );
    // A real write publishes on that topic; the refused view is not subscribed, so it hears
    // nothing and re-renders nothing.
    repo.as_actor(Actor::user(1))
        .create::<LvPost>(&params("x"))
        .await
        .unwrap();
    assert!(
        next_json(&mut ws, Duration::from_millis(400))
            .await
            .is_none()
    );
}

#[tokio::test]
async fn a_burst_of_writes_while_a_view_is_busy_is_one_callback_over_the_socket() {
    let (addr, config, state) = serve().await;
    let repo = state.repo().clone();
    let alice = Actor::user(1);
    let session = session_for(1);
    let _ = live_container(&session, "slow", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    join(&mut ws, &session, "slow").await;
    assert_eq!(render_html(&mut ws).await, "callbacks=0 rows=0");

    // The first write starts a 200ms callback; the other nineteen land while it is busy.
    for i in 0..20 {
        repo.as_actor(alice)
            .create::<LvPost>(&params(&format!("post {i}")))
            .await
            .unwrap();
        tokio::task::yield_now().await;
    }
    // The last frame reflects every write, from at most two callbacks (the one in flight when
    // the burst began and the merged one that followed), not twenty.
    let mut last = String::new();
    while let Some(frame) = next_json(&mut ws, Duration::from_millis(900)).await {
        last = frame["html"].as_str().unwrap_or_default().to_string();
    }
    assert!(last.ends_with("rows=20"), "every write is visible: {last}");
    let callbacks: usize = last
        .strip_prefix("callbacks=")
        .and_then(|rest| rest.split(' ').next())
        .and_then(|n| n.parse().ok())
        .expect("a callback count");
    assert!(
        (1..=3).contains(&callbacks),
        "20 writes must coalesce into a handful of callbacks, got {callbacks}"
    );
}
