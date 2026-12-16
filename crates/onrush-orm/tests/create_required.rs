//! A create with an absent `required` column is a field error on every path (R4-8). Before the
//! fix, `create_with` stored the zero of the type (`""`) for a missing `required` text column,
//! which skipped the `required` rule and, on a `one_of` column, wrote a value the rule refuses.

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Error, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "cr_invites"]
pub struct CrInvite {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 60)]
    pub email: String,
    #[rush(required, one_of = ["cashier", "manager"])]
    pub role: String,
    #[rush(required, default = "open", one_of = ["open", "closed"])]
    pub status: String,
    pub note: Option<String>,
    #[rush(actor)]
    pub sender_id: i64,
}

/// A required column that the hook derives: the hook runs after the presence check, and its
/// `put` fills the column, so the create succeeds.
#[derive(Clone, toasty::Model, Resource)]
#[table = "cr_slugs"]
#[rush(validate = slug_from_title)]
pub struct CrSlug {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
    #[rush(required)]
    pub slug: String,
}

fn slug_from_title(cs: Changeset<CrSlug>) -> Changeset<CrSlug> {
    match cs.get(CrSlug::TITLE) {
        // A hook that blanks the column must not pass the presence rule.
        Some(title) if title == "blank" => cs.put(CrSlug::SLUG, ""),
        Some(title) if cs.get(CrSlug::SLUG).is_none() => {
            let slug = title.to_lowercase().replace(' ', "-");
            cs.put(CrSlug::SLUG, slug)
        }
        _ => cs,
    }
}

fn missing(err: Error) -> Vec<String> {
    let Error::Validation(errors) = err else {
        panic!("expected a validation error, got {err}");
    };
    let mut names: Vec<String> = ["email", "role", "status"]
        .into_iter()
        .filter(|f| errors.get(f).is_some())
        .map(String::from)
        .collect();
    names.sort();
    names
}

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<CrInvite>()
        .register::<CrSlug>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn an_absent_required_column_is_a_field_error_on_every_create_path() {
    let repo = repo().await;
    let only_email = || {
        Changeset::<CrInvite>::new()
            .put(CrInvite::EMAIL, "a@b.test")
            .put(CrInvite::SENDER_ID, 9)
    };

    // Trusted repo.
    let err = repo.create_with(only_email()).await.unwrap_err();
    assert_eq!(err.status_code(), 422, "{err}");
    assert_eq!(missing(err), ["role"]);

    // Transaction.
    let err = repo
        .transaction(async |tx| tx.create_with(only_email()).await)
        .await
        .unwrap_err();
    assert_eq!(missing(err), ["role"]);

    // Scoped to an actor.
    let err = repo
        .as_actor(Actor::user(1))
        .create_with(only_email())
        .await
        .unwrap_err();
    assert_eq!(missing(err), ["role"]);

    // Trusted as an actor.
    let err = repo
        .trusted_as(Actor::user(1))
        .create_with(only_email())
        .await
        .unwrap_err();
    assert_eq!(missing(err), ["role"]);

    // Nothing was written.
    assert_eq!(repo.count::<CrInvite>().await.unwrap(), 0);
}

#[tokio::test]
async fn a_blank_put_and_an_empty_changeset_are_field_errors_too() {
    let repo = repo().await;
    let err = repo
        .create_with(
            Changeset::<CrInvite>::new()
                .put(CrInvite::EMAIL, "a@b.test")
                .put(CrInvite::SENDER_ID, 9)
                .put(CrInvite::ROLE, "  "),
        )
        .await
        .unwrap_err();
    assert_eq!(missing(err), ["role"]);
    let err = repo
        .create_with(
            Changeset::<CrInvite>::new()
                .put(CrInvite::NOTE, "n")
                .put(CrInvite::SENDER_ID, 9),
        )
        .await
        .unwrap_err();
    // `status` has a default, so it is never missing.
    assert_eq!(missing(err), ["email", "role"]);
}

#[tokio::test]
async fn a_column_with_a_default_and_a_complete_changeset_still_create() {
    let repo = repo().await;
    let row = repo
        .create_with(
            Changeset::<CrInvite>::new()
                .put(CrInvite::EMAIL, "a@b.test")
                .put(CrInvite::ROLE, "cashier")
                .put(CrInvite::SENDER_ID, 9),
        )
        .await
        .unwrap();
    assert_eq!(row.status, "open");
    assert_eq!(row.note, None);
    let row = repo
        .as_actor(Actor::user(3))
        .create_with(
            Changeset::<CrInvite>::new()
                .put(CrInvite::EMAIL, "c@d.test")
                .put(CrInvite::ROLE, "manager"),
        )
        .await
        .unwrap();
    assert_eq!(row.sender_id, 3);
}

#[tokio::test]
async fn a_hook_may_fill_a_required_column() {
    let repo = repo().await;
    let row = repo
        .create_with(Changeset::<CrSlug>::new().put(CrSlug::TITLE, "Hello World"))
        .await
        .unwrap();
    assert_eq!(row.slug, "hello-world");
    // The derived changeset path too: the client sends no slug.
    let params = [("title".to_string(), "Two Words".to_string())].into();
    let row = repo.create::<CrSlug>(&params).await.unwrap();
    assert_eq!(row.slug, "two-words");
    // A blank `put` of the hook clears the error of its field, but the check runs again.
    let err = repo
        .create_with(Changeset::<CrSlug>::new().put(CrSlug::TITLE, "blank"))
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected a validation error");
    };
    assert!(errors.get("slug").is_some(), "{errors:?}");
    // With no title the hook fills nothing: both columns are missing.
    let err = repo
        .create_with(Changeset::<CrSlug>::new())
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected a validation error");
    };
    assert!(errors.get("title").is_some() && errors.get("slug").is_some());
}
