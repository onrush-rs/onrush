//! Run with `cargo run -p blog --example post_tags`. All rows live in memory.
use onrush::prelude::*;

#[onrush::resource]
struct Post {
    title: String,
    #[many_to_many(through = PostTag, editable)]
    tags: ManyToMany<Tag>,
}

#[onrush::resource]
struct Tag {
    #[rush(label)]
    name: String,
    #[many_to_many(through = PostTag)]
    posts: ManyToMany<Post>,
}

// The link has its own ID, plus a unique pair. The note describes this use
// of the tag, so it belongs here rather than on every post with that tag.
#[onrush::resource]
#[unique(post_id, tag_id)]
struct PostTag {
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
    #[index]
    tag_id: Uuid,
    #[belongs_to(key = tag_id, references = id)]
    tag: BelongsTo<Tag>,
    #[rush(default = "")]
    note: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let repo = Repo::builder()
        .register::<Post>()
        .register::<Tag>()
        .register::<PostTag>()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    let post = repo
        .create_with::<Post>(Changeset::new().put(Post::TITLE, "A day in Gdańsk"))
        .await?;
    let city = repo
        .create_with::<Tag>(Changeset::new().put(Tag::NAME, "Cities"))
        .await?;
    let travel = repo
        .create_with::<Tag>(Changeset::new().put(Tag::NAME, "Travel"))
        .await?;

    repo.attach_with(
        &post,
        Post::TAGS,
        &city,
        Changeset::new().put(PostTag::NOTE, "Cover photo"),
    )
    .await?;
    repo.sync(&post, Post::TAGS, [city.id, travel.id]).await?;
    let posts = repo
        .query::<Post>()
        .filter(Post::TAGS.any(Tag::NAME.eq("Travel")))
        .preload(Post::TAGS)
        .all()
        .await?;
    assert_eq!(posts.len(), 1);
    let mut names: Vec<_> = posts[0]
        .tags
        .get()
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    names.sort();
    println!("{} — {}", post.title, names.join(", "));

    repo.detach(&post, Post::TAGS, &travel).await?;
    let remaining = repo.list::<PostTag>().await?;
    assert_eq!(remaining[0].note, "Cover photo");
    assert_eq!(repo.count::<Tag>().await?, 2);
    Ok(())
}
