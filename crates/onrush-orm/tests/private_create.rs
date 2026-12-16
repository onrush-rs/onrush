//! A non-`Option` `#[rush(private)]` (or `#[rush(actor)]`) column is never defaulted on
//! create, so a create that does not set it is refused with an error naming the column
//! and the fix, instead of a database NOT NULL failure.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Error, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Vault {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[rush(private)]
    api_key: String,
    #[rush(private)]
    note: Option<String>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Owned {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    #[rush(actor)]
    owner_id: Uuid,
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Vault>()
        .register::<Owned>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[tokio::test]
async fn create_without_a_required_private_column_names_it() {
    let repo = setup().await;
    let err = repo
        .create::<Vault>(&params(&[("label", "x"), ("api_key", "from-the-client")]))
        .await
        .expect_err("a create that cannot set api_key must fail");
    let msg = format!("{err:?}");
    assert!(matches!(err, Error::Internal(_)), "{msg}");
    assert!(msg.contains("`api_key`"), "{msg}");
    assert!(msg.contains("Changeset::new().put(Vault::API_KEY"), "{msg}");
    assert!(!msg.contains("from-the-client"), "{msg}");
    assert_eq!(repo.count::<Vault>().await.unwrap(), 0);
}

#[tokio::test]
async fn create_with_the_private_column_put_still_works() {
    let repo = setup().await;
    let v = repo
        .create_with::<Vault>(
            Changeset::new()
                .put(Vault::LABEL, "x")
                .put(Vault::API_KEY, "k"),
        )
        .await
        .unwrap();
    assert_eq!(v.api_key, "k");
    assert_eq!(v.note, None, "an Option private column may stay unset");
}

#[tokio::test]
async fn a_trusted_create_of_an_owned_resource_names_the_owner_column() {
    let repo = setup().await;
    let err = repo
        .create::<Owned>(&params(&[("title", "x")]))
        .await
        .expect_err("no owner, no row");
    let msg = format!("{err:?}");
    assert!(msg.contains("`owner_id`"), "{msg}");
    assert!(msg.contains("as_actor"), "{msg}");
}
