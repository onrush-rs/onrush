//! The other ways to reach a write with a handle of the wrong class (ADR 0006): a `cast` of a
//! managed column, a cross-field rule, a mixed `validate_required` tuple, a long `cast` tuple
//! with one bad handle at the end, and `AnyField::from` on a non-writable handle.
use onrush_orm::prelude::*;
use onrush_orm::AnyField;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    body: String,
    #[rush(readonly)]
    published: bool,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
}

fn main() {
    let params = std::collections::BTreeMap::new();
    let _ = Changeset::<Post>::new().cast(&params, Post::CREATED_AT);
    let _ = Changeset::<Post>::new().validate_confirmation(Post::CREATED_AT, Post::UPDATED_AT);
    let _ = Changeset::<Post>::new().validate_with(Post::ID, "no", |_| true);
    let _ = Changeset::<Post>::new().validate_required((Post::TITLE, Post::UPDATED_AT));
    let _ = Changeset::<Post>::new().cast(
        &params,
        (
            Post::TITLE, Post::BODY, Post::TITLE, Post::BODY, Post::TITLE, Post::BODY,
            Post::TITLE, Post::BODY, Post::TITLE, Post::BODY, Post::TITLE, Post::BODY,
            Post::TITLE, Post::BODY, Post::TITLE, Post::PUBLISHED,
        ),
    );
    let _: AnyField<Post> = AnyField::from(Post::PUBLISHED);
    let _: AnyField<Post> = Post::ID.into();
}
