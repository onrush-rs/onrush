//! The History of the show page for an audited resource that has no edit (`operations(list,
//! show)`: every write is a typed action). A viewer who may run an action sees the trail, even
//! when the row state hides the button (a closed ticket). A viewer who may only read does not.
//! Own binary: the template engine is process-global.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "dha_tickets"]
#[rush(audited, operations(list, show))]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    closed: bool,
    #[rush(actor)]
    owner_id: Uuid,
}

#[onrush::actions]
impl Ticket {
    /// Close the ticket.
    #[action(available = Self::is_open)]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::CLOSED, true))
    }

    /// Everyone reads a ticket. Only the owner writes it (the default rule).
    #[policy(read)]
    fn everyone_reads(_actor: &Actor) -> Filter<Ticket> {
        Filter::always()
    }
}

impl Ticket {
    fn is_open(&self) -> bool {
        !self.closed
    }
}

onrush::routes! {
    resources "/tickets" => derived Ticket { actions close; };
}

async fn setup() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Ticket>()
        .audit_trail()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

#[tokio::test]
async fn an_action_only_resource_shows_its_history_to_a_viewer_who_may_run_an_action() {
    let (client, repo) = setup().await;
    let owner = Uuid::new_v4();
    let ticket = repo
        .as_actor(Actor::user(owner))
        .create_with(Changeset::<Ticket>::new().put(Ticket::TITLE, "Leak"))
        .await
        .unwrap();
    let show = format!("/tickets/{}", ticket.id);

    // The owner: no edit route, but a runnable action.
    client.log_in(owner);
    let page = client.get(&show).await;
    page.assert_ok().assert_text_contains("History");
    // After the close the button is gone (`available`), and the History stays.
    client
        .post_form(&format!("{show}/close"), &[])
        .await
        .assert_status(303);
    let page = client.get(&show).await;
    page.assert_ok().assert_text_contains("History");
    assert!(
        !page.text().contains(&format!("{show}/close")),
        "{}",
        page.text()
    );

    // Another viewer reads the row but may run nothing: no History.
    let stranger = client.new_browser();
    stranger.log_in(Uuid::new_v4());
    let page = stranger.get(&show).await;
    page.assert_ok().assert_text_contains("Leak");
    assert!(!page.text().contains("History"), "{}", page.text());

    // An anonymous viewer reads the row too, and may run nothing: no History.
    let anonymous = client.new_browser();
    let page = anonymous.get(&show).await;
    page.assert_ok().assert_text_contains("Leak");
    assert!(!page.text().contains("History"), "{}", page.text());
}
