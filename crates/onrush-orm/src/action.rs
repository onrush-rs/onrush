//! Uniform action dispatch — running a resource action *by name* (ADR 0001, Phase B).
//!
//! Extensions describe a resource's actions from its [`ResourceSchema`](crate::ResourceSchema);
//! [`Actions::run`] is the matching execution side: give it an action name and an
//! [`ActionCall`], get an [`ActionOutput`]. The standard CRUD actions are handled by a
//! provided default (it just calls the [`Repo`]); the typed actions that `#[onrush::actions]`
//! declares go through the typed engine.
//!
//! This is what lets a *generic* caller (an MCP tool, an admin) invoke
//! "action X on resource R" without hard-coding each one.

use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;

use onrush_core::{Action, Actor, AnyId, Error, Result, Secret};

use crate::input::{ActionInput, ErasedInput, InputParams};

use crate::changeset::{Changeset, RawChangeset};
use crate::field::{FieldRef, ReadValue};
use crate::parent::ParentGuard;
use crate::repo::{ActorRepo, Repo};
use crate::resource::{ActionSpec, Resource};
use crate::tx::{ScopedTx, TxRepo};
use crate::value::Value;

/// The input to an action: an optional record id (for member actions like `show`,
/// `update`, `destroy`, and custom member actions) and the string params the changeset
/// casts (for `create`/`update`).
///
/// `K` is the resource's key type ([`Resource::Id`]); it defaults to `i64`, so an i64
/// app writes plain `ActionCall` everywhere. [`Actions::run`] takes
/// `ActionCall<Self::Id>`.
#[derive(Clone)]
pub struct ActionCall<K = i64> {
    /// The target record id, for member actions.
    pub id: Option<K>,
    /// Attribute params (same shape HTML forms and JSON writes produce).
    pub params: BTreeMap<String, String>,
}

// Manual: the params can hold a secret (a password), so `Debug` prints the keys only.
impl<K: std::fmt::Debug> std::fmt::Debug for ActionCall<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionCall")
            .field("id", &self.id)
            .field("params", &self.params.keys().collect::<Vec<_>>())
            .finish()
    }
}

// Manual: a derive would demand `K: Default`, which no id type satisfies.
impl<K> Default for ActionCall<K> {
    fn default() -> Self {
        Self {
            id: None,
            params: BTreeMap::new(),
        }
    }
}

impl<K> ActionCall<K> {
    /// An empty input.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the target record id.
    pub fn id(mut self, id: K) -> Self {
        self.id = Some(id);
        self
    }

    /// Set the attribute params.
    pub fn params(mut self, params: BTreeMap<String, String>) -> Self {
        self.params = params;
        self
    }
}

impl<K> ActionCall<K> {
    /// Zero the values of the secret input fields of `spec` (see [`ActionSpec::scrub_secrets`]).
    /// The keys stay, so the keys-only `Debug` still shows what was sent. Returns the number of
    /// values zeroed.
    ///
    /// The engine calls this on every call that it owns, when the run ends, on success and on
    /// error. A caller that keeps its own copy of the params (a form map, a JSON value)
    /// calls [`ActionSpec::scrub_secrets`] on it for the same reason.
    pub fn scrub_secrets(&mut self, spec: &ActionSpec) -> usize {
        spec.scrub_secrets(&mut self.params)
    }
}

/// Zero the secret inputs of the typed action `action`, if it has any.
fn scrub_call<R: Actions>(action: &str, input: &mut ActionCall<R::Id>) {
    if let Some(spec) = R::__typed_specs().iter().find(|s| s.name == action) {
        input.scrub_secrets(spec);
    }
}

/// The result of running an action, mirroring [`ActionSpec::returns`](crate::ActionSpec).
pub enum ActionOutput<R> {
    /// A single record (create/show/update and most custom actions).
    Record(R),
    /// A list of records (list).
    Collection(Vec<R>),
    /// No value (destroy).
    Unit,
}

/// Run a resource's actions by name. Implemented for every `#[derive(Resource)]` type
/// (the derive emits the impl, with the CRUD default and the typed actions). Do not write
/// this impl by hand.
pub trait Actions: Resource + Sized {
    /// Run `action` against `repo`. The standard CRUD names and the typed actions are
    /// handled here. Any other name is a 404.
    fn run(
        repo: &Repo,
        action: &str,
        input: ActionCall<Self::Id>,
    ) -> impl Future<Output = Result<ActionOutput<Self>>> + Send {
        async move {
            if is_typed::<Self>(action) {
                // The trusted path (no actor in hand): `System`. Edges that carry a caller
                // use `run_as`, which scopes and authorizes first.
                return run_typed_input::<Self>(
                    repo,
                    &Actor::System,
                    &Actor::System,
                    action,
                    input,
                )
                .await;
            }
            match action {
                "create" => Ok(ActionOutput::Record(
                    repo.create::<Self>(&input.params).await?,
                )),
                "list" => Ok(ActionOutput::Collection(repo.list::<Self>().await?)),
                "show" => {
                    let id = input
                        .id
                        .ok_or_else(|| Error::bad_request("`show` requires an id"))?;
                    Ok(ActionOutput::Record(repo.fetch_or_404::<Self>(id).await?))
                }
                "update" => {
                    let id = input
                        .id
                        .ok_or_else(|| Error::bad_request("`update` requires an id"))?;
                    Ok(ActionOutput::Record(
                        repo.update::<Self>(id, &input.params).await?,
                    ))
                }
                "destroy" => {
                    let id = input
                        .id
                        .ok_or_else(|| Error::bad_request("`destroy` requires an id"))?;
                    if repo.destroy::<Self>(id).await? {
                        Ok(ActionOutput::Unit)
                    } else {
                        Err(Error::not_found("record not found"))
                    }
                }
                other => Err(Error::not_found(format!("unknown action `{other}`"))),
            }
        }
    }

    /// Run `action` on behalf of `actor`, enforcing the resource's own authorization.
    ///
    /// This is the actor-aware sibling of [`run`](Actions::run), used by the JSON and AI
    /// edges so a resource that declares its policy (via `#[rush(actor)]` or `#[policy]`) is gated
    /// consistently for every caller:
    /// - **actor-aware** resources route through [`Repo::as_actor`] — ownership is enforced
    ///   and reads are owner-scoped, so the edge needs no separate `Policy`;
    /// - everything else falls back to [`run`](Actions::run) unchanged, leaving the edge's
    ///   own policy in charge.
    ///
    /// Actions declared with `#[onrush::actions]` are the exception: they are dispatched
    /// through the typed engine ([`Repo::run`]), which scopes, authorizes and validates.
    fn run_as(
        repo: &Repo,
        actor: Actor,
        action: &str,
        input: ActionCall<Self::Id>,
    ) -> impl Future<Output = Result<ActionOutput<Self>>> + Send {
        async move {
            if Self::RUSH_PARENT.is_some() && !actor.is_system() {
                // Refused by the data layer too; said here with the way out.
                return repo.as_actor(actor).run_scoped::<Self>(action, input).await;
            }
            if !Self::rush_actor_aware() {
                if actor.is_system() {
                    return Self::run(repo, action, input).await;
                }
                // Trusted for the resource, but a key that the caller sends must still name a
                // row that the caller can read (ADR 0015).
                return repo.trusted_as(actor).run_call::<Self>(action, input).await;
            }
            repo.as_actor(actor).run_scoped::<Self>(action, input).await
        }
    }

    /// The typed actions declared with `#[onrush::actions]` on this resource. The derive
    /// overrides this (through an autoref probe); not public API.
    #[doc(hidden)]
    fn __typed_specs() -> &'static [ActionSpec] {
        &[]
    }

    /// Build the changeset of typed action `name` against the stored record. `None` when
    /// the resource declares no such action. Overridden by the derive; not public API.
    #[doc(hidden)]
    #[allow(clippy::manual_async_fn)]
    fn __typed_build<'a>(
        record: &'a Self,
        name: &'a str,
        ctx: &'a ActionContext<'_, '_>,
    ) -> impl Future<Output = Option<Result<RawChangeset>>> + Send + 'a {
        async move {
            let _ = (record, name, ctx);
            None
        }
    }

    /// Run the `prepare` function of typed action `name`, before the transaction opens.
    /// `Ok(None)` when it declares none. Overridden by the derive; not public API.
    #[doc(hidden)]
    #[allow(clippy::manual_async_fn)]
    fn __typed_prepare<'a>(
        name: &'a str,
        ctx: &'a PrepareContext<'_>,
    ) -> impl Future<Output = Result<Option<Prepared>>> + Send + 'a {
        async move {
            let _ = (name, ctx);
            Ok(None)
        }
    }

    /// Build the changeset of collection action `name` (no stored record). `None` when the
    /// resource declares no such action. Overridden by the derive; not public API.
    #[doc(hidden)]
    #[allow(clippy::manual_async_fn)]
    fn __typed_build_collection<'a>(
        name: &'a str,
        ctx: &'a ActionContext<'_, '_>,
    ) -> impl Future<Output = Option<Result<RawChangeset>>> + Send + 'a {
        async move {
            let _ = (name, ctx);
            None
        }
    }
}

// ---------------------------------------------------------------------------------------
// Typed actions (`#[onrush::actions]`)
// ---------------------------------------------------------------------------------------

/// A typed handle to one declared action: `Post::ACTION_PUBLISH`. `#[onrush::actions]`
/// emits one const per `#[action]` fn, in their own `ACTION_` namespace so an action can
/// never collide with a field's `Post::PUBLISHED` handle. Run it with
/// [`Repo::run`]/[`ActorRepo::run`].
///
/// `I` is the input struct of the action (`#[derive(ActionInput)]`), or `()` for an action
/// with no input struct. The handle carries it so that [`ActorRepo::run_with`] checks the
/// value that you pass against the action at compile time.
pub struct ActionRef<R, I = ()> {
    name: &'static str,
    edges: crate::resource::Edges,
    many: bool,
    _resource: PhantomData<fn() -> (R, I)>,
}

impl<R> ActionRef<R, ()> {
    /// Generated code calls this; build handles through `#[onrush::actions]`.
    #[doc(hidden)]
    pub const fn new(name: &'static str) -> Self {
        Self::with_edges(name, crate::resource::Edges::ALL)
    }

    /// Generated code calls this (with the action's `#[action(edges(..))]`); build handles
    /// through `#[onrush::actions]`.
    #[doc(hidden)]
    pub const fn with_edges(name: &'static str, edges: crate::resource::Edges) -> Self {
        Self {
            name,
            edges,
            many: false,
            _resource: PhantomData,
        }
    }

    /// Generated code calls this with the input struct of the action; build handles through
    /// `#[onrush::actions]`.
    #[doc(hidden)]
    pub const fn with_input<I>(self) -> ActionRef<R, I> {
        ActionRef {
            name: self.name,
            edges: self.edges,
            many: self.many,
            _resource: PhantomData,
        }
    }
}

impl<R, I> ActionRef<R, I> {
    /// Generated code calls this with the `#[action(many)]` flag; build handles through
    /// `#[onrush::actions]`.
    #[doc(hidden)]
    pub const fn with_many(mut self, many: bool) -> Self {
        self.many = many;
        self
    }

    /// Whether the action is `#[action(many)]`. `const`, so `routes!` can check that a listed
    /// action carries the `many` marker exactly when it has a bulk route.
    pub const fn is_many(&self) -> bool {
        self.many
    }

