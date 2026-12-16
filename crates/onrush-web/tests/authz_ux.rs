//! Sign-in required and refusal reasons on the derived HTML pages. A refusal with a reason is
//! an error flash on a redirect back, never an error page. An anonymous browser is sent to the
//! login page, not shown an empty list.

use onrush::crud::LoginPage;
use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// A ticket: everyone who signs in reads it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_tickets"]
#[rush(sign_in_required)]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    closed: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush::actions]
impl Ticket {
    #[policy(read)]
    fn everyone_reads(_actor: &Actor) -> Filter<Ticket> {
        Filter::always()
    }

    #[policy(update)]
    fn open_only(_actor: &Actor, ticket: &Ticket) -> Access {
        if ticket.closed {
            Access::deny_with("A closed ticket cannot change.")
        } else {
            Access::allow()
        }
    }

    #[policy(destroy)]
    fn never_destroyed(_actor: &Actor, _ticket: &Ticket) -> Access {
        // The flash escapes the reason like any other text.
        Access::deny_with("Tickets are <kept> for the record.")
    }

    #[policy(create)]
    fn no_blocked_titles(_actor: &Actor, ticket: &Ticket) -> Access {
        if ticket.title == "blocked" {
            Access::deny_with("That title is not allowed.")
        } else {
            Access::allow()
        }
    }

    #[policy(action = reopen)]
    fn nobody_reopens(_actor: &Actor, _ticket: &Ticket) -> Access {
        Access::deny()
    }

    /// Close the ticket.
    #[action]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::CLOSED, true))
    }

    /// Reopen the ticket (a bare refusal: no reason).
    #[action]
    fn reopen(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::CLOSED, false))
    }

    /// Always refused, with a base error.
    #[action]
    fn nag(&self) -> Result<Changeset<Self>> {
        Err(Error::invalid("Too many nags."))
    }
}

/// The same read policy without `sign_in_required`: an anonymous viewer gets an empty list.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush::actions]
impl Note {
    #[policy(read)]
    fn everyone_reads(_actor: &Actor) -> Filter<Note> {
        Filter::always()
    }
}

