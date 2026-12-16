//! Run with `cargo run -p blog --example editor_review`. Everything stays in memory.
use onrush::{orm::audit::document_diff, prelude::*};
use serde::{Deserialize, Serialize};

// The HTML select submits "in_review" or "approved".
#[derive(FormValue, Default, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    #[default]
    InReview,
    Approved,
}

#[derive(FromParams, Clone, Debug, Serialize, Deserialize)]
#[form(locale = "pl-PL")]
struct ReviewForm {
    #[form(required, trim)]
    headline: String,
    due: BusinessDate,
    issue: BusinessMonth,
    #[form(default)]
    stage: Stage,
    #[form(validate = check_fee)]
    fee: Decimal,
}

fn check_fee(fee: &Decimal) -> Result<()> {
    if *fee < Decimal::ZERO {
        return Err(Error::invalid("Enter a nonnegative fee."));
    }
    Ok(())
}

#[onrush::resource(id = i64)]
#[rush(workspace)]
struct Publication {
    #[rush(actor)]
    editor_id: i64,
    #[rush(required)]
    name: String,
    #[has_many]
    reviews: HasMany<Review>,
}

#[onrush::resource(id = i64)]
#[rush(history = draft)]
struct Review {
    #[rush(parent)]
    #[index]
    publication_id: i64,
    #[belongs_to(key = publication_id, references = id)]
    publication: BelongsTo<Publication>,
    #[rush(private)]
    draft: JsonDoc<ReviewForm>,
    #[rush(lock_version)]
    version: i64,
}

// A controller takes these controls from conn.input().
fn form(fee: &str) -> Result<ReviewForm> {
    let params = Params::from_pairs([
        ("headline", "  City guide  "),
        ("due", "29.02.2028"),
        ("issue", "2028-03"),
        ("fee", fee),
        ("stage", "in_review"),
    ]);
    params.parse_form()
}

#[tokio::main]
async fn main() -> Result<()> {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;

    // Use the signed-in editor's id in an app. Both ids here are synthetic.
    let editor = 7_i64;
    let publications = repo.as_actor(Actor::user(editor));
    let paper = publications
        .create_with(Changeset::new().put(Publication::NAME, "Weekly"))
        .await?;
    let desk = repo.workspace_for::<Publication>(editor, paper.id).await?;
    assert!(
        repo.workspace_for::<Publication>(8_i64, paper.id)
            .await
            .is_err()
    );

    let Err(Error::Validation(errors)) = form("-1,00") else {
        panic!("expected a fee error")
    };
    assert!(errors.get("fee").is_some());
    let first = desk
        .create_with(Changeset::new().put_json(Review::DRAFT, &form("120,00")?)?)
        .await?;
    let correction = Changeset::new().put_json(Review::DRAFT, &form("135,00")?)?;
    let saved = desk
        .update_with_version(first.id, first.version, correction)
        .await?;
    assert_eq!(saved.draft.headline, "City guide");

    let count = publications
        .transaction(async |tx| tx.across::<Publication, Review>().await?.count().await)
        .await?;
    assert_eq!(count, 1);

    // Check access to this editor's workspace and row before reading private history.
    desk.fetch_or_404::<Review>(saved.id).await?;
    let history = repo
        .audit_entries()
        .workspace::<Publication>(paper.id)
        .for_row::<Review>(saved.id)
        .trusted_history(desk.actor(), None, 10)
        .await?;
    let entry = &history.entries[0];
    assert_eq!(entry.event.operation, "update");
    assert!(entry.event.change("draft").unwrap().redacted);
    let latest = entry
        .revision
        .as_ref()
        .expect("the update saved a revision");
    let earlier = latest
        .before
        .as_ref()
        .expect("the update has a previous version");
    let changes = document_diff(&earlier.document, &latest.after.document);
    assert_eq!(changes.len(), 1);
    println!(
        "{} due {}. Version {} changed one field.",
        saved.draft.headline, saved.draft.due, saved.version
    );
    Ok(())
}
