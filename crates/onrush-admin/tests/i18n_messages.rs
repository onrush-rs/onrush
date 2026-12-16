//! ADR 0041: validation messages, refusal reasons and message keys follow the locale of the
//! request on the derived pages and in the admin. JSON and MCP stay English (see the tests in
//! `onrush-json` and `onrush-mcp`).
//!
//! The Polish catalogue is `tests/locales_msgs/pl/main.ftl`.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_core::Environment;
use onrush_core::error::MessageKey;
use onrush_i18n::{I18n, error_pages_locale, langid};
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// The target of the foreign key.
#[derive(Clone, toasty::Model, Resource)]
#[table = "msg_categories"]
struct Category {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

/// A support ticket.
#[derive(Clone, toasty::Model, Resource)]
#[table = "msg_tickets"]
#[rush(sign_in_required, validate = check_ticket)]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 8)]
    title: String,
    #[rush(readonly)]
    closed: bool,
    #[rush(required)]
    #[index]
    category_id: Uuid,
    #[belongs_to(key = category_id, references = id)]
    category: BelongsTo<Category>,
    // A second foreign key: only the column key names it in the catalogue.
    #[index]
    region_id: Option<Uuid>,
    #[belongs_to(key = region_id, references = id)]
    region: BelongsTo<Option<Category>>,
    #[rush(created_at)]
    created_at: i64,
    #[rush(actor)]
    owner_id: i64,
}

fn check_ticket(cs: Changeset<Ticket>) -> Changeset<Ticket> {
    if cs.get(Ticket::TITLE).as_deref() == Some("reserved") {
        return cs.add_error_key(
            Ticket::TITLE,
            MessageKey::new("tickets-title-bad", "That title is reserved."),
        );
    }
    cs
}

#[onrush::actions]
impl Ticket {
    #[policy(read)]
    fn everyone_reads(_actor: &Actor) -> Filter<Ticket> {
        Filter::always()
    }

    #[policy(update)]
    fn open_only(_actor: &Actor, ticket: &Ticket) -> Access {
        Access::require_key(
            !ticket.closed,
            MessageKey::new("tickets-closed", "A closed ticket cannot change."),
        )
    }

    #[policy(destroy)]
    fn never_destroyed(_actor: &Actor, _ticket: &Ticket) -> Access {
        // A key that no catalogue has: the English default shows.
        Access::deny_with_key(MessageKey::new("tickets-unknown", "Tickets are kept."))
    }

    /// Always refused, with a translatable base error.
    #[action]
    fn nag(&self) -> Result<Changeset<Self>> {
        Err(Error::invalid_key(
            MessageKey::new("tickets-too-many-nags", "Too many nags (max { $max }).").arg("max", 3),
        ))
    }

    /// Close the ticket. It takes the update policy: a closed ticket refuses it with a key.
    #[action(many)]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::CLOSED, true))
    }

    /// Draft a ticket. Its policy always refuses, with a key.
    #[action]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::TITLE, "draft"))
    }

    #[policy(action = draft)]
    fn no_drafts(_actor: &Actor) -> Access {
        Access::deny_with_key(MessageKey::new("tickets-no-drafts", "No drafts."))
    }
}

onrush::routes! {
    resources "/tickets" => derived Ticket { actions nag, many close, collection draft; };
}

async fn client() -> (TestClient, Repo, Uuid) {
    let repo = Repo::builder()
        .register::<Category>()
        .register::<Ticket>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let category = repo
        .create_with::<Category>(Changeset::new().put(Category::NAME, "Billing"))
        .await
        .unwrap();
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/locales_msgs");
    let catalogue = I18n::builder(dir, langid!("en-US"))
        .build()
        .unwrap()
        .shared();
    let app = Onrush::new(config, repo.clone()).error_pages(
        onrush::web::error_pages::from_fn(|_, _| None).locale(error_pages_locale(catalogue)),
    );
    let app = app.startup().await.unwrap();
    let state = app.state().clone();
    let raw = routes().merge(Router::new().admin_resource::<Ticket>("/admin/tickets"));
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
    let client = TestClient::from_final(router, state);
    client.log_in(1_i64);
    (client, repo, category.id)
}

async fn ticket(repo: &Repo, category: Uuid, closed: bool) -> Ticket {
    repo.create_with::<Ticket>(
        Changeset::new()
            .put(Ticket::TITLE, "t")
            .put(Ticket::CLOSED, closed)
            .put(Ticket::CATEGORY_ID, category)
            .put(Ticket::OWNER_ID, 1_i64),
    )
    .await
    .unwrap()
}

/// R5-B1: the field errors of a derived form follow the locale, as the chrome does.
#[tokio::test]
async fn derived_field_errors_follow_the_locale() {
    let (client, _, category) = client().await;
    let category = category.to_string();
    let resp = client
        .post_form(
            "/tickets?locale=pl",
            &[("title", ""), ("category_id", &category)],
        )
        .await;
    resp.assert_status(422);
    resp.assert_text_contains("nie może być puste");
    assert!(!resp.text().contains("can't be blank"), "{}", resp.text());
    // An argument of the message is filled in.
    let long = client
        .post_form(
            "/tickets?locale=pl",
            &[("title", "far too long"), ("category_id", &category)],
        )
        .await;
    long.assert_status(422);
    long.assert_text_contains("jest za długie (maksimum 8)");
    // The same request in English keeps the English text.
    let english = client
        .post_form("/tickets", &[("title", ""), ("category_id", &category)])
        .await;
    english.assert_status(422);
    english.assert_text_contains("be blank");
    assert!(!english.text().contains("nie może"), "{}", english.text());
}

