//! Typed claims next to roles (ADR 0049): a policy limits a manager to the shops of its claims.
//! The claims come from a column (`claims_from`) or from a join table (`claims_with`).

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, Actor, Changeset, ClaimKey, Claims, Filter, Repo, RepoBuilder, Resource, toasty,
};

const SHOP: ClaimKey<Uuid> = ClaimKey::new("shop_id");

/// A user of the shops. `shops` holds uuids, space separated.
#[derive(Clone, toasty::Model, Resource)]
#[table = "tc_staffs"]
struct TcStaff {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(readonly)]
    shops: String,
}

/// One manager-of-shop row.
#[derive(Clone, toasty::Model, Resource)]
#[table = "tc_assigns"]
struct TcAssign {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    user_id: Uuid,
    shop_id: Uuid,
}

/// A product of one shop.
#[derive(Clone, toasty::Model, Resource)]
#[table = "tc_products"]
struct TcProduct {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(readonly)]
    shop_id: Uuid,
    name: String,
}

#[onrush_orm::actions]
impl TcProduct {
    /// A manager reads the products of its shops. Nobody else reads any.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<TcProduct> {
        TcProduct::SHOP_ID.is_in(actor.claims_of(SHOP))
    }

    /// A manager changes the products of its shops.
    #[policy(update)]
    fn may_update(actor: &Actor, product: &TcProduct) -> Access {
        Access::from(actor.has_role("manager") && actor.has_claim(SHOP, product.shop_id))
    }

    /// A manager of the shop creates in it.
    #[policy(create)]
    fn may_create(actor: &Actor, product: &TcProduct) -> Access {
        Access::from(actor.has_claim(SHOP, product.shop_id))
    }
}

fn base() -> RepoBuilder {
    Repo::builder()
        .register::<TcStaff>()
        .register::<TcAssign>()
        .register::<TcProduct>()
}

async fn product(repo: &Repo, shop: Uuid, name: &str) -> TcProduct {
    repo.create_with::<TcProduct>(
        Changeset::new()
            .put(TcProduct::SHOP_ID, shop)
            .put(TcProduct::NAME, name.to_string()),
    )
    .await
    .unwrap()
}

async fn names(repo: &Repo, actor: Actor) -> Vec<String> {
    let mut names: Vec<String> = repo
        .as_actor(actor)
        .list::<TcProduct>()
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_claim_from_the_user_row_limits_the_reads_and_writes() {
    let repo = base()
        .claims_from::<TcStaff>(|staff| {
            Claims::roles(["manager"]).with_all(
                SHOP,
                staff
                    .shops
                    .split_whitespace()
                    .filter_map(|s| s.parse::<Uuid>().ok()),
            )
        })
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let (north, south, east) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    product(&repo, north, "n").await;
    product(&repo, south, "s").await;
    product(&repo, east, "e").await;
    let staff = repo
        .create_with::<TcStaff>(Changeset::new().put(TcStaff::SHOPS, format!("{north} {south}")))
        .await
        .unwrap();
    let actor = repo.resolve_actor(Actor::user(staff.id)).await.unwrap();
    assert_eq!(actor.claims_of(SHOP).len(), 2);
    assert!(actor.has_claim(SHOP, north));
    assert!(!actor.has_claim(SHOP, east));
    assert_eq!(names(&repo, actor).await, ["n", "s"]);

    // A write inside the claim passes; outside it is refused.
    let scoped = repo.as_actor(actor);
    let ok = scoped
        .create_with::<TcProduct>(
            Changeset::new()
                .put(TcProduct::SHOP_ID, north)
                .put(TcProduct::NAME, "n2".to_string()),
        )
        .await;
    assert!(ok.is_ok(), "{ok:?}");
    let refused = scoped
        .create_with::<TcProduct>(
            Changeset::new()
                .put(TcProduct::SHOP_ID, east)
                .put(TcProduct::NAME, "e2".to_string()),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused}");

    // A user with no shop reads nothing: an empty `is_in` matches no row.
    let loner = repo
        .create_with::<TcStaff>(Changeset::new().put(TcStaff::SHOPS, String::new()))
        .await
        .unwrap();
    let loner = repo.resolve_actor(Actor::user(loner.id)).await.unwrap();
    assert!(loner.claims_of(SHOP).is_empty());
    assert!(names(&repo, loner).await.is_empty());
    assert!(names(&repo, Actor::Anonymous).await.is_empty());

    // A change of the row applies at the next resolve.
    repo.update_with::<TcStaff>(
        staff.id,
        Changeset::new().put(TcStaff::SHOPS, east.to_string()),
    )
    .await
    .unwrap();
    let moved = repo.resolve_actor(Actor::user(staff.id)).await.unwrap();
    assert_eq!(names(&repo, moved).await, ["e"]);
}

#[tokio::test]
async fn a_claim_from_a_join_table() {
    let repo = base()
        .claims_with(|repo, id| async move {
            let Some(user) = id.as_uuid() else {
                return Ok(Claims::none());
            };
            let rows = repo
                .query::<TcAssign>()
                .filter(TcAssign::USER_ID.eq(user))
                .all()
                .await?;
            Ok(Claims::roles(["manager"]).with_all(SHOP, rows.into_iter().map(|r| r.shop_id)))
        })
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let (north, south) = (Uuid::new_v4(), Uuid::new_v4());
    product(&repo, north, "n").await;
    product(&repo, south, "s").await;
    let user = Uuid::new_v4();
    for shop in [north, south] {
        repo.create_with::<TcAssign>(
            Changeset::new()
                .put(TcAssign::USER_ID, user)
                .put(TcAssign::SHOP_ID, shop),
        )
        .await
        .unwrap();
    }
    let actor = repo.resolve_actor(Actor::user(user)).await.unwrap();
    assert_eq!(names(&repo, actor).await, ["n", "s"]);
    let stranger = repo
        .resolve_actor(Actor::user(Uuid::new_v4()))
        .await
        .unwrap();
    assert!(names(&repo, stranger).await.is_empty());
}

#[tokio::test]
async fn a_failed_claims_read_gives_no_claim() {
    let repo = base()
        .claims_with(|_, _| async { Err(onrush_orm::Error::internal("the claims table is down")) })
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    product(&repo, Uuid::new_v4(), "n").await;
    let user = Actor::user(Uuid::new_v4());
    assert!(repo.resolve_actor(user).await.is_err());
    let closed = repo.resolve_actor_or_closed(user).await;
    assert!(closed.claims_of(SHOP).is_empty());
    assert!(names(&repo, closed).await.is_empty());
}

#[tokio::test]
async fn reading_a_claim_of_an_unresolved_actor_fails_loud() {
    let repo = base().connect("sqlite::memory:").await.unwrap();
    repo.sync_schema().await.unwrap();
    product(&repo, Uuid::new_v4(), "n").await;
    let err = repo
        .as_actor(Actor::user(Uuid::new_v4()))
        .list::<TcProduct>()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500, "{err}");
    assert!(err.to_string().contains("resolve_actor"), "{err}");
}
