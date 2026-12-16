//! A create as an actor refuses a child that is not actor-aware but eagerly loads actor-aware
//! rows: the created row would carry rows of other owners. `ActorRepo::create_with` and
//! `ScopedTx::create_with` (`ctx.tx().under(..).create_with(..)` in an action) refuse it alike.

use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionContext, Actor, Changeset, Repo, Resource, Result, actions, toasty};

/// An owner-scoped parent.
#[derive(Clone, toasty::Model, Resource)]
struct Vault {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    slips: toasty::Deferred<Vec<Slip>>,
}

/// A child with no rule of its own, which eagerly loads actor-aware tags.
#[derive(Clone, toasty::Model, Resource)]
struct Slip {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(parent)]
    #[index]
    vault_id: Uuid,
    #[belongs_to(key = vault_id, references = id)]
    vault: toasty::Deferred<Vault>,
    #[has_many]
    tags: Vec<Tag>,
}

/// An owner-scoped grandchild.
#[derive(Clone, toasty::Model, Resource)]
struct Tag {
    #[key]
    #[auto]
    id: Uuid,
    text: String,
    #[rush(actor)]
    owner_id: i64,
    #[index]
    slip_id: Uuid,
    #[belongs_to(key = slip_id, references = id)]
    slip: toasty::Deferred<Slip>,
}

#[actions]
impl Vault {
    /// Add a slip as the actor.
    #[action]
    async fn add_slip(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut slips = tx.under::<Vault>(self.id).await?;
        slips
            .create_with::<Slip>(Changeset::new().put(Slip::BODY, "s"))
            .await?;
        Ok(Changeset::unchanged())
    }
}

#[tokio::test]
async fn a_scoped_create_refuses_a_child_that_eagerly_loads_actor_aware_rows() {
    let repo = Repo::builder()
        .register::<Vault>()
        .register::<Slip>()
        .register::<Tag>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let alice = repo.as_actor(Actor::user(1));
    let vault = alice
        .create_with::<Vault>(Changeset::new().put(Vault::NAME, "v"))
        .await
        .unwrap();

    let refused = |e: onrush_orm::Error| {
        let text = e.to_string();
        assert_eq!(e.status_code(), 500, "{text}");
        assert!(text.contains("eagerly loads"), "{text}");
    };
    // The action path.
    refused(
        alice
            .run(Vault::ACTION_ADD_SLIP, vault.id)
            .await
            .map(|_| ())
            .unwrap_err(),
    );
    // The `ActorRepo` path.
    let under = alice.under::<Vault>(vault.id).await.unwrap();
    refused(
        under
            .create_with::<Slip>(Changeset::new().put(Slip::BODY, "s"))
            .await
            .map(|_| ())
            .unwrap_err(),
    );
    assert_eq!(repo.count::<Slip>().await.unwrap(), 0);
}
