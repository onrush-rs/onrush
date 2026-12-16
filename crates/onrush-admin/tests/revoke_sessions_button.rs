//! ADR 0003, slice 2: `revoke_sessions` (a library action of `onrush-auth`) shows in the admin as
//! an action button on the show page of a user. The admin runs it as the acting user, through the
//! action policy of the app: the button works for the account that the policy allows, and no
//! other row and no anonymous caller can run it, even when the read policy lets them see the row.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_auth::AuthUser;
use onrush_auth::actions as auth;
use onrush_auth::input;
use onrush_core::Environment;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// A user.
#[derive(Clone, toasty::Model, Resource)]
#[table = "rb_users"]
struct User {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    email: String,
    #[rush(private)]
    password_hash: String,
    #[rush(private)]
    auth_version: Option<i64>,
}

impl AuthUser for User {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

#[onrush::actions]
impl User {
    /// Sign this account out on every device.
    #[action(edges(html))]
    fn revoke_sessions(&self, input: &input::RevokeSessions) -> Result<Changeset<Self>> {
        auth::revoke_sessions(self, input)
    }

    /// Everyone who can open the admin reads every user. Only the row itself can revoke.
    #[policy(read)]
    fn everyone(actor: &Actor) -> Filter<User> {
        let _ = actor;
        Filter::always()
    }

    /// Only the own row runs the revocation.
    #[policy(action = revoke_sessions)]
    fn own_revoke(actor: &Actor) -> Filter<User> {
        Filter::is_actor(actor)
    }
}

/// The app rule of [`HookedUser`]: an email that ends in `.invalid` is refused.
fn hooked_rules(cs: Changeset<HookedUser>) -> Changeset<HookedUser> {
    if cs
        .get(HookedUser::EMAIL)
        .is_some_and(|e| e.ends_with(".invalid"))
    {
        cs.add_error(HookedUser::EMAIL, "is not deliverable")
    } else {
        cs
    }
}

/// A user with an app validate hook.
#[derive(Clone, toasty::Model, Resource)]
#[table = "rb_hooked_users"]
#[rush(validate = hooked_rules)]
struct HookedUser {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    email: String,
    #[rush(private)]
    password_hash: String,
    #[rush(private)]
    auth_version: Option<i64>,
}

impl AuthUser for HookedUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

/// The input of an app action that copies the library's mark.
#[derive(ActionInput)]
struct Nudge {
    /// A note.
    note: Option<String>,
}

#[onrush::actions]
impl HookedUser {
    /// Sign this account out on every device.
    #[action(edges(html))]
    fn revoke_sessions(&self, input: &input::RevokeSessions) -> Result<Changeset<Self>> {
        auth::revoke_sessions(self, input)
    }

    /// An app action that copies the library's hook mark. A user run is still judged.
    #[action(edges(html))]
    fn nudge(&self, input: &Nudge) -> Result<Changeset<Self>> {
        let _ = &input.note;
        Ok(Changeset::new()
            .put(Self::AUTH_VERSION, self.auth_version() + 100)
            .skipping_validate_hook())
    }

    /// Everyone reads every user.
    #[policy(read)]
    fn everyone(actor: &Actor) -> Filter<HookedUser> {
        let _ = actor;
        Filter::always()
    }

    /// Only the own row revokes.
    #[policy(action = revoke_sessions)]
    fn own_revoke(actor: &Actor) -> Filter<HookedUser> {
        Filter::is_actor(actor)
    }

