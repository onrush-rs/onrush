//! # onrush-admin
//!
//! A writable admin for any [`Resource`]. One line mounts it:
//!
//! ```ignore
//! use onrush_admin::AdminResources;
//!
//! let router = Router::new()
//!     .admin_resource::<Post>("/admin/posts")
//!     .admin_resource::<User>("/admin/users");
//! ```
//!
//! `admin_resource` gives the resource these pages:
//!
//! - an index with pagination (`?page=`, `?per_page=`);
//! - `new` and `create`, `edit` and `update`, `show` and `destroy`;
//! - one form for each typed action of the resource: member actions on the show page,
//!   collection actions on the index page, `#[action(many)]` actions as checkboxes.
//!
//! ## One engine, no second path
//!
//! The pages are the [`onrush_web::crud`] engine of derived pages. The admin adds no form
//! code and no validation code. Forms come from `form_for`. Validation, the 422 re-render,
//! CSRF and the `_method` override work as on a derived page. The admin keeps its own URL base
//! and its own chrome (header, acting-actor banner, picker). An app template named
//! `{table}_index.html` never replaces an admin page.
//!
//! ## Every call runs as an explicit actor
//!
//! The admin never runs as `System`. No code path in this crate builds that actor, and the seat
//! that carries the actor refuses it. Each read and write runs as the **acting actor**:
//!
//! - An actor-aware resource runs through `repo.as_actor(actor)`. Owner rules and `#[policy]`
//!   rules apply exactly as they apply to that user.
//! - A resource that is not actor-aware has no owner rule. The installed edge
//!   [`Policy`](onrush_web::authz::Policy) must grant each write (`Create`, `Update`,
//!   `Destroy`, `Custom(name)`). No policy means deny.
//! - The policy answers for the acting actor (`ctx.actor`). While the operator impersonates,
//!   `ctx.impersonator` holds the real actor. A policy that admits only admins gates on
//!   `ctx.impersonator.as_ref().unwrap_or(&ctx.actor)`, then answers the data question for
//!   `ctx.actor`.
//! - Controls follow the acting actor (`can.*`, `actions[].allowed`). The server checks each
//!   route again.
//!
//! ## The actor picker
//!
//! The acting actor starts as the signed-in session actor (revocation-checked). Every admin page
//! shows a banner: "Acting as X (you are Y)". The banner has a reset control and a picker.
//! X and Y are the `#[rush(label)]` of the user (when the app names its user model with
//! `actor_model` or `claims_from`), read as the operator. A user whom the operator may not read,
//! and an app without a user model, print `user {id}` (after the `AdminActorChoices` name, if
//! any).
//!
//! - The picker offers **Anonymous** and **another user**. Type the user id as a uuid or an
//!   integer. Install [`AdminActorChoices`] to offer a select list instead.
//! - The choice is a CSRF-protected `POST {base}/_actor`. The edge Policy is not asked about it. The signed session stores it under the
//!   reserved key `_rush_admin_actor`. Only admin routes read it.
//! - The stored choice is tied to the real actor. When the real session ends (logout, revoked
//!   session, another user), the choice ends with it.
//!
//! ## Impersonation
//!
//! Choosing a user other than yourself is impersonation.
//!
//! - In development and in an in-process test (a `Config::for_test()` config) it is
//!   allowed for **every** actor, a visitor who is not signed in too. Each person who can open
//!   the admin can act as any user. Only the dev-only gate and the allowed-Host gate limit that.
//! - In production it needs an explicit opt-in:
//!   `.manage(AdminImpersonation::allow(|real: &Actor| real.user_any_id() == Some(1.into())))`.
//!   The closure decides who may impersonate. Without the opt-in, production can act only as
//!   yourself or as Anonymous.
//! - Each write made while impersonating emits one `tracing` event with the target
//!   `onrush::admin::audit`. Its fields are `real_actor`, `acting_actor`, `resource`,
//!   `operation`, `id` and `outcome`. Route it with a filter on that target (for example
//!   `RUST_LOG=onrush::admin::audit=info`) or a dedicated `tracing` layer. This event is a log
//!   line, not a table. A resource with `#[rush(audited)]` also writes its own audit rows (the
//!   database trail of `onrush::orm::audit`), which name the real operator as the
//!   `impersonator`. Its show page lists them under **History**.
//!
//! ## Gating
//!
//! - Development and an in-process test (`Config::for_test()`) open the routes. Everywhere
//!   else they answer `404` unless the app calls `.manage(allow_in_production())`. This
//!   includes `RUSH_ENV=test` with `Config::from_env()`: a deployed server in the test
//!   environment follows the production rules.
//! - Development and an in-process test need an allowed Host (loopback, or a name in
//!   `DevHosts`). A refusal is a `403` with a short plain-text reason. `TestClient` sends
//!   `Host: localhost` for you.
//! - Outside development and an in-process test, an installed edge Policy must grant every
//!   operation, including `List`. An in-process test that installs a Policy asks it the same
//!   way. Only a test with no Policy keeps the open rule of development.
//! - `#[rush(private)]` columns never render, in lists or in forms.
//! - A resource with a `#[rush(parent)]` column cannot be mounted flat. `admin_resource` panics
//!   at boot and names the column. Mount it under its parent (see below).
//!
//! ## Nested pages
//!
//! A child with `#[rush(parent)]` gets admin pages under its parent:
//!
//! ```ignore
//! let router = Router::new().admin_resource_nested::<Post>("/admin/posts", |nest| {
//!     nest.child::<Comment>("/comments")
//! });
//! // /admin/posts/{post_id}/comments, /new, /{id}, /{id}/edit, and each typed action
//! ```
//!
//! - Every page loads the parent first, as the acting actor. A hidden or missing parent is
//!   `404`. The child is read and written through `repo.as_actor(actor).under::<Post>(id)`.
//!   The data layer stamps the parent key on create. A child of another parent is `404`.
//! - The show page of the parent links to each child index. Child pages link back.
//! - The actor picker, impersonation gate, edge Policy rule and audit event work as on a
//!   flat mount. A child that is not actor-aware needs the edge Policy to grant each write.
//! - Outside development (and in an in-process test that installs a Policy), the edge Policy
//!   must also grant `Show` on the parent, with its id.
//! - One level only. The parent must not have a `#[rush(parent)]` column itself.
//!
//! ## Wiring
//!
//! Mount the admin inside the browser pipeline, so sessions and CSRF work. A write outside it
//! answers `500`, under the API pipeline too:
//!
//! ```ignore
//! let admin = Router::new().admin_resource::<Post>("/admin/posts");
//! let router = PolicyRouter::browser(admin.merge(routes()), state);
//! ```

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::Extension;
use axum::Router;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use onrush_core::{Actor, AnyId, Error, Result};
use onrush_orm::{Actions, Resource};
use onrush_web::admin_seat::{AdminGuard, AdminMarker, AdminSeat};
use onrush_web::authz::actor_from_session_checked;
use onrush_web::middleware::BrowserPipelined;
use onrush_web::{AppState, Conn, Flash, Session};
use serde::Serialize;
use serde_json::json;

