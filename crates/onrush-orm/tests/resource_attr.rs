//! `#[onrush_orm::resource]` against a real database: the forwarder's output is the same
//! model the long form builds (key insertion, derive trio, schema docs, relation aliases).

use std::collections::BTreeMap;

use onrush_orm::prelude::*;

/// A tracked book.
#[onrush_orm::resource]
struct Book {
    /// What it is called.
    #[rush(required, max_length = 80)]
    title: String,
    #[has_many]
    notes: HasMany<Note>,
}

#[onrush_orm::resource]
struct Note {
    body: String,
    #[index]
    book_id: Uuid,
    #[belongs_to(key = book_id, references = id)]
    book: BelongsTo<Book>,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[tokio::test]
async fn forwarder_models_create_validate_preload_and_cascade() {
    let repo = Repo::builder()
        .register::<Book>()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    // Validation comes from the `#[rush(..)]` attributes passed through.
    let err = repo
        .create::<Book>(&params(&[("title", "")]))
        .await
        .unwrap_err();
    assert!(matches!(err, onrush_orm::Error::Validation(_)));

    // The inserted key is a uuid, minted by Toasty (`#[auto]`) and typed as `Resource::Id`.
    let book: Book = repo.create(&params(&[("title", "Dune")])).await.unwrap();
    let id: Uuid = book.id;
    repo.create::<Note>(&params(&[("body", "spice"), ("book_id", &id.to_string())]))
        .await
        .unwrap();
    let books = repo
        .query::<Book>()
        .preload(Book::NOTES)
        .all()
        .await
        .unwrap();
    assert_eq!(books[0].notes.get().len(), 1);

    // `Clone` and `Debug`/`Serialize` come from the trio (the derive owns the latter two).
    let _copy = book.clone();
    assert_eq!(serde_json::to_value(&book).unwrap()["title"], "Dune");

    // Doc comments reach the schema.
    let schema = <Book as Resource>::resource_schema();
    assert_eq!(schema.description, Some("A tracked book."));
    assert_eq!(
        schema.field_description("title"),
        Some("What it is called.")
    );

    assert!(repo.destroy::<Book>(id).await.unwrap());
    assert_eq!(repo.count::<Note>().await.unwrap(), 0);
}
