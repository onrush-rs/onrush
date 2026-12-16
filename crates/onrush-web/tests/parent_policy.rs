//! A parent-aware `#[policy]` (`fn(&Actor, &Payment, &Order) -> Access`) holds on the derived
//! nested pages: a payment cannot be added to, changed on or removed from a closed order, and
//! the page says why (ADR 0046).

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "ppw_orders"]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    status: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    payments: HasMany<Payment>,
}

#[onrush::actions]
impl Order {
    /// Close the order.
    #[action]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Order::STATUS, "closed"))
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "ppw_payments"]
struct Payment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min = 1)]
    amount: i64,
    #[rush(parent)]
    #[index]
    order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    order: BelongsTo<Order>,
}

fn while_open(order: &Order) -> Access {
    Access::require(order.status != "closed", "The order is closed.")
}

#[onrush::actions]
impl Payment {
    #[policy(read)]
    fn everyone(_actor: &Actor) -> Filter<Payment> {
        Filter::always()
    }

    #[policy(create)]
    fn add(_actor: &Actor, _p: &Payment, order: &Order) -> Access {
        while_open(order)
    }

    #[policy(update)]
    fn edit(_actor: &Actor, _p: &Payment, order: &Order) -> Access {
        while_open(order)
    }

    #[policy(destroy)]
    fn remove(_actor: &Actor, _p: &Payment, order: &Order) -> Access {
        while_open(order)
    }
}

onrush::routes! {
    resources "/orders" => derived Order {
        actions close;
        resources "/payments" => derived Payment;
    }
}

async fn setup() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Order>()
        .register::<Payment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    client.log_in(1);
    (client, repo)
}

async fn order(repo: &Repo) -> Order {
    repo.create_with::<Order>(
        Changeset::new()
            .put(Order::TITLE, "o")
            .put(Order::STATUS, "open")
            .put(Order::OWNER_ID, 1_i64),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn the_derived_pages_refuse_a_write_on_a_closed_order_with_the_reason() {
    let (client, repo) = setup().await;
    let o = order(&repo).await;
    let base = format!("/orders/{}/payments", o.id);

    let ok = client.post_form(&base, &[("amount", "7")]).await;
    ok.assert_status(303);
    let p = repo.list::<Payment>().await.unwrap().pop().unwrap();

    client
        .post_form(&format!("/orders/{}/close", o.id), &[])
        .await
        .assert_status(303);

    // Create: a redirect back with the reason, and no row.
    let refused = client.post_form(&base, &[("amount", "9")]).await;
    refused.assert_status(303);
    client
        .follow_redirect(&refused)
        .await
        .assert_text_contains("The order is closed.");
    assert_eq!(repo.list::<Payment>().await.unwrap().len(), 1);

    // Update and destroy refuse the same way, and change nothing.
    let upd = client
        .post_form(
            &format!("{base}/{}", p.id),
            &[("_method", "patch"), ("amount", "99")],
        )
        .await;
    upd.assert_status(303);
    client
        .follow_redirect(&upd)
        .await
        .assert_text_contains("The order is closed.");
    let del = client
        .post_form(&format!("{base}/{}", p.id), &[("_method", "delete")])
        .await;
    del.assert_status(303);
    let kept = repo.fetch_or_404::<Payment>(p.id).await.unwrap();
    assert_eq!(kept.amount, 7);
}
