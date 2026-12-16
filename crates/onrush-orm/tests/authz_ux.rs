//! `#[rush(sign_in_required)]`, `Access::deny_with` and `Error::invalid` in the data layer.

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, Action, Actor, Changeset, Error, Filter, Repo, Resource, Result, actions, toasty,
};

/// Everyone reads (the policy says so), but only signed-in actors may touch it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_gated"]
#[rush(sign_in_required)]
struct Gated {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    closed: bool,
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Gated {
    #[policy(read)]
    fn readable(_actor: &Actor) -> Filter<Gated> {
        Filter::always()
    }

    #[policy(update)]
    fn editable(_actor: &Actor, row: &Gated) -> Access {
        if row.closed {
            Access::deny_with("A closed row cannot change.")
        } else {
            Access::allow()
        }
    }

    /// Always refused with a base error.
    #[action]
    fn nag(&self) -> Result<Changeset<Self>> {
        Err(Error::invalid("Too many nags."))
    }

    /// Open a new row.
    #[action(args(Gated::TITLE))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

/// The same read policy without the flag.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_lax"]
struct Lax {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Lax {
    #[policy(read)]
    fn readable(_actor: &Actor) -> Filter<Lax> {
        Filter::always()
    }
}

/// Owner default, no policy: an anonymous list was already a 401.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_owned"]
struct Owned {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    author_id: i64,
}

/// A public parent (everyone reads it) with a plain child that needs sign-in: the child is
/// not actor-aware, so it is read and written trusted under its parent. The flag must still
/// refuse an anonymous actor there.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_board"]
struct Board {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    notes: onrush_orm::HasMany<BoardNote>,
}

#[actions]
impl Board {
    #[policy(read)]
    fn readable(_actor: &Actor) -> Filter<Board> {
        Filter::always()
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_board_note"]
#[rush(sign_in_required)]
struct BoardNote {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[rush(parent)]
    #[index]
    board_id: Uuid,
    #[belongs_to(key = board_id, references = id)]
    board: onrush_orm::BelongsTo<Board>,
}

/// A gated parent that is not actor-aware (read trusted by `under`) with a plain child: an
/// anonymous actor cannot reach the child, because the parent refuses it first.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_vault"]
#[rush(sign_in_required)]
struct Vault {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    items: onrush_orm::HasMany<VaultItem>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_vault_item"]
struct VaultItem {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(parent)]
    #[index]
    vault_id: Uuid,
    #[belongs_to(key = vault_id, references = id)]
    vault: onrush_orm::BelongsTo<Vault>,
}

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<Board>()
        .register::<BoardNote>()
        .register::<Vault>()
        .register::<VaultItem>()
        .register::<Gated>()
        .register::<Lax>()
        .register::<Owned>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn row(repo: &Repo, closed: bool) -> Gated {
    repo.create_with::<Gated>(
        Changeset::new()
            .put(Gated::TITLE, "t")
            .put(Gated::CLOSED, closed)
            .put(Gated::AUTHOR_ID, 1_i64),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn an_anonymous_actor_is_unauthorized_on_every_path() {
    let repo = repo().await;
    let g = row(&repo, false).await;
    let anon = repo.as_actor(Actor::Anonymous);
    assert!(matches!(
        anon.list::<Gated>().await,
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        anon.count::<Gated>().await,
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        anon.fetch::<Gated>(g.id).await,
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        anon.query::<Gated>().map(|_| ()),
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        anon.update::<Gated>(g.id, &Default::default()).await,
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        anon.destroy::<Gated>(g.id).await,
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        anon.run(Gated::ACTION_NAG, g.id).await,
        Err(Error::Unauthorized(_))
    ));
    assert!(!anon.may_create::<Gated>());
    assert!(matches!(
        anon.create::<Gated>(&Default::default()).await,
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        anon.run_collection_with_args(
            Gated::ACTION_DRAFT,
            &std::collections::BTreeMap::from([("title".to_string(), "x".to_string())])
        )
        .await,
        Err(Error::Unauthorized(_))
    ));
}

#[tokio::test]
async fn users_and_system_are_unaffected() {
    let repo = repo().await;
    let g = row(&repo, false).await;
    assert_eq!(
        repo.as_actor(Actor::user(2_i64))
            .list::<Gated>()
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        repo.as_actor(Actor::System)
            .list::<Gated>()
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        repo.as_actor(Actor::System)
            .fetch::<Gated>(g.id)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn without_the_flag_a_read_policy_gives_anonymous_an_empty_list_and_an_owner_default_a_401() {
    let repo = repo().await;
    repo.create_with::<Lax>(
        Changeset::new()
            .put(Lax::TITLE, "t")
            .put(Lax::AUTHOR_ID, 1_i64),
    )
    .await
    .unwrap();
    let anon = repo.as_actor(Actor::Anonymous);
    // `always()` is a policy decision: the flag is how a resource says "sign in first".
    assert_eq!(anon.list::<Lax>().await.unwrap().len(), 1);
    // The owner default has always needed a user.
    assert!(matches!(
        anon.list::<Owned>().await,
        Err(Error::Unauthorized(_))
    ));
}

#[tokio::test]
async fn deny_with_is_the_forbidden_message_and_may_stays_a_bool() {
    let repo = repo().await;
    let closed = row(&repo, true).await;
    let open = row(&repo, false).await;
    let actor = repo.as_actor(Actor::user(1_i64));
    let err = actor
        .update::<Gated>(
            closed.id,
            &std::collections::BTreeMap::from([("title".to_string(), "x".to_string())]),
        )
        .await
        .unwrap_err();
    assert!(matches!(&err, Error::Forbidden(m) if m == "A closed row cannot change."));
    assert_eq!(err.refusal_reason(), Some("A closed row cannot change."));
    assert!(!actor.may(Action::Update, &closed).await.unwrap());
    assert!(actor.may(Action::Update, &open).await.unwrap());
    // A bare refusal carries no reason.
    assert_eq!(Error::forbidden("not permitted").refusal_reason(), None);
    assert!(!Access::deny_with("why").is_allowed());
}

#[tokio::test]
async fn error_invalid_is_a_base_validation_error() {
    let repo = repo().await;
    let g = row(&repo, false).await;
    let err = repo
        .as_actor(Actor::user(1_i64))
        .run(Gated::ACTION_NAG, g.id)
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected a validation error");
    };
    assert_eq!(
        errors.get("_base"),
        Some(&["Too many nags.".to_string()][..])
    );
    assert_eq!(Error::invalid("x").status_code(), 422);
}

#[tokio::test]
async fn more_actor_paths_refuse_an_anonymous_actor() {
    let repo = repo().await;
    let g = row(&repo, false).await;
    let anon = repo.as_actor(Actor::Anonymous);
    assert!(matches!(
        anon.run_many(Gated::ACTION_NAG, &[g.id]).await,
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        anon.fetch_updatable::<Gated>(g.id).await,
        Err(Error::Unauthorized(_))
    ));
    // `may` is a bool for every refusal, the sign-in one too.
    assert!(!anon.may(Action::Update, &g).await.unwrap());
    assert!(!anon.may_run_collection(Gated::ACTION_DRAFT));
    // A transaction's scoped handle carries the same gate.
    let in_tx = repo
        .transaction(async |tx| tx.as_actor(Actor::Anonymous).query::<Gated>()?.all().await)
        .await;
    assert!(matches!(in_tx, Err(Error::Unauthorized(_))));
}

#[tokio::test]
async fn a_plain_child_with_the_flag_refuses_anonymous_under_a_public_parent() {
    let repo = repo().await;
    let board = repo
        .create_with::<Board>(
            Changeset::new()
                .put(Board::NAME, "b")
                .put(Board::OWNER_ID, 1_i64),
        )
        .await
        .unwrap();
    let note = repo
        .create_with::<BoardNote>(
            Changeset::new()
                .put(BoardNote::BODY, "n")
                .put(BoardNote::BOARD_ID, board.id),
        )
        .await
        .unwrap();
    let anon = repo
        .as_actor(Actor::Anonymous)
        .under::<Board>(board.id)
        .await
        .expect("the parent is public");
    assert!(matches!(
        anon.list::<BoardNote>().await,
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        anon.fetch::<BoardNote>(note.id).await,
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        anon.query::<BoardNote>().map(|_| ()),
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        anon.destroy::<BoardNote>(note.id).await,
        Err(Error::Unauthorized(_))
    ));
    assert!(!anon.may_create::<BoardNote>());
    assert!(!anon.may(Action::Destroy, &note).await.unwrap());
    // A signed-in user reads it, trusted under the parent as before.
    let user = repo
        .as_actor(Actor::user(2_i64))
        .under::<Board>(board.id)
        .await
        .unwrap();
    assert_eq!(user.list::<BoardNote>().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_gated_parent_refuses_anonymous_before_its_children() {
    let repo = repo().await;
    let vault = repo
        .create_with::<Vault>(Changeset::new().put(Vault::NAME, "v"))
        .await
        .unwrap();
    assert!(matches!(
        repo.as_actor(Actor::Anonymous)
            .under::<Vault>(vault.id)
            .await
            .map(|_| ()),
        Err(Error::Unauthorized(_))
    ));
    let in_tx = repo
        .transaction(async |tx| {
            tx.as_actor(Actor::Anonymous)
                .under::<Vault>(vault.id)
                .await
                .map(|_| ())
        })
        .await;
    assert!(matches!(in_tx, Err(Error::Unauthorized(_))));
    assert!(
        repo.as_actor(Actor::user(3_i64))
            .under::<Vault>(vault.id)
            .await
            .is_ok()
    );
}
