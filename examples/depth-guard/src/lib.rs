//! A regression guard, not an example to copy.
//!
//! The `Order` resource below has the shape of the one in the point-of-sale app of the ninth
//! dogfood run: an actor, policies, three aggregate invariants, a number sequence, an audit
//! trail, five derived actions (one bulk, one on the collection) and two nested derived
//! children. The admin mounts it too. Its route handlers are generic futures that nest: a
//! handler holds an action or create future, which holds the engine of the write, which holds
//! the invariants, and so on. Before the handlers were boxed, `cargo build --release` of an app
//! like this one failed with `queries overflow the depth limit` when rustc computed the layout
//! of those futures in the **binary** (the library compiled), and the only advice was to add
//! `#![recursion_limit = "256"]` to `main.rs`.
//!
//! This crate has **no** `recursion_limit` attribute, on purpose. Its binary is the guard: the
//! workspace `Cargo.toml` compiles this one package with optimisations (`opt-level = 3`) in the
//! dev profile, which is where the overflow shows, so `cargo test --workspace` fails at
//! compile time when a change deepens the future types again. The test in `tests/boot.rs`
//! proves that the boxed routes still answer.

use onrush::prelude::*;

onrush::routes! {
    resources "/orders" => derived Order {
        actions many void, collection open, add_item, checkout, refund;
        resources "/lines" => derived OrderLine { actions take_off; };
        resources "/payments" => derived Payment;
    };
}

/// A sale.
#[onrush::resource]
#[rush(
    sign_in_required,
    audited,
    operations(list, show, create, update, destroy)
)]
#[unique(shop, number)]
pub struct Order {
    #[key]
    #[auto]
    pub id: Uuid,
    /// The shop-wide order number, 1, 2, 3, with no gap.
    #[rush(sequence(scope = shop))]
    pub number: i64,
    #[rush(readonly, default = "main")]
    pub shop: String,
    #[index]
    pub customer_id: Option<Uuid>,
    #[belongs_to(key = customer_id, references = id)]
    pub customer: BelongsTo<Option<Customer>>,
    #[rush(readonly)]
    pub receipt_sent_at: Option<i64>,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[rush(updated_at)]
    pub updated_at: i64,
    #[rush(readonly, one_of = ["open", "paid", "void", "refunded"], default = "open")]
    pub status: String,
    #[rush(readonly, scale = 2, default = 0)]
    pub total: Decimal,
    #[rush(readonly, scale = 2, default = 0)]
    pub paid: Decimal,
    #[rush(actor)]
    pub cashier_id: Uuid,
    #[rush(created_at)]
    pub created_at: i64,
    #[has_many]
    pub lines: HasMany<OrderLine>,
    #[has_many]
    pub payments: HasMany<Payment>,
}

/// The account of a cashier or a manager: the roles come from `role`.
#[onrush::resource]
pub struct User {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(readonly, default = "cashier")]
    pub role: String,
}

/// A customer.
#[onrush::resource]
pub struct Customer {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, label)]
    pub name: String,
}

/// One line of an order.
#[onrush::resource]
pub struct OrderLine {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(parent)]
    #[index]
    pub order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    pub order: BelongsTo<Order>,
    #[rush(required, max_length = 80)]
    pub name: String,
    #[rush(readonly, scale = 2, default = 0)]
    pub line_total: Decimal,
    #[rush(readonly, default = false)]
    pub taken_off: bool,
}

/// A payment of an order.
#[onrush::resource]
pub struct Payment {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(parent)]
    #[index]
    pub order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    pub order: BelongsTo<Order>,
    #[rush(required, scale = 2, min = 0.01)]
    pub amount: Decimal,
}

fn manager(actor: &Actor) -> bool {
    actor.has_role("manager")
}

/// The input of `checkout`.
#[derive(ActionInput)]
pub struct Checkout {
    #[rush(min = 0.01, scale = 2)]
    pub amount: Decimal,
}

