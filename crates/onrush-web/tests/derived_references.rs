//! ADR 0015 on the derived pages: the `<select>` of a `belongs_to` key offers the rows that the
//! actor can read, and the write checks the same rule. A form that is edited by hand to name a
//! row of another owner is a `422` that shows the error at the field and writes nothing. A
//! resource that is not actor-aware is written trusted, and the key of the viewer is still
//! checked.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "dref_customers"]
struct Customer {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dref_orders"]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(actor)]
    owner_id: i64,
    #[index]
    customer_id: Option<Uuid>,
    #[belongs_to(key = customer_id, references = id)]
    customer: BelongsTo<Option<Customer>>,
}

/// Not actor-aware: trusted on the derived pages.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dref_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(readonly)]
    status: String,
    #[index]
    customer_id: Option<Uuid>,
    #[belongs_to(key = customer_id, references = id)]
    customer: BelongsTo<Option<Customer>>,
}

#[onrush::actions]
impl Ticket {
    /// Route to a customer.
    #[action(args(Ticket::CUSTOMER_ID), many)]
    fn route(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::STATUS, "routed"))
    }

    /// Open a ticket for a customer.
    #[action(args(Ticket::CUSTOMER_ID))]
    fn open() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::LABEL, "opened"))
    }
}

onrush::routes! {
    resources "/customers" => derived Customer;
    resources "/orders" => derived Order;
    resources "/tickets" => derived Ticket { actions many route, collection open; };
}

async fn setup() -> (TestClient, Repo, Customer, Customer) {
    let repo = Repo::builder()
        .register::<Customer>()
        .register::<Order>()
        .register::<Ticket>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let make = |name: &'static str, owner: i64| {
        let repo = repo.clone();
        async move {
            repo.create_with::<Customer>(
                Changeset::new()
                    .put(Customer::NAME, name)
                    .put(Customer::OWNER_ID, owner),
            )
            .await
            .unwrap()
        }
    };
    let (mine, theirs) = (make("Mine", 1).await, make("Theirs", 2).await);
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo, mine, theirs)
}

#[tokio::test]
async fn a_form_edited_to_name_another_owners_row_is_a_field_error() {
    let (client, repo, mine, theirs) = setup().await;
    client.log_in(1_i64);

    // The select offers only the rows of the actor.
    let form = client.get("/orders/new").await;
    form.assert_ok().assert_text_contains("Mine");
    assert!(!form.text().contains("Theirs"), "{}", form.text());

    // The edited form: the key of the other owner's customer.
    let forged = client
        .post_form(
            "/orders",
            &[("label", "o"), ("customer_id", &theirs.id.to_string())],
        )
        .await;
    forged.assert_status(422);
    forged.assert_text_contains("is not a valid choice");
    assert_eq!(repo.count::<Order>().await.unwrap(), 0);

    // The same form with a row of the actor.
    let ok = client
        .post_form(
            "/orders",
            &[("label", "o"), ("customer_id", &mine.id.to_string())],
        )
        .await;
    ok.assert_status(303);
    let id = ok
        .redirect_target()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();

    // An edit that names the other owner's row: refused, and the stored key stays.
    let refused = client
        .submit(
            "patch",
            &format!("/orders/{id}"),
            &[("label", "o"), ("customer_id", &theirs.id.to_string())],
        )
        .await;
    refused.assert_status(422);
    refused.assert_text_contains("is not a valid choice");
    let stored = repo
        .fetch::<Order>(id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.customer_id, Some(mine.id));
}

#[tokio::test]
async fn a_trusted_resource_checks_the_key_of_the_viewer() {
    let (client, repo, mine, theirs) = setup().await;
    client.log_in(1_i64);
    let theirs_id = theirs.id.to_string();

    let forged = client
        .post_form("/tickets", &[("label", "t"), ("customer_id", &theirs_id)])
        .await;
    forged.assert_status(422);
    forged.assert_text_contains("is not a valid choice");
    assert_eq!(repo.count::<Ticket>().await.unwrap(), 0);

    let ok = client
        .post_form(
            "/tickets",
            &[("label", "t"), ("customer_id", &mine.id.to_string())],
        )
        .await;
    ok.assert_status(303);
    let id = ok
        .redirect_target()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();

    let refused = client
        .submit(
            "patch",
            &format!("/tickets/{id}"),
            &[("label", "t"), ("customer_id", &theirs_id)],
        )
        .await;
    refused.assert_status(422);
    refused.assert_text_contains("is not a valid choice");

    for (path, form) in [
        (
            format!("/tickets/{id}/route"),
            vec![("customer_id", theirs_id.as_str())],
        ),
        (
            "/tickets/route".to_string(),
            vec![("ids", id.as_str()), ("customer_id", theirs_id.as_str())],
        ),
        (
            "/tickets/open".to_string(),
            vec![("customer_id", theirs_id.as_str())],
        ),
    ] {
        let refused = client.post_form(&path, &form).await;
        refused.assert_status(422);
        refused.assert_text_contains("is not a valid choice");
    }
    assert_eq!(repo.count::<Ticket>().await.unwrap(), 1);
    let stored = repo
        .fetch::<Ticket>(id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.customer_id, Some(mine.id));
    assert_eq!(stored.status, "");
}
