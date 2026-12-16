use onrush_orm::{
    Actor, BelongsTo, Changeset, HasMany, ManyToMany, RelKind, Repo, Resource, resource,
};

#[resource]
#[table = "m2m_posts"]
struct Post {
    name: String,
    #[has_many]
    links: HasMany<PostTag>,
    #[many_to_many(through = PostTag, editable)]
    tags: ManyToMany<Tag>,
}

#[resource]
#[table = "m2m_tags"]
struct Tag {
    #[rush(label)]
    name: String,
    #[many_to_many(through = PostTag)]
    posts: ManyToMany<Post>,
}

#[resource]
#[unique(post_id, tag_id)]
#[rush(audited)]
#[table = "m2m_posttags"]
struct PostTag {
    #[index]
    post_id: onrush_orm::uuid::Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
    #[index]
    tag_id: onrush_orm::uuid::Uuid,
    #[belongs_to(key = tag_id, references = id)]
    tag: BelongsTo<Tag>,
    #[rush(default = "normal", one_of = ["normal","featured"])]
    role: String,
}

#[tokio::test]
async fn endpoints_and_links() -> onrush_core::Result<()> {
    links("sqlite::memory:").await
}

async fn links(url: &str) -> onrush_core::Result<()> {
    let repo = Repo::builder()
        .audit_trail()
        .register::<Post>()
        .register::<Tag>()
        .register::<PostTag>()
        .connect(url)
        .await?;
    repo.sync_schema().await?;
    repo.query::<PostTag>().purge_all().await?;
    repo.query::<Post>().purge_all().await?;
    repo.query::<Tag>().purge_all().await?;
    let make =
        |name: &str| std::collections::BTreeMap::from([("name".to_string(), name.to_string())]);
    let a = repo.create::<Post>(&make("a")).await?;
    let b = repo.create::<Post>(&make("b")).await?;
    let x = repo.create::<Tag>(&make("x")).await?;
    let y = repo.create::<Tag>(&make("y")).await?;
    let rel = Post::resource_schema()
        .relationships
        .iter()
        .find(|r| r.name == "tags")
        .unwrap();
    assert_eq!(rel.kind, RelKind::ManyToMany);
    assert_eq!(rel.through, Some("PostTag"));
    assert!(Tag::associations().is_empty());
    repo.attach_with(
        &a,
        Post::TAGS,
        &x,
        Changeset::new().put(PostTag::ROLE, "featured"),
    )
    .await?;
    let original = repo.list::<PostTag>().await?.pop().unwrap();
    repo.attach(&a, Post::TAGS, &x).await?;
    repo.sync(&a, Post::TAGS, [x.id, y.id, x.id]).await?;
    assert_eq!(repo.audit_log::<PostTag>(original.id).await?.len(), 1);
    let rows = repo
        .query::<Post>()
        .preload(Post::TAGS)
        .preload(Post::LINKS)
        .filter(Post::TAGS.any(Tag::NAME.eq("x")))
        .all()
        .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tags.get().len(), 2);
    assert!(
        rows[0]
            .links
            .get()
            .iter()
            .any(|r| r.tag_id == x.id && r.role == "featured")
    );
    assert_eq!(
        repo.query::<Post>()
            .filter(Post::TAGS.none(Tag::NAME.eq("x")))
            .first()
            .await?
            .unwrap()
            .id,
        b.id
    );
    let picker = &Post::associations()[0];
    let set = (picker.run)(
        &repo,
        Actor::Anonymous,
        a.id,
        onrush_orm::SelectionRequest::Read,
    )
    .await?;
    assert_eq!(set.ids.len(), 2);
    repo.attach(&x, Tag::POSTS, &b).await?;
    repo.detach(&a, Post::TAGS, &y).await?;
    assert_eq!(repo.count::<PostTag>().await?, 2);
    repo.destroy::<Post>(a.id).await?;
    assert_eq!(repo.count::<PostTag>().await?, 1);
    assert_eq!(repo.count::<Tag>().await?, 2);
    repo.sync(&b, Post::TAGS, []).await?;
    assert_eq!(repo.count::<PostTag>().await?, 0);
    repo.attach(&b, Post::TAGS, &x).await?;
    repo.destroy::<Tag>(x.id).await?;
    assert_eq!(repo.count::<PostTag>().await?, 0);
    assert_eq!(repo.count::<Post>().await?, 1);
    Ok(())
}

#[resource(id = i64)]
#[table = "m2m_folders"]
struct Folder {
    #[rush(lock_version)]
    revision: i64,
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[many_to_many(through = Assignment, editable)]
    files: ManyToMany<File>,
}

