//! A nested controller's `base_path()` is its own segment, relative to the parent. One that
//! disagrees with its `routes!` line (here the full path, as a flat controller would spell it)
//! is refused when the router is built, before it can mount `/posts/{post_id}/posts/…`.

use onrush::prelude::*;

onrush::routes! {
    resources "/posts" => PostsController {
        resources "/comments" => CommentsController;
    }
}

struct PostsController;
impl Controller for PostsController {
    fn base_path() -> &'static str {
        "/posts"
    }
}

struct CommentsController;
impl Controller for CommentsController {
    fn base_path() -> &'static str {
        "/posts/{post_id}/comments"
    }
}

#[test]
#[should_panic(expected = "disagrees with its Controller::base_path()")]
fn a_nested_base_path_must_be_the_childs_own_segment() {
    let _ = routes();
}