/// A login page stand-in: anonymous viewers can open it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_vendors"]
struct Vendor {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

onrush::routes! {
    resources "/tickets" => derived Ticket { actions close, reopen, nag; };
    resources "/notes" => derived Note;
    resources "/vendors" => derived Vendor;
}

async fn setup(login: bool) -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Ticket>()
        .register::<Note>()
        .register::<Vendor>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    if login {
        state = state.manage(LoginPage::at("/vendors"));
    }
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn ticket(repo: &Repo, closed: bool) -> Ticket {
    repo.create_with::<Ticket>(
        Changeset::new()
            .put(Ticket::TITLE, "t")
            .put(Ticket::CLOSED, closed)
            .put(Ticket::OWNER_ID, 1_i64),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn an_anonymous_browser_is_sent_to_log_in_not_shown_an_empty_list() {
    let (client, repo) = setup(true).await;
    let t = ticket(&repo, false).await;
    let away = client.get("/tickets").await;
    away.assert_status(303);
    assert_eq!(away.redirect_target(), Some("/vendors"));
    client
        .get(&format!("/tickets/{}", t.id))
        .await
        .assert_status(303);
    // htmx keeps the status.
    client
        .request("GET", "/tickets", &[("hx-request", "true")], "")
        .await
        .assert_status(401);
    // Without the policy flag the same read policy is an empty list for anonymous.
    client.get("/notes").await.assert_ok();
    // A signed-in viewer reads.
    client.log_in(1_i64);
    client.get("/tickets").await.assert_ok();
}

#[tokio::test]
async fn an_anonymous_browser_without_a_login_page_gets_401() {
    let (client, _) = setup(false).await;
    client.get("/tickets").await.assert_status(401);
}

#[tokio::test]
async fn a_refusal_reason_is_a_flash_on_a_redirect_back() {
    let (client, repo) = setup(false).await;
    let closed = ticket(&repo, true).await;
    client.log_in(1_i64);
    // Update: back to the record, flash the reason.
    let page = client.get(&format!("/tickets/{}", closed.id)).await;
    page.assert_ok();
    let resp = client
        .post_form(
            &format!("/tickets/{}", closed.id),
            &[("_method", "PATCH"), ("title", "new")],
        )
        .await;
    resp.assert_status(303);
    assert_eq!(
        resp.redirect_target(),
        Some(format!("/tickets/{}", closed.id).as_str())
    );
    let shown = client.follow_redirect(&resp).await;
    assert!(
        shown.text().contains("A closed ticket cannot change."),
        "{}",
        shown.text()
    );
    // The edit page of a refused row does the same.
    let edit = client.get(&format!("/tickets/{}/edit", closed.id)).await;
    edit.assert_status(303);
    assert_eq!(
        edit.redirect_target(),
        Some(format!("/tickets/{}", closed.id).as_str())
    );
    let shown = client.follow_redirect(&edit).await;
    assert!(shown.text().contains("A closed ticket cannot change."));
    // Destroy.
    let resp = client
        .post_form(&format!("/tickets/{}", closed.id), &[("_method", "DELETE")])
        .await;
    resp.assert_status(303);
    assert_eq!(
        resp.redirect_target(),
        Some(format!("/tickets/{}", closed.id).as_str())
    );
    let shown = client.follow_redirect(&resp).await;
    assert!(
        shown
            .text()
            .contains("Tickets are &lt;kept&gt; for the record."),
        "{}",
        shown.text()
    );
    assert!(!shown.text().contains("<kept>"));
    // An action takes the update rule: the same reason, back on the record.
    let resp = client
        .post_form(&format!("/tickets/{}/close", closed.id), &[])
        .await;
    resp.assert_status(303);
    assert_eq!(
        resp.redirect_target(),
        Some(format!("/tickets/{}", closed.id).as_str())
    );
    let shown = client.follow_redirect(&resp).await;
    assert!(
        shown.text().contains("A closed ticket cannot change."),
        "{}",
        shown.text()
    );
    // A create refused with a reason goes back to the index, and nothing is written.
    let before = repo.count::<Ticket>().await.unwrap();
    let resp = client.post_form("/tickets", &[("title", "blocked")]).await;
    resp.assert_status(303);
    assert_eq!(resp.redirect_target(), Some("/tickets"));
    let shown = client.follow_redirect(&resp).await;
    assert!(shown.text().contains("That title is not allowed."));
    assert_eq!(repo.count::<Ticket>().await.unwrap(), before);
    // A bare `deny()` stays the 403 page.
    let open = ticket(&repo, false).await;
    client
        .post_form(&format!("/tickets/{}/reopen", open.id), &[])
        .await
        .assert_status(403);
}

#[tokio::test]
async fn error_invalid_is_a_base_error_above_the_form() {
    let (client, repo) = setup(false).await;
    let open = ticket(&repo, false).await;
    client.log_in(1_i64);
    // Fetch a page so the client has a CSRF token.
    client.get("/tickets").await.assert_ok();
    let resp = client
        .post_form(&format!("/tickets/{}/nag", open.id), &[])
        .await;
    resp.assert_status(422);
    assert!(resp.text().contains("Too many nags."), "{}", resp.text());
}

/// `sign_in_required` on a resource that no actor scope reaches: the derived pages would read
/// it trusted, so the flag would refuse nobody. The mount refuses it at startup.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_plain_gated"]
#[rush(sign_in_required)]
struct PlainGated {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[test]
#[should_panic(expected = "has #[rush(sign_in_required)] but is not actor-aware")]
fn sign_in_required_on_a_trusted_resource_is_a_startup_panic() {
    use onrush::crud::DefaultPages;
    let _ = Router::<AppState>::new().derived_resources::<PlainGated, DefaultPages>("/plain", &[]);
}
