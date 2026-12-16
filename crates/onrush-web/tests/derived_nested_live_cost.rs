//! The cost of a nested `live;` stream, counted: a write to the children of another parent causes
//! **no** re-read (the stream is not even woken), and a bulk notice that names another parent is
//! dropped before any read. Its own binary because the counter is process-wide.

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use onrush::prelude::*;
use onrush_orm::changes::{bulk_topic, parent_topic, resource_topic};
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;
use onrush_web::crud::live::DIGEST_READS;
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "nc_boards"]
struct Board {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    pins: HasMany<Pin>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "nc_pins"]
struct Pin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    note: String,
    #[rush(parent)]
    #[index]
    board_id: Uuid,
    #[belongs_to(key = board_id, references = id)]
    board: BelongsTo<Board>,
}

onrush::routes! {
    resources "/boards" => derived Board {
        resources "/pins" => derived Pin { live; };
    }
}

struct Harness {
    client: TestClient,
    router: Router,
    repo: Repo,
    state: AppState,
}

async fn setup() -> Harness {
    let repo = Repo::builder()
        .register::<Board>()
        .register::<Pin>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    Harness {
        client: TestClient::new(router.clone(), state.clone()),
        router: router.with_state(state.clone()),
        repo,
        state,
    }
}

async fn board(repo: &Repo, name: &str) -> Board {
    repo.create_with::<Board>(Changeset::new().put(Board::NAME, name))
        .await
        .unwrap()
}

async fn pin(repo: &Repo, board: &Board, note: &str) {
    repo.create_with::<Pin>(
        Changeset::new()
            .put(Pin::NOTE, note)
            .put(Pin::BOARD_ID, board.id),
    )
    .await
    .unwrap();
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
async fn only_the_notices_of_its_own_parent_cause_a_read() {
    let h = setup().await;
    h.client.log_in(1);
    let a = board(&h.repo, "a").await;
    let b = board(&h.repo, "b").await;
    let mut sa = open(&h, &format!("/boards/{}/pins/live", a.id))
        .await
        .unwrap();
    let reads = || DIGEST_READS.load(Relaxed);

    // The stream listens on the parent topic of board a and on the bulk topic. It does not
    // listen on the topic of the whole table, so a plain write to another board wakes nobody.
    let hub = h.state.pubsub();
    assert_eq!(hub.subscriber_count(&parent_topic::<Pin>(a.id)), 1);
    assert_eq!(hub.subscriber_count(&bulk_topic::<Pin>()), 1);
    assert_eq!(hub.subscriber_count(&parent_topic::<Pin>(b.id)), 0);
    assert_eq!(hub.subscriber_count(&resource_topic::<Pin>()), 0);

    // Writes to the pins of board b: the stream of board a does not read.
    let before = reads();
    for n in 0..5 {
        pin(&h.repo, &b, &format!("b{n}")).await;
    }
    let seen = sa.drain(Duration::from_millis(600)).await.to_string();
    assert_eq!(refreshes(&seen), 0, "{seen}");
    assert_eq!(
        reads(),
        before,
        "another parent's writes must cause no re-read"
    );

    // A coarse bulk notice that names board b reaches the bulk topic, so the stream is woken.
    // The filter drops it before any read.
    h.repo
        .as_actor(Actor::System)
        .under::<Board>(b.id)
        .await
        .unwrap()
        .query::<Pin>()
        .unwrap()
        .coarse_notice()
        .update_all(Changeset::new().put(Pin::NOTE, "bulk"))
        .await
        .unwrap();
    sa.drain(Duration::from_millis(400)).await;
    assert_eq!(
        reads(),
        before,
        "a bulk notice of another parent must cause no re-read"
    );

    // The counter works: a burst of writes to board a is one read and one frame.
    for n in 0..5 {
        pin(&h.repo, &a, &format!("a{n}")).await;
    }
    sa.until("event: refresh").await;
    sa.drain(Duration::from_millis(300)).await;
    assert_eq!(
        reads(),
        before + 1,
        "a burst for its own parent is one read"
    );

    // A coarse bulk write that names no parent may concern it: one read.
    h.repo
        .query::<Pin>()
        .coarse_notice()
        .update_all(Changeset::new().put(Pin::NOTE, "all"))
        .await
        .unwrap();
    sa.drain(Duration::from_millis(400)).await;
    assert_eq!(reads(), before + 2, "a coarse bulk notice is one read");
}
