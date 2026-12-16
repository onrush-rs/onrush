//! A misspelled nested `path!` is a compile error with a suggestion, like a flat one.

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
}

fn main() {
    // Misspelled child segment.
    let _ = path!("/posts/{}/commnets", 1);
    // The flat form was never declared.
    let _ = path!("/comments/{}", 1);
    // Wrong arity: the parent id is missing.
    let _ = path!("/posts/{}/comments/{}", 1);
    // Named spelling with the wrong parent placeholder name.
    let _ = path!("/posts/{post}/comments", 1);
}
