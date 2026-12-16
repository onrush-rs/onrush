//! Background services: long-lived work (a job runner, a mail transport, a cluster
//! node) that starts with the server and drains after it.
//!
//! The traits live here, below `onrush-web`, so extension crates that cannot depend
//! on the web layer (`onrush-jobs`, `onrush-cluster`) can implement them directly.
//! Register a service with `Onrush::service` in `onrush-web`; `serve` starts services
//! in registration order once the app has booted and shuts them down in reverse order
//! after the HTTP drain, each within its own deadline.
//!
//! ```
//! use std::time::Duration;
//! use onrush_core::service::{BoxFuture, RunningService, Service};
//!
//! struct Ticker;
//! struct RunningTicker;
//!
//! impl Service for Ticker {
//!     fn name(&self) -> &str { "ticker" }
//!     fn start(self: Box<Self>) -> BoxFuture<'static, onrush_core::Result<Box<dyn RunningService>>> {
//!         Box::pin(async { Ok(Box::new(RunningTicker) as Box<dyn RunningService>) })
//!     }
//! }
//! impl RunningService for RunningTicker {
//!     fn shutdown(self: Box<Self>, _deadline: Duration) -> BoxFuture<'static, ()> {
//!         Box::pin(async {})
//!     }
//! }
//! ```

use std::any::{Any, TypeId};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::{Error, Result};

/// A boxed, sendable future (what the object-safe service traits return).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Read access to the values that an app attached to its state with `manage`.
///
/// `AppState` in `onrush-web` implements it. A crate that cannot depend on the web layer
/// (`onrush-jobs`) reads managed values through a [`StateHandle`] instead.
pub trait StateLookup: Send + Sync + 'static {
    /// The managed value of type `id`, or `None`.
    fn lookup(&self, id: TypeId) -> Option<&(dyn Any + Send + Sync)>;
}

/// A cheap, cloneable handle on the app's managed values (`Onrush::manage`).
///
/// `Onrush::serve` hands one to every [`Service`] through [`Service::attach_state`]. The
/// job runner keeps it and gives it to each job as `JobContext::get`.
#[derive(Clone)]
pub struct StateHandle(Arc<dyn StateLookup>);

impl StateHandle {
    /// Wrap a state in a handle.
    pub fn new(state: impl StateLookup) -> Self {
        Self(Arc::new(state))
    }

    /// The managed value of type `T`, or `None` when the app did not manage one.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.0
            .lookup(TypeId::of::<T>())
            .and_then(|value| value.downcast_ref::<T>())
    }

    /// Like [`get`](Self::get), with an error that names the type.
    ///
    /// # Errors
    ///
    /// A `500` when the app did not manage a `T`.
    pub fn require<T: Send + Sync + 'static>(&self) -> Result<&T> {
        self.get::<T>().ok_or_else(|| {
            Error::internal(format!(
                "the app state has no managed `{}`: attach it with `Onrush::manage` at boot",
                std::any::type_name::<T>()
            ))
        })
    }
}

impl std::fmt::Debug for StateHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StateHandle(..)")
    }
}

/// Work that runs for the life of the server. Started once, by `serve`, after boot.
pub trait Service: Send + 'static {
    /// A short name for logs (`jobs`, `cluster`, ...).
    fn name(&self) -> &str;

    /// Whether this service has anything to run. A service that is configured off
    /// (a cluster node with `enabled: false`) returns `false`: `serve` then skips it
    /// and logs at debug that it is disabled, instead of announcing a started service.
    fn enabled(&self) -> bool {
        true
    }

    /// Receive the app's managed values. `serve` calls this once, before [`start`](Self::start).
    ///
    /// The default ignores them. A service that runs app code (the job runner) keeps the handle.
    fn attach_state(&mut self, _state: StateHandle) {}

    /// Start the service. An `Err` aborts the boot: services already started are shut
    /// down again and `serve` returns the error.
    ///
    /// The future must be cancel-safe: a shutdown signal that arrives while it is still
    /// running drops it, so whatever it acquired must be released on drop.
    fn start(self: Box<Self>) -> BoxFuture<'static, Result<Box<dyn RunningService>>>;
}

/// A started [`Service`], held by the server until it stops.
pub trait RunningService: Send + 'static {
    /// Stop, finishing in-flight work if it can within `deadline`. The server also
    /// enforces the deadline from outside: a shutdown that overruns it is dropped.
    fn shutdown(self: Box<Self>, deadline: Duration) -> BoxFuture<'static, ()>;
}

/// A [`Service`] built from closures, for work that has no type of its own.
/// `start` produces the shutdown closure.
pub struct FnService<S> {
    name: String,
    start: S,
}

/// See [`FnService`]: `start` runs once and returns what to run at shutdown.
pub fn service_fn<S, F, D, DF>(name: impl Into<String>, start: S) -> FnService<S>
where
    S: FnOnce() -> F + Send + 'static,
    F: Future<Output = Result<D>> + Send + 'static,
    D: FnOnce(Duration) -> DF + Send + 'static,
    DF: Future<Output = ()> + Send + 'static,
{
    FnService {
        name: name.into(),
        start,
    }
}

impl<S, F, D, DF> Service for FnService<S>
where
    S: FnOnce() -> F + Send + 'static,
    F: Future<Output = Result<D>> + Send + 'static,
    D: FnOnce(Duration) -> DF + Send + 'static,
    DF: Future<Output = ()> + Send + 'static,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn start(self: Box<Self>) -> BoxFuture<'static, Result<Box<dyn RunningService>>> {
        Box::pin(async move {
            let stop = (self.start)().await?;
            Ok(Box::new(FnRunning(stop)) as Box<dyn RunningService>)
        })
    }
}

struct FnRunning<D>(D);

impl<D, DF> RunningService for FnRunning<D>
where
    D: FnOnce(Duration) -> DF + Send + 'static,
    DF: Future<Output = ()> + Send + 'static,
{
    fn shutdown(self: Box<Self>, deadline: Duration) -> BoxFuture<'static, ()> {
        Box::pin((self.0)(deadline))
    }
}
