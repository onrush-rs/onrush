//! The 0.21 spellings removed in 0.23: `FieldRef::in_`, `Query::delete_all`, `live_mount`
//! and `live_mount_with` no longer exist, so each is the compiler's ordinary "not found"
//! error (which suggests the similarly named replacement). The replacements stay clean.
use onrush_orm::prelude::*;

#[onrush_orm::resource]
struct Post {
    #[rush(max_length = 80)]
    title: String,
}

async fn uses(repo: &Repo) {
    let _ = Post::TITLE.is_in(["a"]);
    let _ = Post::TITLE.in_(["a"]);
    let _ = repo.query::<Post>().destroy_all().await;
    let _ = repo.query::<Post>().delete_all().await;
}

fn live(session: &onrush_web::session::Session) {
    let v = onrush_live::prelude::Value::Null;
    let _ = onrush_live::live_container(session, "x", &v);
    let _ = onrush_live::live_mount(session, "x", &v);
    let _ = onrush_live::live_mount_with(session, "x", &v, Default::default());
}

fn main() {
    let _ = uses;
    let _ = live;
}
