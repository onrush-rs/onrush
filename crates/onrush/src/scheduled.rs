//! Schedule viewer-scoped tasks on the existing database queue.
//! Use `register_periodic::<DeliveryJob<Daily>>` on a job runner.
//! Only the job name and empty arguments go into the queue.
use crate::jobs::{Job, JobContext};
use onrush_core::{Actor, Error, Result, time::LocalDay};
use onrush_orm::ActorRepo;
use serde::{Deserialize, Serialize};
use std::marker::PhantomData;

/// A receiver can deduplicate retries by job ID within this app's queue.
#[derive(Serialize)]
pub struct Delivery<T> {
    pub job_id: i64,
    pub name: &'static str,
    pub day: String,
    pub payload: T,
}

/// One scheduled task and its destination. Resolve the intended viewer
/// afresh for every attempt, including any membership and role checks.
/// Delivery is at least once. Never log the body or destination credentials.
pub trait Scheduled: Send + 'static {
    /// The app chooses what to send. Only webhook delivery needs serialization.
    type Output: Send;
    /// A unique, stable job name.
    const NAME: &'static str;
    fn viewer(ctx: &JobContext) -> impl Future<Output = Result<Actor>> + Send;
    /// The local day of enqueue stays the same on retries across midnight.
    fn build(db: ActorRepo<'_>, day: LocalDay)
    -> impl Future<Output = Result<Self::Output>> + Send;
    /// Use a dedicated managed webhook or an application callback.
    fn deliver(
        ctx: &JobContext,
        delivery: Delivery<Self::Output>,
    ) -> impl Future<Output = Result<()>> + Send;
}

/// Queue adapter with no serialized viewer, query, result or credentials.
#[derive(Serialize, Deserialize)]
#[serde(bound = "")]
pub struct DeliveryJob<R> {
    #[serde(skip)]
    marker: PhantomData<R>,
}

impl<R> Default for DeliveryJob<R> {
    fn default() -> Self {
        Self {
            marker: PhantomData,
        }
    }
}

impl<R: Scheduled> Job for DeliveryJob<R> {
    const NAME: &'static str = R::NAME;

    async fn perform(self, ctx: &JobContext) -> Result<()> {
        let actor = R::viewer(ctx).await?;
        if actor.user_any_id().is_none() {
            return Err(Error::forbidden("a scheduled delivery needs a user"));
        }
        let actor = ctx.repo().resolve_actor(actor).await?;
        let day = ctx
            .time_zone()
            .day_containing(ctx.enqueued_at()?.as_second())?;
        let delivery = Delivery {
            job_id: ctx.job_id().0,
            name: R::NAME,
            day: day.date(),
            payload: R::build(ctx.repo().as_actor(actor), day).await?,
        };
        R::deliver(ctx, delivery).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        jobs::{self, JobRunner, Schedule},
        prelude::*,
    };
    use std::sync::Mutex;

    struct Daily;
    #[derive(Default)]
    struct Mailbox(Mutex<Vec<(i64, String)>>);

    impl Scheduled for Daily {
        type Output = String;
        const NAME: &'static str = "daily_digest";

        async fn viewer(ctx: &JobContext) -> Result<Actor> {
            Ok(*ctx.get::<Actor>()?)
        }

        async fn build(db: ActorRepo<'_>, day: LocalDay) -> Result<Self::Output> {
            assert_eq!(db.actor().user_id_as::<i64>(), Some(4));
            Ok(day.date())
        }

        async fn deliver(ctx: &JobContext, delivery: Delivery<Self::Output>) -> Result<()> {
            assert_eq!(delivery.payload, delivery.day);
            #[cfg(feature = "alert-webhook")]
            if let Ok(hook) = ctx.get::<crate::Webhook>() {
                return hook.send(&delivery).await;
            }
            ctx.get::<Mailbox>()?
                .0
                .lock()
                .unwrap()
                .push((delivery.job_id, delivery.day));
            if ctx.attempt() == 1 {
                ctx.clock().advance(86400);
                return Err(Error::internal("temporary failure"));
            }
            Ok(())
        }
    }

    #[cfg(feature = "alert-webhook")]
    #[tokio::test]
    async fn webhook_retries_with_the_original_delivery_id() -> Result<()> {
        use crate::web::axum::{self, http::StatusCode};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/daily", listener.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let endpoint = Router::new().route(
            "/daily",
            post(move |Json(body): Json<serde_json::Value>| {
                let tx = tx.clone();
                async move {
                    tx.send(body).unwrap();
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let repo = Repo::builder().connect("sqlite::memory:").await?;
        jobs::sync_schema(&repo).await?;
        let app = Onrush::new(Config::for_test(), repo.clone())
            .manage(crate::Webhook::new(&url, None)?)
            .manage(Actor::user(4_i64));
        let runner = JobRunner::new(repo.clone())
            .state(app.state().handle())
            .register::<DeliveryJob<Daily>>();
        let id = jobs::enqueue(&repo, DeliveryJob::<Daily>::default()).await?;
        assert_eq!(jobs::testing::drain(&repo, &runner).await?.discarded, 1);
        server.abort();
        for _ in 0..DeliveryJob::<Daily>::MAX_ATTEMPTS {
            let json = rx.try_recv().unwrap();
            assert_eq!(json["job_id"], id.0);
            assert_eq!(json["name"], "daily_digest");
            assert_eq!(json["payload"], json["day"]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn retries_reuse_id_and_local_day_and_refuse_unscoped_viewers() -> Result<()> {
        let repo = Repo::builder().connect("sqlite::memory:").await?;
        jobs::sync_schema(&repo).await?;
        let app = Onrush::new(Config::for_test(), repo.clone())
            .manage(Mailbox::default())
            .manage(Actor::user(4_i64));
        app.state().clock().set(1_700_000_000);
        type DailyJob = DeliveryJob<Daily>;
        let runner = JobRunner::new(repo.clone())
            .state(app.state().handle())
            .register_periodic::<DailyJob>(Schedule::cron("0 8 * * *"));
        assert_eq!(runner.periodic_schedules().len(), 1);
        assert_eq!(serde_json::to_string(&DailyJob::default()).unwrap(), "{}");
        let id = jobs::enqueue(&repo, DailyJob::default()).await?;
        assert_eq!(jobs::testing::drain(&repo, &runner).await?.completed, 1);
        let sent = app.state().get::<Mailbox>().unwrap();
        assert_eq!(
            *sent.0.lock().unwrap(),
            vec![(id.0, "2023-11-14".into()); 2]
        );
        for actor in [Actor::Anonymous, Actor::System] {
            let other = Onrush::new(Config::for_test(), repo.clone())
                .manage(actor)
                .manage(Mailbox::default());
            let runner = JobRunner::new(repo.clone())
                .state(other.state().handle())
                .register::<DailyJob>();
            jobs::enqueue(&repo, DailyJob::default()).await?;
            assert_eq!(jobs::testing::drain(&repo, &runner).await?.discarded, 1);
            assert!(
                other
                    .state()
                    .get::<Mailbox>()
                    .unwrap()
                    .0
                    .lock()
                    .unwrap()
                    .is_empty()
            );
        }
        Ok(())
    }
}
