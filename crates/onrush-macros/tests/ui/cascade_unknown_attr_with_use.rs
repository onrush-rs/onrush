//! One typo in a `#[rush(..)]` attribute is one error, even when the rest of the program
//! uses the model (its typed handles, `Post::TITLE`, and its relation).
use onrush_orm::uuid::Uuid;
use onrush_orm::{BelongsTo, Changeset, HasMany, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(requird)]
    title: String,
    #[has_many]
    comments: HasMany<Comment>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
    #[rush(max_length = 10)]
    body: String,
}

fn use_it(post: &Post) -> String {
    let _ = (Post::TITLE, Comment::BODY, Comment::POST_ID);
    let _ = Changeset::<Post>::new().put(Post::TITLE, "x");
    post.title.clone()
}

fn main() {}
