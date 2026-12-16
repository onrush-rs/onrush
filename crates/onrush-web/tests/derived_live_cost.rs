//! The cost of `live;`: a burst of writes is **one** scoped re-read, counted. Its own binary
//! because the counter is process-wide.
//!
//! Own integration binary: the built-in templates need no directory, so nothing here touches the
//! process-global template config.

use std::time::Duration;

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;
use onrush_web::crud::live::DIGEST_READS;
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
async fn a_burst_of_writes_is_one_refresh() {
    let h = setup().await;
    h.client.log_in(1);
    let mut stream = open(&h, "/memos/live").await.unwrap();
    let before = DIGEST_READS.load(std::sync::atomic::Ordering::Relaxed);
    for i in 0..15 {
        h.repo
            .create_with::<Memo>(memo_params(&format!("m{i}"), 1))
            .await
            .unwrap();
    }
    stream.until("event: refresh").await;
    let seen = stream.drain(Duration::from_millis(500)).await.to_string();
    assert_eq!(
        refreshes(&seen),
        1,
        "the burst is one re-read, one frame: {seen}"
    );
    // One read at connect (the authorization gate and baseline), one for the whole burst.
    let reads = DIGEST_READS.load(std::sync::atomic::Ordering::Relaxed) - before;
    assert_eq!(
        reads, 1,
        "15 writes inside the settle window cost one re-read, not 15"
    );
}
