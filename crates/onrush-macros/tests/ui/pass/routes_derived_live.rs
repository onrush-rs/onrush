//! `live;` on a derived mount compiles, beside `actions` and `with`, and declares its two
//! stream routes for `path!`. A nested derived child takes `live;` too, with its own two routes.
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    published: bool,
    #[has_many]
    comments: HasMany<Comment>,
}

#[onrush_orm::actions]
impl Post {
    #[action]
    fn publish(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::PUBLISHED, true))
    }
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[index]
    #[rush(parent)]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
}

onrush_web::routes! {
    resources "/posts" => derived Post {
        actions publish;
        live;
        resources "/comments" => derived Comment { live; };
    }
}

fn main() {
    let id = Uuid::nil();
    assert_eq!(path!("/posts/live").to_string(), "/posts/live");
    assert_eq!(
        path!("/posts/{id}/live", id).to_string(),
        format!("/posts/{id}/live")
    );
    assert_eq!(
        path!("/posts/{post_id}/comments/live", post_id = id).to_string(),
        format!("/posts/{id}/comments/live")
    );
    assert_eq!(
        path!("/posts/{post_id}/comments/{id}/live", post_id = id, id = id).to_string(),
        format!("/posts/{id}/comments/{id}/live")
    );
    let _ = routes();
}
