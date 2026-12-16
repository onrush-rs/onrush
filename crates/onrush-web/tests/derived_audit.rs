//! The audit trail (ADR 0033) on the derived pages of a resource that is not actor-aware: the
//! pages write trusted, as the signed-in user, so every audit row names that user. The show page
//! has a History section, which prints the id of a user when the app names no user model. Own
//! binary: the template engine is process-global.

use onrush::prelude::*;
use onrush_orm::audit::AuditActor;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "dau_prices"]
#[rush(audited)]
struct Price {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    amount: i64,
}

onrush::routes! {
    resources "/prices" => derived Price;
}

#[tokio::test]
async fn derived_writes_name_the_signed_in_user_and_the_page_shows_the_history() {
    let repo = Repo::builder()
        .register::<Price>()
        .audit_trail()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    client.log_in(7_i64);

    client
        .post_form("/prices", &[("label", "Tea"), ("amount", "100")])
        .await
        .assert_status(303);
    let price = repo.list::<Price>().await.unwrap().pop().unwrap();
    let show = format!("/prices/{}", price.id);
    client
        .post_form(&show, &[("_method", "PATCH"), ("amount", "120")])
        .await
        .assert_status(303);
    let page = client.get(&show).await;
    page.assert_ok();
    page.assert_text_contains("History")
        .assert_text_contains("user 7")
        .assert_text_contains("update");
    client
        .post_form(&show, &[("_method", "DELETE")])
        .await
        .assert_redirect("/prices");

    let log = repo.audit_log::<Price>(price.id).await.unwrap();
    let ops: Vec<&str> = log.iter().map(|e| e.operation.as_str()).collect();
    assert_eq!(ops, ["create", "update", "destroy"], "{log:?}");
    for entry in &log {
        assert_eq!(entry.actor, AuditActor::User("7".to_string()), "{entry:?}");
    }
    let amount = log[1].change("amount").unwrap();
    assert_eq!(amount.before, Some(100.into()));
    assert_eq!(amount.after, Some(120.into()));
}

/// Not audited, used by a line through a required key with no `has_many`: the database refuses
/// the delete.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dau_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dau_lines"]
struct Line {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    product_id: Uuid,
    #[belongs_to(key = product_id, references = id)]
    product: onrush_orm::BelongsTo<Product>,
}

/// Once a resource of the app is audited, a plain delete of any resource runs in a transaction.
/// A delete that a foreign key blocks is still the `409` that names the blocking table, and
/// nothing changes.
#[tokio::test]
async fn a_blocked_delete_in_an_audited_app_is_still_a_conflict() {
    let repo = Repo::builder()
        .register::<Price>()
        .register::<Product>()
        .register::<Line>()
        .audit_trail()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let tea = repo
        .create_with(Changeset::<Product>::new().put(Product::NAME, "Tea"))
        .await
        .unwrap();
    repo.create_with(Changeset::<Line>::new().put(Line::PRODUCT_ID, tea.id))
        .await
        .unwrap();
    let refused = repo.destroy::<Product>(tea.id).await;
    assert!(matches!(refused, Err(Error::Conflict(_))), "{refused:?}");
    let refused = repo.purge::<Product>(tea.id).await;
    assert!(matches!(refused, Err(Error::Conflict(_))), "{refused:?}");
    assert!(repo.fetch::<Product>(tea.id).await.unwrap().is_some());
}
