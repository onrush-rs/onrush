//! Count Toasty statements at the call site without collecting SQL or parameters.
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tracing::{
    Subscriber,
    instrument::WithSubscriber,
    span::{Attributes, Id},
};
use tracing_subscriber::{Layer, prelude::*};

struct Counter(Arc<AtomicUsize>);

impl<S: Subscriber> Layer<S> for Counter {
    fn on_new_span(
        &self,
        span: &Attributes<'_>,
        _: &Id,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        // The driver runs on another task. Count the caller's span exactly once.
        if span.metadata().target() == "toasty::query" && span.metadata().name() == "query" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Return the output and the number of Toasty statements submitted while polling
/// this future. Includes writes and raw SQL. A driver can split one statement into multiple calls.
/// The temporary tracing subscriber replaces the caller's for this scope.
/// Separately spawned tasks and nested counters have their own scope.
pub async fn count_queries<F: Future>(work: F) -> (F::Output, usize) {
    assert!(
        tracing::level_filters::STATIC_MAX_LEVEL >= tracing::Level::DEBUG,
        "query budgets require DEBUG tracing at compile time"
    );
    let count = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(Counter(count.clone()));
    let output = work.with_subscriber(subscriber).await;
    (output, count.load(Ordering::Relaxed))
}

/// Run an operation and return its output. Panics if the statement count
/// exceeds the budget. Warm up sessions and create fixtures outside the scope.
pub async fn assert_queries<F: Future>(max: usize, work: F) -> F::Output {
    let (result, count) = count_queries(work).await;
    assert!(
        count <= max,
        "query budget exceeded: {count} statements, maximum {max}"
    );
    result
}