mod sealed {
    /// Sealed so `AdminResources` can only ever be implemented for `Router<AppState>`.
    pub trait Sealed {}
    impl Sealed for axum::Router<onrush_web::AppState> {}
}

/// The reserved session key that holds the chosen acting actor. Only admin routes read it.
pub const ACTOR_SESSION_KEY: &str = "_rush_admin_actor";

/// Mount the admin pages of a [`Resource`] onto a router. See the [crate docs](self).
/// Sealed for [`Router<AppState>`](axum::Router); you do not implement it.
pub trait AdminResources: sealed::Sealed {
    /// Mount the admin pages of `R` under `base`: index, new, create, show, edit, update,
    /// destroy, one route for each typed action, and `POST {base}/_actor` (the picker).
    ///
    /// # Panics
    ///
    /// At boot, when `R` has a `#[rush(parent)]` column. Use
    /// [`admin_resource_nested`](Self::admin_resource_nested) for its parent.
    fn admin_resource<R: Resource + Actions + Serialize>(self, base: &str) -> Self;

    /// [`admin_resource`](Self::admin_resource) for `P`, plus nested admin pages for each child
    /// that the closure adds with [`AdminChildren::child`]. Each child is a resource with
    /// `#[rush(parent)]` naming `P`. Its pages live at `{base}/{p_id}/{segment}` and read and
    /// write only through `P`, as the acting actor. The show page of `P` links to them.
    ///
    /// # Panics
    ///
    /// At boot, when `P` has a `#[rush(parent)]` column (one level only), when a child has no
    /// `#[rush(parent)]` column or one that names another parent, when a path is malformed, or
    /// when a child segment overlaps a route of `P` (`/edit`, an action of `P`, another child).
    fn admin_resource_nested<P: Resource + Actions + Serialize>(
        self,
        base: &str,
        children: impl FnOnce(AdminChildren<P>) -> AdminChildren<P>,
    ) -> Self;
}

