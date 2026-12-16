//! The seam `onrush-admin` mounts the derived [`crud`](crate::crud) engine through.
//!
//! Not for applications. An application uses `onrush-admin`, which owns the gate, the actor
//! picker and the audit trail. This module only lets that crate do two things:
//!
//! - admit a request before the engine page runs (the [`AdminGuard`]);
//! - make every engine call run as one explicit actor (the [`AdminSeat`]).
//!
//! A seat can never hold [`Actor::System`]: [`AdminSeat::new`] refuses it.

use std::sync::Arc;

use axum::http::request::Parts;
use axum::response::Response;
use onrush_core::{Actor, Error, Result};
use serde_json::Value;

#[doc(hidden)]
pub use crate::references::admin_user_labels;
use crate::session::Session;
use crate::state::AppState;

/// Who a request really is, who it acts as, and the chrome the admin pages show.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct AdminSeat {
    real: Actor,
    acting: Actor,
    chrome: Arc<Value>,
}

impl AdminSeat {
    /// Build a seat. `System` is refused for both actors: the admin never acts as it.
    pub fn new(real: Actor, acting: Actor, chrome: Value) -> Result<Self> {
        if matches!(real, Actor::System) || matches!(acting, Actor::System) {
            return Err(Error::internal(
                "an admin seat cannot hold the System actor: the admin acts as a user or as Anonymous",
            ));
        }
        Ok(Self {
            real,
            acting,
            chrome: Arc::new(chrome),
        })
    }

    /// The actor of the signed-in session (revocation-checked).
    pub fn real(&self) -> Actor {
        self.real
    }

    /// The actor every read and write of this request runs as.
    pub fn acting(&self) -> Actor {
        self.acting
    }

    /// Whether the request acts as someone other than the session actor.
    pub fn impersonating(&self) -> bool {
        self.real != self.acting
    }

    pub(crate) fn chrome(&self) -> Value {
        (*self.chrome).clone()
    }
}

/// Admits a request to an admin route and says which actor it acts as.
#[doc(hidden)]
#[async_trait::async_trait]
pub trait AdminGuard: Send + Sync + 'static {
    /// `Ok(seat)` to run the page, `Err(response)` to answer instead (a gate refusal).
    async fn admit(
        &self,
        parts: &mut Parts,
        state: &AppState,
        session: &Session,
    ) -> std::result::Result<AdminSeat, Response>;
}

/// A route-layer `Extension` that marks a route as an admin route.
#[doc(hidden)]
#[derive(Clone)]
pub struct AdminMarker(pub Arc<dyn AdminGuard>);