    /// The edges this action is projected to ([`Edges::ALL`](crate::Edges::ALL) unless
    /// narrowed with `#[action(edges(..))]`). `const`, so `routes!` can refuse an action that
    /// leaves out `html` at compile time.
    pub const fn edges(&self) -> crate::resource::Edges {
        self.edges
    }

    /// The action's name, e.g. `"publish"`.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// Always `false`: a member action. `const`, so `routes!` can check that a listed action
    /// is the kind its `actions` list says.
    pub const fn is_collection(&self) -> bool {
        false
    }
}

// Manual impls: a derive would demand `R: Copy`/`R: Debug`.
impl<R, I> Clone for ActionRef<R, I> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R, I> Copy for ActionRef<R, I> {}
impl<R, I> std::fmt::Debug for ActionRef<R, I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ActionRef").field(&self.name).finish()
    }
}

/// A typed handle to one declared **collection action**: `Post::ACTION_DRAFT`, an action with no
/// receiver (`fn draft() -> Result<Changeset<Self>>`) that acts on the collection, not on a stored
/// row. `#[onrush::actions]` emits one const per such fn. Run it with
/// [`Repo::run_collection`]/[`ActorRepo::run_collection`]; a member handle ([`ActionRef`]) cannot
/// be passed where this goes, and vice versa.
///
/// `O` is what the action produces, chosen by the fn's return type through [`CollectionOutcome`]
/// (the resource itself for a `Changeset<Self>`, which creates one row).
///
/// `I` is the input struct of the action, or `()` (see [`ActionRef`]).
pub struct CollectionActionRef<R, O = R, I = ()> {
    name: &'static str,
    edges: crate::resource::Edges,
    _marker: PhantomData<fn(I) -> (R, O)>,
}

impl<R, O> CollectionActionRef<R, O, ()> {
    /// Generated code calls this (with the action's `#[action(edges(..))]`); build handles
    /// through `#[onrush::actions]`.
    #[doc(hidden)]
    pub const fn with_edges(name: &'static str, edges: crate::resource::Edges) -> Self {
        Self {
            name,
            edges,
            _marker: PhantomData,
        }
    }

    /// Generated code calls this with the input struct of the action; build handles through
    /// `#[onrush::actions]`.
    #[doc(hidden)]
    pub const fn with_input<I>(self) -> CollectionActionRef<R, O, I> {
        CollectionActionRef {
            name: self.name,
            edges: self.edges,
            _marker: PhantomData,
        }
    }
}

impl<R, O, I> CollectionActionRef<R, O, I> {
    /// The edges this action is projected to. `const`, so `routes!` can refuse an action that
    /// leaves out `html` at compile time.
    pub const fn edges(&self) -> crate::resource::Edges {
        self.edges
    }

    /// The action's name, e.g. `"draft"`.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// Always `true`: a collection action.
    pub const fn is_collection(&self) -> bool {
        true
    }

    /// Always `false`: `#[action(many)]` is for member actions.
    pub const fn is_many(&self) -> bool {
        false
    }
}

/// A member ([`ActionRef`]) or collection ([`CollectionActionRef`]) action handle, for a list
/// that mixes them: what `derived_resources` takes (`routes!` writes
/// `AnyActionRef::from(Post::ACTION_PUBLISH)` for each listed action).
pub enum AnyActionRef<R> {
    /// `POST {base}/{id}/{name}`.
    Member(ActionRef<R>),
    /// `POST {base}/{name}`.
    Collection(CollectionActionRef<R>),
}

impl<R> AnyActionRef<R> {
    /// The action's name.
    pub const fn name(&self) -> &'static str {
        match self {
            AnyActionRef::Member(a) => a.name(),
            AnyActionRef::Collection(a) => a.name(),
        }
    }

    /// The edges the action is projected to.
    pub const fn edges(&self) -> crate::resource::Edges {
        match self {
            AnyActionRef::Member(a) => a.edges(),
            AnyActionRef::Collection(a) => a.edges(),
        }
    }

    /// Whether this is a collection action.
    pub const fn is_collection(&self) -> bool {
        matches!(self, AnyActionRef::Collection(_))
    }

    /// Whether this is a member action marked `#[action(many)]`.
    pub const fn is_many(&self) -> bool {
        match self {
            AnyActionRef::Member(a) => a.is_many(),
            AnyActionRef::Collection(_) => false,
        }
    }
}

impl<R, I> From<ActionRef<R, I>> for AnyActionRef<R> {
    fn from(a: ActionRef<R, I>) -> Self {
        AnyActionRef::Member(ActionRef::with_edges(a.name, a.edges).with_many(a.many))
    }
}

impl<R, O, I> From<CollectionActionRef<R, O, I>> for AnyActionRef<R> {
    fn from(a: CollectionActionRef<R, O, I>) -> Self {
        AnyActionRef::Collection(CollectionActionRef::with_edges(a.name, a.edges))
    }
}

impl<R> Clone for AnyActionRef<R> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R> Copy for AnyActionRef<R> {}
impl<R> std::fmt::Debug for AnyActionRef<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AnyActionRef::Member(a) => a.fmt(f),
            AnyActionRef::Collection(a) => a.fmt(f),
        }
    }
}

impl<R, O, I> Clone for CollectionActionRef<R, O, I> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R, O, I> Copy for CollectionActionRef<R, O, I> {}
impl<R, O, I> std::fmt::Debug for CollectionActionRef<R, O, I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CollectionActionRef")
            .field(&self.name)
            .finish()
    }
}

/// The return type of a collection action picks what the engine does with it. Implemented for
/// `Changeset<R>` only (create one row of the resource itself, `Output = R`); later outcomes (a
/// changeset of another model, a bulk update) add impls without a new declaration form. Not public API: `#[onrush::actions]` names
/// it.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a collection action outcome",
    label = "a collection action returns `Result<Changeset<Self>>`",
    note = "a collection action (a `#[action]` fn with no `&self`) returns `Result<Changeset<Self>>`: the engine creates one record of the resource from it, through the same create path as `create_with`"
)]
pub trait CollectionOutcome<R> {
    /// What running the action yields.
    type Output;
    /// The changeset the engine creates from.
    fn into_raw(self) -> RawChangeset;
}

impl<R> CollectionOutcome<R> for Changeset<R> {
    type Output = R;
    fn into_raw(self) -> RawChangeset {
        Changeset::into_raw(self)
    }
}

/// What an `async` typed action gets besides the record: who is acting, the cast arguments,
/// and the transaction the write commits in.
///
/// ```ignore
/// #[action]
/// async fn log_and_bump(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
///     let mut tx = ctx.unscoped_tx().await;
///     tx.create_with::<AuditLog>(Changeset::new().put(AuditLog::NOTE, "bumped")).await?;
///     Ok(Changeset::new().put(Post::VIEWS, self.views + 1))
/// }
/// ```
///
/// Reads and queries through [`tx`](Self::tx) are scoped to the actor. Everything done through [`unscoped_tx`](Self::unscoped_tx) commits or rolls back together
/// with the action's own update: if the changeset fails validation, or a later step errors,
/// none of it persists. **It is not scoped to the actor**: only the record the action runs on
/// was fetched and authorized for [`actor`](Self::actor); a row read or written through the
/// transaction is not, so the action body is trusted code (see
/// [`unscoped_tx`](Self::unscoped_tx)).
///
/// **One guard at a time.** `ctx.tx()`, `ctx.unscoped_tx()` and the job verbs of `ctx` need the
/// transaction, and a live guard owns it. A second call while a guard is alive can never
/// succeed, so it fails at once: the action ends with a `500`, and the log says "Drop the
/// earlier guard first". It never waits. This is also true for two sibling futures of the body
/// (`join!`): take the guards one after the other. To read as the actor while you hold an
/// unscoped guard, call `tx.as_actor(*ctx.actor())` on that guard. To queue a job, call
/// `tx.enqueue(..)` on it.
///
/// In a **collection action** (no `&self`) no row was authorized before the body runs: only the
/// actor passed the action's gate. `tx` stays scoped; `unscoped_tx` reaches every row.
pub struct ActionContext<'a, 't> {
    actor: Actor,
    args: CastArgs,
    action: &'static str,
    prepared: Option<Prepared>,
    /// The parent the run is narrowed to (`ActorRepo::under`), for `parent_id`.
    parent: Option<ParentGuard>,
    /// The clock and the zone of the repo that opened the transaction (the time of the app).
    clock: onrush_core::Clock,
    time_zone: onrush_core::time::TimeZone,
    tx: tokio::sync::Mutex<&'a mut TxRepo<'t>>,
    /// `after_commit` callbacks that arrived while a guard held the transaction. `finish`
    /// moves them to the transaction.
    deferred: std::sync::Mutex<Vec<DeferredCallback>>,
    /// How many guards of `tx()` and `unscoped_tx()` the body holds now.
    body_guards: std::sync::atomic::AtomicUsize,
    /// The error of an accessor that asked for a second guard (see [`run_body`]).
    misuse: std::sync::Mutex<Option<String>>,
}

type DeferredCallback = Box<dyn FnOnce() + Send>;

/// Poll `body` (the action body) until it ends, or until an accessor of `ctx` records a misuse
/// (a second guard while one is alive). The accessor then stays pending for ever, so the body
/// cannot go on: the engine drops the body (its guards drop with it) and returns the recorded
/// text as a `500`. No panic and no unwind, so a `panic = "abort"` build ends the request too.
async fn run_body<T>(
    ctx: &ActionContext<'_, '_>,
    body: impl std::future::Future<Output = Option<Result<T>>>,
) -> Option<Result<T>> {
    use std::task::Poll;
    let mut body = std::pin::pin!(body);
    std::future::poll_fn(|cx| {
        let polled = body.as_mut().poll(cx);
        if let Some(message) = ctx.take_misuse() {
            return Poll::Ready(Some(Err(Error::internal(message))));
        }
        polled
    })
    .await
}

impl<'a, 't> ActionContext<'a, 't> {
    pub(crate) fn new(
        actor: Actor,
        args: CastArgs,
        action: &'static str,
        prepared: Option<Prepared>,
        parent: Option<&ParentGuard>,
        tx: &'a mut TxRepo<'t>,
    ) -> Self {
        Self {
            actor,
            args,
            action,
            prepared,
            parent: parent.cloned(),
            clock: tx.clock(),
            time_zone: tx.time_zone(),
            tx: tokio::sync::Mutex::new(tx),
            deferred: std::sync::Mutex::new(Vec::new()),
            body_guards: std::sync::atomic::AtomicUsize::new(0),
            misuse: std::sync::Mutex::new(None),
        }
    }

    /// End of the action body: hand the `after_commit` callbacks that waited for a free
    /// transaction to the transaction.
    pub(crate) fn finish(self) {
        let deferred = self
            .deferred
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = self.tx.into_inner();
        for callback in deferred {
            tx.after_commit(callback);
        }
    }

    /// The value the action's `prepare` function returned (`#[action(prepare = path)]`).
    ///
    /// The engine ran `prepare` before it opened the transaction, so slow work (a password hash)
    /// held no lock and no pooled connection. `T` is the type that `prepare` returned.
    ///
    /// # Errors
    ///
    /// A `500` that names the action and the types when the action declares no `prepare`, or when
    /// `prepare` returned another type than `T`. Both are bugs in the action.
    pub fn prepared<T: std::any::Any>(&self) -> Result<&T> {
        let Some(p) = &self.prepared else {
            return Err(Error::internal(format!(
                "action `{}` read a prepared `{}`, but it declares no `prepare` \
                 (`#[action(prepare = path)]`)",
                self.action,
                std::any::type_name::<T>()
            )));
        };
        p.value.downcast_ref::<T>().ok_or_else(|| {
            Error::internal(format!(
                "action `{}` read a prepared `{}`, but its `prepare` returned a `{}`",
                self.action,
                std::any::type_name::<T>(),
                p.type_name
            ))
        })
    }

