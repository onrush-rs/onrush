//! Nesting is one level deep: a nested resource with its own block is a compile error that
//! says why and what to do instead.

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
struct LikesController;
impl Controller for LikesController {
    fn base_path() -> &'static str {
        "/likes"
    }
}

onrush_web::routes! {
    resources "/posts" => PostsController {
        resources "/comments" => CommentsController {
            resources "/likes" => LikesController;
        }
    }
}

fn main() {}