#[onrush::actions]
impl Order {
    /// Open a sale.
    #[action]
    fn open() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Order::STATUS, "open"))
    }

    /// Put a line on the sale.
    #[action]
    async fn add_item(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.unscoped_tx().await;
        let mut scoped = tx.as_actor(*ctx.actor());
        let mut lines = scoped.under::<Order>(self.id).await?;
        lines
            .create_with::<OrderLine>(Changeset::new().put(OrderLine::NAME, "item"))
            .await?;
        let total = lines
            .query::<OrderLine>()?
            .sum(OrderLine::LINE_TOTAL)
            .await?;
        Ok(Changeset::new().put(Order::TOTAL, total.unwrap_or_default()))
    }

    /// Take the money.
    #[action]
    async fn checkout(&self, input: &Checkout, ctx: &ActionContext) -> Result<Changeset<Self>> {
        if self.status != "open" {
            return Err(Error::invalid("The order is not open."));
        }
        let mut tx = ctx.unscoped_tx().await;
        let paid = {
            let mut scoped = tx.as_actor(*ctx.actor());
            let mut children = scoped.under::<Order>(self.id).await?;
            children
                .create_with::<Payment>(Changeset::new().put(Payment::AMOUNT, input.amount))
                .await?;
            children
                .query::<Payment>()?
                .sum(Payment::AMOUNT)
                .await?
                .unwrap_or_default()
        };
        Ok(Changeset::new().put(Order::PAID, paid))
    }

    /// Cancel open sales.
    #[action(many, done = "Voided.")]
    async fn void(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.unscoped_tx().await;
        let lines = tx
            .query::<OrderLine>()
            .filter(OrderLine::ORDER_ID.eq(self.id))
            .all()
            .await?;
        let _ = lines.len();
        Ok(Changeset::new().put(Order::STATUS, "void"))
    }

    /// Give the money back. Managers only.
    #[action]
    fn refund(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Order::STATUS, "refunded"))
    }

    #[policy(action = refund)]
    fn may_refund(actor: &Actor, _order: &Order) -> Access {
        Access::require(manager(actor), "Refunds are for managers.")
    }

    #[policy(action = void)]
    fn may_void(actor: &Actor, order: &Order) -> Access {
        if manager(actor) {
            Access::allow()
        } else {
            Access::owner(actor, order.cashier_id)
        }
    }

    /// A manager reads every order. A cashier reads their own.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Order> {
        if manager(actor) {
            Filter::always()
        } else {
            Filter::owned_by(actor)
        }
    }

    /// Only an empty sale can be deleted.
    #[policy(destroy)]
    fn may_destroy(actor: &Actor, order: &Order) -> Access {
        if !order.total.is_zero() {
            return Access::deny_with("Void the order instead.");
        }
        Access::owner(actor, order.cashier_id)
    }

    /// The total is what the lines add up to.
    #[invariant(aggregate, touched_by(OrderLine))]
    async fn total_is_the_lines(order: &Order, ctx: &mut InvariantCtx<'_>) -> Result<()> {
        let sum = ctx
            .query::<OrderLine>()
            .filter(OrderLine::ORDER_ID.eq(order.id))
            .sum(OrderLine::LINE_TOTAL)
            .await?
            .unwrap_or_default();
        if sum == order.total {
            Ok(())
        } else {
            Err(Error::invalid("The total is not the sum of the lines."))
        }
    }

    /// Payments never exceed the total.
    #[invariant(aggregate, touched_by(Payment, OrderLine))]
    async fn no_overpay(order: &Order, ctx: &mut InvariantCtx<'_>) -> Result<()> {
        let paid = ctx
            .query::<Payment>()
            .filter(Payment::ORDER_ID.eq(order.id))
            .sum(Payment::AMOUNT)
            .await?
            .unwrap_or_default();
        if paid <= order.total {
            Ok(())
        } else {
            Err(Error::invalid("The payments are more than the total."))
        }
    }

    /// A cashier has at most five open orders.
    #[invariant(aggregate, scope = cashier_id)]
    async fn few_open(order: &Order, ctx: &mut InvariantCtx<'_>) -> Result<()> {
        let open = ctx
            .query::<Order>()
            .filter(Order::CASHIER_ID.eq(order.cashier_id))
            .filter(Order::STATUS.eq("open"))
            .count()
            .await?;
        if open <= 5 {
            Ok(())
        } else {
            Err(Error::invalid("A cashier has at most five open orders."))
        }
    }
}

#[onrush::actions]
impl OrderLine {
    /// Take the line off.
    #[action]
    fn take_off(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(OrderLine::TAKEN_OFF, true))
    }
}

/// The one place that wires the app: `main` serves it and the test drives it in memory.
pub async fn build_app(config: Config) -> Result<(Onrush, PolicyRouter)> {
    let repo = Repo::builder()
        .register_all()
        .claims_from::<User>(|u| Claims::roles(u.role.split_whitespace()))
        .connect(&config.database_url)
        .await?;
    repo.sync_schema().await?;
    let app = Onrush::new(config, repo).startup().await?;
    let state = app.state().clone();
    // The admin mounts every typed action of `Order` and its nested child too: the admin is
    // where the overflow showed first, because it lists all of them.
    use onrush::admin::AdminResources as _;
    let admin = Router::new()
        .admin_resource_nested::<Order>("/admin/orders", |n| n.child::<OrderLine>("/lines"));
    let router = PolicyRouter::browser(routes().merge(admin), state);
    Ok((app, router))
}