    /// The clock of the app: the one that stamps `created_at`, `updated_at`, soft delete and the
    /// audit rows. It is the system clock, except in a test that set another
    /// (`Config::for_test()`; `client.set_time(..)`). Use it, never `SystemTime::now()`, so a
    /// test can move time.
    pub fn clock(&self) -> onrush_core::Clock {
        self.clock.clone()
    }

    /// Now, as Unix seconds, by [`clock`](Self::clock): the value of a `created_at` column.
    pub fn now(&self) -> i64 {
        self.clock.now_secs()
    }

    /// The time zone of the app (`RUSH_TIME_ZONE`), the same as `conn.time_zone()` in a handler.
    pub fn time_zone(&self) -> onrush_core::time::TimeZone {
        self.time_zone.clone()
    }

    /// The local day that holds now, in the zone of the app, by the clock of the app. The same
    /// as `conn.today()` in a handler: `ctx.today().range()` is "today's" epoch range.
    pub fn today(&self) -> onrush_core::time::LocalDay {
        self.time_zone.today_by(&self.clock)
    }

    /// Who is running the action ([`Actor::System`] for the trusted `Repo::run` path).
    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    /// The key of the parent `P` that this run is narrowed to, for an action of a
    /// `#[rush(parent)]` child. Every edge that runs a nested action sets it: the derived pages,
    /// the JSON nested mount and the MCP tools (from the parent id in the path or the call), and
    /// Rust code that runs `repo.as_actor(a).under::<P>(id).await?.run_collection(..)`. The
    /// parent was already read under the scope of the actor, so the key names a row that the
    /// actor may see. A collection action has no row of its own yet, so this is how it learns
    /// its parent. For a member action it is the parent of the row.
    ///
    /// # Errors
    ///
    /// A `500` when the action runs with no parent (a flat resource, or a trusted `Repo` run
    /// of a child), or under a parent of another type than `P`. Both are bugs in the action.
    pub fn parent_id<P: Resource>(&self) -> Result<P::Id> {
        let Some(g) = &self.parent else {
            return Err(Error::internal(format!(
                "action `{}` read its parent `{}`, but it runs with no parent: run a child \
                 action through `under::<{}>(id)` or a nested mount",
                self.action,
                P::resource_schema().name,
                P::resource_schema().name
            )));
        };
        if g.parent_type != std::any::TypeId::of::<P>() {
            return Err(Error::internal(format!(
                "action `{}` read its parent as `{}`, but it runs under a `{}`",
                self.action,
                P::resource_schema().name,
                g.parent
            )));
        }
        let any = match &g.fk {
            Value::Int(n) => AnyId::Int(*n),
            Value::Uuid(u) => AnyId::Uuid(*u),
            _ => {
                return Err(Error::internal(
                    "the parent key is neither an integer nor a uuid",
                ));
            }
        };
        P::Id::try_from(any).map_err(|e| Error::internal(e.to_string()))
    }

    /// One declared argument, cast and validated against the resource's per-field rules
    /// (`ctx.arg(Post::VIEWS)`). Holds only the fields named in `#[action(args(..))]`. `None`
    /// means the caller sent no value.
    ///
    /// In an action body, `#[onrush::actions]` checks a handle written as a path: a handle of
    /// another model, or one that `args(..)` does not declare, is a compile error.
    ///
    /// # Errors
    ///
    /// A `500` that names both models when the handle belongs to another model than the
    /// action's (a handle that the macro cannot see, such as a variable). It is a bug in the
    /// action.
    pub fn arg<R: Resource, T: ReadValue>(
        &self,
        field: FieldRef<R, T>,
    ) -> Result<Option<T::Inner>> {
        self.args.arg(self.action, field)
    }

    /// One declared argument that the action cannot run without (`ctx.required_arg(Post::VIEWS)?`).
    /// It is [`arg`](Self::arg) with the `None` turned into an error, so the body needs no
    /// `.ok_or_else(..)`. The engine refuses an absent or blank argument of a non-`Option`
    /// column with a `422` before the body runs, so for such a column this never fails.
    /// An `Option` column can be absent (also with `required`, because an action keeps the
    /// stored value of a field that the caller did not send): read it with `arg`.
    ///
    /// # Errors
    ///
    /// A `500` that names the action and the field when the argument has no value: an `Option`
    /// column that the caller did not send, or a handle that the action does not declare. The
    /// errors of [`arg`](Self::arg) apply too.
    pub fn required_arg<R: Resource, T: ReadValue>(
        &self,
        field: FieldRef<R, T>,
    ) -> Result<T::Inner> {
        self.args.required_arg(self.action, field)
    }

    /// The action's input struct (`#[derive(ActionInput)]`), cast and validated. The action
    /// fn gets the same value as its `input: &T` parameter; use this in code that has only the
    /// context.
    ///
    /// # Errors
    ///
    /// A `500` that names the action and both types when the action declares no input, or
    /// declares another type than `T`. Both are bugs in the action.
    pub fn input<T: crate::ActionInput>(&self) -> Result<&T> {
        self.args.input::<T>(self.action)
    }

    /// A secret field of the action's input struct by name (`None` when the action has no input
    /// or no `Secret` field of that name). Library code that works with any input struct reads
    /// a password or a token this way (`ctx.secret("password")`).
    pub fn secret(&self, name: &str) -> Option<&Secret> {
        self.args.secret(name)
    }

    /// The transaction the action's write commits in. Reads see its own uncommitted writes;
    /// writes roll back with it. Hold the guard only as long as needed.
    ///
    /// **Unscoped**, as the name says: a plain [`TxRepo`], not filtered to
    /// [`actor`](Self::actor)'s rows and not authorized. An action run with
    /// `repo.as_actor(user).run(..)` can read any owner's rows through it (and base its
    /// changeset on them) and write any row, the owner column included; the owner guard
    /// applies only to the changeset the action returns. Scope what it reads yourself
    /// (filter on `ctx.actor()`), or keep cross-row reads out of actions that run on behalf
    /// of a user.
    ///
    /// The guard is an [`UnscopedTx`](crate::UnscopedTx): it dereferences to `TxRepo`, so pass `&mut tx` where a
    /// `&mut TxRepo` is wanted. Use it when a write must skip the rules of the actor. To add a
    /// child row **as the actor**, use `ctx.tx().await.under::<P>(id).await?.create_with(..)`.
    ///
    /// The engine locks only the row the action runs on. A decision that rests on **another**
    /// row needs [`TxRepo::fetch_locked`], not `fetch`: without the lock, two callers read the
    /// same stock on PostgreSQL. SQLite serializes write transactions, so a missing lock passes
    /// every SQLite test. Run a race test on PostgreSQL.
    pub async fn unscoped_tx(&self) -> crate::UnscopedTx<'_, 'a, 't> {
        crate::UnscopedTx::new(self.lock_tx("unscoped_tx").await)
    }

    /// Whether the body holds a guard of `tx()` or `unscoped_tx()` now.
    fn body_holds_guard(&self) -> bool {
        self.body_guards.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    /// The lock on the action's transaction, for a guard that the body holds. One guard at a
    /// time. A guard that the same task still holds never drops, so a wait for a second one
    /// would never end. The call fails at once instead: it records the error and stays pending,
    /// and the engine ([`run_body`]) drops the body after that poll and returns a `500` that
    /// names the call and the fix. The accessors return a guard, not a `Result`, so the body
    /// cannot see the error itself.
    async fn lock_tx(&self, call: &'static str) -> crate::tx::ActionTxGuard<'_, 'a, 't> {
        let guard = match self.tx.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                if self.body_holds_guard() {
                    let message = self.guard_alive_message(call, "ctx");
                    tracing::error!(action = self.action, call, "{message}");
                    self.misuse
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get_or_insert(message);
                    return std::future::pending().await;
                }
                // A short hold of the context itself (a sibling future): wait.
                self.tx.lock().await
            }
        };
        crate::tx::ActionTxGuard::new(guard, Some(&self.body_guards))
    }

    /// The error that an accessor recorded for a second guard, once.
    fn take_misuse(&self) -> Option<String> {
        self.misuse
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// The text of the error for a call that needs the transaction while the body holds a guard.
    fn guard_alive_message(&self, call: &str, via: &str) -> String {
        format!(
            "`{via}.{call}(..)` in action `{}` needs the transaction of the action, but a guard \
             from `ctx.tx()` or `ctx.unscoped_tx()` is alive. Drop the earlier guard first \
             (`drop(tx)`), or use the guard that you hold: `tx.as_actor(actor)` for a scoped \
             read, `tx.enqueue(..)` for a job",
            self.action
        )
    }

    /// Run `callback` after the action's transaction has committed (see
    /// [`TxRepo::after_commit`]). A failed action, a refused changeset or a rolled-back
    /// `run_many` runs none. Use it for a side effect outside the database. For a job, call
    /// `ctx.enqueue(..)` from `onrush::jobs::ActionJobs`: the job row commits with the action.
    ///
    /// It works while a guard from [`tx`](Self::tx) or [`unscoped_tx`](Self::unscoped_tx) is
    /// alive: the callback then waits and joins the transaction when the action body ends.
    pub async fn after_commit(&self, callback: impl FnOnce() + Send + 'static) {
        if let Ok(mut tx) = self.tx.try_lock() {
            tx.after_commit(callback);
        } else if self.body_holds_guard() {
            self.deferred
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Box::new(callback));
        } else {
            // A short hold of the context itself (a `ctx.enqueue` in a sibling future): wait.
            self.tx.lock().await.after_commit(callback);
        }
    }

    /// [`unscoped_tx`](Self::unscoped_tx) for a verb of a library that has no guard of its own
    /// (the job verbs of `onrush::jobs::ActionJobs` call it). It fails at once while the body
    /// holds a guard of `ctx.tx()` or `ctx.unscoped_tx()`, because the wait for a guard that the
    /// same task holds never ends. Otherwise it waits for the transaction as `unscoped_tx` does,
    /// so two such calls in sibling futures (`join!`) run one after the other.
    ///
    /// It is as trusted as `unscoped_tx`: it adds no access.
    ///
    /// # Errors
    ///
    /// A `500` that names `call` and the fix: drop the guard first, or call the verb on the
    /// guard (`tx.enqueue(job)`).
    pub async fn checked_unscoped_tx(&self, call: &str) -> Result<crate::UnscopedTx<'_, 'a, 't>> {
        if self.body_holds_guard() {
            return Err(Error::internal(self.guard_alive_message(call, "ctx")));
        }
        let guard = self.tx.lock().await;
        Ok(crate::UnscopedTx::new(crate::tx::ActionTxGuard::new(
            guard, None,
        )))
    }

    /// The same transaction, **scoped to [`actor`](Self::actor)** for reads: `fetch`, `list`,
    /// `count`, `find_by` and `query` carry the resource's read scope (its `#[policy(read)]`
    /// filter, else the owner rule) exactly as `repo.as_actor(actor)` does, and a resource that
    /// is not actor-aware is refused. [`Actor::System`] reads unscoped.
    ///
    /// `query` is the whole [`Query`](crate::Query): filters, aggregates, `paginate`, and the
    /// bulk writes, which carry the write rule of the resource as a `WHERE`. A `#[rush(parent)]`
    /// child is reached through its parent, which the code names:
    /// `ctx.tx().await.under::<Order>(self.id).await?.query::<OrderLine>()?`. The parent is
    /// read through the scope of the actor, so a hidden parent is a `404`.
    ///
    /// [`ScopedTx::create_with`] stamps the owner and, under a parent, the parent key.
    /// [`ScopedTx::update_with`] and [`ScopedTx::update_with_version`] check the actor's
    /// access on the locked row. These writes run in the action's transaction. Trusted
    /// code may also use [`unscoped_tx`](Self::unscoped_tx).
    ///
    /// While this guard is alive, `ctx.tx()`, `ctx.unscoped_tx()` and `ctx.enqueue(..)` cannot
    /// run, because one guard owns the transaction. Each fails at once: the action ends with a
    /// `500`, and the log says "Drop the earlier guard first". Drop the guard (`drop(tx)`), or
    /// use the guard that you hold. `ctx.after_commit` still works. Relation preloads and relation
    /// predicates over an actor-aware model are refused here.
    pub async fn tx(&self) -> ScopedTx<'_, 'a, 't> {
        ScopedTx::from_guard(self.lock_tx("tx").await, self.actor)
    }
}

