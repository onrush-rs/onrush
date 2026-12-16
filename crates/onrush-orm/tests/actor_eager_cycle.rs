//! The eager-exposure walk is bounded. toasty rejects an eager relation cycle when the repo
//! connects, but `eager_actor_exposure` can run before that (or for a model that was never
//! registered), so a cycle must come back as a refusal, never a stack overflow.

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Repo, Resource, toasty};

// An actor-aware holder that eagerly loads a plain model, which eagerly loads itself.
#[derive(Clone, toasty::Model, Resource)]
struct Holder {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    nodes: Vec<Node>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Node {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    holder_id: Uuid,
    #[belongs_to(key = holder_id, references = id)]
    holder: toasty::Deferred<Holder>,
    #[index]
    up_id: Option<Uuid>,
    #[belongs_to(key = up_id, references = id)]
    up: toasty::Deferred<Option<Node>>,
    #[has_many(pair = up)]
    children: Vec<Node>,
}

// A plain model with no eager relations, so the repo has something to connect with.
#[derive(Clone, toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(actor)]
    owner_id: i64,
    body: String,
}

#[test]
fn a_cycle_is_reported_as_an_exposure_not_a_stack_overflow() {
    let path = Holder::eager_actor_exposure().expect("the cycle counts as an exposure");
    assert!(path.starts_with("nodes.children"), "{path}");
    assert!(path.ends_with(onrush_orm::rel_probe::CYCLE_MARK), "{path}");
    let path = Node::eager_actor_exposure().expect("the cycle counts as an exposure");
    assert!(path.ends_with(onrush_orm::rel_probe::CYCLE_MARK), "{path}");
}

#[tokio::test]
async fn actor_reads_of_a_cyclic_model_are_refused_with_the_cycle_named() {
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let err = match repo.as_actor(Actor::user(1)).query::<Holder>() {
        Ok(_) => panic!("a cyclic eager model must be refused"),
        Err(e) => e,
    };
    let msg = format!("{err:?}");
    assert!(
        msg.contains("eager relation cycle") && msg.contains("Holder.nodes"),
        "{msg}"
    );
}
