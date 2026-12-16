//! A controller declared nested is not also mounted flat: the flat routes would skip the
//! parent check the nested controller relies on.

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
    resources "/posts" => PostsController {
        resources "/comments" => CommentsController;
    }
    resources "/comments" => CommentsController;
}

fn main() {}
