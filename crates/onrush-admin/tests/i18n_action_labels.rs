//! The form of a typed action names a column argument like every other page does: by the
//! catalogue of the request locale. With no catalogue, it keeps the English name.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_core::Environment;
use onrush_i18n::{I18n, error_pages_locale, langid};
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// A memo.
#[derive(Clone, toasty::Model, Resource)]
#[table = "i18n_memos"]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, title = "Subject line")]
    subject: String,
}

#[onrush::actions]
impl Memo {
    /// Rename the memo.
    #[action(args(Memo::SUBJECT))]
    async fn rename(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::SUBJECT, ctx.arg(Memo::SUBJECT)?.unwrap_or_default()))
    }

    /// Draft a memo.
    #[action(args(Memo::SUBJECT))]
    async fn draft(ctx: &ActionContext) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::SUBJECT, ctx.arg(Memo::SUBJECT)?.unwrap_or_default()))
    }

    // A policy makes the resource actor-aware: the admin then shows its action forms.
    #[policy(read)]
    fn visible(_actor: &Actor) -> Filter<Self> {
        Filter::always()
    }

    #[policy(create)]
    fn may_create(actor: &Actor, _row: &Self) -> Access {
        Access::from(actor.is_authenticated())
    }

    #[policy(update)]
    fn may_update(actor: &Actor, _row: &Self) -> Access {
        Access::from(actor.is_authenticated())
    }
}

/// A folder of cards.
#[derive(Clone, toasty::Model, Resource)]
#[table = "i18n_folders"]
struct Folder {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[has_many]
    cards: HasMany<Card>,
}

/// A shelf.
#[derive(Clone, toasty::Model, Resource)]
#[table = "i18n_shelves"]
struct Shelf {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

/// A card in a folder.
#[derive(Clone, toasty::Model, Resource)]
#[table = "i18n_cards"]
struct Card {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    note: String,
    #[index]
    folder_id: Option<Uuid>,
    #[belongs_to(key = folder_id, references = id)]
    folder: BelongsTo<Option<Folder>>,
}

/// Put a card away for some days.
#[derive(ActionInput)]
struct Shelve {
    #[rush(references = Shelf)]
    to: Uuid,
    days: i64,
}

#[onrush::actions]
impl Card {
    /// File the card: a foreign key argument, named by its relation.
    #[action(args(Card::FOLDER_ID))]
    async fn file(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Card::FOLDER_ID, ctx.arg(Card::FOLDER_ID)?))
    }

    /// Shelve the card: an input struct with a reference and a plain field.
    #[action]
    fn shelve(&self, _input: &Shelve) -> Result<Changeset<Self>> {
        Ok(Changeset::unchanged())
    }

    // A policy makes the resource actor-aware: the admin then shows its action forms.
    #[policy(read)]
    fn visible(_actor: &Actor) -> Filter<Self> {
        Filter::always()
    }

    #[policy(create)]
    fn may_create(actor: &Actor, _row: &Self) -> Access {
        Access::from(actor.is_authenticated())
    }

    #[policy(update)]
    fn may_update(actor: &Actor, _row: &Self) -> Access {
        Access::from(actor.is_authenticated())
    }
}

onrush::routes! {
    resources "/memos" => derived Memo { actions rename, collection draft; };
    resources "/cards" => derived Card { actions file, shelve; };
}

async fn client(i18n: bool) -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Memo>()
        .register::<Folder>()
        .register::<Shelf>()
        .register::<Card>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let mut app = Onrush::new(config, repo.clone());
    if i18n {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/locales_actions");
        let catalogue = I18n::builder(dir, langid!("en-US"))
            .build()
            .unwrap()
            .shared();
        app = app.error_pages(
            onrush::web::error_pages::from_fn(|_, _| None).locale(error_pages_locale(catalogue)),
        );
    }
    let app = app.startup().await.unwrap();
    let state = app.state().clone();
    let raw = routes().merge(
        Router::new()
            .admin_resource::<Memo>("/admin/memos")
            .admin_resource::<Card>("/admin/cards"),
    );
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    let router = router.layer(axum::middleware::from_fn(
        |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.headers_mut()
                .entry(axum::http::header::HOST)
                .or_insert(axum::http::HeaderValue::from_static("localhost"));
            next.run(req).await
        },
    ));
    (TestClient::from_final(router, state), repo)
}

async fn get_in(client: &TestClient, path: &str, language: &str) -> onrush_test::TestResponse {
    client
        .request("GET", path, &[("accept-language", language)], "")
        .await
}

#[tokio::test]
async fn action_forms_follow_the_catalogue() {
    let (client, repo) = client(true).await;
    let row = repo
        .create_with::<Memo>(Changeset::new().put(Memo::SUBJECT, "A"))
        .await
        .unwrap();
    client.log_in(1);
    for path in [
        "/memos".to_string(),
        format!("/memos/{}", row.id),
        "/admin/memos".to_string(),
        format!("/admin/memos/{}", row.id),
    ] {
        let pl = get_in(&client, &path, "pl").await;
        pl.assert_ok();
        let text = pl.text();
        assert!(text.contains("Temat"), "{path}: {text}");
        assert!(!text.contains("Subject line"), "{path}: {text}");
        let en = get_in(&client, &path, "en").await.text();
        assert!(en.contains("Subject line"), "{path}: {en}");
    }
}

#[tokio::test]
async fn action_forms_keep_english_without_a_catalogue() {
    let (client, repo) = client(false).await;
    let row = repo
        .create_with::<Memo>(Changeset::new().put(Memo::SUBJECT, "A"))
        .await
        .unwrap();
    client.log_in(1);
    for path in ["/memos".to_string(), format!("/memos/{}", row.id)] {
        let text = get_in(&client, &path, "pl").await.text();
        assert!(text.contains("Subject line"), "{path}: {text}");
    }
}

/// A foreign key argument is named by its relation key, an input with `references = Target` by
/// the title key of the target, and a field of an input struct keeps its own name.
#[tokio::test]
async fn action_forms_name_relations_references_and_inputs() {
    let (client, repo) = client(true).await;
    let card = repo
        .create_with::<Card>(Changeset::new().put(Card::NOTE, "n"))
        .await
        .unwrap();
    client.log_in(1);
    for path in [
        format!("/cards/{}", card.id),
        format!("/admin/cards/{}", card.id),
    ] {
        let pl = get_in(&client, &path, "pl").await;
        pl.assert_ok();
        let text = pl.visible_text();
        assert!(text.contains("Teczka"), "{path}: {text}");
        assert!(!text.contains("Folder"), "{path}: {text}");
        assert!(text.contains("Półka"), "{path}: {text}");
        assert!(!text.contains("Shelf"), "{path}: {text}");
        assert!(text.contains("Days"), "{path}: {text}");
        assert!(!text.contains("Dni"), "{path}: {text}");
        let en = get_in(&client, &path, "en").await.visible_text();
        assert!(en.contains("Folder"), "{path}: {en}");
        assert!(en.contains("Shelf"), "{path}: {en}");
    }
}