    /// Only the own row nudges.
    #[policy(action = nudge)]
    fn own_nudge(actor: &Actor) -> Filter<HookedUser> {
        Filter::is_actor(actor)
    }
}

async fn version(repo: &Repo, id: Uuid) -> i64 {
    repo.fetch::<User>(id)
        .await
        .unwrap()
        .unwrap()
        .auth_version
        .unwrap_or(0)
}

#[tokio::test]
async fn the_admin_button_revokes_the_own_sessions_and_nothing_else() {
    let repo = Repo::builder()
        .register::<User>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let app = Onrush::new(config, repo.clone()).startup().await.unwrap();
    let state = app.state().clone();
    let raw = Router::new().admin_resource::<User>("/admin/users");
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
    let client = TestClient::from_final(router.clone(), state.clone());
    let make = |email: &str| {
        let repo = repo.clone();
        let email = email.to_string();
        async move {
            repo.create_with::<User>(
                Changeset::new()
                    .put(User::EMAIL, email)
                    .put(User::PASSWORD_HASH, "hash"),
            )
            .await
            .unwrap()
        }
    };
    let me = make("me@example.test").await;
    let other = make("other@example.test").await;

    let url_me = format!("/admin/users/{}/revoke_sessions", me.id);
    let url_other = format!("/admin/users/{}/revoke_sessions", other.id);
    client.log_in(me.id);
    // The show page of the own row has the button.
    let show = client.get(&format!("/admin/users/{}", me.id)).await;
    show.assert_ok();
    show.assert_text_contains(&url_me);
    // The button works, and the version goes up by one.
    client.post_form(&url_me, &[]).await.assert_status(303);
    assert_eq!(version(&repo, me.id).await, 1);
    // The flash replaced the page token: load the page again, as a browser does.
    let show = client.get(&format!("/admin/users/{}", me.id)).await;
    show.assert_ok();
    client.post_form(&url_me, &[]).await.assert_status(303);
    assert_eq!(version(&repo, me.id).await, 2);

    // Another user's row is readable, but the action policy refuses it: 403, and nothing moves.
    client
        .get(&format!("/admin/users/{}", me.id))
        .await
        .assert_ok();
    client.post_form(&url_other, &[]).await.assert_status(403);
    assert_eq!(version(&repo, other.id).await, 0);

    // A client with no login acts as Anonymous: the read policy lets it see the page, so the
    // action policy is the gate. The anonymous actor is not the row, and nothing moves.
    let anon = TestClient::from_final(router.clone(), state.clone());
    anon.get(&format!("/admin/users/{}", me.id))
        .await
        .assert_ok();
    anon.post_form(&url_me, &[]).await.assert_status(403);
    assert_eq!(version(&repo, me.id).await, 2);
}

/// ADR 0003, D2: the app's hook does not judge the library's own write, in the admin too. A user
/// whose stored row breaks an app rule is still signed out everywhere by the button. An app action
/// that copies the library's mark is judged by the hook: the mark alone skips nothing for a user.
#[tokio::test]
async fn the_button_revokes_a_row_that_breaks_the_hook_and_an_app_mark_is_still_judged() {
    let repo = Repo::builder()
        .register::<HookedUser>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let app = Onrush::new(config, repo.clone()).startup().await.unwrap();
    let state = app.state().clone();
    let raw = Router::new().admin_resource::<HookedUser>("/admin/hooked");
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
    let me = repo
        .create_with::<HookedUser>(
            Changeset::new()
                .put(HookedUser::EMAIL, "me@example.test")
                .put(HookedUser::PASSWORD_HASH, "hash"),
        )
        .await
        .unwrap();
    // The row breaks the app rule after it was stored.
    repo.query::<HookedUser>()
        .filter(HookedUser::ID.eq(me.id))
        .update_all_skipping_hook(Changeset::new().put(HookedUser::EMAIL, "me@example.invalid"))
        .await
        .unwrap();
    let stored = |repo: Repo| async move {
        repo.fetch::<HookedUser>(me.id)
            .await
            .unwrap()
            .unwrap()
            .auth_version
            .unwrap_or(0)
    };
    client.log_in(me.id);
    let show = format!("/admin/hooked/{}", me.id);
    client.get(&show).await.assert_ok();
    client
        .post_form(&format!("{show}/revoke_sessions"), &[])
        .await
        .assert_status(303);
    assert_eq!(
        stored(repo.clone()).await,
        1,
        "the revocation is not judged by the hook"
    );

    // The app action marks its changeset too, but the actor is a user and the input is the
    // app's own: the hook judges the row and refuses it. Nothing moves.
    client.get(&show).await.assert_ok();
    client
        .post_form(&format!("{show}/nudge"), &[])
        .await
        .assert_status(422);
    assert_eq!(
        stored(repo.clone()).await,
        1,
        "the app mark skips nothing for a user"
    );
    let direct = repo
        .as_actor(Actor::user(me.id))
        .run_with_args(HookedUser::ACTION_NUDGE, me.id, &Default::default())
        .await
        .unwrap_err();
    assert_eq!(direct.status_code(), 422, "{direct}");
    assert_eq!(stored(repo.clone()).await, 1);
}