type ChildMounter = Box<dyn FnOnce(&str) -> (Router<AppState>, String)>;

/// The nested admin pages of the parent `P`. Built inside the closure of
/// [`AdminResources::admin_resource_nested`].
pub struct AdminChildren<P> {
    children: Vec<(String, ChildMounter)>,
    parent: std::marker::PhantomData<fn() -> P>,
}

impl<P: Resource + Actions + Serialize> AdminChildren<P> {
    /// Add the admin pages of the child `R` under `segment` (`"/comments"`).
    #[must_use]
    pub fn child<R: Resource + Actions + Serialize>(mut self, segment: &str) -> Self {
        let segment = segment.to_string();
        let seg = segment.clone();
        self.children.push((
            segment,
            Box::new(move |parent_base| {
                let routes =
                    onrush_web::crud::mount_admin_nested::<P, R>(Router::new(), parent_base, &seg);
                (routes, seg)
            }),
        ));
        self
    }
}

impl AdminResources for Router<AppState> {
    fn admin_resource<R: Resource + Actions + Serialize>(self, base: &str) -> Self {
        self.admin_resource_nested::<R>(base, |nest| nest)
    }

    fn admin_resource_nested<P: Resource + Actions + Serialize>(
        self,
        base: &str,
        children: impl FnOnce(AdminChildren<P>) -> AdminChildren<P>,
    ) -> Self {
        onrush_orm::policy::assert_sign_in_enforced::<P>("admin_resource");
        let nest = children(AdminChildren {
            children: Vec::new(),
            parent: std::marker::PhantomData,
        });
        let segments: Vec<&str> = nest.children.iter().map(|(s, _)| s.as_str()).collect();
        // `{base}/{id}/edit` and `{base}/{id}/{action}` are routes of the parent: a child segment
        // with the same first word would overlap them.
        for (i, segment) in segments.iter().enumerate() {
            let first = segment
                .trim_start_matches('/')
                .split('/')
                .next()
                .unwrap_or("");
            let taken = first == "edit"
                || P::resource_schema().actions.iter().any(|a| a.name == first)
                || segments[..i].contains(segment);
            assert!(
                !taken,
                "admin_resource_nested({base:?}): the child segment {segment:?} is already a \
                 route of `{}` (its edit page, one of its actions, or another child)",
                P::resource_schema().name
            );
        }
        let guard = Guard {
            base: base.to_string(),
            child: None,
        };
        let routes = onrush_web::crud::mount_admin::<P>(Router::new(), base, &segments)
            .route(&format!("{base}/_actor"), post(switch_actor))
            .layer(Extension(AdminMarker(Arc::new(guard))));
        let mut router = self.merge(routes);
        for (_, mount) in nest.children {
            let (routes, segment) = mount(base);
            let guard = Guard {
                base: base.to_string(),
                child: Some(segment),
            };
            router = router.merge(routes.layer(Extension(AdminMarker(Arc::new(guard)))));
        }
        router
    }
}

/// App-scoped production opt-in. Install with `.manage(allow_in_production())`.
/// Applications remain responsible for authenticating every admin route.
#[derive(Clone, Copy, Debug)]
pub struct AllowAdminInProduction;

