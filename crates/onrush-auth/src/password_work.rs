//! Bounded CPU admission for request-time password work.
use onrush_core::{Error, Result};
use std::sync::{Arc, OnceLock};
use tokio::sync::Semaphore;

/// A bounded password CPU pool. Admission has a fixed bound, including waiting callers. The permit moves into the blocking closure, so cancelling the
/// HTTP future cannot release capacity while Argon2 still runs.
#[derive(Clone)]
pub struct PasswordWork {
    slots: Arc<Semaphore>,
    admission: Arc<Semaphore>,
}
impl PasswordWork {
    /// Limit running or scheduled blocking jobs to `concurrency` (minimum one).
    pub fn new(concurrency: usize) -> Self {
        Self::with_queue(concurrency, 0)
    }
    /// Bound active jobs and waiting callers separately. Cancellation of waiting
    /// work frees its queue slot; running work retains both permits until done.
    pub fn with_queue(concurrency: usize, queued: usize) -> Self {
        let concurrency = concurrency.max(1);
        Self {
            slots: Arc::new(Semaphore::new(concurrency)),
            admission: Arc::new(Semaphore::new(concurrency.saturating_add(queued))),
        }
    }
    /// A pool that refuses every job with a `503`, as a full pool does. For tests that check
    /// where a caller hashes. Not public API.
    #[doc(hidden)]
    pub fn closed() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(0)),
            admission: Arc::new(Semaphore::new(0)),
        }
    }
    /// Process-wide default: two CPU jobs and at most 128 queued callers.
    pub fn shared() -> &'static Self {
        static POOL: OnceLock<PasswordWork> = OnceLock::new();
        POOL.get_or_init(|| Self::with_queue(2, 128))
    }
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let admission =
            self.admission.clone().try_acquire_owned().map_err(|_| {
                Error::ServiceUnavailable("password service busy; retry later".into())
            })?;
        let permit = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::internal("password service closed"))?;
        tokio::task::spawn_blocking(move || {
            let _admission = admission;
            let _permit = permit;
            work()
        })
        .await
        .map_err(|_| Error::internal("password worker failed"))?
    }
    /// Hash a password off the async worker, subject to immediate admission.
    pub async fn hash(&self, plain: &str) -> Result<String> {
        let plain = plain.to_owned();
        self.run(move || super::hash_password(&plain)).await
    }
    /// Verify a password off the async worker, subject to immediate admission.
    pub async fn verify(&self, plain: &str, hash: &str) -> Result<bool> {
        let (plain, hash) = (plain.to_owned(), hash.to_owned());
        self.run(move || Ok(super::verify_password(&plain, &hash)))
            .await
    }
}
/// Request-safe hashing using the shared bounded pool.
pub async fn hash_password_async(plain: &str) -> Result<String> {
    PasswordWork::shared().hash(plain).await
}
/// Request-safe verification using the shared bounded pool.
pub async fn verify_password_async(plain: &str, hash: &str) -> Result<bool> {
    PasswordWork::shared().verify(plain, hash).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cancellation_keeps_cpu_permit_until_work_finishes() {
        let pool = PasswordWork::new(1);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let cloned = pool.clone();
        let task = tokio::spawn(async move {
            cloned
                .run(move || {
                    started_tx.send(()).unwrap();
                    finish_rx.recv().unwrap();
                    Ok(())
                })
                .await
        });
        started_rx.await.unwrap();
        task.abort();
        assert!(pool.run(|| Ok(())).await.is_err());
        // Timers remain responsive while the CPU slot is occupied.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        finish_tx.send(()).unwrap();
        // A loaded CI runner can take well over 100 ms to wake the blocking
        // thread, so wait on a deadline, not on a count of short sleeps.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if pool.run(|| Ok(())).await.is_ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("worker did not release admission after completion");
    }
}
