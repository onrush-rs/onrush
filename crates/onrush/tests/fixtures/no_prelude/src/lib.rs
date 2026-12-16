//! A crate that depends only on `onrush`. The models live in a module with no imports at
//! all (no `onrush::prelude`, no `toasty`), and share it, so the expansion's own imports
//! must be enough and must not collide.

pub mod models {
    #[onrush::resource]
    pub struct Post {
        #[rush(required, max_length = 140)]
        pub title: String,
        #[has_many]
        pub comments: onrush::orm::HasMany<Comment>,
    }

    #[onrush::resource(id = Uuid)]
    pub struct Comment {
        #[rush(required)]
        pub body: String,
        #[index]
        pub post_id: onrush::uuid::Uuid,
        #[belongs_to(key = post_id, references = id)]
        pub post: onrush::orm::BelongsTo<Post>,
    }
}

pub fn resource_names() -> Vec<&'static str> {
    use onrush::orm::Resource;
    vec![
        models::Post::resource_schema().name,
        models::Comment::resource_schema().name,
    ]
}
