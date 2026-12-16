//! `derived … { resources "/pins" => derived Pin { live; } }` end to end: the child's streams
//! resolve the parent under the viewer's scope, listen on the parent topic of that one parent,
//! and send a frame only when the child page changes for this viewer.
//!
//! Own integration binary: the built-in templates need no directory, so nothing here touches the
//! process-global template config.

use std::time::Duration;

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;
use tower::ServiceExt;

/// A parent whose visibility is a `#[policy(read)]` filter: its owner's, or anyone's once public.
#[derive(Clone, toasty::Model, Resource)]
#[table = "nl_boards"]
struct Board {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    public: bool,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    pins: HasMany<Pin>,
}

#[onrush::actions]
impl Board {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Board> {
        Filter::owned_by(actor).or(Board::PUBLIC.eq(true))
    }
}

/// An actor-aware child: each user sees only their own pins, on a board they can read.
#[derive(Clone, toasty::Model, Resource)]
#[table = "nl_pins"]
struct Pin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    note: String,
    #[rush(parent)]
    #[index]
    board_id: Uuid,
    #[rush(actor)]
    author_id: i64,
    #[belongs_to(key = board_id, references = id)]
    board: BelongsTo<Board>,
}

/// A live parent whose child is **not** live.
#[derive(Clone, toasty::Model, Resource)]
#[table = "nl_cartons"]
struct Carton {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    toys: HasMany<Toy>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "nl_toys"]
struct Toy {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(parent)]
    #[index]
    carton_id: Uuid,
    #[belongs_to(key = carton_id, references = id)]
    carton: BelongsTo<Carton>,
}

onrush::routes! {
    resources "/boards" => derived Board {
        resources "/pins" => derived Pin { live; };
    }
    resources "/cartons" => derived Carton {
        live;
        resources "/toys" => derived Toy;
    }
}

struct Harness {
    client: TestClient,
    router: Router,
    repo: Repo,
}

