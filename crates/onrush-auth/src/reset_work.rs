//! Bounded, best-effort reset delivery independent of the HTTP response.
use crate::RateLimiter;
use std::{future::Future, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

/// Reset admission and delivery workers. Each submitted identity gets the same
/// policy whether or not an account exists. No waiting queue: at most `capacity`
/// jobs may be active. Delivery is best effort, not durable; a crash, timeout,
/// overload or transport failure can lose a request. Use a durable jobs backend
/// when delivery must survive restart. The HTTP response must remain uniform.
#[derive(Clone)]
pub struct ResetWork {
    limiter: RateLimiter,
    slots: Arc<Semaphore>,
    deadline: Duration,
}
impl Default for ResetWork {
    fn default() -> Self {
        Self::new(
            32,
            RateLimiter::new(3, Duration::from_secs(3600)),
            Duration::from_secs(15),
        )
    }
}
impl ResetWork {
    pub fn new(capacity: usize, limiter: RateLimiter, deadline: Duration) -> Self {
        Self {
            limiter,
            slots: Arc::new(Semaphore::new(capacity.max(1))),
            deadline,
        }
    }
    /// Admit and detach the entire account lookup/token/mail workflow. Return
    /// value is for metrics only and must never change the public response.
    pub fn submit(
        &self,
        identity: &str,
        work: impl Future<Output = onrush_core::Result<()>> + Send + 'static,
    ) -> bool {
        if identity.len() > 1024 || !self.limiter.try_attempt(identity) {
            return false;
        }
        let Ok(permit) = self.slots.clone().try_acquire_owned() else {
            return false;
        };
        let deadline = self.deadline;
        tokio::spawn(async move {
            let _permit = permit;
            match tokio::time::timeout(deadline, work).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!(error = %err, "password reset delivery failed"),
                Err(_) => tracing::warn!("password reset delivery timed out"),
            }
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn reset_admission_is_bounded_for_all_identities() {
        let work = ResetWork::new(
            1,
            RateLimiter::new(1, Duration::from_secs(60)),
            Duration::from_secs(60),
        );
        let (done, wait) = tokio::sync::oneshot::channel();
        assert!(work.submit("exists@example.com", async {
            wait.await.unwrap();
            Ok(())
        }));
        assert!(!work.submit("exists@example.com", async { Ok(()) }));
        assert!(!work.submit("unknown@example.com", async { Ok(()) }));
        done.send(()).unwrap();
    }
}
