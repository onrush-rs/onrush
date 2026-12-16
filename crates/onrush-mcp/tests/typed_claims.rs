//! Typed claims over the built-in OAuth server (ADR 0049). A token names only the user. Each
//! call reads the claims of that user from the database again, so a tool sees them and a read
//! rule limits a resource tool to the shops of the user. A claim change applies to the next call.

use onrush_core::{ClaimKey, Claims};
use onrush_mcp::{Mcp, OAuth, ToolDef, ToolResult};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Filter, Resource, actions, toasty};
use onrush_test::TestClient;
use serde_json::json;

const SHOP: ClaimKey<Uuid> = ClaimKey::new("shop_id");

#[derive(Clone, toasty::Model, Resource)]
#[table = "mtc_staff"]
struct Staff {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    shop_id: Option<Uuid>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "mtc_goods"]
struct Good {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    shop_id: Uuid,
}

#[actions]
impl Good {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Good> {
        Good::SHOP_ID.is_in(actor.claims_of(SHOP))
    }
}

fn shops_tool() -> ToolDef {
    ToolDef::from_handler(
        "shops",
        "Count the shops of the caller",
        json!({ "type": "object" }),
        |ctx, _| async move {
            Ok(ToolResult::json(json!({
                "shops": ctx.actor().claims_of(SHOP).len(),
            })))
        },
    )
}

#[tokio::test]
async fn a_token_user_holds_the_claims_of_the_database() {
    let state = onrush_test::app_state()
        .register::<Staff>()
        .register::<Good>()
        .claims_from::<Staff>(|staff| Claims::none().with_all(SHOP, staff.shop_id))
        .build()
        .await;
    let repo = state.repo().clone();
    let oauth = OAuth::builtin()
        .require_scope("mcp:read")
        .client("c", ["http://localhost:9999/callback"]);
    let router = Mcp::new("typed-claims")
        .resource::<Good>()
        .add_tool(shops_tool())
        .oauth(oauth)
        .routes("/mcp");
    let client = TestClient::new(router, state);

    let (north, south) = (Uuid::new_v4(), Uuid::new_v4());
    for (shop, name) in [(north, "n"), (south, "s")] {
        repo.create_with::<Good>(
            Changeset::new()
                .put(Good::NAME, name)
                .put(Good::SHOP_ID, shop),
        )
        .await
        .unwrap();
    }
    let manager = repo
        .create_with::<Staff>(
            Changeset::new()
                .put(Staff::NAME, "m")
                .put(Staff::SHOP_ID, Some(north)),
        )
        .await
        .unwrap();
    let token = client
        .mcp_oauth(manager.id)
        .client("c", "http://localhost:9999/callback")
        .scopes(["mcp:read", "mcp:write"])
        .token()
        .await;

    let reply = client.mcp_call(&token, "shops", json!({})).await;
    assert_eq!(reply.mcp_content(), json!({"shops": 1}));
    let reply = client.mcp_call(&token, "good_list", json!({})).await;
    let text = reply.mcp_content().to_string();
    assert!(text.contains("\"n\"") && !text.contains("\"s\""), "{text}");

    // The next call sees a changed claim, with the same token.
    repo.update_with::<Staff>(
        manager.id,
        Changeset::new().put(Staff::SHOP_ID, Some(south)),
    )
    .await
    .unwrap();
    let reply = client.mcp_call(&token, "good_list", json!({})).await;
    let text = reply.mcp_content().to_string();
    assert!(text.contains("\"s\"") && !text.contains("\"n\""), "{text}");
}
