//! A live view knows the locale of the request that mounted it. `conn.live` signs the tag
//! into the container, the socket resolves it again with the resolver of the app, and the
//! view reads it with `socket.locale()`. The first paint and the render after the join agree.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use onrush::prelude::*;
use onrush::web::error::ErrorLocale;
use onrush::web::session::cookie_name;
use onrush_test::TestClient;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Prints the locale that the socket gives: the tag, a chrome text and an app message.
#[derive(Default)]
struct Greeter {
    line: String,
    connected: bool,
}

#[async_trait]
impl LiveView for Greeter {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        self.connected = socket.connected();
        let locale = socket.locale();
        let app = locale
            .message("clinic-greeting", &[("name", "Ola")])
            .unwrap_or_else(|| "(no message)".to_string());
        self.line = format!("tag={} app={app}", locale.tag());
    }

    async fn handle_event(&mut self, event: &str, _p: &Value, _socket: &mut Socket) -> EventResult {
        if event != "probe" {
            return EventResult::Unhandled;
        }
        // A template that a callback renders (a stream item, say) reads the locale too.
        self.line = self.render_template("live_where.html", context! {});
        EventResult::Handled
    }

    fn render(&self) -> String {
        escape_html(&format!("{} connected={}", self.line, self.connected))
    }
}

/// The templates of the test apps: one that prints the `locale` of its context.
fn templates_dir() -> std::path::PathBuf {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("live_locale_templates");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("live_where.html"), "in-callback={{ locale }}").unwrap();
    dir
}

/// A resolver that negotiates `?locale=`, the cookie and `Accept-Language`, like the real one,
/// and knows one app message in Polish.
fn resolver(head: &onrush::web::RequestHead) -> Option<ErrorLocale> {
    let signals = head.locale_signals();
    let polish = signals
        .query
        .as_deref()
        .is_some_and(|q| q.contains("locale=pl"))
        || signals
            .cookie
            .as_deref()
            .is_some_and(|c| c.contains("locale=pl"))
        || signals
            .accept_language
            .as_deref()
            .is_some_and(|a| a.starts_with("pl"));
    let (tag, greeting) = if polish {
        ("pl", "Cześć, Ola!")
    } else {
        ("en", "Hello, Ola!")
    };
    Some(
        ErrorLocale::new(tag, |_| None).with_messages(move |id, _args| {
            (id == "clinic-greeting").then(|| greeting.to_string())
        }),
    )
}

async fn page(conn: Conn) -> Result<Response> {
    let live = conn.live("greeter", &Value::Null).await?;
    Ok(Html(format!("<main>{live}</main>")).into_response())
}

async fn page_with_params(conn: Conn) -> Result<Response> {
    let live = conn.live("greeter", &json!({"room": 1})).await?;
    Ok(Html(format!("<main>{live}</main>")).into_response())
}

