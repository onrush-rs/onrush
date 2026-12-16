//! `as id` would give the parent's placeholder the child's own `{id}` name.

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

onrush_web::routes! {
    resources "/posts" => PostsController as id {
        resources "/comments" => CommentsController;
    }
}

fn main() {}