/// Explicitly enable the admin for the app that manages this value.
/// Migration: replace `allow_in_production();` with
/// `Onrush::new(config, repo).manage(allow_in_production())`.
#[must_use = "install this value with Onrush::manage; admin opt-in is app-scoped"]
pub fn allow_in_production() -> AllowAdminInProduction {
    AllowAdminInProduction
}

fn admin_allowed(state: &AppState) -> bool {
    state.is_dev() || state.is_test_harness() || state.get::<AllowAdminInProduction>().is_some()
}

/// The production opt-in for impersonation. Install with
/// `.manage(AdminImpersonation::allow(|real| ..))`. The closure gets the **real** actor (the
/// signed-in session actor) and says whether it may act as another user. Development and an
/// in-process test (`Config::for_test()`) always allow impersonation. Without this value, production allows none.
#[derive(Clone)]
pub struct AdminImpersonation(Arc<dyn Fn(&Actor) -> bool + Send + Sync>);

impl AdminImpersonation {
    /// Let the actors for which `decide` returns `true` act as other users.
    #[must_use = "install this value with Onrush::manage"]
    pub fn allow(decide: impl Fn(&Actor) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(decide))
    }
}

impl std::fmt::Debug for AdminImpersonation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AdminImpersonation(..)")
    }
}

type ChoiceFuture = Pin<Box<dyn Future<Output = Vec<(AnyId, String)>> + Send>>;

/// Users the picker offers in a select list, instead of a text box. Install with
/// `.manage(AdminActorChoices::new(|state| async move { vec![(AnyId::from(1), "Ada".into())] }))`.
/// The list is a convenience: the server accepts any valid user id the impersonation gate allows.
#[derive(Clone)]
pub struct AdminActorChoices(Arc<dyn Fn(AppState) -> ChoiceFuture + Send + Sync>);

impl AdminActorChoices {
    /// Offer the `(id, label)` pairs the closure returns. It runs on each admin page view.
    #[must_use = "install this value with Onrush::manage"]
    pub fn new<F, Fut>(list: F) -> Self
    where
        F: Fn(AppState) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Vec<(AnyId, String)>> + Send + 'static,
    {
        Self(Arc::new(move |state| Box::pin(list(state))))
    }
}

impl std::fmt::Debug for AdminActorChoices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AdminActorChoices(..)")
    }
}

/// Whether `real` may act as another user: always in development and an in-process test, else
/// the opt-in decides.
fn may_impersonate(state: &AppState, real: &Actor) -> bool {
    state.is_dev()
        || state.is_test_harness()
        || state
            .get::<AdminImpersonation>()
            .is_some_and(|opt_in| (opt_in.0)(real))
}

// ---------------------------------------------------------------------------------------
// The stored choice
// ---------------------------------------------------------------------------------------

/// `anon` or `user:{id}`. `System` has no tag: it can never be stored or read back.
fn tag(actor: &Actor) -> Option<String> {
    match actor {
        Actor::Anonymous => Some("anon".to_string()),
        Actor::User { id, .. } => Some(format!("user:{id}")),
        _ => None,
    }
}

fn untag(text: &str) -> Option<Actor> {
    if text == "anon" {
        return Some(Actor::Anonymous);
    }
    text.strip_prefix("user:")
        .and_then(|id| id.parse::<AnyId>().ok())
        .map(Actor::user)
}

/// The stored value: the real actor the choice was made for, then the chosen actor.
fn stored_value(real: &Actor, acting: &Actor) -> Option<String> {
    Some(format!("{}>{}", tag(real)?, tag(acting)?))
}

fn read_choice(session: &Session) -> Option<(Actor, Actor)> {
    let raw = session.get(ACTOR_SESSION_KEY)?;
    let (real, acting) = raw.split_once('>')?;
    Some((untag(real)?, untag(acting)?))
}