/// The value a `prepare` function hands to its action body. Built by the engine from the
/// return value of `prepare`; the body reads it with [`ActionContext::prepared`]. Not public API.
#[doc(hidden)]
pub struct Prepared {
    type_name: &'static str,
    value: Box<dyn std::any::Any + Send + Sync>,
}

impl Prepared {
    /// Box `value`, remembering its type name for the error of a mistyped read.
    pub fn new<T: std::any::Any + Send + Sync>(value: T) -> Self {
        Self {
            type_name: std::any::type_name::<T>(),
            value: Box::new(value),
        }
    }
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The value can be a secret (a password hash): print the type only.
        f.debug_tuple("Prepared").field(&self.type_name).finish()
    }
}

/// What a `prepare` function gets: who acts, which row (a member action), the cast arguments
/// and a **read-only** repo scoped to the actor. It gets **no transaction**: the engine runs
/// `prepare` before it opens one.
///
/// ```ignore
/// async fn hash_it(ctx: &PrepareContext<'_>) -> Result<String> {
///     let title = ctx.arg(Post::TITLE)?.unwrap_or_default();
///     Ok(slow_hash(&title).await)
/// }
/// ```
///
/// The engine authorizes the call **before** `prepare` runs: a member action asks the same rule as
/// the run (a hidden row is a `404`, a refused one a `403`), and a collection action asks its
/// create pre-check. So `prepare` runs only for a caller that may run the action. It runs
/// **before** the row is locked, though, and the write transaction authorizes again on the locked
/// row. Treat what `prepare` read as a hint: the body sees the locked row and decides (for
/// example, it compares a stored hash that `prepare` read with the one it sees now).
pub struct PrepareContext<'a> {
    action: &'static str,
    actor: Actor,
    id: Option<crate::AnyId>,
    args: &'a CastArgs,
    repo: &'a Repo,
    /// The parent of a `#[rush(parent)]` child run through `under`, so `repo()` reads under it.
    guard: Option<&'a ParentGuard>,
}

/// The cast arguments of one call: the column arguments (`args(..)`) and the input struct
/// (`#[derive(ActionInput)]`). The body and `prepare` read both through their context. Not public
/// API.
#[doc(hidden)]
#[derive(Clone)]
pub struct CastArgs {
    pub(crate) columns: RawChangeset,
    /// The resource that the action belongs to, for the model check of `ctx.arg`.
    pub(crate) model: (std::any::TypeId, &'static str),
    pub(crate) input: Option<std::sync::Arc<dyn ErasedInput>>,
    /// The input fields that name a row (`#[rush(references = T)]`), checked for the actor
    /// before the body runs (ADR 0015).
    pub(crate) input_refs: Vec<crate::RefCheck>,
}

// Manual: the input can hold a secret, so `Debug` prints the type name only.
impl std::fmt::Debug for CastArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CastArgs")
            .field("model", &self.model.1)
            .field("columns", &self.columns)
            .field("input", &self.input.as_ref().map(|i| i.type_name()))
            .finish()
    }
}

impl CastArgs {
    /// Column arguments only (no input struct).
    pub(crate) fn columns<R: Resource>(columns: RawChangeset) -> Self {
        Self {
            columns,
            model: (std::any::TypeId::of::<R>(), R::resource_schema().name),
            input: None,
            input_refs: Vec::new(),
        }
    }

    /// Read one declared argument through a handle, after the model check.
    fn arg<M: Resource, T: ReadValue>(
        &self,
        action: &str,
        field: FieldRef<M, T>,
    ) -> Result<Option<T::Inner>> {
        if self.model.0 != std::any::TypeId::of::<M>() {
            return Err(Error::internal(format!(
                "action `{action}` of `{}` read the argument `{}` of `{}`: a handle must belong \
                 to the model of the action",
                self.model.1,
                field.name(),
                M::resource_schema().name
            )));
        }
        Ok(RawChangeset::value(&self.columns, field.name()).and_then(T::read))
    }

    /// [`arg`](Self::arg), with an absent value as a `500` that names the action and the field.
    fn required_arg<M: Resource, T: ReadValue>(
        &self,
        action: &str,
        field: FieldRef<M, T>,
    ) -> Result<T::Inner> {
        let name = field.name();
        self.arg(action, field)?.ok_or_else(|| {
            Error::internal(format!(
                "action `{action}` of `{}` read the argument `{name}` with `required_arg`, but it \
                 has no value (an `Option` column that the caller did not send, or an argument \
                 that the action does not declare): read an optional argument with `arg`",
                self.model.1
            ))
        })
    }

    fn input<T: crate::ActionInput>(&self, action: &str) -> Result<&T> {
        let Some(input) = &self.input else {
            return Err(Error::internal(format!(
                "action `{action}` read an input `{}`, but it declares none (add `input: &{}` to \
                 its signature)",
                std::any::type_name::<T>(),
                std::any::type_name::<T>()
            )));
        };
        input.as_any().downcast_ref::<T>().ok_or_else(|| {
            Error::internal(format!(
                "action `{action}` read an input `{}`, but it declares a `{}`",
                std::any::type_name::<T>(),
                input.type_name()
            ))
        })
    }

    fn secret(&self, name: &str) -> Option<&Secret> {
        self.input.as_ref()?.secret(name)
    }
}

impl<'a> PrepareContext<'a> {
    /// Who runs the action ([`Actor::System`] for the trusted `Repo::run` path).
    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    /// The row a member action runs on. `None` for a collection action.
    pub fn id(&self) -> Option<crate::AnyId> {
        self.id
    }

    /// One declared argument (see [`ActionContext::arg`]).
    ///
    /// # Errors
    ///
    /// A `500` that names both models when the handle belongs to another model.
    pub fn arg<R: Resource, T: ReadValue>(
        &self,
        field: FieldRef<R, T>,
    ) -> Result<Option<T::Inner>> {
        self.args.arg(self.action, field)
    }

    /// One declared argument that must have a value (see [`ActionContext::required_arg`]).
    ///
    /// # Errors
    ///
    /// A `500` that names the action and the field when the caller sent no value.
    pub fn required_arg<R: Resource, T: ReadValue>(
        &self,
        field: FieldRef<R, T>,
    ) -> Result<T::Inner> {
        self.args.required_arg(self.action, field)
    }

    /// The action's input struct (see [`ActionContext::input`]).
    pub fn input<T: crate::ActionInput>(&self) -> Result<&T> {
        self.args.input::<T>(self.action)
    }

    /// A secret field of the input struct by name (see [`ActionContext::secret`]).
    pub fn secret(&self, name: &str) -> Option<&Secret> {
        self.args.secret(name)
    }

    /// Read-only access, scoped to [`actor`](Self::actor) like `repo.as_actor(actor)`. For a
    /// `#[rush(parent)]` child run through `under`, the reads are narrowed to that parent too.
    pub fn repo(&self) -> PrepareRepo<'a> {
        PrepareRepo(self.repo.as_actor_under(self.actor, self.guard.cloned()))
    }
}

/// The reads of an [`ActorRepo`] that a `prepare` function may use: `fetch`, `fetch_or_404`,
/// `list` and `count`, each scoped to the actor. It has no write and no
/// `query()` builder (a query can end in a bulk write).
pub struct PrepareRepo<'a>(ActorRepo<'a>);

impl PrepareRepo<'_> {
    /// See [`ActorRepo::fetch`].
    pub async fn fetch<R: Resource>(&self, id: R::Id) -> Result<Option<R>> {
        self.0.fetch::<R>(id).await
    }

    /// See [`ActorRepo::fetch_or_404`].
    pub async fn fetch_or_404<R: Resource>(&self, id: R::Id) -> Result<R> {
        self.0.fetch_or_404::<R>(id).await
    }

    /// See [`ActorRepo::list`].
    pub async fn list<R: Resource>(&self) -> Result<Vec<R>> {
        self.0.list::<R>().await
    }

    /// See [`ActorRepo::count`].
    pub async fn count<R: Resource>(&self) -> Result<u64> {
        self.0.count::<R>().await
    }
}

/// The hidden trait `#[onrush::actions]` implements: the declared actions' specs, names, and
/// dispatch. The derive reads it through an autoref probe (see [`typed`]), so a resource
/// without typed actions needs no flag and no impl. Not public API.
#[doc(hidden)]
#[allow(non_camel_case_types)]
pub trait __OnrushActions: Resource {
    /// Every declared action name (for compile-time `has_action` checks).
    const NAMES: &'static [&'static str];

    /// Their [`ActionSpec`]s.
    fn specs() -> &'static [ActionSpec];

    /// Run action `name`'s fn against `self` (the stored record).
    #[allow(clippy::manual_async_fn)]
    fn build(
        &self,
        name: &str,
        ctx: &ActionContext<'_, '_>,
    ) -> impl Future<Output = Result<RawChangeset>> + Send;

    /// Run the `prepare` function of action `name` (before the transaction). `Ok(None)` when the
    /// action declares none. The macro overrides this when an action declares `prepare`.
    #[allow(clippy::manual_async_fn)]
    fn prepare(
        name: &str,
        ctx: &PrepareContext<'_>,
    ) -> impl Future<Output = Result<Option<Prepared>>> + Send {
        async move {
            let _ = (name, ctx);
            Ok(None)
        }
    }

    /// Run collection action `name`'s fn (no receiver). The macro overrides this when the
    /// block declares one; the default is never reached for a name the specs list.
    #[allow(clippy::manual_async_fn)]
    fn build_collection(
        name: &str,
        ctx: &ActionContext<'_, '_>,
    ) -> impl Future<Output = Result<RawChangeset>> + Send {
        async move {
            let _ = ctx;
            Err(Error::internal(format!(
                "collection action `{name}` is not declared on this resource"
            )))
        }
    }
}

