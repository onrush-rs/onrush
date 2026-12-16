//! An `#[invariant]` (`fn(&Payment, &Order) -> Result<()>`) holds on the nested admin pages:
//! create, update, destroy, a member action, a bulk action and a collection action of a child
//! are refused on a closed order, and nothing is written (ADR 0053). Every policy allows, so
//! only the invariant refuses.

use axum::{Extension, Router};
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_core::{Action, AnyId, Environment};
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;
use onrush_web::AppState;
use onrush_web::authz::{AuthzContext, Policy, shared};

#[derive(Clone, toasty::Model, Resource)]
#[table = "app_orders"]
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

#[derive(Clone, toasty::Model, Resource)]
#[table = "app_payments"]
struct Payment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    amount: i64,
    #[rush(readonly)]
    voided: bool,
    #[rush(parent)]
    #[index]
    order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    order: BelongsTo<Order>,
}

#[onrush::actions]
impl Payment {
    /// Void the payment.
    #[action(many)]
    fn void(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Payment::VOIDED, true))
    }

    /// Add a tip of one.
    #[action]
    fn tip() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Payment::AMOUNT, 1_i64))
    }

    #[policy(read)]
    fn everyone(_actor: &Actor) -> Filter<Payment> {
        Filter::always()
    }

    #[policy(create)]
    fn add(_actor: &Actor, _p: &Payment) -> Access {
        Access::allow()
    }

    #[policy(update)]
    fn edit(_actor: &Actor, _p: &Payment) -> Access {
        Access::allow()
    }

    #[policy(destroy)]
    fn remove(_actor: &Actor, _p: &Payment) -> Access {
        Access::allow()
    }

    #[policy(action = tip)]
    fn may_tip(_actor: &Actor) -> Access {
        Access::allow()
    }

    #[invariant(create, update, destroy)]
    fn while_open(_p: &Payment, order: &Order) -> Result<()> {
        if order.status == "open" {
            Ok(())
        } else {
            Err(Error::invalid("The order is closed."))
        }
    }
}

/// Grants every edge question: only the data layer decides.
#[derive(Clone, Default)]
struct Open;

#[async_trait::async_trait]
impl Policy for Open {
    async fn authorize(
        &self,
        _ctx: &AuthzContext<'_>,
        _resource: onrush_web::authz::ResourceRef,
        _action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        Ok(())
    }
}

async fn boot() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Order>()
        .register::<Payment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let app = Onrush::new(config, repo.clone()).startup().await.unwrap();
    let state: AppState = app.state().clone();
    let raw = Router::new()
        .admin_resource_nested::<Order>("/admin/orders", |nest| nest.child::<Payment>("/payments"))
        .layer(Extension(shared(Open)));
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    (TestClient::from_final(router, state), repo)
}

async fn order(repo: &Repo, status: &str) -> Order {
    repo.create_with::<Order>(
        Changeset::new()
            .put(Order::TITLE, "o")
            .put(Order::STATUS, status)
            .put(Order::OWNER_ID, 1_i64),
    )
    .await
    .unwrap()
}

async fn payment(repo: &Repo, order: &Order) -> Payment {
    repo.create_with::<Payment>(
        Changeset::new()
            .put(Payment::AMOUNT, 7_i64)
            .put(Payment::ORDER_ID, order.id),
    )
    .await
    .unwrap()
}

/// A refusal is never a success: the admin answers `422` with the form, or redirects back with
/// the reason.
async fn assert_refused(client: &TestClient, resp: onrush_test::TestResponse) {
    match resp.status().as_u16() {
        422 => {
            resp.assert_text_contains("The order is closed.");
        }
        303 => {
            client
                .follow_redirect(&resp)
                .await
                .assert_text_contains("The order is closed.");
        }
        other => panic!("a refused write answered {other}: {}", resp.text()),
    }
}

#[tokio::test]
async fn the_nested_admin_meets_the_invariant() {
    let (client, repo) = boot().await;
    let open = order(&repo, "open").await;
    // The rule binds the test setup too: pay the order while it is open, then close it.
    let closed = order(&repo, "open").await;
    let on_closed = payment(&repo, &closed).await;
    repo.update_with::<Order>(closed.id, Changeset::new().put(Order::STATUS, "closed"))
        .await
        .unwrap();
    client.log_in(1);

    // An open order takes a payment: the rule passes.
    let base = format!("/admin/orders/{}/payments", open.id);
    client.get(&base).await.assert_ok();
    client
        .post_form(&base, &[("amount", "3")])
        .await
        .assert_status(303);

    let base = format!("/admin/orders/{}/payments", closed.id);
    let member = format!("{base}/{}", on_closed.id);
    let prime = || async {
        client.get(&base).await.assert_ok();
    };

    prime().await;
    assert_refused(&client, client.post_form(&base, &[("amount", "9")]).await).await;
    prime().await;
    assert_refused(
        &client,
        client.submit("patch", &member, &[("amount", "99")]).await,
    )
    .await;
    prime().await;
    assert_refused(&client, client.submit("delete", &member, &[]).await).await;
    prime().await;
    assert_refused(
        &client,
        client.post_form(&format!("{member}/void"), &[]).await,
    )
    .await;
    prime().await;
    let id = on_closed.id.to_string();
    assert_refused(
        &client,
        client
            .post_form(&format!("{base}/void"), &[("ids[]", id.as_str())])
            .await,
    )
    .await;
    // A collection action creates through the create path, so the create invariant judges its row.
    prime().await;
    assert_refused(&client, client.post_form(&format!("{base}/tip"), &[]).await).await;

    let rows = repo
        .query::<Payment>()
        .filter(Payment::ORDER_ID.eq(closed.id))
        .all()
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "no payment was added to the closed order");
    assert_eq!((rows[0].amount, rows[0].voided), (7, false));
}
