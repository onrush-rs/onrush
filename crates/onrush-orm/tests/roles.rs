//! Role rules in `#[policy]` (ADR 0009), on SQLite. The cases live in `common/role_cases.rs`;
//! the PostgreSQL lane (`postgres.rs`) runs the same ones.

#[path = "common/role_cases.rs"]
mod cases;

use onrush_orm::Repo;

async fn repo() -> Repo {
    let repo = cases::builder().connect("sqlite::memory:").await.unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

macro_rules! sqlite_case {
    ($($name:ident),* $(,)?) => {$(
        #[tokio::test]
        async fn $name() {
            cases::$name(&repo().await).await;
        }
    )*};
}

sqlite_case!(
    case_resolve_reads_the_roles,
    case_role_gates_every_verb,
    case_role_scopes_reads,
    case_many_and_collection,
    case_a_role_change_applies_at_the_next_resolve,
    case_unresolved_actor_fails_loud,
);

#[tokio::test]
async fn case_claims_with() {
    cases::case_claims_with("sqlite::memory:").await;
}

#[tokio::test]
async fn case_without_a_source() {
    cases::case_without_a_source("sqlite::memory:").await;
}

/// A note: the owner default reads it, and only the update rule asks for a role.
#[derive(Clone, onrush_orm::toasty::Model, onrush_orm::Resource)]
#[table = "rl_notes"]
struct RlNote {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(actor)]
    owner_id: onrush_orm::uuid::Uuid,
    note: String,
}

#[onrush_orm::actions]
impl RlNote {
    #[policy(update)]
    fn may_update(actor: &onrush_orm::Actor) -> onrush_orm::Filter<RlNote> {
        if actor.has_role("manager") {
            onrush_orm::Filter::always()
        } else {
            onrush_orm::Filter::owned_by(actor)
        }
    }
}

/// A bulk write whose filter rule reads a role of an unresolved actor is the loud `500` of
/// every other path, not a `403` that reads as "no role".
#[tokio::test]
async fn a_bulk_write_with_an_unresolved_actor_fails_loud() {
    use onrush_orm::{Actor, Changeset, Claims};
    let repo = cases::builder()
        .register::<RlNote>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let me = onrush_orm::uuid::Uuid::new_v4();
    let bare = Actor::user(me);
    let err = repo
        .as_actor(bare)
        .query::<RlNote>()
        .unwrap()
        .update_all(Changeset::new().put(RlNote::NOTE, "x"))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500, "{err}");
    assert!(err.to_string().contains("resolve_actor"), "{err}");
    // Resolved claims decide: no role, so the owner scope applies and nothing matches.
    let resolved = bare.with_claims(Claims::none());
    let n = repo
        .as_actor(resolved)
        .query::<RlNote>()
        .unwrap()
        .update_all(Changeset::new().put(RlNote::NOTE, "x"))
        .await
        .unwrap();
    assert_eq!(n, 0);
}
