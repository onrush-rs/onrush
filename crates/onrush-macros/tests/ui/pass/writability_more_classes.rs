//! The class of the columns that `writability_all_classes` does not cover (ADR 0006, W3): an
//! `i64` key, a plain and a `readonly` `belongs_to` key, `#[unique]`, `Decimal`,
//! `#[rush(decimal)]`, `#[rush(datetime)]`, `private` with `skip`. Aggregates, `order_by` and
//! `find_by` take every class.
use onrush_orm::prelude::*;
use onrush_orm::{Managed, ServerSet};

#[derive(Clone, toasty::Model, Resource)]
struct Author {
    #[key]
    #[auto]
    id: i64,
    #[unique]
    email: String,
    #[rush(readonly)]
    post_count: i64,
    #[rush(private, skip)]
    legacy: Option<String>,
    #[rush(created_at)]
    created_at: i64,
}

#[derive(Clone, toasty::Model, Resource)]
struct Book {
    #[key]
    #[auto]
    id: i64,
    #[index]
    author_id: i64,
    #[belongs_to(key = author_id, references = id)]
    author: BelongsTo<Author>,
    #[index]
    #[rush(readonly)]
    editor_id: i64,
    #[belongs_to(key = editor_id, references = id)]
    editor: BelongsTo<Author>,
    price: Decimal,
    #[rush(decimal)]
    cents: i64,
    #[rush(datetime)]
    starts_at: Option<i64>,
}

async fn aggregates(repo: &Repo) {
    let q = || repo.query::<Author>();
    let _: Option<i64> = q().sum(Author::POST_COUNT).await.ok().flatten();
    let _: Option<i64> = q().max(Author::CREATED_AT).await.ok().flatten();
    let _: Option<i64> = q().min(Author::ID).await.ok().flatten();
    let _: Option<f64> = q().avg(Author::POST_COUNT).await.ok().flatten();
    let _ = q().group_count(Author::POST_COUNT).await;
    let _ = q().order_by(Author::CREATED_AT, SortDir::Desc).order_by(Author::ID, SortDir::Asc);
    let _ = repo.find_by(Author::EMAIL, "a@b.c").await;
}

fn main() {
    let _: FieldRef<Author, i64, Managed> = Author::ID;
    let _: FieldRef<Author, String> = Author::EMAIL;
    let _: FieldRef<Author, i64, ServerSet> = Author::POST_COUNT;
    let _: FieldRef<Author, Option<String>, Managed> = Author::LEGACY;
    let _: FieldRef<Book, i64, Managed> = Book::ID;
    let _: FieldRef<Book, i64> = Book::AUTHOR_ID;
    let _: FieldRef<Book, i64, ServerSet> = Book::EDITOR_ID;
    let _: FieldRef<Book, Decimal> = Book::PRICE;
    let _: FieldRef<Book, i64> = Book::CENTS;
    let _: FieldRef<Book, Option<i64>> = Book::STARTS_AT;
    let params = std::collections::BTreeMap::new();
    let _ = Changeset::<Book>::new()
        .cast(&params, (Book::AUTHOR_ID, Book::PRICE, Book::CENTS, Book::STARTS_AT))
        .put(Book::EDITOR_ID, 1)
        .validate_number(Book::EDITOR_ID, Some(1), None);
    let _ = aggregates;
}
