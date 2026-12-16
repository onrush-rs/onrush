//! `Repo::builder().register_all()` — one model declaration, zero bookkeeping in
//! `main()`. Lives in its own test binary because `register_all` registers *every*
//! model the binary declares (that's the point), so the model set here is kept clean.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Author {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Book {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[tokio::test]
async fn register_all_registers_every_declared_model() {
    // No `.register::<…>()` per model — the declarations are the single source of truth.
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    let author: Author = repo
        .create::<Author>(&params(&[("name", "Ada")]))
        .await
        .unwrap();
    assert_eq!(author.name, "Ada");
    let book: Book = repo
        .create::<Book>(&params(&[("title", "Notes")]))
        .await
        .unwrap();
    assert_eq!(book.title, "Notes");

    assert_eq!(repo.count::<Author>().await.unwrap(), 1);
    assert_eq!(repo.count::<Book>().await.unwrap(), 1);
}

#[tokio::test]
async fn register_all_composes_with_explicit_register() {
    // Mixing styles is fine: explicit registration of one model plus the blanket call.
    let repo = Repo::builder()
        .register::<Author>()
        .register_all()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    assert_eq!(repo.count::<Author>().await.unwrap(), 0);
    assert_eq!(repo.count::<Book>().await.unwrap(), 0);
}