/// A message that the app added with a key follows the locale, and the English default shows
/// where the catalogue has no message.
#[tokio::test]
async fn an_app_validation_message_follows_the_locale() {
    let (client, _, category) = client().await;
    let category = category.to_string();
    let form = [("title", "reserved"), ("category_id", category.as_str())];
    let pl = client.post_form("/tickets?locale=pl", &form).await;
    pl.assert_status(422);
    pl.assert_text_contains("Ten tytuł jest zarezerwowany.");
    let en = client.post_form("/tickets", &form).await;
    en.assert_status(422);
    en.assert_text_contains("That title is reserved.");
}

/// The admin form too.
#[tokio::test]
async fn admin_field_errors_follow_the_locale() {
    let (client, _, category) = client().await;
    let category = category.to_string();
    let resp = client
        .post_form(
            "/admin/tickets?locale=pl",
            &[("title", ""), ("category_id", &category)],
        )
        .await;
    resp.assert_status(422);
    resp.assert_text_contains("nie może być puste");
    let reserved = client
        .post_form(
            "/admin/tickets?locale=pl",
            &[("title", "reserved"), ("category_id", &category)],
        )
        .await;
    reserved.assert_text_contains("Ten tytuł jest zarezerwowany.");
}

/// A keyed `_base` error of an action: translated on the re-rendered page, with its argument.
#[tokio::test]
async fn a_keyed_base_error_follows_the_locale() {
    let (client, repo, category) = client().await;
    let row = ticket(&repo, category, false).await;
    client
        .get(&format!("/tickets/{}", row.id))
        .await
        .assert_ok();
    let pl = client
        .post_form(&format!("/tickets/{}/nag?locale=pl", row.id), &[])
        .await;
    pl.assert_status(422);
    pl.assert_text_contains("Za dużo ponagleń (maksimum 3).");
    let en = client
        .post_form(&format!("/tickets/{}/nag", row.id), &[])
        .await;
    en.assert_status(422);
    en.assert_text_contains("Too many nags (max 3).");
}

/// A refusal with a message key is a flash in the locale of the request; a key that the
/// catalogue lacks flashes the English default.
#[tokio::test]
async fn a_keyed_refusal_flashes_in_the_locale() {
    let (client, repo, category) = client().await;
    let closed = ticket(&repo, category, true).await;
    let path = format!("/tickets/{}", closed.id);
    let resp = client
        .post_form(
            &format!("{path}?locale=pl"),
            &[("_method", "PATCH"), ("title", "new")],
        )
        .await;
    resp.assert_status(303);
    let shown = client.follow_redirect(&resp).await;
    shown.assert_text_contains("Zamknięte zgłoszenie nie może się zmienić.");

    let english = client
        .post_form(&path, &[("_method", "PATCH"), ("title", "new")])
        .await;
    english.assert_status(303);
    client
        .follow_redirect(&english)
        .await
        .assert_text_contains("A closed ticket cannot change.");

    let open = ticket(&repo, category, false).await;
    let gone = client
        .post_form(
            &format!("/tickets/{}?locale=pl", open.id),
            &[("_method", "DELETE")],
        )
        .await;
    gone.assert_status(303);
    client
        .follow_redirect(&gone)
        .await
        .assert_text_contains("Tickets are kept.");
}

/// The admin shows a keyed refusal in the locale too.
#[tokio::test]
async fn the_admin_flashes_a_keyed_refusal_in_the_locale() {
    let (client, repo, category) = client().await;
    let closed = ticket(&repo, category, true).await;
    let resp = client
        .post_form(
            &format!("/admin/tickets/{}?locale=pl", closed.id),
            &[("_method", "PATCH"), ("title", "new")],
        )
        .await;
    let page = if resp.status() == 303 {
        client.follow_redirect(&resp).await
    } else {
        resp
    };
    page.assert_text_contains("Zamknięte zgłoszenie nie może się zmienić.");
}

/// R5-9: the page prints the relation name of a foreign key, so the key follows it. A lifecycle
/// column has one shared key.
#[tokio::test]
async fn column_names_follow_the_printed_name_and_the_shared_key() {
    let (client, repo, category) = client().await;
    ticket(&repo, category, false).await;
    let index = client
        .request("GET", "/tickets", &[("accept-language", "pl")], "")
        .await;
    index.assert_ok();
    // The relation key (`field-category`) wins over the column key (`field-category-id`).
    index.assert_text_contains("Kategoria");
    assert!(
        !index.text().contains("Kolumna kategorii"),
        "{}",
        index.text()
    );
    // The column key (`field-region-id`) still names a key whose relation has no key.
    index.assert_text_contains("Obszar");
    // The shared key names `created_at` for every resource.
    index.assert_text_contains("Utworzono");
}

/// A bulk action and a collection action show a keyed refusal in the locale too.
#[tokio::test]
async fn bulk_and_collection_refusals_with_a_key_follow_the_locale() {
    let (client, repo, category) = client().await;
    let closed = ticket(&repo, category, true).await;
    let id = closed.id.to_string();
    // The index page gives the CSRF token for the posts below.
    client.get("/tickets").await.assert_ok();
    let bulk = client
        .post_form("/tickets/close?locale=pl", &[("ids[]", &id)])
        .await;
    bulk.assert_status(403);
    bulk.assert_text_contains("Zamknięte zgłoszenie nie może się zmienić.");
    assert!(!bulk.text().contains("A closed ticket"), "{}", bulk.text());

    let draft = client.post_form("/tickets/draft?locale=pl", &[]).await;
    draft.assert_status(303);
    client
        .follow_redirect(&draft)
        .await
        .assert_text_contains("Bez szkiców.");
    let english = client.post_form("/tickets/draft", &[]).await;
    english.assert_status(303);
    client
        .follow_redirect(&english)
        .await
        .assert_text_contains("No drafts.");
}
