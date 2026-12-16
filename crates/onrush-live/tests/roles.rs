//! Role rules in `#[policy]` reach live views (ADR 0009). The connection reads the roles of its
//! user from the database before `mount` and each event, so a view that re-reads through
//! `socket.actor_repo()` is decided by the same rule as every other edge.

use onrush_core::Claims;
use onrush_live::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::Session;
use onrush_web::session::USER_ID_KEY;
use serde_json::Value;

#[derive(Clone, toasty::Model, Resource)]
#[table = "rl_staff"]
struct Staff {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    role: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "rl_items"]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    banned: bool,
}

#[actions]
impl Item {
    /// Ban an item.
    #[action]
    fn ban(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Item::BANNED, true))
    }

    #[policy(read)]
    fn visible(actor: &Actor) -> onrush_orm::Filter<Item> {
        if actor.is_authenticated() {
            onrush_orm::Filter::always()
        } else {
            onrush_orm::Filter::never()
        }
    }

    #[policy(action = ban)]
    fn may_ban(actor: &Actor, _item: &Item) -> Access {
        Access::from(actor.has_role("manager"))
    }
}

#[derive(Default)]
struct Board {
    manager: bool,
    last: String,
}

#[async_trait]
impl LiveView for Board {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        self.manager = socket.actor().has_role("manager");
    }

    async fn handle_event(
        &mut self,
        event: &str,
        payload: &Value,
        socket: &mut Socket,
    ) -> EventResult {
        if event != "ban" {
            return EventResult::Unhandled;
        }
        let id: Uuid = payload["id"].as_str().unwrap().parse().unwrap();
        let repo = socket.actor_repo().expect("the session has a repo");
        self.last = match repo.run(Item::ACTION_BAN, id).await {
            Ok(_) => "banned".to_string(),
            Err(e) => format!("error {}", e.status_code()),
        };
        EventResult::Handled
    }

    fn render(&self) -> String {
        format!("<p>manager={} last={}</p>", self.manager, self.last)
    }
}

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Item>()
        .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn staff(repo: &Repo, role: &str) -> Session {
    let row = repo
        .create_with::<Staff>(
            Changeset::new()
                .put(Staff::NAME, "x")
                .put(Staff::ROLE, role),
        )
        .await
        .unwrap();
    let session = Session::empty();
    session.put(USER_ID_KEY, row.id.to_string());
    session
}

#[tokio::test]
async fn a_live_view_decides_by_the_roles_of_the_database() {
    let repo = repo().await;
    let item = repo
        .create_with::<Item>(Changeset::new().put(Item::NAME, "a"))
        .await
        .unwrap();
    let payload = serde_json::json!({ "id": item.id.to_string() });

    let cashier = staff(&repo, "cashier").await;
    let mut view = LiveSession::new(Box::new(Board::default()), PubSub::new(), cashier)
        .with_repo(repo.clone());
    assert!(view.mount(&Value::Null).await.contains("manager=false"));
    let (_, html) = view.handle_event("ban", &payload).await;
    assert!(html.contains("last=error 403"), "{html}");
    assert!(!repo.fetch::<Item>(item.id).await.unwrap().unwrap().banned);

    let manager = staff(&repo, "manager").await;
    let mut view = LiveSession::new(Box::new(Board::default()), PubSub::new(), manager)
        .with_repo(repo.clone());
    assert!(view.mount(&Value::Null).await.contains("manager=true"));
    let (_, html) = view.handle_event("ban", &payload).await;
    assert!(html.contains("last=banned"), "{html}");
    assert!(repo.fetch::<Item>(item.id).await.unwrap().unwrap().banned);
}

const SHOP: onrush_core::ClaimKey<Uuid> = onrush_core::ClaimKey::new("shop_id");

/// A view that shows how many shops the user holds as a typed claim.
#[derive(Default)]
struct Shops {
    held: usize,
}

#[async_trait]
impl LiveView for Shops {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        self.held = socket.actor().claims_of(SHOP).len();
    }

    fn render(&self) -> String {
        format!("<p>shops={}</p>", self.held)
    }
}

#[tokio::test]
async fn a_live_view_reads_the_typed_claims_of_the_database() {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Item>()
        .claims_from::<Staff>(|staff| {
            Claims::none().with_all(
                SHOP,
                staff
                    .role
                    .split_whitespace()
                    .filter_map(|s| s.parse::<Uuid>().ok()),
            )
        })
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    // The `role` column holds the shop ids here.
    let shops = format!("{} {}", Uuid::new_v4(), Uuid::new_v4());
    let session = staff(&repo, &shops).await;
    let mut view = LiveSession::new(Box::new(Shops::default()), PubSub::new(), session)
        .with_repo(repo.clone());
    assert!(view.mount(&Value::Null).await.contains("shops=2"));
}
