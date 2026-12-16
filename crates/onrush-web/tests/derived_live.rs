//! `derived … { live; }` end to end: the page wires a live region only when asked, the change
//! stream stays silent for what the viewer cannot see (and for a rolled-back write), and a real
//! commit refreshes the viewer through the same scoped re-read the page itself does.
//!
//! Own integration binary: the built-in templates need no directory, so nothing here touches the
//! process-global template config.

use std::time::Duration;

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;
use tower::ServiceExt;

/// An owner-scoped resource: each user sees only their own rows. Live.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dl_memos"]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
}

/// A plain, trusted resource. Live.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dl_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

/// Nobody but `System` reads the note (`#[rush(read_if = ..)]`).
fn nobody(_: &onrush_orm::Actor) -> bool {
    false
}

/// A trusted resource with a column that no viewer reads. Live.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dl_cards"]
struct Card {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(read_if = nobody)]
    note: String,
}

/// The same shape, mounted without `live;`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dl_pins"]
struct Pin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

onrush::routes! {
    resources "/memos" => derived Memo { live; };
    resources "/notes" => derived Note { live; };
    resources "/pins" => derived Pin;
    resources "/cards" => derived Card { live; };
}

struct Harness {
    client: TestClient,
    router: Router,
    repo: Repo,
}

async fn setup() -> Harness {
    let repo = Repo::builder()
        .register::<Memo>()
        .register::<Note>()
        .register::<Pin>()
        .register::<Card>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    Harness {
        client: TestClient::new(router.clone(), state.clone()),
        router: router.with_state(state),
        repo,
    }
}

fn memo_params(title: &str, owner: i64) -> Changeset<Memo> {
    Changeset::new()
        .put(Memo::TITLE, title)
        .put(Memo::OWNER_ID, owner)
}

/// An open `text/event-stream` response, read frame by frame.
struct Stream {
    body: axum::body::BodyDataStream,
    seen: String,
}

impl Stream {
    /// Everything the stream sends within `wait`, appended to what was seen before.
    async fn drain(&mut self, wait: Duration) -> &str {
        let deadline = tokio::time::Instant::now() + wait;
        while let Ok(Some(Ok(chunk))) =
            tokio::time::timeout_at(deadline, futures_next(&mut self.body)).await
        {
            self.seen.push_str(&String::from_utf8_lossy(&chunk));
        }
        &self.seen
    }

    /// Wait until the stream has sent `needle`, or panic after two seconds.
    async fn until(&mut self, needle: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !self.seen.contains(needle) {
            match tokio::time::timeout_at(deadline, futures_next(&mut self.body)).await {
                Ok(Some(Ok(chunk))) => self.seen.push_str(&String::from_utf8_lossy(&chunk)),
                other => panic!(
                    "no `{needle}` in the stream: {other:?}; saw {:?}",
                    self.seen
                ),
            }
        }
    }
}

async fn futures_next(
    body: &mut axum::body::BodyDataStream,
) -> Option<Result<axum::body::Bytes, axum::Error>> {
    use tokio_stream::StreamExt;
    body.next().await
}