async fn app() -> (TestClient, Router) {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    repo.sync_schema().await.unwrap();
    let registry = Arc::new(LiveRegistry::new().register::<Greeter>("greeter"));
    let app = Onrush::new(Config::for_test(), repo)
        .templates(templates_dir())
        .manage(registry.clone())
        .error_pages(onrush::web::error_pages::from_fn(|_, _| None).locale(resolver))
        .startup()
        .await
        .unwrap();
    let state = app.state().clone();
    let raw = Router::new()
        .route("/", get(page))
        .route("/params", get(page_with_params))
        .merge(onrush::live::server::routes(registry));
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    (TestClient::from_final(router.clone(), state), router)
}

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

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open_socket(client: &TestClient, router: Router) -> Ws {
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
    // The upgrade carries no locale of its own: only the signed tag can give one.
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

async fn next_json(ws: &mut Ws) -> Value {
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

#[tokio::test]
async fn the_first_paint_follows_the_accept_language_of_the_page() {
    let (client, _) = app().await;
    let pl = client
        .request("GET", "/", &[("accept-language", "pl-PL,pl;q=0.9")], "")
        .await;
    let html = pl.text().to_string();
    assert!(
        html.contains("tag=pl app=Cześć, Ola! connected=false"),
        "{html}"
    );
    assert_eq!(attr(&html, "data-rush-locale").as_deref(), Some("pl"));
    let en = client.get("/").await.text().to_string();
    assert!(en.contains("tag=en app=Hello, Ola!"), "{en}");
}

#[tokio::test]
async fn the_joined_view_keeps_the_locale_of_the_page() {
    let (client, router) = app().await;
    let html = client
        .request("GET", "/?locale=pl", &[], "")
        .await
        .text()
        .to_string();
    let csrf = attr(&html, "data-rush-csrf").expect("a CSRF token");
    let sig = attr(&html, "data-rush-params-sig").expect("a signature that covers the locale");
    let locale = attr(&html, "data-rush-locale").expect("the locale tag");
    assert_eq!(locale, "pl");
    let mut ws = open_socket(&client, router).await;

    let join = |r: &str, locale: &str| json!({"t": "join", "ref": r, "view": "greeter", "csrf": csrf, "params_sig": sig, "locale": locale});
    ws.send(Message::Text(join("1", "pl").to_string().into()))
        .await
        .unwrap();
    let frame = next_json(&mut ws).await;
    assert_eq!(frame["t"], "render", "{frame}");
    let rendered = frame["html"].as_str().unwrap();
    // The socket joined from a request without `?locale=` or `Accept-Language`.
    assert!(
        rendered.contains("tag=pl app=Cześć, Ola! connected=true"),
        "{frame}"
    );
    // An event: the socket loop gives the callback the locale of the view.
    ws.send(Message::Text(
        json!({"t": "event", "ref": "1", "event": "probe"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let frame = next_json(&mut ws).await;
    assert!(
        frame["html"]
            .as_str()
            .unwrap_or("")
            .contains("in-callback=pl connected=true"),
        "{frame}"
    );

    // The client cannot swap the signed tag for another one.
    ws.send(Message::Text(join("2", "en").to_string().into()))
        .await
        .unwrap();
    let frame = next_json(&mut ws).await;
    assert_ne!(frame["t"], "render", "{frame}");
    // Dropping it is no gain: a join without a locale is a join of a view that has none.
    ws.send(Message::Text(
        json!({"t": "join", "ref": "3", "view": "greeter", "csrf": csrf, "params_sig": sig})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let frame = next_json(&mut ws).await;
    assert!(
        frame["html"]
            .as_str()
            .unwrap_or("")
            .contains("tag=en app=(no message)"),
        "{frame}"
    );
}

#[tokio::test]
async fn the_locale_is_signed_with_the_params() {
    let (client, router) = app().await;
    let html = client
        .request("GET", "/params?locale=pl", &[], "")
        .await
        .text()
        .to_string();
    let csrf = attr(&html, "data-rush-csrf").unwrap();
    let params = attr(&html, "data-rush-params").unwrap();
    let sig = attr(&html, "data-rush-params-sig").unwrap();
    let mut ws = open_socket(&client, router).await;
    let join = |r: &str, locale: &str| json!({"t": "join", "ref": r, "view": "greeter", "csrf": csrf, "params": params, "params_sig": sig, "locale": locale});
    ws.send(Message::Text(join("1", "pl").to_string().into()))
        .await
        .unwrap();
    let frame = next_json(&mut ws).await;
    assert!(
        frame["html"].as_str().unwrap_or("").contains("tag=pl"),
        "{frame}"
    );
    ws.send(Message::Text(join("2", "en").to_string().into()))
        .await
        .unwrap();
    assert_ne!(next_json(&mut ws).await["t"], "render");
    // With params, dropping the tag is an edit too: the signature covers both.
    ws.send(Message::Text(
        json!({"t": "join", "ref": "3", "view": "greeter", "csrf": csrf, "params": params, "params_sig": sig})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert_ne!(next_json(&mut ws).await["t"], "render");
}

/// A container with no locale (`live_container`, no `conn`) joins as English, as before.
#[tokio::test]
async fn a_container_without_a_locale_is_english() {
    let session = Session::empty();
    let html = live_container(&session, "greeter", &Value::Null).to_string();
    assert!(!html.contains("data-rush-locale"), "{html}");
}

/// The real resolver of `onrush::i18n`: the page negotiates `Accept-Language`, and the socket,
/// which joins with no header and no cookie, gets the same catalogue from the signed tag.
#[cfg(feature = "i18n-error-pages")]
#[tokio::test]
async fn the_i18n_resolver_gives_the_socket_the_language_of_the_page() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("live_locale_i18n");
    for (lang, text) in [("en-US", "Hello, Ola!"), ("pl", "Cześć, Ola!")] {
        std::fs::create_dir_all(dir.join(lang)).unwrap();
        std::fs::write(
            dir.join(lang).join("main.ftl"),
            format!("clinic-greeting = {text}\n"),
        )
        .unwrap();
    }
    let i18n = onrush::i18n::I18n::from_dir(&dir, onrush::i18n::langid!("en-US"))
        .unwrap()
        .shared();
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    repo.sync_schema().await.unwrap();
    let registry = Arc::new(LiveRegistry::new().register::<Greeter>("greeter"));
    let app = Onrush::new(Config::for_test(), repo)
        .manage(registry.clone())
        .error_pages(
            onrush::web::error_pages::from_fn(|_, _| None)
                .locale(onrush::i18n::error_pages_locale(i18n)),
        )
        .startup()
        .await
        .unwrap();
    let state = app.state().clone();
    let raw = Router::new()
        .route("/params", get(page_with_params))
        .merge(onrush::live::server::routes(registry));
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    let client = TestClient::from_final(router.clone(), state);
    let html = client
        .request(
            "GET",
            "/params",
            &[("accept-language", "pl-PL,pl;q=0.9")],
            "",
        )
        .await
        .text()
        .to_string();
    assert!(html.contains("app=Cześć, Ola! connected=false"), "{html}");
    let csrf = attr(&html, "data-rush-csrf").unwrap();
    let params = attr(&html, "data-rush-params").unwrap();
    let sig = attr(&html, "data-rush-params-sig").unwrap();
    let locale = attr(&html, "data-rush-locale").expect("the negotiated tag");
    let mut ws = open_socket(&client, router).await;
    ws.send(Message::Text(
        json!({"t": "join", "ref": "1", "view": "greeter", "csrf": csrf, "params": params, "params_sig": sig, "locale": locale})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let frame = next_json(&mut ws).await;
    assert!(
        frame["html"]
            .as_str()
            .unwrap_or("")
            .contains(&format!("tag={locale} app=Cześć, Ola! connected=true")),
        "{frame}"
    );
}
