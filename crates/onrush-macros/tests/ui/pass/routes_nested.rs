//! `resources "/posts" => PostsController { resources "/comments" => CommentsController; }`:
//! the nested block expands to `/posts/{post_id}/comments…`, feeds `path!` (named and
//! normalized spellings) and `ROUTE_PATTERNS`, and `routes()` wires routes that resolve.
//! The parent keeps its own four routes; `as <name>` renames the placeholder for a parent
//! whose path is not a regular plural.

use onrush_core::Config;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::{AppState, Controller};

struct PostsController;
impl Controller for PostsController {
    fn base_path() -> &'static str {
        "/posts"
    }
}

/// A nested controller's `base_path` is its own segment, relative to the parent.
struct CommentsController;
impl Controller for CommentsController {
    fn base_path() -> &'static str {
        "/comments"
    }
}

struct PeopleController;
impl Controller for PeopleController {
    fn base_path() -> &'static str {
        "/people"
    }
}

struct NotesController;
impl Controller for NotesController {
    fn base_path() -> &'static str {
        "/notes"
    }
}

onrush_web::routes! {
    resources "/posts" => PostsController {
        resources "/comments" => CommentsController;
    }
    resources "/people" => PeopleController as person_id {
        resources "/notes" => NotesController;
    };
}

fn main() {
    // The nested shapes, in both spellings, positional and named.
    assert_eq!(
        path!("/posts/{}/comments", 3).as_str(),
        "/posts/3/comments"
    );
    assert_eq!(
        path!("/posts/{}/comments/{}", 3, 9).as_str(),
        "/posts/3/comments/9"
    );
    assert_eq!(
        path!("/posts/{}/comments/{}/edit", 3, 9).as_str(),
        "/posts/3/comments/9/edit"
    );
    assert_eq!(
        path!("/posts/{}/comments/new", 3).as_str(),
        "/posts/3/comments/new"
    );
    assert_eq!(
        path!("/posts/{post_id}/comments/{id}", post_id = 3, id = 9).as_str(),
        "/posts/3/comments/9"
    );
    assert_eq!(
        path!("/posts/{}/comments", 3, ?page = 2).as_str(),
        "/posts/3/comments?page=2"
    );
    // A parent id that would escape its slot is encoded, not interpreted.
    assert_eq!(
        path!("/posts/{}/comments", "../x").as_str(),
        "/posts/..%2Fx/comments"
    );
    // The parent's own routes are untouched.
    assert_eq!(path!("/posts/{}", 3).as_str(), "/posts/3");
    // `as person_id` names the placeholder.
    assert_eq!(
        path!("/people/{person_id}/notes", 4).as_str(),
        "/people/4/notes"
    );

    assert_eq!(
        ROUTE_PATTERNS,
        &[
            ("GET,POST", "/people"),
            ("GET", "/people/new"),
            ("GET,PUT,PATCH,DELETE", "/people/{id}"),
            ("GET", "/people/{id}/edit"),
            ("GET,POST", "/people/{person_id}/notes"),
            ("GET", "/people/{person_id}/notes/new"),
            ("GET,PUT,PATCH,DELETE", "/people/{person_id}/notes/{id}"),
            ("GET", "/people/{person_id}/notes/{id}/edit"),
            ("GET,POST", "/posts"),
            ("GET", "/posts/new"),
            ("GET,PUT,PATCH,DELETE", "/posts/{id}"),
            ("GET", "/posts/{id}/edit"),
            ("GET,POST", "/posts/{post_id}/comments"),
            ("GET", "/posts/{post_id}/comments/new"),
            ("GET,PUT,PATCH,DELETE", "/posts/{post_id}/comments/{id}"),
            ("GET", "/posts/{post_id}/comments/{id}/edit"),
        ],
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        use onrush_web::axum::body::Body;
        use onrush_web::axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        repo.sync_schema().await.unwrap();
        let state = AppState::new(&Config::for_test(), repo, PubSub::new());
        let router = routes().with_state(state);
        let get = |path: &'static str| {
            Request::builder()
                .uri(path)
                .body(Body::empty())
                .unwrap()
        };
        // Every nested route resolves to the (unimplemented) controller action: 501, not 404.
        for path in [
            "/posts/1/comments",
            "/posts/1/comments/new",
            "/posts/1/comments/2",
            "/posts/1/comments/2/edit",
            "/people/1/notes",
            "/people/1/notes/2",
            "/posts/1",
            "/posts/1/edit",
        ] {
            let status = router.clone().oneshot(get(path)).await.unwrap().status();
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{path}");
        }
        // Flat mounts were never declared: `/comments` is a 404.
        for path in ["/comments", "/comments/2", "/notes"] {
            let status = router.clone().oneshot(get(path)).await.unwrap().status();
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
    });
}
