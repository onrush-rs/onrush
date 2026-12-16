//! A nested base is the child's own segment: placeholders are the macro's job.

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
        resources "/{post_id}/comments" => CommentsController;
    }
}

fn main() {}