/// The actor this request acts as. A stored choice counts only while it still fits: it must
/// belong to the **current** real actor (a logout, a revoked session or another user ends it),
/// and a user other than the real one must pass the impersonation gate.
fn resolve(state: &AppState, session: &Session, real: &Actor) -> Actor {
    let Some((for_real, acting)) = read_choice(session) else {
        return *real;
    };
    if for_real != *real {
        // The real session ended or changed: the choice ends with it, for good.
        session.delete(ACTOR_SESSION_KEY);
        return *real;
    }
    match acting {
        Actor::Anonymous => Actor::Anonymous,
        Actor::User { .. } if acting == *real => *real,
        Actor::User { .. } if may_impersonate(state, real) => acting,
        _ => *real,
    }
}

/// The banner text of `actor`: the user label (`#[rush(label)]` of the model that the app names
/// with `actor_model`), else the name that the picker offers and the id, else the id. A user whom
/// the operator may not read has no label: the banner prints the name and the id. The operator
/// chose that id, and the picker prints the same text.
fn label(
    actor: &Actor,
    choices: &[(AnyId, String)],
    labels: Option<&BTreeMap<String, String>>,
) -> Option<String> {
    match actor {
        Actor::Anonymous => None,
        Actor::User { id, .. } => Some(match labels.and_then(|found| found.get(&id.to_string())) {
            Some(name) => name.clone(),
            None => match choices.iter().find(|(c, _)| *c == *id) {
                Some((_, name)) => format!("{name} (user {id})"),
                None => format!("user {id}"),
            },
        }),
        _ => Some("unknown".to_string()),
    }
}

// ---------------------------------------------------------------------------------------
// The guard: gate, resolve the actor, build the chrome
// ---------------------------------------------------------------------------------------

struct Guard {
    /// The admin base of the flat resource. For a nested child, the base of its parent.
    base: String,
    /// The child segment (`/comments`) of a nested mount.
    child: Option<String>,
}

