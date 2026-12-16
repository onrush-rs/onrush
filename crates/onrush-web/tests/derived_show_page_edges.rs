//! The show page of a derived resource, at its edges: a child that the viewer may not list, and a
//! History that names a row the viewer may not read. Own binary: the template engine is
//! process-global.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// Trusted: every viewer reads it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dse_boards"]
struct Board {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    pins: HasMany<Pin>,
}

/// Owned, with no read policy: an anonymous viewer may not list it (`401`).
#[derive(Clone, toasty::Model, Resource)]
#[table = "dse_pins"]
struct Pin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    text: String,
    #[rush(actor)]
    author_id: Uuid,
    #[rush(parent)]
    #[index]
    board_id: Uuid,
    #[belongs_to(key = board_id, references = id)]
    board: BelongsTo<Board>,
}

/// Owned and labelled: only its owner reads it, so only its owner reads its key or its label.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dse_vaults"]
struct Vault {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[rush(actor)]
    owner_id: Uuid,
}

/// Audited and trusted, with a key to a vault.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dse_ledgers"]
#[rush(audited)]
struct Ledger {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[index]
    vault_id: Option<Uuid>,
    #[belongs_to(key = vault_id, references = id)]
    vault: BelongsTo<Option<Vault>>,
}

/// The users: each reads only its own row, so a viewer reads the name of no other user.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dse_members"]
struct Member {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

#[onrush::actions]
impl Member {
    #[policy(read)]
    fn only_self(actor: &Actor) -> Filter<Member> {
        Filter::is_actor(actor)
    }
}

/// A parent whose show page is the app's own template: it prints the raw `records` of its
/// children.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dse_shelves"]
struct Shelf {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    items: HasMany<Item>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dse_items"]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    // Nobody reads it through a page.
    #[rush(read_if = nobody)]
    secret: String,
    #[rush(parent)]
    #[index]
    shelf_id: Uuid,
    #[belongs_to(key = shelf_id, references = id)]
    shelf: BelongsTo<Shelf>,
}

fn nobody(_actor: &Actor) -> bool {
    false
}

onrush::routes! {
    resources "/boards" => derived Board {
        resources "/pins" => derived Pin;
    }
    resources "/vaults" => derived Vault;
    resources "/ledgers" => derived Ledger;
    resources "/shelves" => derived Shelf {
        resources "/items" => derived Item;
    }
}

fn templates() {
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("dse").remove_at_exit();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("shelves_show.html"),
            r#"{% extends "onrush:layout" %}{% block content %}SHELF {% for c in children %}{{ c.label }}={% for r in c.records %}{% for k, v in r | items %}{{ k }}:{{ v }},{% endfor %}{% endfor %};{% endfor %}{% endblock %}"#,
        )
        .unwrap();
        onrush_view::templating::configure_dir(&dir);
    });
}

