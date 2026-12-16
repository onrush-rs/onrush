//! R9-18: the owner column (`#[rush(actor)]`) of a derived page prints like a labelled foreign
//! key when the app names its user model: the title drops `_id`, and the cell is the user label,
//! read as the viewer. A user the viewer may not read prints `(hidden)`, never the label and
//! never the key. CSV follows the rule of a labelled key. Without a named user model the cell
//! keeps its key, and the title still drops `_id`.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "dol_users"]
struct Member {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

#[onrush::actions]
impl Member {
    /// A member reads only themselves.
    #[policy(read)]
    fn me(actor: &Actor) -> Filter<Member> {
        Filter::is_actor(actor)
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dol_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[rush(actor)]
    cashier_id: Uuid,
    // An owner with its own title.
    #[rush(readonly, title = "Checked by")]
    checker_id: Option<Uuid>,
    // A key column with no relation and no owner role.
    #[rush(readonly)]
    shop_id: Option<Uuid>,
}

#[onrush::actions]
impl Note {
    /// Everybody reads every note.
    #[policy(read)]
    fn everyone(_actor: &Actor) -> Filter<Note> {
        Filter::always()
    }
}

onrush::routes! {
    resources "/notes" => derived Note;
}

struct Seat {
    client: TestClient,
    alice: Member,
    bob: Member,
    note_a: Note,
    note_b: Note,
}

async fn setup(name_users: bool) -> Seat {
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
        toasty::sql::statement("DROP TABLE IF EXISTS dol_notes".to_string())
            .exec(&mut conn)
            .await
            .unwrap();
        toasty::sql::statement("DROP TABLE IF EXISTS dol_users".to_string())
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
    let note = |body: &'static str, who: Uuid| {
        let repo = repo.clone();
        async move {
            repo.create_with::<Note>(
                Changeset::new()
                    .put(Note::BODY, body)
                    .put(Note::CASHIER_ID, who),
            )
            .await
            .unwrap()
        }
    };
    let (note_a, note_b) = (
        note("by alice", alice.id).await,
        note("by bob", bob.id).await,
    );
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    client.log_in(alice.id);
    Seat {
        client,
        alice,
        bob,
        note_a,
        note_b,
    }
}

#[tokio::test]
async fn the_index_prints_the_title_and_the_label_of_the_owner() {
    let s = setup(true).await;
    let page = s.client.get("/notes").await;
    page.assert_ok();
    let text = page.text();
    assert!(text.contains("Cashier"), "{text}");
    assert!(!text.contains("Cashier id"), "{text}");
    assert!(text.contains("Checked by"), "{text}");
    assert!(text.contains("Alice Adams"), "{text}");
    // Bob is a user that Alice may not read: no label, no key.
    assert!(!text.contains("Bob Brown"), "{text}");
    assert!(!text.contains(&s.bob.id.to_string()), "{text}");
    assert!(text.contains("(hidden)"), "{text}");
    // The column without a relation drops `_id` too.
    assert!(text.contains("Shop"), "{text}");
    assert!(!text.contains("Shop id"), "{text}");
}

#[tokio::test]
async fn the_show_page_prints_the_owner_as_the_viewer_reads_it() {
    let s = setup(true).await;
    let mine = s.client.get(&format!("/notes/{}", s.note_a.id)).await;
    mine.assert_ok();
    assert!(mine.text().contains("Alice Adams"), "{}", mine.text());
    assert!(!mine.text().contains("Cashier id"), "{}", mine.text());
    let theirs = s.client.get(&format!("/notes/{}", s.note_b.id)).await;
    theirs.assert_ok();
    assert!(!theirs.text().contains("Bob Brown"), "{}", theirs.text());
    assert!(
        !theirs.text().contains(&s.bob.id.to_string()),
        "{}",
        theirs.text()
    );
    assert!(theirs.text().contains("(hidden)"), "{}", theirs.text());
}

#[tokio::test]
async fn csv_follows_the_rule_of_a_labelled_key() {
    let s = setup(true).await;
    let csv = s.client.get("/notes?format=csv").await;
    csv.assert_ok();
    let text = csv.text();
    let head = text.lines().next().unwrap();
    assert!(head.contains("Cashier id,Cashier"), "{head}");
    assert!(
        text.contains(&format!("{},Alice Adams", s.alice.id)),
        "{text}"
    );
    assert!(text.contains(&format!("{},(hidden)", s.bob.id)), "{text}");
    assert!(!text.contains("Bob Brown"), "{text}");
    // `headers=names`: the raw names and no label column, for a program that reads the file.
    let raw = s.client.get("/notes?format=csv&headers=names").await;
    raw.assert_ok();
    let raw = raw.text();
    let head = raw.lines().next().unwrap();
    assert_eq!(head, "id,body,cashier_id,checker_id,shop_id", "{raw}");
    assert!(!raw.contains("Alice Adams"), "{raw}");
}

#[tokio::test]
async fn an_app_that_names_no_user_model_keeps_the_key_with_the_short_title() {
    let s = setup(false).await;
    let page = s.client.get("/notes").await;
    page.assert_ok();
    let text = page.text();
    assert!(text.contains("Cashier"), "{text}");
    assert!(!text.contains("Cashier id"), "{text}");
    assert!(text.contains(&s.alice.id.to_string()), "{text}");
    assert!(!text.contains("Alice Adams"), "{text}");
    assert!(!text.contains("(hidden)"), "{text}");
    // JSON-shaped data stays raw: the CSV key column and no label column.
    let csv = s.client.get("/notes?format=csv").await;
    assert!(!csv.text().contains("Alice Adams"), "{}", csv.text());
}