/// Whether `names` contains `name` — `const`, for compile-time checks against
/// [`__OnrushActions::NAMES`]. Not public API.
#[doc(hidden)]
pub const fn has_action(names: &[&str], name: &str) -> bool {
    let (mut i, want) = (0, name.as_bytes());
    while i < names.len() {
        let have = names[i].as_bytes();
        if have.len() == want.len() {
            let mut j = 0;
            while j < want.len() && have[j] == want[j] {
                j += 1;
            }
            if j == want.len() {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Autoref-specialization probe the derive uses to ask "does this resource have typed
/// actions?" without a flag: `(&Probe::<R>::new()).typed_specs()` resolves to
/// `ViaTyped` when `R: __OnrushActions` and to `ViaNone` otherwise. Not public API.
#[doc(hidden)]
#[allow(clippy::manual_async_fn)] // `+ Send` on the returned future cannot be written with `async fn`
pub mod typed {
    use super::*;

    /// The probe value. See the module docs.
    pub struct Probe<R>(PhantomData<fn() -> R>);

    impl<R> Probe<R> {
        /// A probe for `R`.
        pub const fn new() -> Self {
            Probe(PhantomData)
        }
    }

    impl<R> Default for Probe<R> {
        fn default() -> Self {
            Self::new()
        }
    }

    /// The name of an action argument, `args(Post::TITLE)`: generated code calls this so a
    /// handle of another resource (`Comment::BODY`) or a relation handle is a type error,
    /// not a field of the same name read off this resource.
    pub const fn arg_name<M, T, W>(field: crate::FieldRef<M, T, W>) -> &'static str {
        field.name()
    }

    /// The winning side of the probe: `R` has typed actions.
    pub trait ViaTyped {
        /// The resource type.
        type Rec;
        /// See [`__OnrushActions::specs`].
        fn typed_specs(&self) -> &'static [ActionSpec];
        /// See [`Actions::__typed_build`].
        fn typed_build(
            &self,
            record: &Self::Rec,
            name: &str,
            ctx: &ActionContext<'_, '_>,
        ) -> impl Future<Output = Option<Result<RawChangeset>>> + Send;
        /// See [`Actions::__typed_build_collection`].
        fn typed_build_collection(
            &self,
            name: &str,
            ctx: &ActionContext<'_, '_>,
        ) -> impl Future<Output = Option<Result<RawChangeset>>> + Send;
        /// See [`Actions::__typed_prepare`].
        fn typed_prepare(
            &self,
            name: &str,
            ctx: &PrepareContext<'_>,
        ) -> impl Future<Output = Result<Option<Prepared>>> + Send;
    }

    impl<R: __OnrushActions> ViaTyped for Probe<R> {
        type Rec = R;
        fn typed_specs(&self) -> &'static [ActionSpec] {
            R::specs()
        }
        fn typed_build(
            &self,
            record: &R,
            name: &str,
            ctx: &ActionContext<'_, '_>,
        ) -> impl Future<Output = Option<Result<RawChangeset>>> + Send {
            async move {
                if R::NAMES.contains(&name) {
                    Some(record.build(name, ctx).await)
                } else {
                    None
                }
            }
        }
        fn typed_build_collection(
            &self,
            name: &str,
            ctx: &ActionContext<'_, '_>,
        ) -> impl Future<Output = Option<Result<RawChangeset>>> + Send {
            async move {
                if R::NAMES.contains(&name) {
                    Some(R::build_collection(name, ctx).await)
                } else {
                    None
                }
            }
        }
        fn typed_prepare(
            &self,
            name: &str,
            ctx: &PrepareContext<'_>,
        ) -> impl Future<Output = Result<Option<Prepared>>> + Send {
            R::prepare(name, ctx)
        }
    }

    /// The fallback side of the probe: no typed actions.
    pub trait ViaNone {
        /// The resource type.
        type Rec;
        /// Always empty.
        fn typed_specs(&self) -> &'static [ActionSpec];
        /// Always `None`.
        fn typed_build(
            &self,
            record: &Self::Rec,
            name: &str,
            ctx: &ActionContext<'_, '_>,
        ) -> impl Future<Output = Option<Result<RawChangeset>>> + Send;
        /// Always `None`.
        fn typed_build_collection(
            &self,
            name: &str,
            ctx: &ActionContext<'_, '_>,
        ) -> impl Future<Output = Option<Result<RawChangeset>>> + Send;
        /// Always `Ok(None)`.
        fn typed_prepare(
            &self,
            name: &str,
            ctx: &PrepareContext<'_>,
        ) -> impl Future<Output = Result<Option<Prepared>>> + Send;
    }

    impl<R: Send + Sync> ViaNone for &Probe<R> {
        type Rec = R;
        fn typed_specs(&self) -> &'static [ActionSpec] {
            &[]
        }
        fn typed_build(
            &self,
            record: &R,
            name: &str,
            ctx: &ActionContext<'_, '_>,
        ) -> impl Future<Output = Option<Result<RawChangeset>>> + Send {
            async move {
                let _ = (record, name, ctx);
                None
            }
        }
        fn typed_build_collection(
            &self,
            name: &str,
            ctx: &ActionContext<'_, '_>,
        ) -> impl Future<Output = Option<Result<RawChangeset>>> + Send {
            async move {
                let _ = (name, ctx);
                None
            }
        }
        fn typed_prepare(
            &self,
            name: &str,
            ctx: &PrepareContext<'_>,
        ) -> impl Future<Output = Result<Option<Prepared>>> + Send {
            async move {
                let _ = (name, ctx);
                Ok(None)
            }
        }
    }

    /// Check at the call site of a `prepare` function that its value can be stored. Not public
    /// API: `#[onrush::actions]` names it.
    pub fn prepared<T: std::any::Any + Send + Sync>(value: Result<T>) -> Result<Option<Prepared>> {
        value.map(|v| Some(Prepared::new(v)))
    }
}

fn is_typed<R: Actions>(action: &str) -> bool {
    R::__typed_specs().iter().any(|s| s.name == action)
}

pub(crate) async fn run_typed_input<R: Actions>(
    repo: &Repo,
    actor: &Actor,
    refs_by: &Actor,
    action: &str,
    mut input: ActionCall<R::Id>,
) -> Result<ActionOutput<R>> {
    let out = run_typed_input_ref::<R>(repo, actor, refs_by, action, &input).await;
    // The call is ours: zero the secret values now, on success and on error alike.
    scrub_call::<R>(action, &mut input);
    out
}

async fn run_typed_input_ref<R: Actions>(
    repo: &Repo,
    actor: &Actor,
    refs_by: &Actor,
    action: &str,
    input: &ActionCall<R::Id>,
) -> Result<ActionOutput<R>> {
    if R::__typed_specs()
        .iter()
        .any(|s| s.name == action && !s.member)
    {
        if input.id.is_some() {
            return Err(Error::bad_request(format!(
                "`{action}` is a collection action: it takes no id"
            )));
        }
        return Ok(ActionOutput::Record(
            run_collection::<R>(repo, actor, refs_by, action, &input.params, None).await?,
        ));
    }
    let id = input
        .id
        .ok_or_else(|| Error::bad_request(format!("`{action}` requires an id")))?;
    Ok(ActionOutput::Record(
        run_typed::<R>(repo, actor, refs_by, action, id, &input.params, None).await?,
    ))
}

/// The one place a typed action's authorization is decided: given the actor, the action and the
/// row (locked, inside the action's transaction), load the record the actor may run it on.
/// Everything that runs a declared action goes through here, so a policy layer plugs in at this
/// function.
///
/// * [`Actor::System`] is trusted: the row, or `404` if there is none.
/// * A resource that declares `#[policy]`s is decided by them (see [`crate::policy`]): the read
///   scope hides a row (`404`), the action's rule (else the `update` rule, else the owner default)
///   refuses a readable one (`403`, or `404` for `Access::deny_as_not_found`). Both are checked on
///   the locked row inside this transaction.
/// * Any other resource keeps the data layer's own rule: the derived owner rule for an update
///   of the record (owner only, on an `#[rush(actor)]` resource), a denial
///   reported as the `404` a missing record gets, so a foreign record's existence never leaks.
pub(crate) async fn authorize_action<R: Resource>(
    tx: &mut TxRepo<'_>,
    actor: &Actor,
    spec: &ActionSpec,
    id: R::Id,
) -> Result<R> {
    if actor.is_system() {
        return tx
            .fetch::<R>(id)
            .await?
            .ok_or_else(crate::repo::not_found::<R>);
    }
    if R::rush_policies().is_some() {
        return crate::policy::check_member::<R>(
            &mut tx.tx,
            tx.sqlite,
            actor,
            crate::policy::Op::Action(spec.name),
            id,
            false,
        )
        .await;
    }
    let record = tx
        .fetch::<R>(id)
        .await?
        .ok_or_else(crate::repo::not_found::<R>)?;
    match R::rush_authorize(actor, Action::Update, Some(&record)) {
        Ok(()) => Ok(record),
        Err(e) if e.status_code() == 403 => Err(crate::repo::not_found::<R>()),
        Err(e) => Err(e),
    }
}

/// Who an audit row names for an action run: the caller (`refs_by`) when the run is trusted on
/// its behalf, else the effective actor.
fn audit_actor(actor: &Actor, refs_by: &Actor) -> Actor {
    if refs_by.is_system() {
        *actor
    } else {
        *refs_by
    }
}

/// The typed-action engine: fetch the record under the actor's scope, authorize, build the
/// action's changeset, and persist it through the **same update finisher** `update_with`
/// uses (mass-assignment guard, per-field rules, stored row, requiredness relaxation,
/// validation hook) — all inside one transaction, with the row locked.
///
/// `actor` is the effective actor (`System` for a trusted run). `refs_by` is the actor whose
/// client keys are checked (ADR 0015): the caller, also when the run itself is trusted.
pub(crate) async fn run_typed<R: Actions>(
    repo: &Repo,
    actor: &Actor,
    refs_by: &Actor,
    name: &str,
    id: R::Id,
    params: &BTreeMap<String, String>,
    guard: Option<&ParentGuard>,
) -> Result<R> {
    let (spec, args) = prepare_member::<R>(repo, actor, refs_by, name, params, guard)?;
    // Before the transaction: slow work here holds no lock and no pooled connection. A caller
    // that may not run the action is refused first, so it cannot make `prepare` do that work.
    if spec.prepare {
        preauthorize::<R>(repo, actor, spec, &[id], guard, false).await?;
    }
    let prepared = run_prepare::<R>(repo, actor, spec, Some(id.into()), &args, guard).await?;
    repo.transaction_as(audit_actor(actor, refs_by), async move |tx| {
        run_member_in_tx::<R>(tx, actor, refs_by, spec, id, &args, prepared, guard, true).await
    })
    .await
}

/// The authorization of a member action, asked **before** `prepare` runs: for each id, the parent
/// match and [`authorize_action`], in one short read transaction that locks nothing and writes
/// nothing. A hidden or missing row is the `404`, a refused one the `403`, that the run itself
/// would give. So a caller that may not run the action never reaches `prepare` (a password hash
/// is a cheap way to burn CPU otherwise). The write transaction decides again on the locked row:
/// this answer is never trusted for the write.
async fn preauthorize<R: Actions>(
    repo: &Repo,
    actor: &Actor,
    spec: &ActionSpec,
    ids: &[R::Id],
    guard: Option<&ParentGuard>,
    name_ids: bool,
) -> Result<()> {
    repo.transaction(async |tx| {
        for id in ids {
            let checked = async {
                if let Some(g) = guard {
                    g.verify::<R>(&mut tx.tx, tx.sqlite, *id, false).await?;
                }
                authorize_action::<R>(tx, actor, spec, *id).await.map(drop)
            }
            .await;
            checked.map_err(|e| {
                if name_ids {
                    name_the_id(e, spec.name, *id)
                } else {
                    e
                }
            })?;
        }
        Ok(())
    })
    .await
}

/// Run the action's `prepare` function (if it declares one) **outside** any transaction. The
/// caller opens the write transaction after this returns. A failure (a validation error from
/// `prepare` is a `422`) ends the call before a transaction exists.
async fn run_prepare<R: Actions>(
    repo: &Repo,
    actor: &Actor,
    spec: &ActionSpec,
    id: Option<crate::AnyId>,
    args: &CastArgs,
    guard: Option<&ParentGuard>,
) -> Result<Option<Prepared>> {
    if !spec.prepare {
        return Ok(None);
    }
    let ctx = PrepareContext {
        action: spec.name,
        actor: *actor,
        id,
        args,
        repo,
        guard,
    };
    let prepared = R::__typed_prepare(spec.name, &ctx).await?;
    if prepared.is_none() {
        return Err(Error::internal(format!(
            "action `{}` declares `prepare` but has no dispatch arm for it",
            spec.name
        )));
    }
    Ok(prepared)
}

/// Everything a member action checks before it touches a row: the parent-scoped refusal, the
/// declared action, registration, the actor-scoped admission gate and the declared arguments.
/// Shared by [`run_typed`] and [`run_many`], so one id and a set of ids are gated identically.
fn prepare_member<R: Actions>(
    repo: &Repo,
    actor: &Actor,
    refs_by: &Actor,
    name: &str,
    params: &BTreeMap<String, String>,
    guard: Option<&ParentGuard>,
) -> Result<(&'static ActionSpec, CastArgs)> {
    if !actor.is_system()
        && guard.is_none()
        && let Some(link) = R::RUSH_PARENT
    {
        return Err(Error::internal(format!(
            "`{}` is parent-scoped (`#[rush(parent)] {}`): an actor runs its actions through its \
             parent, `repo.as_actor(actor).under::<{}>(id).await?`",
            R::resource_schema().name,
            link.field,
            link.parent
        )));
    }
    let spec = R::__typed_specs()
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| Error::not_found(format!("unknown action `{name}`")))?;
    if !spec.member {
        return Err(Error::bad_request(format!(
            "`{name}` is a collection action: it creates a record and takes no ids; \
             `run_many` runs a member action over several records"
        )));
    }
    repo.ensure_registered::<R>()?;
    if !actor.is_system() {
        // Same gate as every actor-scoped read/write: a non-actor-aware resource is not
        // available for actor-scoped access, and an eager relation to an actor-aware model
        // would hand the actor another owner's rows.
        repo.as_actor(*actor).admit_read::<R>()?;
    }
    let args = cast_args::<R>(spec, params, false, refs_by)?;
    Ok((spec, args))
}

