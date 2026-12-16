//! `TestClient::new_browser`, `log_in_new` and `actor_of`: the one-line setup of a test of roles.

use axum::Router;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::get;
use onrush_core::{ClaimKey, Claims};
use onrush_orm::prelude::*;
use onrush_test::TestClient;
use onrush_web::AppState;
use onrush_web::middleware::session_from_state;

#[derive(Clone, toasty::Model, Resource)]
#[table = "helper_users"]
struct Member {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
    email: String,
    // Server-only: a test can only set it with `put`, as the role of a real app.
    #[rush(readonly)]
    role: String,
    // Server-only: the shop of a manager. It becomes the typed claim `shop_id`.
    #[rush(readonly)]
    shop_id: Option<Uuid>,
}

const SHOP: ClaimKey<Uuid> = ClaimKey::new("shop_id");

fn roles_of(member: &Member) -> Claims {
    Claims::roles(member.role.split_whitespace()).with_all(SHOP, member.shop_id)
}

/// `GET /me` says who the session is and whether the actor holds the `manager` role.
async fn me(State(state): State<AppState>, headers: HeaderMap) -> String {
    let session = session_from_state(&headers, &state);
    let actor = onrush_web::actor_from_session_checked(&session, &state).await;
    let actor = state.repo().resolve_actor(actor).await.unwrap();
    format!(
        "user={} manager={} shops={}",
        actor.user_any_id().is_some(),
        actor.has_role("manager"),
        actor.claims_of(SHOP).len()
    )
}

async fn app() -> (TestClient, AppState) {
    let state = onrush_test::app_state()
        .register::<Member>()
        .claims_from::<Member>(roles_of)
        .build()
        .await;
    let router: Router<AppState> = Router::new().route("/me", get(me));
    (TestClient::new(router, state.clone()), state)
}

fn member(email: &str, role: &str) -> Changeset<Member> {
    Changeset::new()
        .put(Member::EMAIL, email)
        .put(Member::ROLE, role)
}

#[tokio::test]
async fn log_in_new_creates_the_row_and_signs_the_client_in_with_its_roles() {
    let (client, state) = app().await;
    let boss = client.log_in_new(member("boss@x.test", "manager")).await;

    assert_eq!(boss.role, "manager");
    assert!(
        state
            .repo()
            .fetch::<Member>(boss.id)
            .await
            .unwrap()
            .is_some()
    );
    client
        .get("/me")
        .await
        .assert_ok()
        .assert_text_contains("user=true manager=true shops=0");
}

#[tokio::test]
async fn new_browsers_are_different_people_on_one_database() {
    let (client, state) = app().await;
    let manager = client.new_browser();
    let cashier = client.new_browser();
    manager.log_in_new(member("m@x.test", "manager")).await;
    cashier.log_in_new(member("c@x.test", "cashier")).await;

    manager
        .get("/me")
        .await
        .assert_text_contains("manager=true");
    cashier
        .get("/me")
        .await
        .assert_text_contains("user=true manager=false shops=0");
    // The original browser never signed in.
    client.get("/me").await.assert_text_contains("user=false");
    assert_eq!(state.repo().count::<Member>().await.unwrap(), 2);
}

#[tokio::test]
async fn a_new_browser_is_anonymous_even_when_its_parent_is_signed_in() {
    let (client, _state) = app().await;
    client.log_in_new(member("m@x.test", "manager")).await;
    client.get("/me").await.assert_text_contains("user=true");
    // An empty cookie jar, not a copy of the session.
    client
        .new_browser()
        .get("/me")
        .await
        .assert_text_contains("user=false");
}

#[tokio::test]
async fn actor_of_carries_the_resolved_roles() {
    let (client, _state) = app().await;
    let manager = client
        .new_browser()
        .log_in_new(member("m@x.test", "manager"))
        .await;
    let cashier = client
        .new_browser()
        .log_in_new(member("c@x.test", "cashier"))
        .await;

    assert!(client.actor_of(manager.id).await.has_role("manager"));
    let cashier_actor = client.actor_of(cashier.id).await;
    assert!(!cashier_actor.has_role("manager"));
    // The bare actor holds no role at all: that is why a test needs `actor_of`.
    assert!(!Actor::user(manager.id).has_role("manager"));
}

#[tokio::test]
#[should_panic(expected = "could not create")]
async fn log_in_new_names_an_invalid_row() {
    let (client, _state) = app().await;
    client
        .new_browser()
        .log_in_new(member("same@x.test", "manager"))
        .await;
    // `email` is unique: the second row is refused, and the panic names the model.
    client
        .new_browser()
        .log_in_new(member("same@x.test", "cashier"))
        .await;
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "helper_int_users"]
struct IntMember {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    email: String,
}

#[tokio::test]
async fn log_in_new_signs_in_a_user_with_an_integer_key() {
    let state = onrush_test::app_state()
        .register::<IntMember>()
        .build()
        .await;
    let router: Router<AppState> = Router::new().route("/me", get(me));
    let client = TestClient::new(router, state);
    let user = client
        .log_in_new(Changeset::<IntMember>::new().put(IntMember::EMAIL, "i@x.test"))
        .await;
    assert!(user.id > 0);
    client
        .get("/me")
        .await
        .assert_text_contains("user=true manager=false shops=0");
}

#[tokio::test]
async fn log_in_new_and_actor_of_carry_the_typed_claims() {
    let (client, _state) = app().await;
    let shop = Uuid::new_v4();
    let manager = client.new_browser();
    let row = manager
        .log_in_new(member("m@x.test", "manager").put(Member::SHOP_ID, Some(shop)))
        .await;
    // The request edge resolves the claim from the row.
    manager
        .get("/me")
        .await
        .assert_text_contains("manager=true shops=1");
    // `actor_of` resolves it too; a bare actor holds none and is unresolved.
    assert_eq!(client.actor_of(row.id).await.claims_of(SHOP), [shop]);
    assert!(Actor::user(row.id).claims_unresolved());
    assert!(Actor::user(row.id).claims_of(SHOP).is_empty());
}

#[tokio::test]
async fn scenario_reopens_sessions_by_name() {
    let (client, _) = app().await;
    let mut scene = onrush_test::Scenario::new(client);
    let [owner, tablet] = scene.browsers(["owner", "tablet"]);
    owner.log_in_new(member("a@x.test", "manager")).await;
    assert!(
        scene
            .browser("owner")
            .page("/me")
            .await
            .contains("manager=true")
    );
    assert!(tablet.page("/me").await.contains("user=false"));
}
