//! `#[rush(read_if = path::fn)]` (ADR 0042) in the data layer: a viewer who may not read a column
//! cannot write it on any actor-scoped write path (params, a pre-built changeset, a bulk write,
//! an action argument), and a rule that reads an unresolved role hides the column.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionContext, Actor, Changeset, Claims, Filter, Repo, Resource, Result, actions, toasty,
};

fn managers(actor: &Actor) -> bool {
    actor.has_role("manager")
}

/// A rule that is `true` for everybody but a guest: with unresolved claims it must not show.
fn not_guests(actor: &Actor) -> bool {
    !actor.has_role("guest")
}

/// Actor-aware (an owner column), so `as_actor` reaches it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "rif_items"]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(read_if = managers)]
    note: String,
    #[rush(read_if = not_guests)]
    stock: i64,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl Item {
    /// Set the note from an argument.
    #[action(args(Item::NOTE))]
    async fn annotate(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let note: Option<String> = ctx.arg(Item::NOTE)?;
        Ok(Changeset::new().put(Item::NOTE, note.unwrap_or_else(|| "none".into())))
    }

    /// Create an item from a name and a note.
    #[action(args(Item::NAME, Item::NOTE))]
    async fn draft(ctx: &ActionContext) -> Result<Changeset<Self>> {
        let note: Option<String> = ctx.arg(Item::NOTE)?;
        Ok(Changeset::new().put(Item::NOTE, note.unwrap_or_else(|| "none".into())))
    }

    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Item> {
        Filter::owned_by(actor)
    }
}

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<Item>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

fn cashier() -> Actor {
    Actor::user(1i64).with_claims(Claims::roles(["cashier"]))
}

