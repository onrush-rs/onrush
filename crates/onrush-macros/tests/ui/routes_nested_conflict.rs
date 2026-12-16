//! A nested route collides with a hand-declared route of the same shape under another
//! placeholder name (`/posts/{id}/comments` vs the derived `/posts/{post_id}/comments`):
//! axum would panic at startup, so it is a compile error.

use onrush_web::Controller;

struct PostsController;
impl Controller for PostsController {
    fn base_path() -> &'static str {
        "/posts"
    }
}
struct CommentsController;
impl Controller for CommentsController {
    fn base_path() -> &'static str {
        "/comments"
    }
}

async fn act() {}

onrush_web::routes! {
    post "/posts/{id}/comments" => act;
    resources "/posts" => PostsController {
        resources "/comments" => CommentsController;
    }
}

fn main() {}