impl Guard {
    /// The index page this request belongs to, as a path: the base, or for a nested child
    /// `{base}/{parent id}{segment}` read from the request path.
    fn home(&self, path: &str) -> String {
        let Some(segment) = &self.child else {
            return self.base.clone();
        };
        let id = path
            .strip_prefix(self.base.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
            .and_then(|rest| rest.split('/').next())
            .filter(|id| !id.is_empty());
        match id {
            Some(id) => format!("{}/{id}{segment}", self.base),
            None => self.base.clone(),
        }
    }
}

#[async_trait::async_trait]
impl AdminGuard for Guard {
    async fn admit(
        &self,
        parts: &mut Parts,
        state: &AppState,
        session: &Session,
    ) -> std::result::Result<AdminSeat, Response> {
        // Development and an in-process test (`Config::for_test()`) need an allowed Host.
        // Everything else (production, and `RUSH_ENV=test` from `Config::from_env`) answers
        // `404` below unless the app opted in, and then follows the production rules.
        if state.is_dev() || state.is_test_harness() {
            onrush_web::dev_hosts::enforce_host(parts, state)
                .map_err(axum::response::IntoResponse::into_response)?;
        }
        if !admin_allowed(state) {
            return Err(Error::not_found("this page").into_response());
        }
        // A write needs the session and the CSRF check of the browser pipeline. Outside it, a
        // form `POST` has neither, so refuse it instead of writing without them. The API
        // pipeline is not enough: it checks CSRF and the origin only when a session cookie
        // comes with the request, so a cookie-less cross-site `POST` would act as Anonymous.
        let safe = matches!(
            parts.method,
            axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
        );
        if !safe && parts.extensions.get::<BrowserPipelined>().is_none() {
            return Err(Error::internal(
                "onrush-admin writes need the browser pipeline (sessions and CSRF): mount the \
                 admin inside `PolicyRouter::browser(..)`",
            )
            .into_response());
        }
        let real = actor_from_session_checked(session, state).await;
        // The impersonated user holds its own roles, not those of the operator.
        let acting = state
            .repo()
            .resolve_actor_or_closed(resolve(state, session, &real))
            .await;
        let choices = match state.get::<AdminActorChoices>() {
            Some(c) => (c.0)(state.clone()).await,
            None => Vec::new(),
        };
        // The names of the users on the banner and in the picker: one read, as the operator
        // (the person who looks at the page), with the rule of the other derived pages.
        let mut user_ids: Vec<String> = Vec::new();
        for actor in [&acting, &real] {
            if let Actor::User { id, .. } = actor {
                user_ids.push(id.to_string());
            }
        }
        // The acting and the real user go first: the read takes at most `LABELS_MAX` keys, and
        // a long picker list must not push the banner users out.
        for (id, _) in &choices {
            let id = id.to_string();
            if !user_ids.contains(&id) {
                user_ids.push(id);
            }
        }
        user_ids.dedup();
        // The read takes no more keys: an id past the cap keeps the picker text, and the edge
        // policy is not asked about it.
        user_ids.truncate(onrush_orm::LABELS_MAX);
        let labels = onrush_web::admin_seat::admin_user_labels(
            state, &*parts, session, real, &user_ids,
        )
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "the admin banner prints ids: the user labels did not load");
            None
        });
        let can_impersonate = may_impersonate(state, &real);
        let mode = if acting == real {
            "self"
        } else if acting == Actor::Anonymous {
            "anonymous"
        } else {
            "user"
        };
        // Back to the same index page (the page number stays). Another page would be a `404` for
        // an actor who cannot see its record, and a form `POST` is not a page.
        let home = self.home(parts.uri.path());
        let return_to = match parts.uri.path_and_query() {
            Some(p) if parts.method == axum::http::Method::GET && p.path() == home => {
                p.as_str().to_string()
            }
            _ => home.clone(),
        };
        let select: Vec<_> = choices
            .iter()
            .map(|(id, name)| {
                let text = labels.as_ref().and_then(|l| l.get(&id.to_string()));
                json!({
                    "value": id.to_string(),
                    "label": match text {
                        Some(label) => label.clone(),
                        None => format!("{name} (user {id})"),
                    },
                    "selected": Actor::user(*id) == acting,
                })
            })
            .collect();
        let acting_label = label(&acting, &choices, labels.as_ref());
        let real_label = label(&real, &choices, labels.as_ref());
        let chrome = json!({
            "home": home,
            "switch_url": format!("{}/_actor", self.base),
            "return_to": return_to,
            "acting": acting_label.as_deref().unwrap_or_default(),
            "real": real_label.as_deref().unwrap_or_default(),
            // The page prints the word for "Anonymous" in the locale of the request.
            "acting_anonymous": acting_label.is_none(),
            "real_anonymous": real_label.is_none(),
            "mode": mode,
            "impersonating": acting != real,
            "can_impersonate": can_impersonate,
            "choices": if select.is_empty() { serde_json::Value::Null } else { select.into() },
        });
        AdminSeat::new(real, acting, chrome).map_err(IntoResponse::into_response)
    }
}

// ---------------------------------------------------------------------------------------
// The picker
// ---------------------------------------------------------------------------------------

/// A local path only: one leading slash, no scheme, no backslash, no control character.
fn local_path(raw: &str) -> Option<&str> {
    let ok = raw.starts_with('/')
        && !raw.starts_with("//")
        && !raw.contains('\\')
        && !raw.chars().any(char::is_control);
    ok.then_some(raw)
}