#[resource(id = i64)]
#[table = "m2m_files"]
struct File {
    name: String,
    #[rush(actor)]
    owner_id: i64,
}

#[resource(id = i64)]
#[unique(folder_id, file_id)]
#[table = "m2m_assignments"]
struct Assignment {
    #[index]
    folder_id: i64,
    #[belongs_to(key = folder_id, references = id)]
    folder: BelongsTo<Folder>,
    #[index]
    file_id: i64,
    #[belongs_to(key = file_id, references = id)]
    file: BelongsTo<File>,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush_orm::actions]
impl Assignment {
    #[policy(create)]
    fn create_link(actor: &Actor, _link: &Assignment) -> onrush_orm::Access {
        onrush_orm::Access::allow_if(actor.has_role("editor"))
    }
}

#[tokio::test]
async fn scoped_edits_recheck_all_three_resources_and_rollback() -> onrush_core::Result<()> {
    scoped("sqlite::memory:").await
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_many_to_many() -> onrush_core::Result<()> {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping PostgreSQL relationships without a disposable TEST_DATABASE_URL");
        return Ok(());
    };
    assert!(url.starts_with("postgres"));
    links(&url).await?;
    scoped(&url).await
}

async fn scoped(url: &str) -> onrush_core::Result<()> {
    let repo = Repo::builder()
        .register::<Folder>()
        .register::<File>()
        .register::<Assignment>()
        .connect(url)
        .await?;
    repo.sync_schema().await?;
    repo.query::<Assignment>().purge_all().await?;
    repo.query::<Folder>().purge_all().await?;
    repo.query::<File>().purge_all().await?;
    let alice = repo.as_actor(Actor::user(1).with_claims(onrush_core::Claims::roles(["editor"])));
    let bob = repo.as_actor(Actor::user(2));
    let folder = alice
        .create_with::<Folder>(Changeset::new().put(Folder::NAME, "work"))
        .await?;
    let file = alice
        .create_with::<File>(Changeset::new().put(File::NAME, "a"))
        .await?;
    let hidden = bob
        .create_with::<File>(Changeset::new().put(File::NAME, "b"))
        .await?;
    let refused = alice
        .create_with::<File>(Changeset::new().put(File::NAME, "c"))
        .await?;
    alice.attach(&folder, Folder::FILES, &file).await?;
    assert_eq!(
        bob.attach(&folder, Folder::FILES, &hidden)
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    assert_eq!(
        alice
            .attach(&folder, Folder::FILES, &hidden)
            .await
            .unwrap_err()
            .status_code(),
        422
    );
    assert_eq!(
        repo.as_actor(Actor::user(1).with_claims(onrush_core::Claims::none()))
            .sync(&folder, Folder::FILES, [refused.id])
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    let links = repo.list::<Assignment>().await?;
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].file_id, file.id);
    assert_eq!(links[0].owner_id, 1);
    assert_eq!(alice.related(&folder, Folder::FILES).await?[0].id, file.id);
    assert_eq!(
        bob.related(&folder, Folder::FILES)
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    assert!(
        alice
            .query::<Folder>()?
            .preload(Folder::FILES)
            .all()
            .await
            .is_err()
    );
    assert!(
        alice
            .query::<Folder>()?
            .filter(Folder::FILES.any(File::NAME.eq("b")))
            .count()
            .await
            .is_err()
    );
    let picker = &Folder::associations()[0];
    let set = (picker.run)(
        &repo,
        alice.actor(),
        folder.id,
        onrush_orm::SelectionRequest::Read,
    )
    .await?;
    assert_eq!(set.ids, vec![file.id]);
    let groups = alice
        .preload_many(std::slice::from_ref(&folder), Folder::FILES)
        .await?;
    assert_eq!(groups[&folder.id][0].id, file.id);
    assert_eq!(
        bob.preload_many(std::slice::from_ref(&folder), Folder::FILES)
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    let rename = || Changeset::new().put(Folder::NAME, "revised");
    assert_eq!(
        alice
            .update_linked(&folder, rename(), Folder::FILES, [hidden.id])
            .await
            .unwrap_err()
            .status_code(),
        422
    );
    let previous = alice.fetch_or_404::<Folder>(folder.id).await?;
    assert_eq!(previous.name, "work");
    assert_eq!(previous.revision, folder.revision);
    let saved = alice
        .update_linked(&folder, rename(), Folder::FILES, [])
        .await?;
    assert_eq!(saved.name, "revised");
    assert_eq!(
        alice
            .update_linked(&folder, rename(), Folder::FILES, [file.id])
            .await
            .unwrap_err()
            .status_code(),
        409
    );
    assert!(alice.related(&saved, Folder::FILES).await?.is_empty());
    Ok(())
}
