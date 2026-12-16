//! R9-6: the admin banner and the actor picker print the label of a user (`#[rush(label)]` of the
//! model that the app names with `actor_model`), read as the signed-in operator. A user that the
//! operator may not read keeps the text of the picker (the app name and the id), never the label.
//! Without a named user model the banner keeps the id.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::{AdminActorChoices, AdminResources};
use onrush_core::Environment;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "aul_members"]
struct Member {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

#[onrush::actions]
impl Member {
    // A member reads only themselves.
    #[policy(read)]
    fn me(actor: &Actor) -> Filter<Member> {
        Filter::is_actor(actor)
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "aul_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[rush(actor)]
    cashier_id: Uuid,
}

async fn boot(name_users: bool) -> (TestClient, Member, Member) {
    boot_with(name_users, 0).await
}

/// `extra` adds picker choices for users that do not exist, with ids that sort before the real
/// users.
async fn boot_with(name_users: bool, extra: usize) -> (TestClient, Member, Member) {
    let mut builder = Repo::builder().register::<Member>().register::<Note>();
    if name_users {
        builder = builder.actor_model::<Member>();
    }
    // In-memory SQLite, or PostgreSQL when `TEST_DATABASE_URL` is set and the crate is built
    // with `--features onrush-orm/postgres` (run with `--test-threads=1`: the tests share tables).
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = builder.connect(&url).await.unwrap();
    if !url.starts_with("sqlite") {
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement("DROP TABLE IF EXISTS aul_notes".to_string())
            .exec(&mut conn)
            .await
            .unwrap();
        toasty::sql::statement("DROP TABLE IF EXISTS aul_members".to_string())
            .exec(&mut conn)
            .await
            .unwrap();
    }
    repo.sync_schema().await.unwrap();
    let alice = repo
        .create_with::<Member>(Changeset::new().put(Member::NAME, "Alice Adams"))
        .await
        .unwrap();
    let bob = repo
        .create_with::<Member>(Changeset::new().put(Member::NAME, "Bob Brown"))
        .await
        .unwrap();
    for (body, who) in [("by alice", alice.id), ("by bob", bob.id)] {
        repo.create_with::<Note>(
            Changeset::new()
                .put(Note::BODY, body)
                .put(Note::CASHIER_ID, who),
        )
        .await
        .unwrap();
    }
    let mut config = Config::for_test();
    config.secret_key_base = "test-secret-0123456789-abcdefghijklmnopqrstuvwxyz".to_string();
    config.environment = Environment::Development;
    let (a, b) = (alice.id, bob.id);
    let app = Onrush::new(config, repo.clone())
        .manage(AdminActorChoices::new(move |_state| async move {
            let mut list: Vec<(AnyId, String)> = (0..extra)
                .map(|i| {
                    let id = Uuid::parse_str(&format!("00000000-0000-4000-8000-{i:012}")).unwrap();
                    (AnyId::from(id), format!("ghost {i}"))
                })
                .collect();
            list.push((AnyId::from(a), "alice-choice".to_string()));
            list.push((AnyId::from(b), "bob-choice".to_string()));
            list
        }))
        .startup()
        .await
        .unwrap();
    let state: AppState = app.state().clone();
    let raw = Router::new().admin_resource::<Note>("/admin/notes");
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
    client.log_in(alice.id);
    (client, alice, bob)
}

#[tokio::test]
async fn the_banner_and_the_picker_print_the_user_label_and_hide_an_unreadable_user() {
    let (client, _alice, bob) = boot(true).await;
    let page = client.get("/admin/notes").await;
    page.assert_ok();
    let text = page.text();
    assert!(
        text.contains(
            "Acting as <strong>Alice Adams</strong> (you are <strong>Alice Adams</strong>)"
        ),
        "{text}"
    );
    // The admin index: Alice sees only her own notes (owner rule), with her label as the owner.
    let table = &text[text.find("<table").unwrap()..text.find("</table>").unwrap()];
    assert!(table.contains("Cashier"), "{table}");
    assert!(!table.contains("Cashier id"), "{table}");
    assert!(table.contains("Alice Adams"), "{table}");
    // The picker lists the label of a readable user, and the app name for any other.
    assert!(text.contains(">Alice Adams</option>"), "{text}");
    assert!(!text.contains("Bob Brown"), "{text}");
    assert!(
        text.contains(&format!("bob-choice (user {})", bob.id)),
        "{text}"
    );

    // Acting as Bob: Alice may not read him. His label does not show; the banner prints the
    // text of the picker, which the operator chose.
    client
        .post_form(
            "/admin/notes/_actor",
            &[
                ("mode", "user"),
                ("choice", &bob.id.to_string()),
                ("return", "/admin/notes"),
            ],
        )
        .await
        .assert_status(303);
    let page = client.get("/admin/notes").await;
    page.assert_ok();
    let text = page.text();
    assert!(
        text.contains(&format!(
            "Acting as <strong>bob-choice (user {})</strong> (you are <strong>Alice Adams</strong>)",
            bob.id
        )),
        "{text}"
    );
    let banner = &text[text.find("admin-actor-banner").unwrap()..text.find("<table").unwrap()];
    assert!(!banner.contains("Bob Brown"), "{banner}");
    // The data pages read as the acting actor, like every admin read: Bob reads his own note
    // and his own label.
    let table = &text[text.find("<table").unwrap()..text.find("</table>").unwrap()];
    assert!(table.contains("by bob"), "{table}");
    assert!(table.contains("Bob Brown"), "{table}");
    assert!(!table.contains("by alice"), "{table}");
}

#[tokio::test]
async fn a_long_picker_list_does_not_push_the_banner_user_out_of_the_label_read() {
    // 250 choices sort before Alice: the label read takes at most 200 keys.
    let (client, _alice, _bob) = boot_with(true, 250).await;
    let page = client.get("/admin/notes").await;
    page.assert_ok();
    let text = page.text();
    assert!(
        text.contains(
            "Acting as <strong>Alice Adams</strong> (you are <strong>Alice Adams</strong>)"
        ),
        "{text}"
    );
}

#[tokio::test]
async fn an_app_that_names_no_user_model_keeps_the_id_in_the_banner() {
    let (client, alice, _bob) = boot(false).await;
    let page = client.get("/admin/notes").await;
    page.assert_ok();
    let text = page.text();
    assert!(
        text.contains(&format!(
            "Acting as <strong>alice-choice (user {0})</strong> (you are <strong>alice-choice (user {0})</strong>)",
            alice.id
        )),
        "{text}"
    );
    assert!(!text.contains("Alice Adams"), "{text}");
}
