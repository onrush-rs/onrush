//! Where the roles and claims of an actor come from.
//!
//! An [`Actor`] carries [`Claims`]: the role names and the typed claims of a user (the shops of
//! a manager). The app registers one **claims source** on its repo. The source reads them from
//! the database, so a change takes effect for the next request. A sync `#[policy]` then asks
//! [`Actor::has_role`] or [`Actor::claims_of`], and the rule holds for every edge, job and seed.
//!
//! ```
//! use onrush::prelude::*;
//!
//! #[onrush::resource]
//! struct Staff {
//!     #[key] #[auto] id: Uuid,
//!     #[rush(required)] name: String,
//!     // Server-only: no form or API call can set it.
//!     #[rush(readonly)] role: String,
//! }
//!
//! # async fn demo() -> Result<()> {
//! let repo = Repo::builder()
//!     .register::<Staff>()
//!     // One call: the roles of a user are the words of its `role` column.
//!     .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()))
//!     .connect("sqlite::memory:")
//!     .await?;
//! # repo.sync_schema().await?;
//! let boss = repo
//!     .create_with::<Staff>(Staff::changeset(&Default::default())
//!         .put(Staff::NAME, "Ann")
//!         .put(Staff::ROLE, "manager"))
//!     .await?;
//! let actor = repo.resolve_actor(Actor::user(boss.id)).await?;
//! assert!(actor.has_role("manager"));
//! // A typed claim is added with `Claims::with(KEY, value)`: see `ClaimKey`.
//! # Ok(())
//! # }
//! # fn main() {}
//! ```

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use onrush_core::{Actor, AnyId, Claims, Result};

use crate::repo::Repo;
use crate::resource::Resource;

type ClaimsFuture = Pin<Box<dyn Future<Output = Result<Claims>> + Send>>;

/// The registered claims source: `(repo, user id) -> claims`.
#[derive(Clone)]
pub(crate) struct ClaimsSource(Arc<dyn Fn(Repo, AnyId) -> ClaimsFuture + Send + Sync>);

impl ClaimsSource {
    /// A source that reads the user row of model `U` and maps it with `read`.
    pub(crate) fn from_model<U: Resource>(read: fn(&U) -> Claims) -> Self {
        ClaimsSource(Arc::new(move |repo, id| {
            Box::pin(async move {
                // A user id of the other kind than the model key has no row, so no role.
                let Ok(key) = <U::Id as TryFrom<AnyId>>::try_from(id) else {
                    return Ok(Claims::none());
                };
                Ok(match repo.fetch::<U>(key).await? {
                    Some(user) => read(&user),
                    None => Claims::none(),
                })
            })
        }))
    }

    /// A source that is an async closure of the app.
    pub(crate) fn from_fn<F, Fut>(resolve: F) -> Self
    where
        F: Fn(Repo, AnyId) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Claims>> + Send + 'static,
    {
        ClaimsSource(Arc::new(move |repo, id| Box::pin(resolve(repo, id))))
    }
}

impl Repo {
    /// Whether a claims source is registered ([`RepoBuilder::claims_from`](crate::RepoBuilder::claims_from)).
    pub fn has_claims_source(&self) -> bool {
        self.claims.is_some()
    }

    /// The name of the model of the users, when the app named it
    /// ([`RepoBuilder::actor_model`](crate::RepoBuilder::actor_model), or `claims_from`).
    pub fn actor_model_name(&self) -> Option<&'static str> {
        self.actor_model
    }

    /// The claims of user `id`, read from the database now. Without a registered claims source
    /// this is an error: the app declared no roles.
    pub async fn claims_for(&self, id: impl Into<AnyId>) -> Result<Claims> {
        let Some(source) = &self.claims else {
            return Err(onrush_core::Error::internal(
                "no claims source: register one with `Repo::builder().claims_from::<User>(|user| ..)` \
                 (or `claims_with`) to give actors roles",
            ));
        };
        (source.0)(self.clone(), id.into()).await
    }

    /// `actor` with its claims resolved from the database.
    ///
    /// A user actor whose claims are still unresolved gets them from the claims source. Any other
    /// actor, and a user that already has claims, comes back unchanged. Without a claims source
    /// the actor also comes back unchanged. Each request edge calls this once (`conn.actor()`,
    /// the JSON and MCP edges, the live socket). Call it yourself for an actor that you build in a
    /// job or a test with `Actor::user(id)`.
    ///
    /// ```
    /// # use onrush::prelude::*;
    /// # async fn demo(repo: Repo, user_id: Uuid) -> Result<()> {
    /// let actor = repo.resolve_actor(Actor::user(user_id)).await?;
    /// let scoped = repo.as_actor(actor);
    /// # let _ = scoped;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn resolve_actor(&self, actor: Actor) -> Result<Actor> {
        match (&actor, &self.claims) {
            (Actor::User { id, .. }, Some(source)) if actor.claims_unresolved() => {
                let claims = (source.0)(self.clone(), *id).await?;
                Ok(actor.with_claims(claims))
            }
            _ => Ok(actor),
        }
    }

    /// [`resolve_actor`](Self::resolve_actor) for the edges, which have no way to return an
    /// error. A failed read logs and gives the actor **empty** claims: it holds no role, so a
    /// role rule refuses it (fail closed).
    pub async fn resolve_actor_or_closed(&self, actor: Actor) -> Actor {
        match self.resolve_actor(actor).await {
            Ok(resolved) => resolved,
            Err(error) => {
                tracing::error!(%error, "could not resolve the claims of an actor; it holds no role");
                actor.with_claims(Claims::none())
            }
        }
    }
}