/// Open `path` as the logged-in browser would (its session cookie), returning the stream or
/// the plain response status when the server refused it.
async fn open(h: &Harness, path: &str) -> Result<Stream, StatusCode> {
    let cookie = format!(
        "_rush_session={}",
        h.client.cookie("_rush_session").unwrap()
    );
    let response = h
        .router
        .clone()
        .oneshot(
            axum::http::Request::get(path)
                .header("cookie", cookie)
                .header("accept", "text/event-stream")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    if response.status() != StatusCode::OK {
        return Err(response.status());
    }
    assert_eq!(
        response.headers()["content-type"],
        "text/event-stream",
        "an event stream"
    );
    let mut stream = Stream {
        body: response.into_body().into_data_stream(),
        seen: String::new(),
    };
    stream.until("retry").await; // the opening frame: the stream is live and subscribed
    Ok(stream)
}

fn refreshes(s: &str) -> usize {
    s.matches("event: refresh").count()
}

#[tokio::test]
async fn only_a_live_mount_wires_the_region_and_the_stream() {
    let h = setup().await;
    h.client.log_in(1);
    let live = h.client.get("/memos").await;
    live.assert_ok()
        .assert_text_contains("id=\"rush-live-region\"")
        .assert_text_contains("data-rush-live-url=\"/memos/live?page=1&amp;d=")
        .assert_text_contains("new EventSource(");

    let plain = h.client.get("/pins").await;
    plain.assert_ok();
    assert!(
        !plain.text().contains("rush-live-region") && !plain.text().contains("EventSource"),
        "a page without `live;` has no live wiring: {}",
        plain.text()
    );
    // And no stream route exists for it.
    h.client.get("/pins/live").await.assert_status(404);
}

#[tokio::test]
async fn the_show_page_carries_its_own_stream_and_where_to_go_when_gone() {
    let h = setup().await;
    h.client.log_in(1);
    let mine = h
        .repo
        .create_with::<Memo>(memo_params("mine", 1))
        .await
        .unwrap();
    let page = h.client.get(&format!("/memos/{}", mine.id)).await;
    page.assert_ok()
        .assert_text_contains(&format!("data-rush-live-url=\"/memos/{}/live?d=", mine.id))
        .assert_text_contains("data-rush-live-gone=\"/memos\"");
}

#[tokio::test]
async fn a_commit_refreshes_the_viewer_and_the_page_then_shows_it() {
    let h = setup().await;
    h.client.log_in(1);
    let mut stream = open(&h, "/memos/live?page=1").await.unwrap();

    h.repo
        .create_with::<Memo>(memo_params("fresh memo", 1))
        .await
        .unwrap();
    stream.until("event: refresh").await;
    // The refresh is a plain GET of the page: the new row is there.
    h.client
        .get("/memos")
        .await
        .assert_ok()
        .assert_text_contains("fresh memo");
}

#[tokio::test]
async fn another_users_private_row_sends_no_frame_and_changes_nothing() {
    let h = setup().await;
    h.client.log_in(1);
    let mut stream = open(&h, "/memos/live?page=1").await.unwrap();

    // Bob's row: a notice fires, the scoped re-read finds the same page, the stream stays quiet.
    h.repo
        .create_with::<Memo>(memo_params("bobs secret", 2))
        .await
        .unwrap();
    let seen = stream.drain(Duration::from_millis(600)).await.to_string();
    assert_eq!(
        refreshes(&seen),
        0,
        "no frame for a row alice cannot read: {seen}"
    );
    assert!(
        !seen.contains("bobs secret"),
        "no data on the stream, ever: {seen}"
    );
    h.client.get("/memos").await.assert_ok();
    assert!(!h.client.get("/memos").await.text().contains("bobs secret"));

    // Her own row still arrives.
    h.repo
        .create_with::<Memo>(memo_params("alices", 1))
        .await
        .unwrap();
    stream.until("event: refresh").await;
}

#[tokio::test]
async fn a_rolled_back_write_sends_nothing() {
    let h = setup().await;
    h.client.log_in(1);
    let mut stream = open(&h, "/memos/live").await.unwrap();
    let rolled = h
        .repo
        .transaction(async |tx| {
            tx.create_with::<Memo>(memo_params("never", 1)).await?;
            Err::<(), _>(Error::bad_request("nope"))
        })
        .await;
    assert!(rolled.is_err());
    let seen = stream.drain(Duration::from_millis(500)).await.to_string();
    assert_eq!(refreshes(&seen), 0, "{seen}");
}

#[tokio::test]
async fn a_page_rendered_before_a_write_is_told_at_connect() {
    let h = setup().await;
    h.client.log_in(1);
    // The viewer's page was rendered with a digest that is no longer current.
    let mut stream = open(&h, "/memos/live?page=1&d=0000000000000000")
        .await
        .unwrap();
    stream.until("event: refresh").await;
}

#[tokio::test]
async fn the_show_stream_follows_one_record_and_says_gone_when_it_is_destroyed() {
    let h = setup().await;
    h.client.log_in(1);
    let mine = h
        .repo
        .create_with::<Memo>(memo_params("mine", 1))
        .await
        .unwrap();
    let other = h
        .repo
        .create_with::<Memo>(memo_params("bobs", 2))
        .await
        .unwrap();

    // A record the viewer cannot read is a 404 before any stream opens.
    assert_eq!(
        open(&h, &format!("/memos/{}/live", other.id)).await.err(),
        Some(StatusCode::NOT_FOUND)
    );

    let mut stream = open(&h, &format!("/memos/{}/live", mine.id)).await.unwrap();
    // Another record changing is not this page's business.
    h.repo
        .update::<Memo>(
            other.id,
            &[("title".to_string(), "renamed".to_string())].into(),
        )
        .await
        .unwrap();
    let seen = stream.drain(Duration::from_millis(400)).await.to_string();
    assert_eq!(refreshes(&seen), 0, "{seen}");

    h.repo
        .update::<Memo>(
            mine.id,
            &[("title".to_string(), "edited".to_string())].into(),
        )
        .await
        .unwrap();
    stream.until("event: refresh").await;

    h.repo.destroy::<Memo>(mine.id).await.unwrap();
    stream.until("event: gone").await;
}

#[tokio::test]
async fn a_trusted_resource_refreshes_too() {
    let h = setup().await;
    h.client.log_in(1); // a session cookie to present; the resource itself is trusted
    let mut stream = open(&h, "/notes/live").await.unwrap();
    h.repo
        .create_with::<Note>(Changeset::new().put(Note::TITLE, "hello"))
        .await
        .unwrap();
    stream.until("event: refresh").await;
}

/// The stream URL that a page embeds, with `&amp;` decoded.
fn stream_url_of(html: &str) -> String {
    let start = html.find("data-rush-live-url=\"").expect("a live region") + 20;
    let end = start + html[start..].find('"').unwrap();
    html[start..end].replace("&amp;", "&")
}

#[tokio::test]
async fn a_page_that_is_current_gets_no_refresh_at_connect() {
    // The page digest and the stream digest come from the same rows. If they differed, every
    // connect (and every reconnect) would send a refresh that the viewer does not need.
    let h = setup().await;
    h.client.log_in(1);
    let mine = h
        .repo
        .create_with::<Memo>(memo_params("mine", 1))
        .await
        .unwrap();
    for page in ["/memos".to_string(), format!("/memos/{}", mine.id)] {
        let response = h.client.get(&page).await;
        let html = response.text();
        let mut stream = open(&h, &stream_url_of(&html)).await.unwrap();
        let seen = stream.drain(Duration::from_millis(400)).await.to_string();
        assert_eq!(refreshes(&seen), 0, "{page}: {seen}");
    }
}

/// Moves while a stream is open: stands in for an `auth_version` bump in the database.
#[derive(Clone, Default)]
struct Revocations(std::sync::Arc<std::sync::Mutex<Vec<AnyId>>>);

#[onrush::web::async_trait]
impl onrush::web::authz::SessionAuthVerifier for Revocations {
    async fn verify(&self, _repo: &Repo, user_id: AnyId, _session: &Session) -> bool {
        !self.0.lock().unwrap().contains(&user_id)
    }
}

impl Stream {
    /// Whether the server ends the stream within `wait`.
    async fn ends_within(&mut self, wait: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match tokio::time::timeout_at(deadline, futures_next(&mut self.body)).await {
                Ok(Some(Ok(chunk))) => self.seen.push_str(&String::from_utf8_lossy(&chunk)),
                Ok(_) => return true,
                Err(_) => return false,
            }
        }
    }
}

