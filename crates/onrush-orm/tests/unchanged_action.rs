//! `Changeset::unchanged()` on SQLite. The cases live in `common/unchanged_cases.rs`; the
//! PostgreSQL lane (`postgres.rs`) runs the same ones.

#[path = "common/unchanged_cases.rs"]
mod cases;

use onrush_orm::Repo;

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<cases::UcJob>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn a_repeat_run_is_a_quiet_success() {
    cases::case_a_repeat_run_is_a_quiet_success(&repo().await).await;
}

#[tokio::test]
async fn the_hook_does_not_run() {
    cases::case_the_hook_does_not_run(&repo().await).await;
}

#[tokio::test]
async fn a_put_after_unchanged_writes() {
    cases::case_a_put_after_unchanged_writes(&repo().await).await;
}

#[tokio::test]
async fn an_empty_changeset_is_still_a_422() {
    cases::case_an_empty_changeset_is_still_a_422(&repo().await).await;
}

#[tokio::test]
async fn run_many_mixes_both() {
    cases::case_run_many_mixes_both(&repo().await).await;
}

mod owned {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use onrush_orm::uuid::Uuid;
    use onrush_orm::{
        Access, ActionContext, Actor, Changeset, Error, Repo, Resource, Result, toasty,
    };

    pub static COMMITS: AtomicUsize = AtomicUsize::new(0);

    /// An owned ticket whose `close` action always finds nothing to do.
    #[derive(Clone, toasty::Model, Resource)]
    pub struct UcTicket {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub memo: String,
        #[rush(actor)]
        pub owner_id: Uuid,
    }

    #[onrush_orm::actions]
    impl UcTicket {
        /// Close the ticket: nothing to write, but a callback after the commit.
        #[action]
        async fn close(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
            ctx.after_commit(|| {
                COMMITS.fetch_add(1, Ordering::SeqCst);
            })
            .await;
            Ok(Changeset::unchanged())
        }

        /// A ticket named `locked` cannot be closed.
        #[policy(action = close)]
        fn may_close(_actor: &Actor, ticket: &UcTicket) -> Access {
            if ticket.memo == "locked" {
                Access::deny()
            } else {
                Access::allow()
            }
        }
    }

    /// `unchanged()` is decided after the scope and the policy: a caller who cannot run the
    /// action is refused as before, and the transaction of an allowed call still commits.
    #[tokio::test]
    async fn the_scope_and_the_policy_run_first_and_the_commit_still_happens() {
        let repo = Repo::builder()
            .register::<UcTicket>()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
        let (alice, bob) = (Actor::user(Uuid::new_v4()), Actor::user(Uuid::new_v4()));
        let create = |memo: &'static str| {
            let repo = repo.clone();
            async move {
                repo.as_actor(alice)
                    .create_with::<UcTicket>(Changeset::new().put(UcTicket::MEMO, memo))
                    .await
                    .unwrap()
            }
        };
        let open = create("open").await;
        let locked = create("locked").await;
        let before = COMMITS.load(Ordering::SeqCst);
        // Another owner does not see the row: 404, and no callback.
        match repo
            .as_actor(bob)
            .run(UcTicket::ACTION_CLOSE, open.id)
            .await
        {
            Err(Error::NotFound(_)) => {}
            other => panic!("expected a 404, got {other:?}"),
        }
        // The owner is refused by the policy: 403.
        match repo
            .as_actor(alice)
            .run(UcTicket::ACTION_CLOSE, locked.id)
            .await
        {
            Err(Error::Forbidden(_)) => {}
            other => panic!("expected a 403, got {other:?}"),
        }
        assert_eq!(COMMITS.load(Ordering::SeqCst), before);
        let row = repo
            .as_actor(alice)
            .run(UcTicket::ACTION_CLOSE, open.id)
            .await
            .unwrap();
        assert_eq!(row.memo, "open");
        assert_eq!(COMMITS.load(Ordering::SeqCst), before + 1);
    }
}
