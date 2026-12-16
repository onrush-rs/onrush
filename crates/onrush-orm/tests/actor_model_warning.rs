//! The resources that print a user while the repo does not know the user model: an owner column
//! or an audited resource. The web boot warns with this list (see `onrush-web`).
use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Ledger {
    #[key]
    #[auto]
    id: Uuid,
    note: String,
    #[rush(actor)]
    owner_id: Uuid,
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(audited)]
struct Journal {
    #[key]
    #[auto]
    id: Uuid,
    note: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Person {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

async fn repo(with_model: bool) -> Repo {
    let mut builder = Repo::builder()
        .register::<Ledger>()
        .register::<Journal>()
        .register::<Person>();
    if with_model {
        builder = builder.actor_model::<Person>();
    }
    builder.connect("sqlite::memory:").await.unwrap()
}

#[tokio::test]
async fn owner_and_audited_resources_without_a_user_model_are_listed() {
    let repo = repo(false).await;
    assert_eq!(
        repo.resources_without_actor_model(),
        vec!["Journal", "Ledger"]
    );
}

#[tokio::test]
async fn a_known_user_model_lists_nothing() {
    let repo = repo(true).await;
    assert!(repo.resources_without_actor_model().is_empty());
}

#[tokio::test]
async fn a_repo_with_no_owner_or_audited_resource_lists_nothing() {
    let repo = Repo::builder()
        .register::<Person>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    assert!(repo.resources_without_actor_model().is_empty());
}