/// One member action on one row, inside the caller's transaction: lock, authorize, build the
/// changeset, and write it through the update finisher.
#[allow(clippy::too_many_arguments)] // the engine entry: each flag is a distinct step
async fn run_member_in_tx<R: Actions>(
    tx: &mut TxRepo<'_>,
    actor: &Actor,
    refs_by: &Actor,
    spec: &ActionSpec,
    id: R::Id,
    args: &CastArgs,
    prepared: Option<Prepared>,
    guard: Option<&ParentGuard>,
    check_args: bool,
) -> Result<R> {
    let name = spec.name;
    // Every action, not only a hooked one: the fn computes from the stored record, so an
    // unlocked read would let a concurrent write land in between and be overwritten.
    tx.lock_for_action::<R>(id).await?;
    // A child runs only under its parent: the key is matched on the locked row.
    if let Some(g) = guard {
        g.verify::<R>(&mut tx.tx, tx.sqlite, id, false).await?;
    }
    let current = authorize_action::<R>(tx, actor, spec, id).await?;
    // A key that names a row of another resource must name one that the actor can read. The
    // check runs before the body, on this transaction. `run_many` checked them once, up front.
    if check_args {
        crate::references::check_refs(&mut tx.tx, tx.sqlite, refs_by, &args.input_refs).await?;
    }
    let ctx = ActionContext::new(*actor, args.clone(), spec.name, prepared, guard, tx);
    let built = run_body(&ctx, R::__typed_build(&current, name, &ctx)).await;
    ctx.finish();
    let changeset = built.ok_or_else(|| {
        Error::internal(format!(
            "action `{name}` is declared but has no dispatch arm"
        ))
    })??;
    // The action found nothing to do (`Changeset::unchanged()`): the stored row is the answer.
    // No write, no `updated_at`, no hook and no change notice. The declared column arguments
    // are not layered in either: the body saw them and decided. The transaction still commits,
    // so the `after_commit` callbacks and the jobs that the body enqueued run.
    if changeset.is_unchanged() {
        return Ok(current);
    }
    // A library body (onrush-auth) may mark its changeset to skip the app's validation hook.
    // A `System` run honours the mark. A non-`System` run honours it only for an action whose
    // input struct the library flagged (`InputSchema::library_owned`): the actor passed the
    // action's policy on the locked row above. The field rules and the guards still apply.
    let skip_hook = changeset.skips_validate_hook()
        && (actor.is_system() || spec.input.is_some_and(|i| i.library_owned));
    let merged = changeset.layered_over(args.columns.clone());
    let finished = if skip_hook {
        merged.finish_bulk::<R>()
    } else {
        merged.finish_update::<R>(crate::repo::hook_view(&current))
    };
    let refs = if check_args {
        crate::references::unchanged_removed(
            crate::repo::write_refs::<R>(refs_by, &finished),
            &current,
        )
    } else {
        Vec::new()
    };
    let changes = finished.apply()?;
    crate::references::check_refs(&mut tx.tx, tx.sqlite, refs_by, &refs).await?;
    if !actor.is_system()
        && let Some(field) = R::owner_field()
        && changes.contains_key(field)
    {
        return Err(Error::forbidden(
            "the owner of a record cannot be reassigned",
        ));
    }
    if let Some(g) = guard {
        g.refuse_changes::<R>(&changes)?;
    }
    let (exec, out) = tx.split();
    crate::write::update::<R>(exec, out, id, &changes, Some(spec.name), false)
        .await
        .map_err(crate::repo::conflict_to_validation::<R>)
}

/// The most ids [`run_many`](Repo::run_many) takes in one call. Each id is its own row lock,
/// authorization and write inside **one** transaction, so the bound keeps a request from holding
/// a pooled connection and a pile of locks for as long as it likes. A larger set is a loop of
/// calls (each all-or-nothing) in the caller's own batching.
pub const RUN_MANY_MAX: usize = 100;

/// The cap, as a `400` naming it. The edges check it before they ask their own policy about each
/// id; [`run_many`] checks it again, so no path skips it. Not public API.
#[doc(hidden)]
pub fn check_run_many_len(len: usize) -> Result<()> {
    if len > RUN_MANY_MAX {
        return Err(Error::bad_request(format!(
            "at most {RUN_MANY_MAX} ids can be run in one call, got {len}; run the action in \
             several calls"
        )));
    }
    Ok(())
}

/// `run_many`'s engine: the member engine ([`run_member_in_tx`]) for each distinct id, in one
/// transaction. The first failure rolls back everything, so the result is all or nothing.
///
/// Rows are processed in ascending id order (a stable lock order, so two overlapping runs cannot
/// deadlock on each other); the records come back in the order the ids were given, de-duplicated
/// on first occurrence. A validation failure is re-keyed to name the id it came from.
pub(crate) async fn run_many<R: Actions>(
    repo: &Repo,
    actor: &Actor,
    refs_by: &Actor,
    name: &str,
    ids: &[R::Id],
    params: &BTreeMap<String, String>,
    guard: Option<&ParentGuard>,
) -> Result<Vec<R>> {
    check_run_many_len(ids.len())?;
    let (spec, args) = prepare_member::<R>(repo, actor, refs_by, name, params, guard)?;
    let mut order: Vec<R::Id> = Vec::with_capacity(ids.len());
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    for id in ids {
        if seen.insert(*id) {
            order.push(*id);
        }
    }
    if order.is_empty() {
        return Ok(Vec::new());
    }
    let mut lock_order = order.clone();
    lock_order.sort();
    // One `prepare` for each distinct id, before the transaction (it can read the row, so its
    // value is per id), in the same ascending order. Every id is authorized first, so a hidden or
    // refused id ends the call before any `prepare` runs. Nothing is open yet, so a failure here
    // changed nothing.
    let mut prepared = std::collections::HashMap::with_capacity(lock_order.len());
    if spec.prepare {
        preauthorize::<R>(repo, actor, spec, &lock_order, guard, true).await?;
    }
    for id in &lock_order {
        let value = run_prepare::<R>(repo, actor, spec, Some((*id).into()), &args, guard)
            .await
            .map_err(|e| name_the_id(e, name, *id))?;
        prepared.insert(*id, value);
    }
    let mut done = repo
        .transaction_as(audit_actor(actor, refs_by), async move |tx| {
            let mut done = std::collections::HashMap::with_capacity(lock_order.len());
            // The keys that the client sent are the same for every id: check them once for the
            // whole call, not once for each id.
            let mut refs = args.input_refs.clone();
            if !refs_by.is_system() {
                refs.extend(crate::references::client_refs::<R>(&args.columns));
            }
            crate::references::check_refs(&mut tx.tx, tx.sqlite, refs_by, &refs).await?;
            for id in &lock_order {
                let value = prepared.remove(id).flatten();
                let row = run_member_in_tx::<R>(
                    tx, actor, refs_by, spec, *id, &args, value, guard, false,
                )
                .await
                .map_err(|e| name_the_id(e, name, *id))?;
                done.insert(*id, row);
            }
            Ok(done)
        })
        .await?;
    Ok(order
        .iter()
        .filter_map(|id| done.remove(id))
        .collect::<Vec<R>>())
}

/// A validation failure on one of several ids says which: the field errors stay as they were,
/// and a `_base` message names the id and says nothing was written.
fn name_the_id(err: Error, action: &str, id: impl std::fmt::Display) -> Error {
    match err {
        Error::Validation(mut errors) => {
            errors.add_base(format!(
                "`{action}` was refused for id {id}; no record was changed"
            ));
            Error::Validation(errors)
        }
        other => other,
    }
}

/// The collection-action engine (the sibling of [`run_typed`]): gate on the actor alone, run
/// the body, and create the row it describes through the **same create path** as
/// `create_with` ([`create_in_tx_as`](crate::repo::create_in_tx_as): parent stamp, mass-assignment
/// guard, per-field rules, validation hook, owner stamp, then the create policy on the inserted
/// row), in one transaction, so a refusal after the body rolls back whatever the body wrote.
///
/// `actor` is the effective actor (`System` for a trusted write), `guard` the parent the
/// caller's handle is narrowed to.
pub(crate) async fn run_collection<R: Actions>(
    repo: &Repo,
    actor: &Actor,
    refs_by: &Actor,
    name: &str,
    params: &BTreeMap<String, String>,
    guard: Option<&ParentGuard>,
) -> Result<R> {
    if !actor.is_system()
        && guard.is_none()
        && let Some(link) = R::RUSH_PARENT
    {
        return Err(Error::internal(format!(
            "`{}` is parent-scoped (`#[rush(parent)] {}`): an actor runs its collection actions \
             through its parent, `repo.as_actor(actor).under::<{}>(id).await?`",
            R::resource_schema().name,
            link.field,
            link.parent
        )));
    }
    let spec = R::__typed_specs()
        .iter()
        .find(|s| s.name == name && !s.member)
        .ok_or_else(|| Error::not_found(format!("unknown collection action `{name}`")))?;
    repo.ensure_registered::<R>()?;
    if !actor.is_system() {
        repo.as_actor(*actor).admit_read::<R>()?;
        // Before the body: the create pre-check and the action's own rule.
        crate::policy::precheck_collection::<R>(actor, name)?;
    }
    let args = cast_args::<R>(spec, params, true, refs_by)?;
    // The create pre-check above already refused a caller that may not run it.
    let prepared = run_prepare::<R>(repo, actor, spec, None, &args, guard).await?;
    repo.transaction_as(audit_actor(actor, refs_by), async move |tx| {
        crate::references::check_refs(&mut tx.tx, tx.sqlite, refs_by, &args.input_refs).await?;
        let ctx = ActionContext::new(*actor, args.clone(), spec.name, prepared, guard, tx);
        let built = run_body(&ctx, R::__typed_build_collection(name, &ctx)).await;
        ctx.finish();
        let changeset = built.ok_or_else(|| {
            Error::internal(format!(
                "collection action `{name}` is declared but has no dispatch arm"
            ))
        })??;
        crate::repo::create_in_tx_as::<R>(
            tx,
            actor,
            refs_by,
            guard,
            changeset.layered_over(args.columns),
            Some(spec.name),
        )
        .await
    })
    .await
}