async fn setup() -> (TestClient, Repo) {
    templates();
    let repo = Repo::builder()
        .register::<Board>()
        .register::<Pin>()
        .register::<Vault>()
        .register::<Ledger>()
        .register::<Member>()
        .register::<Shelf>()
        .register::<Item>()
        .audit_trail()
        .actor_model::<Member>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

#[tokio::test]
async fn a_child_the_viewer_may_not_list_leaves_the_parent_page_readable() {
    let (client, repo) = setup().await;
    let board = repo
        .create_with(Changeset::<Board>::new().put(Board::NAME, "Public board"))
        .await
        .unwrap();
    let author = Uuid::new_v4();
    repo.create_with(
        Changeset::<Pin>::new()
            .put(Pin::TEXT, "PIN-TEXT")
            .put(Pin::AUTHOR_ID, author)
            .put(Pin::BOARD_ID, board.id),
    )
    .await
    .unwrap_or_else(|e| panic!("{e}"));
    // Anonymous: the board is public, its pins are not. The page stays, with a link only.
    let page = client.get(&format!("/boards/{}", board.id)).await;
    page.assert_ok().assert_text_contains("Public board");
    let text = page.text();
    assert!(!text.contains("PIN-TEXT"), "{text}");
    assert!(
        text.contains(&format!("/boards/{}/pins", board.id).replace('/', "&#x2f;"))
            || text.contains(&format!("/boards/{}/pins", board.id)),
        "{text}"
    );
    // The author reads the pin on the same page, and may add one.
    client.log_in(author);
    let page = client.get(&format!("/boards/{}", board.id)).await;
    page.assert_ok().assert_text_contains("PIN-TEXT");
    assert!(page.text().contains("New pin"), "{}", page.text());
}

#[tokio::test]
async fn the_history_prints_no_key_of_a_row_the_viewer_may_not_read() {
    let (client, repo) = setup().await;
    let stranger = Uuid::new_v4();
    let theirs = repo
        .trusted_as(Actor::user(stranger))
        .create_with(
            Changeset::<Vault>::new()
                .put(Vault::NAME, "STRANGER-VAULT")
                .put(Vault::OWNER_ID, stranger),
        )
        .await
        .unwrap();
    let me = Uuid::new_v4();
    let mine = repo
        .trusted_as(Actor::user(me))
        .create_with(
            Changeset::<Vault>::new()
                .put(Vault::NAME, "MY-VAULT")
                .put(Vault::OWNER_ID, me),
        )
        .await
        .unwrap();
    let ledger = repo
        .create_with(
            Changeset::<Ledger>::new()
                .put(Ledger::TITLE, "L")
                .put(Ledger::VAULT_ID, Some(theirs.id)),
        )
        .await
        .unwrap();
    client.log_in(me);
    let show = format!("/ledgers/{}", ledger.id);
    client
        .post_form(
            &show,
            &[("_method", "PATCH"), ("vault_id", &mine.id.to_string())],
        )
        .await
        .assert_status(303);
    let page = client.get(&show).await;
    page.assert_ok()
        .assert_text_contains("History")
        // The new value prints as the page prints it: the label.
        .assert_text_contains("MY-VAULT");
    let text = page.text();
    assert!(!text.contains(&theirs.id.to_string()), "{text}");
    assert!(!text.contains("STRANGER-VAULT"), "{text}");
}

#[tokio::test]
async fn the_history_hides_the_name_of_a_user_the_viewer_may_not_read() {
    let (client, repo) = setup().await;
    let mut members = Vec::new();
    for name in ["ANN-NAME", "BOB-NAME"] {
        members.push(
            repo.create_with(Changeset::<Member>::new().put(Member::NAME, name))
                .await
                .unwrap(),
        );
    }
    let ledger = repo
        .create_with(Changeset::<Ledger>::new().put(Ledger::TITLE, "L"))
        .await
        .unwrap();
    let show = format!("/ledgers/{}", ledger.id);
    client.log_in(members[0].id);
    client
        .post_form(&show, &[("_method", "PATCH"), ("title", "by ann")])
        .await
        .assert_status(303);
    // Ann reads her own name.
    client
        .get(&show)
        .await
        .assert_ok()
        .assert_text_contains("ANN-NAME");
    // Bob may not read Ann: the entry says `(hidden)`, never her name or her id.
    let bob = client.new_browser();
    bob.log_in(members[1].id);
    let page = bob.get(&show).await;
    page.assert_ok()
        .assert_text_contains("History")
        .assert_text_contains("(hidden)");
    let text = page.text();
    assert!(!text.contains("ANN-NAME"), "{text}");
    assert!(!text.contains(&members[0].id.to_string()), "{text}");
}

#[tokio::test]
async fn the_records_of_a_child_table_carry_no_column_the_viewer_may_not_read() {
    let (client, repo) = setup().await;
    let shelf = repo
        .create_with(Changeset::<Shelf>::new().put(Shelf::NAME, "S"))
        .await
        .unwrap();
    repo.create_with(
        Changeset::<Item>::new()
            .put(Item::NAME, "ITEM-NAME")
            .put(Item::SECRET, "SECRET-VALUE")
            .put(Item::SHELF_ID, shelf.id),
    )
    .await
    .unwrap();
    client.log_in(1i64);
    let page = client.get(&format!("/shelves/{}", shelf.id)).await;
    page.assert_ok()
        .assert_text_contains("SHELF")
        .assert_text_contains("ITEM-NAME");
    assert!(!page.text().contains("SECRET-VALUE"), "{}", page.text());
}
