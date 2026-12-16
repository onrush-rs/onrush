//! Best-effort delivery for alerts and typed application events.
//! Use the database job queue for durable work. Keep secrets out of events.
use crate::Onrush;
use onrush_core::{Error, Result, service::service_fn};
use onrush_pubsub::RecvError;
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};
use tokio::{
    sync::oneshot,
    task::JoinSet,
    time::{sleep, timeout},
};

type Callback<T> = dyn Fn(T) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send + Sync;

/// One destination. Callbacks should deduplicate retries by an app-defined ID.
#[derive(Clone)]
pub struct Notifier<T>(Arc<Callback<T>>);

impl<T: Clone + Send + 'static> Notifier<T> {
    pub fn new<F, Fut>(callback: F) -> Self
    where
        F: Fn(T) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        Self(Arc::new(move |event| Box::pin(callback(event))))
    }

    /// Send JSON to a fixed endpoint with the same rules as alert webhooks.
    #[cfg(feature = "alert-webhook")]
    pub fn webhook(endpoint: &str, bearer: Option<onrush_core::Secret>) -> Result<Self>
    where
        T: serde::Serialize + Sync,
    {
        let hook = Arc::new(crate::Webhook::new(endpoint, bearer)?);
        Ok(Self::new(move |event| {
            let hook = hook.clone();
            async move { hook.send(&event).await }
        }))
    }

    /// Try three times with five seconds per attempt. A timeout or panic
    /// counts as failure. Never include a callback's error text in logs.
    pub async fn send(&self, event: T) -> Result<()> {
        for delay in 0..3 {
            if delay > 0 {
                sleep(Duration::from_secs(delay)).await;
            }
            let callback = self.0.clone();
            let payload = event.clone();
            // The set cancels an unfinished callback on timeout or shutdown.
            let mut task = JoinSet::new();
            task.spawn(async move { callback(payload).await });
            if matches!(
                timeout(Duration::from_secs(5), task.join_next()).await,
                Ok(Some(Ok(Ok(()))))
            ) {
                return Ok(());
            }
        }
        Err(Error::internal("notification delivery failed"))
    }
}

impl Onrush {
    /// Deliver local `PubSub::emit` events in order. Each subscription gets
    /// its own bounded buffer. Slow receivers can miss events.
    pub fn subscribe<T: Clone + Send + 'static>(self, destination: Notifier<T>) -> Self {
        let hub = self.pubsub().clone();
        let event_type = std::any::type_name::<T>();
        self.service(service_fn(
            format!("subscription:{event_type}"),
            move || async move {
                let mut rx = hub.listen::<T>();
                let (stop, mut shutdown) = oneshot::channel();
                let mut worker = tokio::spawn(async move {
                    loop {
                        let event = tokio::select! {
                            biased;
                            _ = &mut shutdown => break,
                            result = rx.recv() => result,
                        };
                        match event {
                            Ok(value) => {
                                if destination.send(value).await.is_err() {
                                    tracing::error!(event_type, "event delivery failed");
                                }
                            }
                            Err(RecvError::Lagged(skipped)) => {
                                tracing::warn!(event_type, skipped, "event subscriber fell behind")
                            }
                            Err(RecvError::Closed) => break,
                        }
                    }
                });
                Ok(move |deadline| async move {
                    // Finish the in-flight delivery, then unsubscribe.
                    let _ = stop.send(());
                    if timeout(deadline, &mut worker).await.is_err() {
                        worker.abort();
                        let _ = worker.await;
                    }
                })
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[tokio::test]
    async fn subscriber_retries_in_order_and_stops_with_the_app() -> Result<()> {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let log = attempts.clone();
        let app = Onrush::stateless(onrush_core::Config::for_test())
            .await?
            .subscribe(Notifier::new(move |id: u32| {
                let attempts = log.clone();
                async move {
                    let mut attempts = attempts.lock().unwrap();
                    attempts.push(id);
                    if attempts.len() == 1 {
                        return Err(Error::internal("try again"));
                    }
                    Ok(())
                }
            }))
            .start_services();
        let hub = app.pubsub().clone();
        let sender = hub.clone();
        let seen = attempts.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(Error::internal)?;
        // The shutdown signal can be polled before any service starts.
        // Emit from the next service to exercise the real startup order.
        let app = app.service(service_fn("producer", move || async move {
            assert_eq!(sender.emit(7_u32), 1);
            sender.emit(8_u32);
            Ok(|_| async {})
        }));
        timeout(
            Duration::from_secs(8),
            app.serve_on(listener, axum::Router::new(), |r| r, async move {
                while seen.lock().unwrap().len() < 3 {
                    sleep(Duration::from_millis(10)).await;
                }
            }),
        )
        .await
        .unwrap()?;
        assert_eq!(*attempts.lock().unwrap(), [7, 7, 8]);
        assert_eq!(hub.emit(9_u32), 0);
        Ok(())
    }
}