/// Whether `actor` would pass a collection action's actor-only gate (the same decision
/// [`run_collection`] makes before the body): the create pre-check and the action's own
/// `fn(&Actor) -> Access`. UX only: the inserted row is judged at write time.
pub(crate) fn may_run_collection<R: Actions>(actor: &Actor, name: &str) -> bool {
    if actor.is_system() {
        return true;
    }
    admit_ok::<R>() && crate::policy::precheck_collection::<R>(actor, name).is_ok()
}

fn admit_ok<R: Resource>() -> bool {
    crate::repo::admit_read::<R>().is_ok()
}

/// Cast and validate the declared arguments (`#[action(args(..))]`) from the raw params:
/// only the declared fields are read (anything else is dropped, the mass-assignment
/// boundary), each through the resource's own cast and per-field rules. A non-nullable
/// argument that is absent is an error keyed on the argument.
///
/// Then the input struct of the action (if it has one) is cast and validated, and the errors of
/// both are merged: a caller sees every error at once, in one `422`.
///
/// A column argument that `caller` may not read (`#[rush(read_if = ..)]`, ADR 0042) is not
/// read: it is absent, as on every other write of the caller.
fn cast_args<R: Resource>(
    spec: &ActionSpec,
    params: &BTreeMap<String, String>,
    create: bool,
    caller: &Actor,
) -> Result<CastArgs> {
    let hidden = R::resource_schema().hidden_for(caller);
    let columns = declared_args_as::<R>(spec, params, create, &hidden);
    let Some(schema) = spec.input else {
        return columns.map(CastArgs::columns::<R>);
    };
    let input = schema.cast(params);
    match (columns, input) {
        (Ok(columns), Ok((input, input_refs))) => Ok(CastArgs {
            columns,
            model: (std::any::TypeId::of::<R>(), R::resource_schema().name),
            input: Some(input),
            input_refs,
        }),
        (Err(Error::Validation(mut a)), Err(Error::Validation(b))) => {
            a.absorb_new(&b);
            Err(Error::Validation(a))
        }
        (Err(e), _) | (_, Err(e)) => Err(e),
    }
}

/// The column arguments, for either semantics. A **create** (`create == true`, a collection action)
/// keeps the requiredness of fields no argument names, because the changeset becomes a new row
/// (the body may still `put` them, which clears the error); only errors on the declared
/// arguments themselves refuse the call before the body runs.
fn declared_args_as<R: Resource>(
    spec: &ActionSpec,
    params: &BTreeMap<String, String>,
    create: bool,
    hidden: &[&str],
) -> Result<RawChangeset> {
    if spec.accepts.is_empty() && !create {
        return Ok(RawChangeset::new());
    }
    let mut declared = BTreeMap::new();
    let mut missing = Vec::new();
    for &arg in spec.accepts {
        if !R::permitted().contains(&arg) {
            return Err(Error::internal(format!(
                "action `{}` declares argument `{arg}`, which is not a writable field of {} \
                 (private, readonly, managed and key fields cannot be arguments)",
                spec.name,
                R::resource_schema().name,
            )));
        }
        match params.get(arg).filter(|_| !hidden.contains(&arg)) {
            Some(v) => {
                declared.insert(arg.to_string(), v.clone());
            }
            None if !R::nullable_input_fields().contains(&arg) => missing.push(arg),
            None => {}
        }
    }
    let mut args = R::changeset(&declared).into_raw();
    if !create {
        args = args.relax_required_for_update();
    }
    // A non-nullable argument sent blank (`count=""`, `flag=""`) casts to no value, which the
    // update would skip: it is as absent as one never sent, so it is missing too (an action
    // reading `ctx.arg(Post::COUNT)` relies on a required argument being there).
    for &arg in spec.accepts {
        if declared.contains_key(arg)
            && !R::nullable_input_fields().contains(&arg)
            && args.errors().get(arg).is_none()
            && args.change(arg).is_none_or(|v| v.is_null())
        {
            missing.push(arg);
        }
    }
    for arg in missing {
        // On a create the requiredness check may already have said so.
        if create && args.errors().get(arg).is_some() {
            continue;
        }
        args = args.add_keyed_error(arg, "missing_argument", "is required");
    }
    if args.is_valid() {
        return Ok(args);
    }
    if create {
        // Errors on fields the arguments do not name wait for the body (it may `put` them).
        let declared_bad = spec.accepts.iter().any(|a| args.errors().get(a).is_some());
        if !declared_bad {
            return Ok(args);
        }
        let mut errors = args.errors().clone();
        let others: Vec<String> = errors
            .iter()
            .map(|(f, _)| f.clone())
            .filter(|f| !spec.accepts.contains(&f.as_str()))
            .collect();
        for field in others {
            errors.remove_field(&field);
        }
        return Err(Error::Validation(errors));
    }
    Err(Error::Validation(args.errors().clone()))
}

impl Repo {
    /// Run the typed action `action` (`Post::ACTION_PUBLISH`) on record `id`, trusted:
    /// no actor scope (the [`Actor::System`] path). The action's changeset goes through the
    /// same update path as [`update_with`](Self::update_with), in one transaction, and the
    /// updated record comes back. Use [`as_actor`](Self::as_actor) to run it on behalf of
    /// a caller.
    pub async fn run<R: Actions>(&self, action: ActionRef<R, impl Sized>, id: R::Id) -> Result<R> {
        self.run_with_args(action, id, &BTreeMap::new()).await
    }

    /// [`run`](Self::run) with arguments: the raw params for the fields declared in
    /// `#[action(args(..))]`, cast and validated like any write.
    pub async fn run_with_args<R: Actions>(
        &self,
        action: ActionRef<R, impl Sized>,
        id: R::Id,
        args: &BTreeMap<String, String>,
    ) -> Result<R> {
        run_typed::<R>(
            self,
            &Actor::System,
            &Actor::System,
            action.name,
            id,
            args,
            None,
        )
        .await
    }
}

impl Repo {
    /// Run the member action `action` over `ids` in **one** transaction, trusted (the
    /// [`Actor::System`] path): all or nothing. See [`ActorRepo::run_many`] for the contract.
    pub async fn run_many<R: Actions>(
        &self,
        action: ActionRef<R, impl Sized>,
        ids: &[R::Id],
    ) -> Result<Vec<R>> {
        self.run_many_with_args(action, ids, &BTreeMap::new()).await
    }

    /// [`run_many`](Self::run_many) with arguments (the same raw params for every id).
    pub async fn run_many_with_args<R: Actions>(
        &self,
        action: ActionRef<R, impl Sized>,
        ids: &[R::Id],
        args: &BTreeMap<String, String>,
    ) -> Result<Vec<R>> {
        run_many::<R>(
            self,
            &Actor::System,
            &Actor::System,
            action.name(),
            ids,
            args,
            None,
        )
        .await
    }
}

impl Repo {
    /// [`Actions::run_as`]'s sibling for [`run_many`](Self::run_many): the edges' dispatch. An
    /// actor-aware resource (or any parent-scoped one) goes through the actor's own scope; any
    /// other is trusted, as a single `run_as` leaves it to the edge `Policy`. Not public API.
    #[doc(hidden)]
    pub async fn run_many_as<R: Actions>(
        &self,
        actor: Actor,
        name: &str,
        ids: &[R::Id],
        args: &BTreeMap<String, String>,
    ) -> Result<Vec<R>> {
        if !actor.is_system() && (R::RUSH_PARENT.is_some() || R::rush_actor_aware()) {
            return self
                .as_actor(actor)
                .run_many_named::<R>(name, ids, args)
                .await;
        }
        // Trusted for the resource, but the caller's keys are checked (ADR 0015).
        run_many::<R>(self, &Actor::System, &actor, name, ids, args, None).await
    }
}

impl Repo {
    /// Run the collection action `action` (`Post::ACTION_DRAFT`), trusted: no actor scope (the
    /// [`Actor::System`] path). The action's changeset is created through the same path as
    /// [`create_with`](Self::create_with), in one transaction, and the new record comes back.
    pub async fn run_collection<R: Actions, O>(
        &self,
        action: CollectionActionRef<R, O, impl Sized>,
    ) -> Result<R> {
        self.run_collection_with_args(action, &BTreeMap::new())
            .await
    }

    /// [`run_collection`](Self::run_collection) with arguments: the raw params for the fields
    /// declared in `#[action(args(..))]`, cast and validated like any write.
    pub async fn run_collection_with_args<R: Actions, O>(
        &self,
        action: CollectionActionRef<R, O, impl Sized>,
        args: &BTreeMap<String, String>,
    ) -> Result<R> {
        run_collection::<R>(
            self,
            &Actor::System,
            &Actor::System,
            action.name,
            args,
            None,
        )
        .await
    }
}