async fn setup() -> Harness {
    let repo = Repo::builder()
        .register::<Board>()
        .register::<Pin>()
        .register::<Carton>()
        .register::<Toy>()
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

async fn board(repo: &Repo, name: &str, owner: i64, public: bool) -> Board {
    repo.create_with::<Board>(
        Changeset::new()
            .put(Board::NAME, name)
            .put(Board::OWNER_ID, owner)
            .put(Board::PUBLIC, public),
    )
    .await
    .unwrap()
}

async fn pin(repo: &Repo, board: &Board, note: &str, author: i64) -> Pin {
    repo.create_with::<Pin>(
        Changeset::new()
            .put(Pin::NOTE, note)
            .put(Pin::BOARD_ID, board.id)
            .put(Pin::AUTHOR_ID, author),
    )
    .await
    .unwrap()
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

fn stream_url_of(html: &str) -> String {
    let start = html.find("data-rush-live-url=\"").expect("a live region") + 20;
    let end = start + html[start..].find('"').unwrap();
    html[start..end].replace("&amp;", "&")
}

#[tokio::test]
async fn each_mount_opts_in_on_its_own() {
    let h = setup().await;
    h.client.log_in(1);
    let b = board(&h.repo, "b", 1, false).await;
    let p = pin(&h.repo, &b, "hello", 1).await;
    // A live child under a static parent: the child has the region, the parent page has none.
    h.client
        .get(&format!("/boards/{}/pins", b.id))
        .await
        .assert_ok()
        .assert_text_contains(&format!(
            "data-rush-live-url=\"/boards/{}/pins/live?page=1&amp;d=",
            b.id
        ));
    h.client
        .get(&format!("/boards/{}/pins/{}", b.id, p.id))
        .await
        .assert_ok()
        .assert_text_contains(&format!(
            "data-rush-live-url=\"/boards/{}/pins/{}/live?d=",
            b.id, p.id
        ))
        .assert_text_contains(&format!("data-rush-live-gone=\"/boards/{}/pins\"", b.id));
    let parent = h.client.get(&format!("/boards/{}", b.id)).await;
    parent.assert_ok();
    assert!(!parent.text().contains("rush-live-region"));

    // A live parent does not make its child live.
    let c = h
        .repo
        .create_with::<Carton>(Changeset::new().put(Carton::NAME, "c"))
        .await
        .unwrap();
    h.repo
        .create_with::<Toy>(
            Changeset::new()
                .put(Toy::NAME, "t")
                .put(Toy::CARTON_ID, c.id),
        )
        .await
        .unwrap();
    h.client
        .get(&format!("/cartons/{}", c.id))
        .await
        .assert_ok()
        .assert_text_contains("rush-live-region");
    let toys = h.client.get(&format!("/cartons/{}/toys", c.id)).await;
    toys.assert_ok();
    assert!(!toys.text().contains("rush-live-region"));
    h.client
        .get(&format!("/cartons/{}/toys/live", c.id))
        .await
        .assert_status(404);
}

#[tokio::test]
async fn a_hidden_parent_is_a_404_at_connect() {
    let h = setup().await;
    h.client.log_in(1);
    let theirs = board(&h.repo, "bobs", 2, false).await;
    let p = pin(&h.repo, &theirs, "x", 2).await;
    assert_eq!(
        open(&h, &format!("/boards/{}/pins/live", theirs.id))
            .await
            .err(),
        Some(StatusCode::NOT_FOUND)
    );
    assert_eq!(
        open(&h, &format!("/boards/{}/pins/{}/live", theirs.id, p.id))
            .await
            .err(),
        Some(StatusCode::NOT_FOUND)
    );
    // A malformed or missing parent is the same answer.
    assert_eq!(
        open(&h, "/boards/not-a-uuid/pins/live").await.err(),
        Some(StatusCode::NOT_FOUND)
    );
}

#[tokio::test]
async fn a_child_write_refreshes_the_stream_of_its_own_parent_only() {
    let h = setup().await;
    h.client.log_in(1);
    let a = board(&h.repo, "a", 1, false).await;
    let b = board(&h.repo, "b", 1, false).await;
    let mut sa = open(&h, &format!("/boards/{}/pins/live", a.id))
        .await
        .unwrap();
    let mut sb = open(&h, &format!("/boards/{}/pins/live", b.id))
        .await
        .unwrap();

    pin(&h.repo, &a, "on a", 1).await;
    sa.until("event: refresh").await;
    let seen = sb.drain(Duration::from_millis(500)).await.to_string();
    assert_eq!(refreshes(&seen), 0, "board b has no change: {seen}");
    h.client
        .get(&format!("/boards/{}/pins", a.id))
        .await
        .assert_ok()
        .assert_text_contains("on a");

    pin(&h.repo, &b, "on b", 1).await;
    sb.until("event: refresh").await;
    let seen = sa.drain(Duration::from_millis(400)).await;
    assert_eq!(refreshes(seen), 1, "{seen}");
}

#[tokio::test]
async fn another_users_private_child_sends_nothing() {
    let h = setup().await;
    h.client.log_in(1);
    let shared = board(&h.repo, "shared", 2, true).await; // public: alice can read the board
    let mut stream = open(&h, &format!("/boards/{}/pins/live", shared.id))
        .await
        .unwrap();
    pin(&h.repo, &shared, "bobs secret", 2).await;
    let seen = stream.drain(Duration::from_millis(600)).await.to_string();
    assert_eq!(refreshes(&seen), 0, "alice cannot read bobs pin: {seen}");
    assert!(
        !seen.contains("bobs secret"),
        "no data on the stream: {seen}"
    );
    pin(&h.repo, &shared, "alices", 1).await;
    stream.until("event: refresh").await;
}

#[tokio::test]
async fn a_moved_row_refreshes_both_parents() {
    let h = setup().await;
    h.client.log_in(1);
    let old = board(&h.repo, "old", 1, false).await;
    let new = board(&h.repo, "new", 1, false).await;
    let moved = pin(&h.repo, &old, "moving", 1).await;
    let mut s_old = open(&h, &format!("/boards/{}/pins/live", old.id))
        .await
        .unwrap();
    let mut s_new = open(&h, &format!("/boards/{}/pins/live", new.id))
        .await
        .unwrap();
    let mut s_row = open(&h, &format!("/boards/{}/pins/{}/live", old.id, moved.id))
        .await
        .unwrap();

    h.repo
        .update_with::<Pin>(moved.id, Changeset::new().put(Pin::BOARD_ID, new.id))
        .await
        .unwrap();
    s_old.until("event: refresh").await; // the old parent's page drops the row
    s_new.until("event: refresh").await; // the new parent's page gets it
    s_row.until("event: gone").await; // the record is not in the old parent any more
    h.client
        .get(&format!("/boards/{}/pins", old.id))
        .await
        .assert_ok();
    assert!(
        !h.client
            .get(&format!("/boards/{}/pins", old.id))
            .await
            .text()
            .contains("moving")
    );
    h.client
        .get(&format!("/boards/{}/pins", new.id))
        .await
        .assert_text_contains("moving");
}

#[tokio::test]
async fn a_bulk_write_refreshes_the_child_index() {
    let h = setup().await;
    h.client.log_in(1);
    let a = board(&h.repo, "a", 1, false).await;
    let b = board(&h.repo, "b", 1, false).await;
    pin(&h.repo, &a, "one", 1).await;
    pin(&h.repo, &b, "two", 1).await;
    let mut sa = open(&h, &format!("/boards/{}/pins/live", a.id))
        .await
        .unwrap();
    let mut sb = open(&h, &format!("/boards/{}/pins/live", b.id))
        .await
        .unwrap();

    // A bulk write under board a: board a refreshes, board b does not.
    let n = h
        .repo
        .as_actor(Actor::user(1))
        .under::<Board>(a.id)
        .await
        .unwrap()
        .query::<Pin>()
        .unwrap()
        .update_all(Changeset::new().put(Pin::NOTE, "bulk"))
        .await
        .unwrap();
    assert_eq!(n, 1);
    sa.until("event: refresh").await;
    let seen = sb.drain(Duration::from_millis(500)).await.to_string();
    assert_eq!(refreshes(&seen), 0, "{seen}");

    // A coarse bulk write that names no parent (`coarse_notice`) reaches every child stream.
    h.repo
        .query::<Pin>()
        .coarse_notice()
        .update_all(Changeset::new().put(Pin::NOTE, "everywhere"))
        .await
        .unwrap();
    sb.until("event: refresh").await;
    let seen = sa.drain(Duration::from_millis(600)).await.to_string();
    assert_eq!(
        refreshes(&seen),
        2,
        "the first bulk and the coarse one: {seen}"
    );
}

#[tokio::test]
async fn a_bulk_move_refreshes_both_parents() {
    // A bulk move to another parent cannot name the old parent: the notice is coarse and
    // has no parent, so it reaches every child stream.
    let h = setup().await;
    h.client.log_in(1);
    let old = board(&h.repo, "old", 1, false).await;
    let new = board(&h.repo, "new", 1, false).await;
    let moved = pin(&h.repo, &old, "moving", 1).await;
    let mut s_old = open(&h, &format!("/boards/{}/pins/live", old.id))
        .await
        .unwrap();
    let mut s_new = open(&h, &format!("/boards/{}/pins/live", new.id))
        .await
        .unwrap();
    h.repo
        .query::<Pin>()
        .filter(Pin::ID.eq(moved.id))
        .update_all(Changeset::new().put(Pin::BOARD_ID, new.id))
        .await
        .unwrap();
    s_old.until("event: refresh").await;
    s_new.until("event: refresh").await;
}

#[tokio::test]
async fn a_current_nested_page_gets_no_refresh_at_connect() {
    let h = setup().await;
    h.client.log_in(1);
    let a = board(&h.repo, "a", 1, false).await;
    let p = pin(&h.repo, &a, "one", 1).await;
    for page in [
        format!("/boards/{}/pins", a.id),
        format!("/boards/{}/pins/{}", a.id, p.id),
    ] {
        let html = h.client.get(&page).await;
        let mut stream = open(&h, &stream_url_of(&html.text())).await.unwrap();
        let seen = stream.drain(Duration::from_millis(400)).await.to_string();
        assert_eq!(refreshes(&seen), 0, "{page}: {seen}");
    }
}

#[tokio::test]
async fn a_write_whose_notice_names_no_parent_still_refreshes_the_child_index() {
    // `delete_unless_last` and a manual notice do not know the parent key of the row. The
    // child index of every parent must still hear them (through the bulk topic).
    let h = setup().await;
    h.client.log_in(1);
    let a = board(&h.repo, "a", 1, false).await;
    let first = pin(&h.repo, &a, "first", 1).await;
    let second = pin(&h.repo, &a, "second", 1).await;
    let mut sa = open(&h, &format!("/boards/{}/pins/live", a.id))
        .await
        .unwrap();

    let n = h
        .repo
        .query::<Pin>()
        .filter(Pin::ID.eq(first.id))
        .delete_unless_last(onrush_orm::SiblingGuard::Require, "board_id")
        .await
        .unwrap();
    assert_eq!(n, 1);
    sa.until("event: refresh").await;

    // A write the ORM did not make (raw SQL), then the manual notice for it.
    let mut conn = h.repo.db().connection().await.unwrap();
    toasty::sql::statement("UPDATE nl_pins SET note = 'raw'".to_string())
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);
    let seen = sa.drain(Duration::from_millis(300)).await.to_string();
    assert_eq!(refreshes(&seen), 1, "raw SQL publishes nothing: {seen}");
    h.repo
        .notify_changed_now::<Pin>(onrush_orm::ChangeKind::Updated, [second.id])
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while refreshes(&sa.seen) < 2 && tokio::time::Instant::now() < deadline {
        sa.drain(Duration::from_millis(100)).await;
    }
    assert_eq!(refreshes(&sa.seen), 2, "the manual notice: {}", sa.seen);
}

#[tokio::test]
async fn a_parent_hidden_mid_stream_ends_the_child_streams() {
    let h = setup().await;
    h.client.log_in(1);
    // Bob's board is public, so alice reads it and her own pin on it.
    let shared = board(&h.repo, "shared", 2, true).await;
    let mine = pin(&h.repo, &shared, "alices", 1).await;
    let mut index = open(&h, &format!("/boards/{}/pins/live", shared.id))
        .await
        .unwrap();
    let mut show = open(&h, &format!("/boards/{}/pins/{}/live", shared.id, mine.id))
        .await
        .unwrap();

    // Bob makes the board private. No child notice yet: the streams stay open and quiet.
    h.repo
        .update_with::<Board>(shared.id, Changeset::new().put(Board::PUBLIC, false))
        .await
        .unwrap();
    // The next child write makes both streams read again, under alice's scope: the parent is
    // hidden now. The show stream says `gone`, the index stream ends with no frame.
    h.repo
        .update_with::<Pin>(mine.id, Changeset::new().put(Pin::NOTE, "edited"))
        .await
        .unwrap();
    show.until("event: gone").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let ended = loop {
        match tokio::time::timeout_at(deadline, futures_next(&mut index.body)).await {
            Ok(None) => break true,
            Ok(Some(Ok(chunk))) => index.seen.push_str(&String::from_utf8_lossy(&chunk)),
            Ok(Some(Err(_))) => break true,
            Err(_) => break false,
        }
    };
    assert!(ended, "the index stream ends: {}", index.seen);
    assert_eq!(refreshes(&index.seen), 0, "{}", index.seen);
    assert!(!index.seen.contains("edited"));
    // The browser connects again and gets the page's answer.
    assert_eq!(
        open(&h, &format!("/boards/{}/pins/live", shared.id))
            .await
            .err(),
        Some(StatusCode::NOT_FOUND)
    );
}

#[tokio::test]
async fn a_destroyed_parent_ends_the_child_index_and_the_child_show_says_gone() {
    let h = setup().await;
    h.client.log_in(1);
    let doomed = board(&h.repo, "doomed", 1, false).await;
    let other = board(&h.repo, "other", 1, false).await;
    let mine = pin(&h.repo, &doomed, "goes with the board", 1).await;
    let safe = pin(&h.repo, &other, "stays", 1).await;
    let mut index = open(&h, &format!("/boards/{}/pins/live", doomed.id))
        .await
        .unwrap();
    let mut show = open(&h, &format!("/boards/{}/pins/{}/live", doomed.id, mine.id))
        .await
        .unwrap();
    let mut elsewhere = open(&h, &format!("/boards/{}/pins/live", other.id))
        .await
        .unwrap();

    // The cascade removes the pin with the board. Only the cascade notices tell the streams:
    // the board's own notice goes to the board topics, which no child stream listens on.
    assert!(h.repo.destroy::<Board>(doomed.id).await.unwrap());
    assert!(h.repo.fetch::<Pin>(mine.id).await.unwrap().is_none());

    // The page would answer 404, so the index stream ends with no frame, and the browser's
    // new connect gets that 404. The show stream says `gone`.
    show.until("event: gone").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let ended = loop {
        match tokio::time::timeout_at(deadline, futures_next(&mut index.body)).await {
            Ok(None) | Ok(Some(Err(_))) => break true,
            Ok(Some(Ok(chunk))) => index.seen.push_str(&String::from_utf8_lossy(&chunk)),
            Err(_) => break false,
        }
    };
    assert!(ended, "the index stream ends: {}", index.seen);
    assert_eq!(refreshes(&index.seen), 0, "{}", index.seen);
    assert_eq!(
        open(&h, &format!("/boards/{}/pins/live", doomed.id))
            .await
            .err(),
        Some(StatusCode::NOT_FOUND)
    );

    // The stream of another board hears nothing, and still works.
    assert_eq!(
        refreshes(elsewhere.drain(Duration::from_millis(300)).await),
        0
    );
    h.repo
        .update_with::<Pin>(safe.id, Changeset::new().put(Pin::NOTE, "still here"))
        .await
        .unwrap();
    elsewhere.until("event: refresh").await;
}