async fn setup_with_revocations(recheck: Duration) -> (Harness, Revocations, AppState) {
    let repo = Repo::builder()
        .register::<Memo>()
        .register::<Note>()
        .register::<Pin>()
        .register::<Card>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let revocations = Revocations::default();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new())
        .manage(std::sync::Arc::new(revocations.clone())
            as onrush::web::authz::SharedSessionAuthVerifier)
        .manage(onrush::web::authz::ConnectionRecheckInterval(recheck));
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let h = Harness {
        client: TestClient::new(router.clone(), state.clone()),
        router: router.with_state(state.clone()),
        repo,
    };
    (h, revocations, state)
}

#[tokio::test]
async fn a_revoked_session_ends_the_stream_at_the_revocation_notice() {
    // A long cadence: only the `rush:credential_revoked` notice can end the stream in time.
    let (h, revocations, state) = setup_with_revocations(Duration::from_secs(3600)).await;
    h.client.log_in(1);
    let mut stream = open(&h, "/memos/live").await.unwrap();
    // A notice for a session that still verifies changes nothing.
    onrush::web::authz::notify_credential_revoked(&state, 1i64);
    assert!(!stream.ends_within(Duration::from_millis(300)).await);

    revocations.0.lock().unwrap().push(AnyId::from(1i64));
    onrush::web::authz::notify_credential_revoked(&state, 1i64);
    assert!(
        stream.ends_within(Duration::from_secs(2)).await,
        "a revoked session must not keep its stream: {}",
        stream.seen
    );
}