impl ActorRepo<'_> {
    /// Run the collection action `action` on behalf of the actor and return the created record.
    ///
    /// The actor passes the same gates as a plain create (an anonymous caller on an owner
    /// resource is `401`; a resource that is not actor-aware is `403`) **and** the action's own
    /// `#[policy(action = ..)] fn(&Actor) -> Access` (`403`; `404` for `deny_as_not_found`);
    /// neither runs the body when it refuses. The row is then created through the create path
    /// (per-field rules, hook, owner stamp, `#[policy(create)]` on the inserted row), so an
    /// action never creates what a plain create by this actor could not, except for the
    /// readonly/private columns the body `put`s on purpose. A parent-scoped resource is run
    /// through its parent: `repo.as_actor(a).under::<Post>(id).await?.run_collection(..)`.
    pub async fn run_collection<R: Actions, O>(
        &self,
        action: CollectionActionRef<R, O, impl Sized>,
    ) -> Result<R> {
        self.run_collection_with_args(action, &BTreeMap::new())
            .await
    }

    /// [`run_collection`](Self::run_collection) with arguments (see
    /// [`Repo::run_collection_with_args`]).
    pub async fn run_collection_with_args<R: Actions, O>(
        &self,
        action: CollectionActionRef<R, O, impl Sized>,
        args: &BTreeMap<String, String>,
    ) -> Result<R> {
        self.run_collection_named::<R>(action.name, args).await
    }

    /// Whether the actor passes the collection action's actor-only gate: the create pre-check
    /// and the action's own policy. Sync and cosmetic, like [`may_create`](Self::may_create):
    /// `true` promises nothing about the inserted row, which is judged when it is written.
    pub fn may_run_collection<R: Actions, O>(
        &self,
        action: CollectionActionRef<R, O, impl Sized>,
    ) -> bool {
        let guard = match self.child_guard::<R>() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let trusted = guard.is_some() && !R::rush_actor_aware();
        let actor = if trusted { Actor::System } else { self.actor() };
        may_run_collection::<R>(&actor, action.name)
    }

    /// The by-name run both the typed handle and string dispatch use.
    pub(crate) async fn run_collection_named<R: Actions>(
        &self,
        name: &str,
        args: &BTreeMap<String, String>,
    ) -> Result<R> {
        let guard = self.child_guard::<R>()?;
        let trusted = guard.is_some() && !R::rush_actor_aware() && !self.actor().is_system();
        if trusted {
            crate::parent::trusted_gate::<R>("running a collection action on")?;
        }
        let actor = if trusted { Actor::System } else { self.actor() };
        // A trusted child run still checks the keys of the caller (ADR 0015).
        run_collection::<R>(self.repo(), &actor, &self.actor(), name, args, guard).await
    }

    /// [`Actions::run_as`]'s dispatch on this handle: the CRUD names and typed actions, through
    /// the handle's own scope (so a handle from [`under`](ActorRepo::under) is what runs a
    /// child's). A name that is neither a CRUD name nor a typed action is a 404.
    #[doc(hidden)]
    pub async fn run_scoped<R: Actions>(
        &self,
        action: &str,
        mut input: ActionCall<R::Id>,
    ) -> Result<ActionOutput<R>> {
        let out = self.run_scoped_ref::<R>(action, &input).await;
        // The call is ours: zero the secret values now, on success and on error alike.
        scrub_call::<R>(action, &mut input);
        out
    }

    async fn run_scoped_ref<R: Actions>(
        &self,
        action: &str,
        input: &ActionCall<R::Id>,
    ) -> Result<ActionOutput<R>> {
        if let Some(spec) = R::__typed_specs().iter().find(|s| s.name == action) {
            if !spec.member {
                if input.id.is_some() {
                    return Err(Error::bad_request(format!(
                        "`{action}` is a collection action: it takes no id"
                    )));
                }
                return Ok(ActionOutput::Record(
                    self.run_collection_named::<R>(spec.name, &input.params)
                        .await?,
                ));
            }
            let id = input
                .id
                .ok_or_else(|| Error::bad_request(format!("`{action}` requires an id")))?;
            return Ok(ActionOutput::Record(
                self.run_with_args(ActionRef::<R>::new(spec.name), id, &input.params)
                    .await?,
            ));
        }
        match action {
            "create" => Ok(ActionOutput::Record(self.create::<R>(&input.params).await?)),
            "list" => Ok(ActionOutput::Collection(self.list::<R>().await?)),
            "show" => {
                let id = input
                    .id
                    .ok_or_else(|| Error::bad_request("`show` requires an id"))?;
                Ok(ActionOutput::Record(self.fetch_or_404::<R>(id).await?))
            }
            "update" => {
                let id = input
                    .id
                    .ok_or_else(|| Error::bad_request("`update` requires an id"))?;
                Ok(ActionOutput::Record(
                    self.update::<R>(id, &input.params).await?,
                ))
            }
            "destroy" => {
                let id = input
                    .id
                    .ok_or_else(|| Error::bad_request("`destroy` requires an id"))?;
                if self.destroy::<R>(id).await? {
                    Ok(ActionOutput::Unit)
                } else {
                    Err(Error::not_found("record not found"))
                }
            }
            other => Err(Error::not_found(format!("unknown action `{other}`"))),
        }
    }

    /// Run the member action `action` over `ids` on behalf of the actor, **all or nothing**: one
    /// transaction, and the first failure rolls back every id.
    ///
    /// Each distinct id goes through exactly the engine a single [`run`](Self::run) does: its own
    /// row lock, its own authorization (the read scope hides a row: `404`; the action's rule
    /// refuses a readable one: `403`), the action's changeset through the update finisher. So a
    /// hidden or missing id is a `404` and a refused one a `403` for the **whole call**, and a
    /// validation failure is a `422` whose `_base` message names the id it came from. On a handle
    /// from [`under`](Self::under) every id must be a child of that parent (another's is a `404`).
    ///
    /// - Ids are de-duplicated (first occurrence wins): a repeated id runs once. An empty list
    ///   is `Ok(vec![])`.
    /// - The records come back in the order the ids were given.
    /// - More than [`RUN_MANY_MAX`] ids (counted as given) is a `400` before any work.
    /// - Rows are processed in ascending id order, so two overlapping calls lock in one order and
    ///   cannot deadlock; which of several failing ids is reported follows that order.
    /// - It runs a **member** action only: the handle is an [`ActionRef`], so a collection
    ///   action's handle (which creates, and takes no id) does not type-check.
    pub async fn run_many<R: Actions>(
        &self,
        action: ActionRef<R, impl Sized>,
        ids: &[R::Id],
    ) -> Result<Vec<R>> {
        self.run_many_with_args(action, ids, &BTreeMap::new()).await
    }

    /// [`run_many`](Self::run_many) with arguments (see [`Repo::run_with_args`]): the same raw
    /// params for every id, cast and validated once.
    pub async fn run_many_with_args<R: Actions>(
        &self,
        action: ActionRef<R, impl Sized>,
        ids: &[R::Id],
        args: &BTreeMap<String, String>,
    ) -> Result<Vec<R>> {
        self.run_many_named::<R>(action.name(), ids, args).await
    }

    /// The by-name run both the typed handle and the edges use.
    #[doc(hidden)]
    pub async fn run_many_named<R: Actions>(
        &self,
        name: &str,
        ids: &[R::Id],
        args: &BTreeMap<String, String>,
    ) -> Result<Vec<R>> {
        let guard = self.child_guard::<R>()?;
        let trusted = guard.is_some() && !R::rush_actor_aware() && !self.actor().is_system();
        if trusted {
            crate::parent::trusted_gate::<R>("running an action on")?;
        }
        let actor = if trusted { Actor::System } else { self.actor() };
        run_many::<R>(self.repo(), &actor, &self.actor(), name, ids, args, guard).await
    }

    /// Whether the actor would pass the action's write rule on every one of `records` (the same
    /// per-row decision as [`may`](Self::may) with `Action::Custom(name)`). UX only, like `may`:
    /// the run decides again, on the locked rows.
    pub async fn may_run_many<R: Actions>(
        &self,
        action: ActionRef<R, impl Sized>,
        records: &[R],
    ) -> Result<bool> {
        let name = action.name();
        for record in records {
            if !self.may(Action::Custom(name), record).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Run the typed action `action` on record `id` on behalf of the actor. On an
    /// `#[rush(actor)]` resource without policies, a record that is missing or not the actor's
    /// is a `404` (never `403`); an anonymous actor never owns one, so it is a `404` too. On a
    /// resource that declares `#[policy]`s, a record the read policy hides (or a missing one) is
    /// a `404` and a readable one the action's rule (else the `update` rule) refuses is a `403`.
    /// A resource that is not actor-aware is refused (`403`) like every other actor-scoped
    /// call. Returns the updated record.
    pub async fn run<R: Actions>(&self, action: ActionRef<R, impl Sized>, id: R::Id) -> Result<R> {
        self.run_with_args(action, id, &BTreeMap::new()).await
    }

    /// [`run`](Self::run) with arguments (see [`Repo::run_with_args`]).
    pub async fn run_with_args<R: Actions>(
        &self,
        action: ActionRef<R, impl Sized>,
        id: R::Id,
        args: &BTreeMap<String, String>,
    ) -> Result<R> {
        let guard = self.child_guard::<R>()?;
        // A child that is not actor-aware runs trusted, as it always has, but only under its
        // parent (the key is matched on the locked row).
        let trusted = guard.is_some() && !R::rush_actor_aware() && !self.actor().is_system();
        if trusted {
            crate::parent::trusted_gate::<R>("running an action on")?;
        }
        let actor = if trusted { Actor::System } else { self.actor() };
        run_typed::<R>(
            self.repo(),
            &actor,
            &self.actor(),
            action.name,
            id,
            args,
            guard,
        )
        .await
    }
}

// Typed input (ADR 0004, G8): the input struct is checked against the action at compile time.
// The value becomes the raw params of the string path, so the cast, the rules, the `prepare`
// step, the policies and the one transaction are the ones that the edges use.

impl Repo {
    /// [`run`](Self::run) with the typed input of the action, trusted. `input` must be the input
    /// struct that the action takes: `repo.run_with(Post::ACTION_SNOOZE, id, &Snooze { .. })`
    /// does not compile with another type. The value still goes through the cast and the
    /// `#[rush(..)]` rules, so a bad value is a `422`. An action that also takes column
    /// arguments (`args(..)`) uses [`run_with_args`](Self::run_with_args).
    pub async fn run_with<R: Actions, I: ActionInput>(
        &self,
        action: ActionRef<R, I>,
        id: R::Id,
        input: &I,
    ) -> Result<R> {
        let params = InputParams::new(input);
        self.run_with_args(action, id, params.as_map()).await
    }

    /// [`run_many`](Self::run_many) with the typed input (the same value for every id).
    pub async fn run_many_with<R: Actions, I: ActionInput>(
        &self,
        action: ActionRef<R, I>,
        ids: &[R::Id],
        input: &I,
    ) -> Result<Vec<R>> {
        let params = InputParams::new(input);
        self.run_many_with_args(action, ids, params.as_map()).await
    }

    /// [`run_collection`](Self::run_collection) with the typed input.
    pub async fn run_collection_with<R: Actions, O, I: ActionInput>(
        &self,
        action: CollectionActionRef<R, O, I>,
        input: &I,
    ) -> Result<R> {
        let params = InputParams::new(input);
        self.run_collection_with_args(action, params.as_map()).await
    }
}

impl ActorRepo<'_> {
    /// [`run`](Self::run) with the typed input of the action, on behalf of the actor. See
    /// [`Repo::run_with`].
    ///
    /// ```ignore
    /// let post = repo
    ///     .as_actor(actor)
    ///     .run_with(Post::ACTION_SNOOZE, id, &Snooze { days: 3, note: None })
    ///     .await?;
    /// ```
    pub async fn run_with<R: Actions, I: ActionInput>(
        &self,
        action: ActionRef<R, I>,
        id: R::Id,
        input: &I,
    ) -> Result<R> {
        let params = InputParams::new(input);
        self.run_with_args(action, id, params.as_map()).await
    }

    /// [`run_many`](Self::run_many) with the typed input: one value for every id, cast and
    /// validated once, in one transaction.
    pub async fn run_many_with<R: Actions, I: ActionInput>(
        &self,
        action: ActionRef<R, I>,
        ids: &[R::Id],
        input: &I,
    ) -> Result<Vec<R>> {
        let params = InputParams::new(input);
        self.run_many_with_args(action, ids, params.as_map()).await
    }

    /// [`run_collection`](Self::run_collection) with the typed input.
    pub async fn run_collection_with<R: Actions, O, I: ActionInput>(
        &self,
        action: CollectionActionRef<R, O, I>,
        input: &I,
    ) -> Result<R> {
        let params = InputParams::new(input);
        self.run_collection_with_args(action, params.as_map()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_input_debug_shows_keys_only() {
        let input = ActionCall::<i64>::new().id(3).params(
            [("password".to_string(), "hunter2".to_string())]
                .into_iter()
                .collect(),
        );
        let shown = format!("{input:?}");
        assert!(shown.contains("password"), "{shown}");
        assert!(!shown.contains("hunter2"), "{shown}");
    }
}
