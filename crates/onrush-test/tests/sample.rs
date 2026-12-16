//! `sample_params` / `create_sample`: valid records from a resource's own schema.

use onrush_core::Actor;
use onrush_orm::Repo;
use onrush_orm::prelude::*;
use onrush_test::{create_sample, sample_params};

#[derive(Clone, toasty::Model, Resource)]
#[table = "sample_widgets"]
struct Widget {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required, min_length = 14, max_length = 18)]
    name: String,
    #[rush(required, email)]
    contact: String,
    #[rush(required, min = 5, max = 9)]
    size: i64,
    #[rush(required, max = -3)]
    offset: i64,
    flag: bool,
    #[rush(required, one_of = ["draft", "live"])]
    state: String,
    #[rush(readonly)]
    locked: bool,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "sample_owned"]
struct Owned {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
}

#[tokio::test]
async fn a_sample_satisfies_every_declared_constraint_and_never_repeats() {
    let repo = Repo::builder()
        .register::<Widget>()
        .register::<Owned>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    let params = sample_params::<Widget>();
    assert!(
        !params.contains_key("locked"),
        "a readonly column is not writable input"
    );
    assert!((5..=9).contains(&params["size"].parse::<i64>().unwrap()));
    assert!(params["offset"].parse::<i64>().unwrap() <= -3);
    assert!(params["contact"].contains('@'));
    assert!(["draft", "live"].contains(&params["state"].as_str()));
    assert!(
        (14..=18).contains(&params["name"].len()),
        "{}",
        params["name"]
    );

    // Two samples of one resource coexist even with a unique column.
    let a = create_sample::<Widget>(&repo, Actor::Anonymous).await;
    let b = create_sample::<Widget>(&repo, Actor::Anonymous).await;
    assert_ne!(a.name, b.name);

    // An actor-aware resource is created as the given owner.
    let owned = create_sample::<Owned>(&repo, Actor::user(7i64)).await;
    assert_eq!(owned.owner_id, 7);
}

/// A parent with a writable key of its own: a sample of `Line` needs an `Order`, which needs a
/// `Shop` (ADR 0021: the database refuses a key that names no row).
#[derive(Clone, toasty::Model, Resource)]
#[table = "sample_shops"]
struct Shop {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    orders: HasMany<Order>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "sample_orders"]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    code: String,
    #[index]
    #[rush(required)]
    shop_id: Uuid,
    #[belongs_to(key = shop_id, references = id)]
    shop: BelongsTo<Shop>,
    #[has_many]
    lines: HasMany<Line>,
    // A self reference stays empty: no sample can satisfy a required one.
    #[index]
    previous_id: Option<Uuid>,
    #[belongs_to(key = previous_id, references = id)]
    previous: BelongsTo<Option<Order>>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "sample_lines"]
struct Line {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    #[rush(required)]
    order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    order: BelongsTo<Order>,
}

#[tokio::test]
async fn a_sample_creates_the_rows_its_keys_name() {
    let repo = Repo::builder()
        .register::<Shop>()
        .register::<Order>()
        .register::<Line>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    let line = create_sample::<Line>(&repo, Actor::Anonymous).await;
    let order = repo.fetch::<Order>(line.order_id).await.unwrap().unwrap();
    assert!(repo.fetch::<Shop>(order.shop_id).await.unwrap().is_some());
    assert_eq!(order.previous_id, None);
    let again = onrush_test::try_create_sample::<Line>(&repo, Actor::Anonymous)
        .await
        .unwrap();
    assert_ne!(
        again.order_id, line.order_id,
        "each sample has its own parent"
    );
}

/// A target whose hook refuses every sample, and a child that needs one.
#[derive(Clone, toasty::Model, Resource)]
#[table = "sample_gates"]
#[rush(validate = refuse_sample)]
struct Gate {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    phone: String,
    #[has_many]
    passes: HasMany<Pass>,
}

fn refuse_sample(cs: Changeset<Gate>) -> Changeset<Gate> {
    cs.add_error(Gate::PHONE, "is not a phone number")
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "sample_passes"]
struct Pass {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    #[rush(required)]
    gate_id: Uuid,
    #[belongs_to(key = gate_id, references = id)]
    gate: BelongsTo<Gate>,
    #[has_many]
    visits: HasMany<Visit>,
}

/// Two hops above the refused `Gate`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "sample_visits"]
struct Visit {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    #[rush(required)]
    pass_id: Uuid,
    #[belongs_to(key = pass_id, references = id)]
    pass: BelongsTo<Pass>,
}

#[tokio::test]
async fn a_refused_target_is_named_with_the_chain() {
    let repo = Repo::builder()
        .register::<Gate>()
        .register::<Pass>()
        .register::<Visit>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    let error = onrush_test::try_create_sample::<Pass>(&repo, Actor::Anonymous)
        .await
        .expect_err("the Gate hook refuses the sample");
    let text = error.to_string();
    assert!(text.contains("a sample Gate"), "{text}");
    assert!(
        text.contains("while creating the sample Gate for Pass.gate_id"),
        "{text}"
    );
    assert!(text.contains("phone: is not a phone number"), "{text}");

    // Two hops: the innermost hop first, then the one that the test asked for.
    let error = onrush_test::try_create_sample::<Visit>(&repo, Actor::Anonymous)
        .await
        .expect_err("the Gate hook refuses the sample");
    let text = error.to_string();
    assert!(
        text.contains(
            "could not create a sample Gate (while creating the sample Gate for Pass.gate_id, \
             while creating the sample Pass for Visit.pass_id)"
        ),
        "{text}"
    );

    let panic = tokio::spawn(async move { create_sample::<Pass>(&repo, Actor::Anonymous).await })
        .await
        .expect_err("create_sample panics")
        .into_panic();
    let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(
        message.contains("could not create a sample Gate"),
        "{message}"
    );
    assert!(
        !message.contains("could not create a sample Pass"),
        "{message}"
    );
}