/// `POST {base}/_actor`: switch the acting actor. The browser pipeline checks CSRF first.
async fn switch_actor(conn: Conn) -> Result<Response> {
    let seat = conn
        .admin_seat()
        .ok_or_else(|| Error::internal("the admin picker ran without an admin seat"))?;
    let real = seat.real();
    let return_to = conn
        .input()
        .get("return")
        .and_then(local_path)
        .unwrap_or("/")
        .to_string();
    let target = match conn.input().get("mode").unwrap_or("") {
        "self" => real,
        "anonymous" => Actor::Anonymous,
        "user" => {
            let raw = ["user_id", "choice"]
                .iter()
                .filter_map(|name| conn.input().get(name))
                .map(str::trim)
                .find(|text| !text.is_empty())
                .unwrap_or("");
            match raw.parse::<AnyId>() {
                Ok(id) => Actor::user(id),
                Err(_) => {
                    return Ok(conn
                        .flash(Flash::Error, &conn.t("admin_user_id_invalid"))
                        .redirect(&return_to));
                }
            }
        }
        _ => return Err(Error::bad_request("unknown actor choice")),
    };
    if matches!(target, Actor::User { .. })
        && target != real
        && !may_impersonate(conn.state(), &real)
    {
        tracing::warn!(
            target: "onrush::admin::audit",
            real_actor = tag(&real).as_deref().unwrap_or("other"),
            requested_actor = tag(&target).as_deref().unwrap_or("other"),
            operation = "impersonate",
            outcome = "denied",
            "admin impersonation refused"
        );
        return Err(Error::forbidden(
            "impersonation is not allowed for this actor",
        ));
    }
    let session = conn.session();
    match (target == real, stored_value(&real, &target)) {
        (false, Some(value)) => {
            session.put(ACTOR_SESSION_KEY, value);
            if matches!(target, Actor::User { .. }) {
                tracing::info!(
                    target: "onrush::admin::audit",
                    real_actor = tag(&real).as_deref().unwrap_or("other"),
                    acting_actor = tag(&target).as_deref().unwrap_or("other"),
                    operation = "impersonate",
                    outcome = "ok",
                    "admin impersonation started"
                );
            }
        }
        _ => session.delete(ACTOR_SESSION_KEY),
    }
    Ok(conn
        .flash(Flash::Info, &conn.t("admin_actor_changed"))
        .redirect(&return_to))
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_orm::{BelongsTo, uuid::Uuid};

    #[derive(Clone, toasty::Model, onrush_orm::Resource)]
    struct Post {
        #[key]
        #[auto]
        id: Uuid,
        #[rush(required)]
        title: String,
    }

    #[derive(Clone, toasty::Model, onrush_orm::Resource)]
    struct Remark {
        #[key]
        #[auto]
        id: Uuid,
        #[rush(required)]
        body: String,
        #[rush(parent)]
        #[index]
        post_id: Uuid,
        #[belongs_to(key = post_id, references = id)]
        post: BelongsTo<Post>,
    }

    /// A flat listing of every row has no parent to check, so a parent-scoped resource is not
    /// mountable (a boot panic naming the column), dev or not.
    #[test]
    fn a_parent_scoped_resource_is_refused_at_mount() {
        let result = std::panic::catch_unwind(|| {
            let _ = Router::<AppState>::new().admin_resource::<Remark>("/admin/remarks");
        });
        let msg = result
            .unwrap_err()
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(
            msg.contains("#[rush(parent)]") && msg.contains("post_id"),
            "{msg}"
        );
    }

    #[test]
    fn a_stored_choice_round_trips_and_never_holds_system() {
        let real = Actor::user(7);
        let acting = Actor::user(Uuid::nil());
        let text = stored_value(&real, &acting).unwrap();
        let (r, a) = text.split_once('>').unwrap();
        assert_eq!((untag(r), untag(a)), (Some(real), Some(acting)));
        assert_eq!(stored_value(&real, &Actor::System), None);
        assert_eq!(stored_value(&Actor::System, &real), None);
        assert_eq!(untag("system"), None);
        assert_eq!(untag("user:nope"), None);
    }

    #[test]
    fn the_seat_refuses_system() {
        assert!(AdminSeat::new(Actor::Anonymous, Actor::System, json!({})).is_err());
        assert!(AdminSeat::new(Actor::System, Actor::Anonymous, json!({})).is_err());
        assert!(AdminSeat::new(Actor::Anonymous, Actor::user(1), json!({})).is_ok());
    }

    #[test]
    fn a_return_path_must_be_local() {
        assert_eq!(
            local_path("/admin/posts?page=2"),
            Some("/admin/posts?page=2")
        );
        for bad in [
            "//evil.example",
            "https://evil.example",
            "/a\\b",
            "x",
            "/a\nb",
        ] {
            assert_eq!(local_path(bad), None, "{bad}");
        }
    }
}
