//! A unit-enum action input on the derived HTML edge: the form renders a `<select>` with one
//! option per wire name (a required field has no blank option, an optional one has), a chosen
//! value is kept on a `422` re-render, and an unknown name is refused.

use std::collections::BTreeMap;

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(InputEnum)]
enum Level {
    Low,
    #[rush(rename = "very-high")]
    VeryHigh,
}

#[derive(ActionInput)]
struct Triage {
    /// How urgent the job is.
    level: Level,
    fallback: Option<Level>,
    #[rush(min_length = 3)]
    reason: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "aie_jobs"]
struct Job {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    note: String,
}

#[onrush::actions]
impl Job {
    /// Triage the job.
    #[action(edges(html, json))]
    fn triage(&self, input: &Triage) -> Result<Changeset<Self>> {
        let note = match (&input.level, &input.fallback) {
            (Level::VeryHigh, Some(Level::Low)) => "very-high/low",
            (Level::VeryHigh, _) => "very-high",
            (Level::Low, _) => "low",
        };
        Ok(Changeset::new().put(Job::NOTE, note))
    }
}

onrush::routes! {
    get "/" => blank;
    resources "/jobs" => derived Job { actions triage; };
}

async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

#[tokio::test]
async fn the_enum_is_a_select_and_the_value_is_checked() {
    let repo = Repo::builder()
        .register::<Job>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let job = repo
        .create::<Job>(&BTreeMap::from([("name".to_string(), "j".to_string())]))
        .await
        .unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    client.get("/").await.assert_ok();

    let show_url = format!("/jobs/{}", job.id);
    let action_url = format!("{show_url}/triage");
    let shown = client.get(&show_url).await;
    let html = shown.text();
    assert!(
        html.contains(r#"<select"#) && html.contains(r#"name="level""#),
        "{html}"
    );
    assert!(
        html.contains(r#"value="very-high""#) && html.contains(r#"value="low""#),
        "{html}"
    );
    // The Rust variant name is not offered.
    assert!(!html.contains("VeryHigh"), "{html}");

    // A bad value re-renders with the choice kept.
    let bad = client
        .post_form(&action_url, &[("level", "very-high"), ("reason", "x")])
        .await;
    bad.assert_status(422);
    let text = bad.text();
    assert!(
        text.contains(r#"<option value="very-high" selected>"#)
            && !text.contains(r#"<option value="low" selected>"#),
        "{text}"
    );

    // An unknown name is refused, and nothing is written.
    let unknown = client
        .post_form(&action_url, &[("level", "urgent"), ("reason", "fine")])
        .await;
    unknown.assert_status(422);
    assert!(unknown.text().contains("must be one of"));
    assert_eq!(repo.fetch_or_404::<Job>(job.id).await.unwrap().note, "");

    client
        .post_form(
            &action_url,
            &[
                ("level", "very-high"),
                ("fallback", "low"),
                ("reason", "fine"),
            ],
        )
        .await
        .assert_status(303);
    assert_eq!(
        repo.fetch_or_404::<Job>(job.id).await.unwrap().note,
        "very-high/low"
    );
    // An optional enum may stay blank.
    client
        .post_form(
            &action_url,
            &[("level", "low"), ("fallback", ""), ("reason", "fine")],
        )
        .await
        .assert_status(303);
    assert_eq!(repo.fetch_or_404::<Job>(job.id).await.unwrap().note, "low");
}
