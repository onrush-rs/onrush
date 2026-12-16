//! `ActorRepo::fetch_updatable` answers what `ActorRepo::update` would, without writing: for
//! every actor kind (owner, another user, anonymous, a user id of the wrong kind, System) and
//! every row (own, foreign, readable-but-refused, missing), the outcome's status is the
//! update's. Hidden and missing rows are the same `404`, message included.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Filter, Repo, Resource, actions, toasty};

/// Owner-only: no `#[policy]`, the derived owner rule (an `i64` owner).
#[derive(Clone, toasty::Model, Resource)]
#[table = "fu_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    #[rush(actor)]
    author_id: i64,
}

/// Declared policies: the owner's rows and every published one are readable; the update rule
/// is an `Access` fn (owner, and only while the title is not "locked").
#[derive(Clone, toasty::Model, Resource)]
#[table = "fu_docs"]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Doc {
    #[policy(read)]
    fn readable(actor: &Actor) -> Filter<Doc> {
        Filter::owned_by(actor).or(Doc::PUBLISHED.eq(true))
    }

    #[policy(update)]
    fn editable(actor: &Actor, doc: &Doc) -> Access {
        if actor.user_id_as::<i64>() == Some(doc.author_id) && doc.title != "locked" {
            Access::allow()
        } else {
            Access::deny()
        }
    }
}

fn status<T>(r: &onrush_orm::Result<T>) -> u16 {
    match r {
        Ok(_) => 200,
        Err(e) => e.status_code(),
    }
}

/// The status `fetch_updatable` gives, then the one `update` gives (which writes when allowed).
async fn both<R: Resource<Id = Uuid>>(repo: &Repo, actor: Actor, id: Uuid) -> (u16, u16, String) {
    let pre = repo.as_actor(actor).fetch_updatable::<R>(id).await;
    let msg = pre
        .as_ref()
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    let params: BTreeMap<String, String> =
        [("title".into(), format!("t{}", Uuid::new_v4()))].into();
    let post = repo.as_actor(actor).update::<R>(id, &params).await;
    (status(&pre), status(&post), msg)
}

#[tokio::test]
async fn fetch_updatable_answers_what_update_would() {
    let repo = Repo::builder()
        .register::<Note>()
        .register::<Doc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    let note = repo
        .create_with::<Note>(
            Changeset::new()
                .put(Note::TITLE, "n".to_string())
                .put(Note::AUTHOR_ID, 1_i64),
        )
        .await
        .unwrap();
    let doc = |title: &str, published: bool| {
        Changeset::new()
            .put(Doc::TITLE, title.to_string())
            .put(Doc::PUBLISHED, published)
            .put(Doc::AUTHOR_ID, 1_i64)
    };
    let draft = repo.create_with::<Doc>(doc("d", false)).await.unwrap();
    let public = repo.create_with::<Doc>(doc("p", true)).await.unwrap();
    let locked = repo.create_with::<Doc>(doc("locked", false)).await.unwrap();
    let missing = Uuid::new_v4();

    let owner = Actor::user(1_i64);
    let other = Actor::user(2_i64);
    let wrong_kind = Actor::user(Uuid::new_v4());

    // Owner-only resource: a refusal is concealed as a 404 (like `update`).
    let cases: Vec<(&str, (u16, u16, String), u16)> = vec![
        ("note own", both::<Note>(&repo, owner, note.id).await, 200),
        (
            "note foreign",
            both::<Note>(&repo, other, note.id).await,
            404,
        ),
        (
            "note anonymous",
            both::<Note>(&repo, Actor::Anonymous, note.id).await,
            404,
        ),
        (
            "note wrong kind",
            both::<Note>(&repo, wrong_kind, note.id).await,
            404,
        ),
        (
            "note missing",
            both::<Note>(&repo, owner, missing).await,
            404,
        ),
        (
            "note system",
            both::<Note>(&repo, Actor::System, note.id).await,
            200,
        ),
        // Policies: hidden is 404, readable-but-refused is 403.
        ("doc own", both::<Doc>(&repo, owner, draft.id).await, 200),
        (
            "doc hidden draft",
            both::<Doc>(&repo, other, draft.id).await,
            404,
        ),
        (
            "doc readable, refused",
            both::<Doc>(&repo, other, public.id).await,
            403,
        ),
        (
            "doc own, rule refuses",
            both::<Doc>(&repo, owner, locked.id).await,
            403,
        ),
        (
            "doc anonymous draft",
            both::<Doc>(&repo, Actor::Anonymous, draft.id).await,
            404,
        ),
        (
            "doc anonymous public",
            both::<Doc>(&repo, Actor::Anonymous, public.id).await,
            403,
        ),
        (
            "doc wrong kind draft",
            both::<Doc>(&repo, wrong_kind, draft.id).await,
            404,
        ),
        ("doc missing", both::<Doc>(&repo, owner, missing).await, 404),
        (
            "doc system",
            both::<Doc>(&repo, Actor::System, locked.id).await,
            200,
        ),
    ];
    for (name, (pre, post, _), want) in &cases {
        assert_eq!(
            (*pre, *post),
            (*want, *want),
            "{name}: fetch_updatable {pre}, update {post}, want {want}"
        );
    }
    // A hidden row and a missing one are indistinguishable, message included.
    let msg = |name: &str| cases.iter().find(|c| c.0 == name).unwrap().1.2.clone();
    assert_eq!(msg("note foreign"), msg("note missing"));
    assert_eq!(msg("doc hidden draft"), msg("doc missing"));
}
