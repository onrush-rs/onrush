use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_test::TestClient;

#[onrush::resource(id = i64)]
struct Book {
    #[rush(actor)]
    owner_id: i64,
    title: String,
    #[many_to_many(through = BookTag, editable)]
    tags: ManyToMany<Tag>,
}

#[onrush::resource(id = i64)]
struct Tag {
    #[rush(actor)]
    owner_id: i64,
    #[rush(label)]
    name: String,
}

#[onrush::resource(id = i64)]
#[unique(book_id, tag_id)]
struct BookTag {
    #[index]
    book_id: i64,
    #[belongs_to(key = book_id, references = id)]
    book: BelongsTo<Book>,
    #[index]
    tag_id: i64,
    #[belongs_to(key = tag_id, references = id)]
    tag: BelongsTo<Tag>,
}

#[tokio::test]
async fn the_admin_picker_uses_the_acting_user() -> Result<()> {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let app = Onrush::new(config, repo.clone()).startup().await?;
    let state = app.state().clone();
    let raw = Router::new().admin_resource::<Book>("/admin/books");
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await?;
    let router = router.layer(axum::middleware::from_fn(
        |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.headers_mut()
                .entry(axum::http::header::HOST)
                .or_insert(axum::http::HeaderValue::from_static("localhost"));
            next.run(req).await
        },
    ));
    let client = TestClient::from_final(router, state);
    repo.as_actor(Actor::user(1))
        .create_with::<Book>(Changeset::new().put(Book::TITLE, "Title"))
        .await?;
    for (id, name) in [(1, "Tag from Alice"), (2, "Tag from Bob")] {
        repo.as_actor(Actor::user(id))
            .create_with::<Tag>(Changeset::new().put(Tag::NAME, name))
            .await?;
    }
    client.log_in(1);
    let page = client.get("/admin/books/1/edit").await;
    page.assert_ok();
    page.assert_text_contains("Tag from Alice");
    assert!(!page.text().contains("Tag from Bob"));
    let fields = |id| {
        [
            ("_method", "patch"),
            ("_rush_relation", "tags"),
            ("_rush_ids", id),
        ]
    };
    client
        .post_form("/admin/books/1", &fields("1"))
        .await
        .assert_status(303);
    client
        .post_form("/admin/books/1", &fields("2"))
        .await
        .assert_status(422);
    assert_eq!(repo.list::<BookTag>().await?[0].tag_id, 1);
    Ok(())
}
