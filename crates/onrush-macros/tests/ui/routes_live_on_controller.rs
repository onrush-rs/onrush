//! `live;` belongs to a derived mount. A controller renders its own pages, so the compile error
//! says so and names the way out.
use onrush_web::prelude::*;

struct PostsController;

impl Controller for PostsController {
    fn base_path() -> &'static str {
        "/posts"
    }
}

onrush_web::routes! {
    resources "/posts" => PostsController { live; };
}

fn main() {}