fn manager() -> Actor {
    Actor::user(1i64).with_claims(Claims::roles(["manager"]))
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn stored(repo: &Repo, id: Uuid) -> Item {
    repo.fetch::<Item>(id).await.unwrap().unwrap()
}

#[tokio::test]
async fn an_actor_repo_drops_a_hidden_column_from_params() {
    let repo = repo().await;
    let till = repo.as_actor(cashier());
    let row = till
        .create::<Item>(&params(&[("name", "Tea"), ("note", "forged")]))
        .await
        .unwrap();
    assert_eq!(stored(&repo, row.id).await.note, "");
    repo.as_actor(manager())
        .update::<Item>(row.id, &params(&[("note", "real")]))
        .await
        .unwrap();
    till.update::<Item>(row.id, &params(&[("name", "Tea2"), ("note", "forged")]))
        .await
        .unwrap();
    let row = stored(&repo, row.id).await;
    assert_eq!((row.name.as_str(), row.note.as_str()), ("Tea2", "real"));
}

#[tokio::test]
async fn a_cast_changeset_cannot_write_a_hidden_column_a_put_can() {
    let repo = repo().await;
    let till = repo.as_actor(cashier());
    let forged = params(&[("name", "Jam"), ("note", "forged")]);
    let row = till
        .create_with::<Item>(Changeset::new().cast(&forged, (Item::NAME, Item::NOTE)))
        .await
        .unwrap();
    assert_eq!(stored(&repo, row.id).await.note, "");
    till.update_with::<Item>(
        row.id,
        Changeset::new().cast(&forged, (Item::NAME, Item::NOTE)),
    )
    .await
    .unwrap();
    assert_eq!(stored(&repo, row.id).await.note, "");
    // The trusted-as handle (what the edges use for a resource that is not actor-aware) too.
    repo.trusted_as(cashier())
        .update_with::<Item>(
            row.id,
            Changeset::new().cast(&forged, (Item::NAME, Item::NOTE)),
        )
        .await
        .unwrap();
    assert_eq!(stored(&repo, row.id).await.note, "");
    // A `put` is server code: it writes.
    till.update_with::<Item>(row.id, Changeset::new().put(Item::NOTE, "server"))
        .await
        .unwrap();
    assert_eq!(stored(&repo, row.id).await.note, "server");
    // A manager's cast writes.
    repo.as_actor(manager())
        .update_with::<Item>(row.id, Changeset::new().cast(&forged, Item::NOTE))
        .await
        .unwrap();
    assert_eq!(stored(&repo, row.id).await.note, "forged");
}

#[tokio::test]
async fn a_scoped_bulk_write_drops_a_hidden_column_from_client_input() {
    let repo = repo().await;
    let till = repo.as_actor(cashier());
    let row = till
        .create::<Item>(&params(&[("name", "Tea")]))
        .await
        .unwrap();
    let forged = params(&[("name", "Tea2"), ("note", "forged")]);
    let n = till
        .query::<Item>()
        .unwrap()
        .update_all(Changeset::new().cast(&forged, (Item::NAME, Item::NOTE)))
        .await
        .unwrap();
    assert_eq!(n, 1);
    let row = stored(&repo, row.id).await;
    assert_eq!((row.name.as_str(), row.note.as_str()), ("Tea2", ""));
}

#[tokio::test]
async fn an_action_argument_on_a_hidden_column_is_not_read_from_that_caller() {
    let repo = repo().await;
    let till = repo.as_actor(cashier());
    let row = till
        .create::<Item>(&params(&[("name", "Tea")]))
        .await
        .unwrap();
    // The argument is absent for the cashier: a required argument is missing (`422`), and the
    // row keeps its note.
    let refused = till
        .run_with_args(
            Item::ACTION_ANNOTATE,
            row.id,
            &params(&[("note", "forged")]),
        )
        .await;
    match refused {
        Err(onrush_orm::Error::Validation(errors)) => {
            assert!(errors.get(&Item::NOTE).is_some(), "{errors:?}")
        }
        other => panic!("expected a 422 on `note`, got {:?}", other.map(|r| r.note)),
    }
    assert_eq!(stored(&repo, row.id).await.note, "");
    repo.as_actor(manager())
        .run_with_args(Item::ACTION_ANNOTATE, row.id, &params(&[("note", "real")]))
        .await
        .unwrap();
    assert_eq!(stored(&repo, row.id).await.note, "real");

    let refused = till
        .run_collection_with_args(
            Item::ACTION_DRAFT,
            &params(&[("name", "Jam"), ("note", "forged")]),
        )
        .await;
    assert!(
        matches!(refused, Err(onrush_orm::Error::Validation(_))),
        "{:?}",
        refused.map(|r| r.note)
    );
    let made = repo
        .as_actor(manager())
        .run_collection_with_args(
            Item::ACTION_DRAFT,
            &params(&[("name", "Jam"), ("note", "real")]),
        )
        .await
        .unwrap();
    assert_eq!(stored(&repo, made.id).await.note, "real");
}

#[test]
fn a_rule_that_reads_an_unresolved_role_hides_the_column() {
    let schema = Item::resource_schema();
    let plain = Actor::user(1i64); // claims never resolved
    assert!(plain.claims_unresolved());
    // `!has_role("guest")` would answer `true`: it cannot decide, so the column is hidden.
    assert!(!schema.can_read("stock", &plain));
    assert!(schema.hidden_for(&plain).contains(&"stock"));
    // Resolved claims decide.
    assert!(schema.can_read("stock", &cashier()));
    let guest = Actor::user(1i64).with_claims(Claims::roles(["guest"]));
    assert!(!schema.can_read("stock", &guest));
    assert!(schema.can_read("stock", &Actor::System));
    // An anonymous visitor has no claims to resolve: the rule decides.
    assert!(schema.can_read("stock", &Actor::Anonymous));
    let projected = onrush_orm::project(
        schema,
        serde_json::json!({"id": "x", "name": "Tea", "stock": 4, "note": "n"}),
        &plain,
    );
    assert_eq!(projected, serde_json::json!({"id": "x", "name": "Tea"}));
}

#[tokio::test]
async fn a_scoped_tx_create_drops_a_hidden_column_from_client_input() {
    let repo = repo().await;
    let forged = params(&[("name", "Jam"), ("note", "forged")]);
    let id = repo
        .transaction(async |tx| {
            let row = tx
                .as_actor(cashier())
                .create_with::<Item>(Changeset::new().cast(&forged, (Item::NAME, Item::NOTE)))
                .await?;
            // A `put` is server code: it writes.
            let put = tx
                .as_actor(cashier())
                .create_with::<Item>(
                    Changeset::new()
                        .cast(&forged, Item::NAME)
                        .put(Item::NOTE, "server"),
                )
                .await?;
            let manager = tx
                .as_actor(manager())
                .create_with::<Item>(Changeset::new().cast(&forged, (Item::NAME, Item::NOTE)))
                .await?;
            Ok((row.id, put.id, manager.id))
        })
        .await
        .unwrap();
    assert_eq!(stored(&repo, id.0).await.note, "");
    assert_eq!(stored(&repo, id.1).await.note, "server");
    assert_eq!(stored(&repo, id.2).await.note, "forged");
}

/// `project_for` is what a template context carries instead of the model: the plain
/// `Serialize` of the model keeps a `read_if` column (the trap of ADR 0061), the projection
/// does not.
#[tokio::test]
async fn project_for_drops_the_columns_that_the_viewer_may_not_read() {
    let repo = repo().await;
    let made = repo
        .create_with::<Item>(
            Changeset::new()
                .put(Item::NAME, "Tea")
                .put(Item::NOTE, "cost 4")
                .put(Item::STOCK, 4)
                .put(Item::OWNER_ID, 1i64),
        )
        .await
        .unwrap();
    let plain = serde_json::to_value(&made).unwrap();
    assert_eq!(plain["note"], "cost 4");
    let cashier = cashier();
    let seen = onrush_orm::project_for(&made, &cashier);
    assert!(seen.get("note").is_none(), "{seen}");
    assert_eq!(seen["name"], "Tea");
    let manager = Actor::user(1i64).with_claims(Claims::roles(["manager"]));
    assert_eq!(onrush_orm::project_for(&made, &manager)["note"], "cost 4");
    assert_eq!(
        onrush_orm::project_for(&made, &Actor::System)["note"],
        "cost 4"
    );
    let all = onrush_orm::project_all_for(std::slice::from_ref(&made), &cashier);
    assert!(all[0].get("note").is_none());
    // A bare `Actor::user` has unresolved claims: every rule that reads a role hides its
    // column (fail closed), also a rule that is `true` for every role but one.
    let bare = onrush_orm::project_for(&made, &Actor::user(1i64));
    assert!(bare.get("note").is_none(), "{bare}");
    assert!(bare.get("stock").is_none(), "{bare}");
    // The trusted resolve gives the real roles back.
    let resolved = repo.resolve_actor(manager).await.unwrap();
    assert_eq!(onrush_orm::project_for(&made, &resolved)["note"], "cost 4");
}