#[tokio::test]
async fn a_revoked_session_ends_the_stream_at_the_next_recheck() {
    // No notice: the cadence alone finds the revocation.
    let (h, revocations, _state) = setup_with_revocations(Duration::from_millis(100)).await;
    h.client.log_in(1);
    let mut stream = open(&h, "/memos/live").await.unwrap();
    assert!(!stream.ends_within(Duration::from_millis(300)).await);
    revocations.0.lock().unwrap().push(AnyId::from(1i64));
    assert!(
        stream.ends_within(Duration::from_secs(2)).await,
        "the periodic check must end a revoked stream: {}",
        stream.seen
    );
}

#[tokio::test]
async fn a_closed_stream_releases_its_subscriptions() {
    let (h, _revocations, state) = setup_with_revocations(Duration::from_secs(3600)).await;
    h.client.log_in(1);
    let topic = onrush_orm::changes::resource_topic::<Memo>();
    let revoke = onrush::web::authz::credential_revoked_topic(1i64);
    let stream = open(&h, "/memos/live").await.unwrap();
    assert_eq!(state.pubsub().subscriber_count(&topic), 1);
    assert_eq!(state.pubsub().subscriber_count(&revoke), 1);
    // The browser goes away: the body is dropped, and the task must end with it.
    drop(stream);
    for _ in 0..100 {
        if state.pubsub().subscriber_count(&topic) == 0
            && state.pubsub().subscriber_count(&revoke) == 0
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("a stream whose client left still holds its subscriptions");
}

#[tokio::test]
async fn a_change_to_a_column_the_viewer_cannot_read_sends_no_frame() {
    let h = setup().await;
    h.client.log_in(1);
    let card = h
        .repo
        .create_with::<Card>(
            Changeset::new()
                .put(Card::TITLE, "Tea")
                .put(Card::NOTE, "a"),
        )
        .await
        .unwrap();
    let mut show = open(&h, &format!("/cards/{}/live", card.id)).await.unwrap();
    let mut index = open(&h, "/cards/live?page=1").await.unwrap();

    // Only the hidden column changes: the page the viewer sees is the same, so no frame says
    // that it changed.
    h.repo
        .update_with::<Card>(card.id, Changeset::new().put(Card::NOTE, "b"))
        .await
        .unwrap();
    for stream in [&mut show, &mut index] {
        let seen = stream.drain(Duration::from_millis(600)).await.to_string();
        assert_eq!(
            refreshes(&seen),
            0,
            "a hidden change sends no frame: {seen}"
        );
    }

    // A column the viewer reads still refreshes both.
    h.repo
        .update_with::<Card>(card.id, Changeset::new().put(Card::TITLE, "Jam"))
        .await
        .unwrap();
    show.until("event: refresh").await;
    index.until("event: refresh").await;
}

#[tokio::test]
async fn a_sorted_page_gets_no_refresh_at_connect() {
    // The stream re-reads the page in the order of the page (`?sort=`). If it dropped the sort,
    // its digest would differ from the digest of the page, and every connect would refresh.
    let h = setup().await;
    for title in ["a-note", "b-note", "c-note"] {
        h.repo
            .create_with(Changeset::<Note>::new().put(Note::TITLE, title))
            .await
            .unwrap();
    }
    let html = h.client.get("/notes?sort=-title").await.assert_ok().text();
    let url = stream_url_of(&html);
    assert!(url.contains("sort=-title"), "{url}");
    h.client.log_in(1); // `open` sends the session cookie of the client
    let mut stream = open(&h, &url).await.unwrap();
    let seen = stream.drain(Duration::from_millis(400)).await.to_string();
    assert_eq!(refreshes(&seen), 0, "{seen}");
}
