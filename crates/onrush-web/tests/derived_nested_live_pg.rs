//! `live;` on a nested derived child whose parent and child have **`i64` keys**, on PostgreSQL.
//! The write side names the parent with the integer key that it reads off the row. The stream
//! names it with the integer key that `under` checked. Both must build the same topic string.
//!
//! The test runs on in-memory SQLite by default (toasty 0.12 stores an `#[auto]` `i64` key in
//! 8 bytes there) and on PostgreSQL when `TEST_DATABASE_URL` is set and the crate is built with
//! `--features onrush-orm/postgres` (CI's `postgres` job).

use std::time::Duration;

use onrush::prelude::*;
use onrush_orm::changes::{parent_topic, resource_topic};
use onrush_test::TestClient;
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "nlpg_shelves"]
struct Shelf {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    name: String,
    #[has_many]
    books: HasMany<Book>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "nlpg_books"]
struct Book {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    #[rush(parent)]
    #[index]
    shelf_id: i64,
    #[belongs_to(key = shelf_id, references = id)]
    shelf: BelongsTo<Shelf>,
}

onrush::routes! {
    resources "/shelves" => derived Shelf {
        resources "/books" => derived Book { live; };
    }
}

async fn run(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn shelf(repo: &Repo, name: &str) -> Shelf {
    repo.create_with::<Shelf>(Changeset::new().put(Shelf::NAME, name))
        .await
        .unwrap()
}

async fn book(repo: &Repo, shelf: &Shelf, title: &str) -> Book {
    repo.create_with::<Book>(
        Changeset::new()
            .put(Book::TITLE, title)
            .put(Book::SHELF_ID, shelf.id),
    )
    .await
    .unwrap()
}

async fn next(
    body: &mut axum::body::BodyDataStream,
) -> Option<Result<axum::body::Bytes, axum::Error>> {
    use tokio_stream::StreamExt;
    body.next().await
}

/// Everything `body` sends within `wait`.
async fn drain(body: &mut axum::body::BodyDataStream, wait: Duration) -> String {
    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + wait;
    while let Ok(Some(Ok(chunk))) = tokio::time::timeout_at(deadline, next(body)).await {
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
    seen
}

async fn open(router: &Router, path: &str) -> axum::body::BodyDataStream {
    let response = router
        .clone()
        .oneshot(
            axum::http::Request::get(path)
                .header("accept", "text/event-stream")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    let mut body = response.into_body().into_data_stream();
    assert!(
        drain(&mut body, Duration::from_millis(300))
            .await
            .contains("retry")
    );
    body
}

#[tokio::test]
async fn an_i64_parent_names_the_same_topic_on_both_sides() {
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = match Repo::builder()
        .register::<Shelf>()
        .register::<Book>()
        .connect(&url)
        .await
    {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            return;
        }
        Err(e) => panic!("could not connect to {url}: {e}"),
    };
    run(&repo, "DROP TABLE IF EXISTS nlpg_books").await;
    run(&repo, "DROP TABLE IF EXISTS nlpg_shelves").await;
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let raw = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(raw.clone(), state.clone());
    let router = raw.with_state(state.clone());

    let a = shelf(&repo, "a").await;
    let b = shelf(&repo, "b").await;
    let first = book(&repo, &a, "first").await;
    // The pages work on integer keys.
    client
        .get(&format!("/shelves/{}/books", a.id))
        .await
        .assert_ok()
        .assert_text_contains(&format!(
            "data-rush-live-url=\"/shelves/{}/books/live?page=1&amp;d=",
            a.id
        ));

    let mut index = open(&router, &format!("/shelves/{}/books/live", a.id)).await;
    let mut show = open(
        &router,
        &format!("/shelves/{}/books/{}/live", a.id, first.id),
    )
    .await;
    let hub = state.pubsub();
    assert_eq!(hub.subscriber_count(&parent_topic::<Book>(a.id)), 1);
    assert_eq!(hub.subscriber_count(&resource_topic::<Book>()), 0);

    // Another shelf's write: no frame.
    book(&repo, &b, "elsewhere").await;
    let seen = drain(&mut index, Duration::from_millis(500)).await;
    assert!(!seen.contains("event: refresh"), "{seen}");

    // Its own shelf's write: the topic string matches, so a frame comes.
    book(&repo, &a, "second").await;
    let seen = drain(&mut index, Duration::from_millis(800)).await;
    assert!(seen.contains("event: refresh"), "{seen}");

    // A destroy reads the parent key first (an integer from PostgreSQL) and names the same topic.
    repo.destroy::<Book>(first.id).await.unwrap();
    let seen = drain(&mut index, Duration::from_millis(800)).await;
    assert!(seen.contains("event: refresh"), "{seen}");
    let seen = drain(&mut show, Duration::from_millis(800)).await;
    assert!(seen.contains("event: gone"), "{seen}");

    // A cascade names the integer ids it removes, on the parent topic of the destroyed shelf:
    // the index stream reads again, finds no shelf, and ends. (Fresh streams: the ones above
    // have seen their `gone`.)
    let c = shelf(&repo, "c").await;
    let held = book(&repo, &c, "held").await;
    let mut index = open(&router, &format!("/shelves/{}/books/live", c.id)).await;
    let mut show = open(
        &router,
        &format!("/shelves/{}/books/{}/live", c.id, held.id),
    )
    .await;
    repo.destroy::<Shelf>(c.id).await.unwrap();
    let seen = drain(&mut show, Duration::from_millis(800)).await;
    assert!(seen.contains("event: gone"), "{seen}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut ended = false;
    while let Ok(chunk) = tokio::time::timeout_at(deadline, next(&mut index)).await {
        match chunk {
            None | Some(Err(_)) => {
                ended = true;
                break;
            }
            Some(Ok(bytes)) => assert!(
                !String::from_utf8_lossy(&bytes).contains("event: refresh"),
                "a destroyed parent sends no refresh"
            ),
        }
    }
    assert!(ended, "the index stream of a destroyed shelf ends");
}
