//! `HasMany<T>` / `BelongsTo<T>` / `HasOne<T>` against a real Toasty model: the aliases
//! compile through Toasty's own derive, sync a schema, create rows, preload (both
//! directions, so the derive's alias unwrapping feeds the typed `RelationRef` consts),
//! and cascade on destroy through the declared `#[has_many]`.

use std::collections::BTreeMap;

use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Author {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    books: HasMany<Book>,
    #[has_one]
    profile: HasOne<Option<Profile>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Book {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[index]
    author_id: Uuid,
    #[belongs_to(key = author_id, references = id)]
    author: BelongsTo<Author>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Profile {
    #[key]
    #[auto]
    id: Uuid,
    bio: String,
    #[unique]
    author_id: Option<Uuid>,
    #[belongs_to(key = author_id, references = id)]
    author: BelongsTo<Option<Author>>,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<Author>()
        .register::<Book>()
        .register::<Profile>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn aliases_create_preload_and_read_the_schema() {
    let repo = repo().await;
    let a: Author = repo.create(&params(&[("name", "Ann")])).await.unwrap();
    for t in ["One", "Two"] {
        repo.create::<Book>(&params(&[("title", t), ("author_id", &a.id.to_string())]))
            .await
            .unwrap();
    }
    repo.create::<Profile>(&params(&[("bio", "hi"), ("author_id", &a.id.to_string())]))
        .await
        .unwrap();

    // has_many preload through the alias-derived `RelationRef` const.
    let authors = repo
        .query::<Author>()
        .preload(Author::BOOKS)
        .all()
        .await
        .unwrap();
    assert_eq!(authors[0].books.get().len(), 2);

    // belongs_to preload.
    let books = repo
        .query::<Book>()
        .preload(Book::AUTHOR)
        .all()
        .await
        .unwrap();
    assert!(books.iter().all(|b| b.author.get().name == "Ann"));

    // has_one preload (`HasOne<Option<_>>`) and nullable belongs_to.
    let authors = repo
        .query::<Author>()
        .preload(Author::PROFILE)
        .all()
        .await
        .unwrap();
    assert_eq!(authors[0].profile.get().as_ref().unwrap().bio, "hi");

    // Without preload the aliased fields are Deferred (unloaded), and the derive
    // recognised them as deferred (no eager-exposure probe, so no refusal).
    let plain = repo.query::<Author>().all().await.unwrap();
    assert!(plain[0].books.is_unloaded());

    // The schema reads the targets through the aliases.
    let schema = <Author as Resource>::resource_schema();
    let books = schema
        .relationships
        .iter()
        .find(|r| r.name == "books")
        .unwrap();
    assert_eq!(books.target, "Book");
    let profile = schema
        .relationships
        .iter()
        .find(|r| r.name == "profile")
        .unwrap();
    assert_eq!(profile.target, "Profile");
    let author = <Book as Resource>::resource_schema();
    let rel = author
        .relationships
        .iter()
        .find(|r| r.name == "author")
        .unwrap();
    assert_eq!(rel.target, "Author");
}

#[tokio::test]
async fn destroy_cascades_through_the_aliased_has_many() {
    let repo = repo().await;
    let a: Author = repo.create(&params(&[("name", "Ann")])).await.unwrap();
    repo.create::<Book>(&params(&[
        ("title", "One"),
        ("author_id", &a.id.to_string()),
    ]))
    .await
    .unwrap();
    assert_eq!(repo.count::<Book>().await.unwrap(), 1);

    assert!(repo.destroy::<Author>(a.id).await.unwrap());
    assert_eq!(repo.count::<Book>().await.unwrap(), 0);
}

// Actor-aware on both sides: the aliases must count as deferred, or `ActorRepo` would
// refuse every read of `Desk` as an eager exposure of the owned `Memo` rows.
#[derive(Clone, toasty::Model, Resource)]
struct Desk {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    memos: HasMany<Memo>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(actor)]
    writer_id: i64,
    #[index]
    desk_id: Uuid,
    #[belongs_to(key = desk_id, references = id)]
    desk: BelongsTo<Desk>,
}

#[tokio::test]
async fn aliased_relations_are_deferred_so_actor_reads_are_not_refused() {
    assert_eq!(Desk::eager_actor_exposure(), None);
    assert_eq!(Memo::eager_actor_exposure(), None);

    let repo = Repo::builder()
        .register::<Desk>()
        .register::<Memo>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let me = repo.as_actor(Actor::user(AnyId::Int(1)));
    let desk: Desk = me.create(&params(&[("name", "mine")])).await.unwrap();
    assert_eq!(me.list::<Desk>().await.unwrap().len(), 1);
    assert!(me.fetch::<Desk>(desk.id).await.unwrap().is_some());
}
