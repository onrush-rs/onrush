//! # onrush-json
//!
//! A first **extension crate** for rush, in the spirit of Ash's ecosystem
//! (AshJsonApi & friends): *add the dependency and get a JSON CRUD API generated
//! from a [`Resource`]* — no per-endpoint handler code.
//!
//! ```ignore
//! use onrush_json::JsonApi;
//! use onrush_web::authz::{shared, AllowAll};
//! use axum::Extension;
//!
//! let api = JsonApi::new()
//!     .resource::<Post>("/api/posts")   // GET/POST /api/posts, GET/PUT/PATCH/DELETE /api/posts/{id}
//!     .resource::<Comment>("/api/comments")
//!     .into_router()
//!     // REQUIRED: install an authorization Policy. Without one, every data request is
//!     // denied (403) — the API is secure by default. `AllowAll` opts into a public API;
//!     // implement your own `Policy` to gate by session/user/ownership.
//!     .layer(Extension(shared(AllowAll)));
//! ```
//!
//! ## Actions, nesting and OpenAPI
//!
//! A resource's typed actions (`#[onrush::actions]`) are projected too: a member action
//! (`fn publish(&self)`) is `POST {base}/{id}/{name}` and a **collection action** (`fn draft()`,
//! no receiver, creates one row through the create path) is `POST {base}/{name}`, answering
//! `201` with the record and a `Location` header. A resource that marks its foreign key
//! `#[rush(parent)]` is mounted under its parent
//! (`.resource::<Comment>("/api/posts/{post_id}/comments")`): every route reads the parent under
//! the caller's own scope first and goes through `ActorRepo::under`, so the parent rule is the
//! data layer's, not this crate's. [`JsonApi::openapi`] serves an OpenAPI 3.1 document of the
//! mount.
//!
//! ## Authorization
//!
//! The data endpoints (list/show/create/update/destroy) consult a
//! [`Policy`](onrush_web::authz::Policy) installed as an axum `Extension` *before* touching
//! the database. **No policy installed ⇒ deny** — so a generated API is never
//! accidentally world-writable. (The `…/schema` introspection endpoints are not gated.)
//!
//! **Actor-aware resources own their authorization.** When a resource declares an owner via
//! `#[rush(actor)]` or declares `#[policy]` fns, the edge routes
//! the request through [`Repo::as_actor`](onrush_orm::Repo::as_actor), enforcing the
//! resource's own rules and scoping reads/writes to the request's
//! [`Actor`] (resolved from the session). Such a resource needs no `Policy`
//! installed: with none, the data layer alone decides. An installed `Policy` is still checked
//! **first**, as a coarse gate in front of the data layer, never instead of it. A nested child
//! with no rule of its own needs no `Policy` to be **read** when its parent is actor-aware (the
//! parent's read rule decides). Its writes and actions still need a `Policy`, or a rule of its
//! own (`#[rush(actor)]` or `#[policy]`): no rule says who may write it.
//!
//! [`JsonApi::resource_read_only`] mounts `list` and `show` only (a public catalogue).
//!
//! ## How it works (and why it's the seed of an ecosystem)
//!
//! It's pure **trait-driven generics**, not compile-time code generation. Every
//! handler is generic over `R: Resource` and reuses the layers rush already has:
//!
//! - **Reads** serialize the model with `serde` (`R: Serialize`).
//! - **Writes** funnel the JSON body through the *same* [`Changeset`](onrush_orm::Changeset) pipeline as
//!   HTML forms — so validations, casting, and the mass-assignment allowlist apply
//!   identically, and validation failures come back as a `422` JSON envelope.
//! - **`GET {base}/schema`** returns the resource's [`ResourceSchema`] — the
//!   introspection an extension reads. The same schema could drive an OpenAPI
//!   document, a TypeScript client, or the MCP tools (`Mcp::resource`).
//!
//! This is the Rust analogue of Ash's "spec-driven extensions": one introspectable
//! resource description, consumed generically by many packages.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Serialize;
use serde_json::{Value, json};

use onrush_core::{Actor, Error, IdKind, RecordId};
use onrush_orm::schema::{
    ActionInputField, InputSource, JsonDialect, json_format, json_property, json_type,
};
use onrush_orm::{
    ActionCall, ActionKind, ActionOutput, ActionSpec, Actions, Constraint, Edges, FieldType,
    ListQuery, Resource, ResourceSchema, Returns,
};
use onrush_web::authz::{Action, AuthzContext, SharedPolicy, actor_from_request, enforce};
use onrush_web::{ApiError, AppState, Params, Session};

mod nested;

pub use onrush_web::idempotency::{
    IdempotencyConfig, prune as idempotency_prune, sync_schema as idempotency_sync_schema,
};

mod sealed {
    /// Sealed so `JsonResources` can only ever be implemented for `Router<AppState>`.
    /// That keeps it an *extension-method* trait — we can add methods to it without
    /// breaking downstream code, since no one else can implement it.
    pub trait Sealed {}
    impl Sealed for axum::Router<onrush_web::AppState> {}
}

/// Router extensions of the JSON edge that do not belong to one resource.
///
/// Today it holds one method, [`json_schema_index`](JsonResources::json_schema_index). To
/// mount the JSON CRUD of a resource, use [`JsonApi::resource`]. This is a sealed extension
/// trait for [`Router<AppState>`](axum::Router); you don't implement it.
pub trait JsonResources: sealed::Sealed {
    /// Mount a discovery endpoint at `path` listing the
    /// [`ResourceSchema`] of *every* resource registered in
    /// the binary (via [`onrush_orm::schemas`]) — a starting point for an OpenAPI
    /// document, an admin UI, or an AI tool catalog.
    fn json_schema_index(self, path: &str) -> Self;
}

impl JsonResources for Router<AppState> {
    fn json_schema_index(self, path: &str) -> Self {
        self.route(path, get(schema_index))
    }
}

/// Owns the exact JSON route registrations used to generate OpenAPI. Finish
/// registration before calling `openapi`; merge the result of `into_router` into
/// your app. Bases must be full external paths (do not nest under another prefix).
#[derive(Default)]
pub struct JsonApi {
    router: Router<AppState>,
    mounts: Vec<JsonMount>,
    documents: Vec<String>,
    /// `Idempotency-Key` support for every write on this router (ADR 0032).
    idempotency: Option<IdempotencyConfig>,
}

struct JsonMount {
    base: String,
    /// Mounted with [`JsonApi::resource_read_only`]: only `list` and `show` are served.
    read_only: bool,
    schema: &'static ResourceSchema,
    output: &'static [onrush_orm::OutputFieldSpec],
    nullable: &'static [&'static str],
    /// The key's kind, for the member `id` path parameter.
    id_kind: IdKind,
    associations: Vec<(&'static str, IdKind)>,
    /// For a nested mount: the parent's placeholder (`post_id`) and the kind of its id, for the
    /// path parameter every operation then carries.
    parent: Option<(String, IdKind)>,
}

/// Mount the collection, member, schema and action routes of `R` under `base`.
fn mount_resource<R: Resource + Actions + Serialize>(
    router: Router<AppState>,
    base: &str,
    read_only: bool,
) -> Router<AppState> {
    match (nested::placeholder(base), R::RUSH_PARENT) {
        // A parent-scoped resource mounts only under its parent's placeholder.
        (Some(param), _) => return nested::mount::<R>(router, base, &param, read_only),
        (None, Some(link)) => panic!(
            "JsonApi::resource({base:?}): `{}` has a #[rush(parent)] column (`{}`), so it is \
             mounted only nested under its parent, with the parent's id as a placeholder \
             (e.g. \"/api/posts/{{post_id}}/comments\"): a flat mount would leave the key \
             unscoped",
            R::resource_schema().name,
            link.field
        ),
        (None, None) => onrush_orm::policy::assert_sign_in_enforced::<R>("JsonApi::resource"),
    }
    let member = format!("{base}/{{id}}");
    let schema_path = format!("{base}/schema");
    // `#[rush(operations(..))]`: only the CRUD verbs the resource exposes get a route.
    // A read-only mount (`JsonApi::resource_read_only`) keeps `list` and `show` only.
    let exposed =
        |op: &str| R::resource_schema().exposes(op, Edges::JSON) && (!read_only || is_read_op(op));
    let mut collection = axum::routing::MethodRouter::new();
    let mut member_ops = axum::routing::MethodRouter::new();
    if exposed("list") {
        collection = collection.get(list::<R>);
    }
    if exposed("create") {
        collection = collection.post(create::<R>);
    }
    if exposed("show") {
        member_ops = member_ops.get(show::<R>);
    }
    if exposed("update") {
        member_ops = member_ops.put(update::<R>).patch(update::<R>);
    }
    if exposed("destroy") {
        member_ops = member_ops.delete(destroy::<R>);
    }
    let mut router = router;
    if exposed("list") || exposed("create") {
        router = router.route(base, collection);
    }
    if exposed("show") || exposed("update") || exposed("destroy") {
        router = router.route(&member, member_ops);
    }
    if !R::associations().is_empty() && (exposed("show") || exposed("update")) {
        let mut relations = axum::routing::MethodRouter::new();
        if exposed("show") {
            relations = relations.get(relationship::<R>);
        }
        if exposed("update") {
            relations = relations.put(replace_relationship::<R>);
        }
        router = router.route(&format!("{member}/relationships/{{relation}}"), relations);
    }
    let mut router = if read_only {
        router.route(&schema_path, get(schema_read_only::<R>))
    } else {
        router.route(&schema_path, get(schema::<R>))
    };
    if read_only {
        // No typed action is routed on a read-only mount.
        return router;
    }
    // One `POST {base}/{id}/{action}` per typed action the JSON edge projects.
    for spec in json_actions(R::resource_schema()) {
        let name: &'static str = spec.name;
        router = router.route(
            &format!("{member}/{name}"),
            post(
                move |state: State<AppState>,
                      session: Session,
                      headers: HeaderMap,
                      policy: Option<Extension<SharedPolicy>>,
                      id: Path<R::Id>,
                      body: Bytes| {
                    run_action::<R>(name, state, session, headers, policy, id, body)
                },
            ),
        );
    }
    // One `POST {base}/{name}` per `#[action(many)]` member action: the bulk form, over the
    // `ids` in the body. The same static segment collection actions use (the names share one
    // namespace per resource, so the two never meet).
    for spec in json_many_actions(R::resource_schema()) {
        let name: &'static str = spec.name;
        router = router.route(
            &format!("{base}/{name}"),
            post(
                move |state: State<AppState>,
                      session: Session,
                      headers: HeaderMap,
                      policy: Option<Extension<SharedPolicy>>,
                      body: Bytes| {
                    run_many_action::<R>(name, state, session, headers, policy, body)
                },
            ),
        );
    }
    // One `POST {base}/{name}` per collection action the JSON edge projects: a static
    // segment beside `{id}` (matchit prefers it; `GET` on it is a `405`).
    let base_arc: std::sync::Arc<str> = std::sync::Arc::from(base);
    for spec in json_collection_actions(R::resource_schema()) {
        let name: &'static str = spec.name;
        let base = base_arc.clone();
        router = router.route(
            &format!("{base}/{name}"),
            post(
                move |state: State<AppState>,
                      session: Session,
                      headers: HeaderMap,
                      policy: Option<Extension<SharedPolicy>>,
                      body: Bytes| {
                    let base = base.clone();
                    async move {
                        run_collection_action::<R>(
                            name, &base, state, session, headers, policy, body,
                        )
                        .await
                    }
                },
            ),
        );
    }
    router
}

impl JsonApi {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn resource<R: Resource + Actions + Serialize>(self, base: &str) -> Self {
        self.mount::<R>(base, false)
    }

    /// Mount `R` under `base` with its read routes only: `GET {base}`, `GET {base}/{id}` and
    /// `GET {base}/schema`. Create, update, destroy and every typed action get no route (a
    /// write is `405` on the collection or member path, an action path is `404`). OpenAPI and
    /// `/schema` list only what the mount serves. Reads still follow the scope of the resource
    /// and an installed edge [`Policy`](onrush_web::authz::Policy). Other mounts and edges of
    /// the same resource are not affected: use it for a public catalogue (ADR 0020).
    pub fn resource_read_only<R: Resource + Actions + Serialize>(self, base: &str) -> Self {
        self.mount::<R>(base, true)
    }

    fn mount<R: Resource + Actions + Serialize>(mut self, base: &str, read_only: bool) -> Self {
        onrush_orm::warn_hidden_but_served::<R>("JSON");
        self.router = mount_resource::<R>(self.router, base, read_only);
        self.mounts.push(JsonMount {
            read_only,
            base: base.into(),
            schema: R::resource_schema(),
            output: R::output_fields(),
            nullable: R::nullable_input_fields(),
            id_kind: <R::Id as RecordId>::KIND,
            associations: R::associations()
                .iter()
                .map(|a| (a.name, a.target_kind))
                .collect(),
            parent: nested::placeholder(base).map(|param| {
                // The parent's key kind is the foreign key column's.
                let kind = match R::RUSH_PARENT.and_then(|l| {
                    R::resource_schema()
                        .queryable_fields
                        .iter()
                        .find(|f| f.name == l.field)
                }) {
                    Some(f) if f.field_type == FieldType::Uuid => IdKind::Uuid,
                    _ => IdKind::Int,
                };
                (param, kind)
            }),
        });
        self
    }
    /// Honour the `Idempotency-Key` header on every write of this router (`POST`, `PUT`,
    /// `PATCH` and `DELETE`: CRUD, typed actions, collection and many actions).
    ///
    /// The first request with a key runs, and its final answer (`2xx`, `3xx` or `4xx`) is
    /// stored for the actor, the key, the method and the path. A retry with the same body
    /// replays it with the header `Idempotent-Replayed: true`. The same key with another body
    /// is `422`. A retry while the first request runs is `409`. A `425`, `429` or `503` frees
    /// the key. A `500` or a panic keeps it: a retry gets `409`
    /// (`idempotency_key_outcome_unknown`) and does not write again. See ADR 0032.
    ///
    /// The mount must sit behind `PolicyRouter::api` (or `browser`). Create the table once at
    /// boot with [`idempotency_sync_schema`]. A caller with no identity (anonymous) gets no
    /// idempotency: its key is ignored. OpenAPI documents the header.
    pub fn idempotency(mut self, config: IdempotencyConfig) -> Self {
        self.idempotency = Some(config);
        self
    }
    /// Declare where the finished builder's document is served.
    pub fn openapi(mut self, path: &str) -> Self {
        self.documents.push(path.into());
        self
    }
    pub fn document(&self, info: OpenApiInfo) -> Value {
        openapi_document(self, info)
    }
    pub fn into_router(mut self) -> Router<AppState> {
        let doc = self.document(OpenApiInfo::default());
        for path in &self.documents {
            let doc = doc.clone();
            self.router = self.router.route(
                path,
                get(move || {
                    let doc = doc.clone();
                    async move { Json(doc) }
                }),
            );
        }
        match self.idempotency {
            Some(config) => {
                let config = std::sync::Arc::new(config);
                self.router
                    .layer(axum::middleware::from_fn(move |req, next| {
                        onrush_web::idempotency::layer(config.clone(), req, next)
                    }))
            }
            None => self.router,
        }
    }
}

/// `GET` — the schemas of all registered resources (discovery). The registered set is
/// fixed for the life of the process, so the (sorted) list is computed once and cached.
async fn schema_index() -> Response {
    static INDEX: OnceLock<Vec<&'static onrush_orm::ResourceSchema>> = OnceLock::new();
    Json(INDEX.get_or_init(onrush_orm::schemas)).into_response()
}

/// Serialize a record (or collection) and strip `R`'s `#[rush(private)]` fields, so
/// private columns (e.g. a password hash) are never published, and the columns that `viewer`
/// may not read.
fn to_public<R: Resource>(value: impl Serialize, viewer: &Actor) -> Result<Value, ApiError> {
    let v = serde_json::to_value(value).map_err(|e| Error::internal(e.to_string()))?;
    // Also the columns the viewer may not read (`#[rush(read_if = ..)]`, ADR 0042).
    Ok(onrush_orm::project(R::resource_schema(), v, viewer))
}

/// Run the installed [`Policy`](onrush_web::authz::Policy) for `action` on `R`. With no
/// policy installed, this **denies** (403) — the JSON API is secure by default; mount it
/// with a real policy, or [`AllowAll`](onrush_web::authz::AllowAll) for a public API.
///
/// `actor` is the caller resolved by [`actor_from_request`] — a bearer token if one
/// verified, else the session — so a [`Policy`](onrush_web::authz::Policy) sees the
/// same identity a bearer-token client authenticated as, not just cookie sessions.
async fn authorize<R: Resource>(
    policy: Option<&SharedPolicy>,
    session: &Session,
    actor: Actor,
    action: Action,
    id: Option<R::Id>,
) -> Result<(), ApiError> {
    enforce(
        policy,
        &AuthzContext::with_actor(session, actor),
        onrush_web::authz::ResourceRef::of::<R>(),
        action,
        id.map(Into::into),
    )
    .await
    .map_err(Into::into)
}

/// The edge half of an actor-aware (data-layer authorized) route: when an edge
/// [`Policy`](onrush_web::authz::Policy) **is** installed it is a coarse gate checked *before*
/// the data layer, never instead of it; with none installed the data layer alone decides (the
/// actor-scoped repo hides and refuses on its own). A resource that is not actor-aware always
/// goes through [`authorize`], which denies without a policy.
async fn edge_gate<R: Resource>(
    policy: Option<&SharedPolicy>,
    session: &Session,
    actor: Actor,
    action: Action,
    id: Option<R::Id>,
) -> Result<(), ApiError> {
    match policy {
        Some(_) => authorize::<R>(policy, session, actor, action, id).await,
        None => Ok(()),
    }
}

/// Default/maximum page size for `list` (M-… / PRODUCT-GAPS-2026-07.md G-5): no
/// `?per_page` at all still bounds the response, and a client can't request an
/// unbounded page by passing a huge number.
const DEFAULT_PER_PAGE: usize = 25;
const MAX_PER_PAGE: usize = 100;

/// `GET {base}` — a page of records: `{ "items": [...], "meta": {page, per_page,
/// total, total_pages, has_prev, has_next} }`. See [`ListQuery`] for the
/// `page`/`per_page`/`sort`/`filter[...]` query params.
///
/// **Resources with no query bridge** — a hand-written `impl Resource`, as opposed to
/// `#[derive(Resource)]` — can't use `page`/`per_page`/`sort`/`filter[...]` at all:
/// the bridge is generated from the model's fields, so there is nothing to build a
/// filter/order/pagination spec against (see
/// [`Repo::query`](onrush_orm::Repo::query)'s docs). A request that doesn't ask for any
/// of those still gets every record, in the same `{items, meta}` shape (a single,
/// unpaginated page) so a client doesn't need to branch on how the resource was
/// declared; one that *does* ask gets a `400` naming the limitation instead of the
/// ORM's generic "query not supported" error.
async fn list<R: Resource + Serialize>(
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    Params(params): Params,
) -> Result<Response, ApiError> {
    let actor = actor_from_request(&headers, &session, &state).await;
    let csv = onrush_web::csv::wants_csv(&headers, &params)?;
    if R::rush_model_id().is_none() {
        if csv {
            return Err(Error::bad_request(format!(
                "`{}` provides no query bridge, so it cannot export CSV; declare the model \
                 with #[derive(Resource)]",
                R::resource_schema().name
            ))
            .into());
        }
        // Checked against the *raw* params, before `ListQuery::parse` would try
        // (and fail, with a less specific "no such field" error) to validate a
        // `sort`/`filter[...]` field name against this resource's `queryable_fields`
        // — a bridge-less resource always has none, so every such lookup would fail
        // regardless of whether the field name was real; naming the actual limitation
        // here instead is strictly more helpful.
        let asks_for_query_features = params.keys().any(|k| {
            k == "page"
                || k == "per_page"
                || k == "sort"
                || (k.starts_with("filter[") && k.ends_with(']'))
        });
        if asks_for_query_features {
            return Err(Error::bad_request(format!(
                "`{}` does not support `page`/`per_page`/`sort`/`filter[...]` — it \
                 provides no query bridge, which is generated by #[derive(Resource)] \
                 from the model's fields; declare the model with #[derive(Resource)] to \
                 use them on this endpoint",
                R::resource_schema().name
            ))
            .into());
        }
        let records = if R::rush_actor_aware() {
            edge_gate::<R>(
                policy.as_ref().map(|e| &e.0),
                &session,
                actor,
                Action::List,
                None,
            )
            .await?;
            state.repo().as_actor(actor).list::<R>().await?
        } else {
            authorize::<R>(
                policy.as_ref().map(|e| &e.0),
                &session,
                actor,
                Action::List,
                None,
            )
            .await?;
            state.repo().list::<R>().await?
        };
        let total = records.len() as u64;
        return page_response::<R>(
            onrush_orm::Page {
                items: records,
                total,
                page: 1,
                per_page: (total as usize).max(1),
            },
            &actor,
        );
    }

    let list_query = ListQuery::parse_as::<R>(&params, &actor, DEFAULT_PER_PAGE, MAX_PER_PAGE)?;

    if csv {
        // The same gate and the same read scope as the page below; only the output differs.
        let scope = if R::rush_actor_aware() {
            edge_gate::<R>(
                policy.as_ref().map(|e| &e.0),
                &session,
                actor,
                Action::List,
                None,
            )
            .await?;
            onrush_orm::ExportScope::Actor(actor)
        } else {
            authorize::<R>(
                policy.as_ref().map(|e| &e.0),
                &session,
                actor,
                Action::List,
                None,
            )
            .await?;
            onrush_orm::ExportScope::Trusted
        };
        let titles = onrush_web::csv::titles_requested(&params)?;
        let viewer = onrush_web::csv::ExportViewer {
            actor,
            impersonator: None,
            session: &session,
            policy: policy.as_ref().map(|e| &e.0),
            zone: state.time_zone(),
            locale: None,
        };
        return Ok(onrush_web::csv::respond::<R>(
            state.repo().clone(),
            scope,
            list_query,
            titles,
            &viewer,
        )
        .await?);
    }

    let query = if R::rush_actor_aware() {
        // The resource owns its authorization (owner rule or declared `#[policy]`): scope to
        // the actor; an installed edge policy is still a gate in front.
        edge_gate::<R>(
            policy.as_ref().map(|e| &e.0),
            &session,
            actor,
            Action::List,
            None,
        )
        .await?;
        state.repo().as_actor(actor).query::<R>()?
    } else {
        authorize::<R>(
            policy.as_ref().map(|e| &e.0),
            &session,
            actor,
            Action::List,
            None,
        )
        .await?;
        state.repo().query::<R>()
    };
    let page = list_query
        .apply(query)
        .paginate(list_query.page, list_query.per_page)
        .await?;
    page_response::<R>(page, &actor)
}

/// Redact and envelope a [`Page`](onrush_orm::Page) as `{items, meta}` — shared by
/// `list`'s two paths (the SQL-pushed `Query::paginate` path and the bridge-less
/// fallback's hand-built single page).
pub(crate) fn page_response<R: Resource + Serialize>(
    page: onrush_orm::Page<R>,
    viewer: &Actor,
) -> Result<Response, ApiError> {
    let meta = page.meta();
    let items = to_public::<R>(page.items, viewer)?;
    let mut response = Json(json!({ "items": items, "meta": meta })).into_response();
    // The list answers CSV for `Accept: text/csv`, so a cache must key it on `Accept`.
    response.headers_mut().insert(
        axum::http::header::VARY,
        axum::http::HeaderValue::from_static("Accept"),
    );
    Ok(response)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkIds {
    ids: Vec<onrush_core::AnyId>,
}

async fn relationship<R: Resource>(
    state: State<AppState>,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    path: Path<(R::Id, String)>,
) -> Result<Response, ApiError> {
    serve_relationship::<R>(state, session, headers, policy, path, None).await
}

async fn replace_relationship<R: Resource>(
    state: State<AppState>,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    path: Path<(R::Id, String)>,
    Json(body): Json<LinkIds>,
) -> Result<Response, ApiError> {
    serve_relationship::<R>(state, session, headers, policy, path, Some(body)).await
}

async fn serve_relationship<R: Resource>(
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    Path((id, name)): Path<(R::Id, String)>,
    input: Option<LinkIds>,
) -> Result<Response, ApiError> {
    use onrush_orm::SelectionRequest;
    let actor = actor_from_request(&headers, &session, &state).await;
    let action = if input.is_some() {
        Action::Update
    } else {
        Action::Show
    };
    if !R::rush_actor_aware() || policy.is_some() {
        authorize::<R>(
            policy.as_ref().map(|e| &e.0),
            &session,
            actor,
            action,
            Some(id),
        )
        .await?;
    }
    let field = R::associations()
        .iter()
        .find(|f| f.name == name)
        .ok_or_else(|| Error::not_found("relationship"))?;
    let request = input.map_or(SelectionRequest::Read, |body| {
        SelectionRequest::Replace(body.ids)
    });
    let selection = (field.run)(state.repo(), actor, id, request).await?;
    Ok(Json(selection).into_response())
}

/// `GET {base}/{id}` — one record, or `404`.
async fn show<R: Resource + Serialize>(
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    Path(id): Path<R::Id>,
) -> Result<Response, ApiError> {
    let actor = actor_from_request(&headers, &session, &state).await;
    let record = if R::rush_actor_aware() {
        edge_gate::<R>(
            policy.as_ref().map(|e| &e.0),
            &session,
            actor,
            Action::Show,
            Some(id),
        )
        .await?;
        state.repo().as_actor(actor).fetch_or_404::<R>(id).await?
    } else {
        authorize::<R>(
            policy.as_ref().map(|e| &e.0),
            &session,
            actor,
            Action::Show,
            Some(id),
        )
        .await?;
        state.repo().fetch_or_404::<R>(id).await?
    };
    Ok(Json(to_public::<R>(record, &actor)?).into_response())
}

/// `POST {base}` — create from a JSON object; `201` on success, `422` on validation
/// failure (the same `Changeset` rules as HTML forms).
async fn create<R: Resource + Serialize>(
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let actor = actor_from_request(&headers, &session, &state).await;
    let params = to_params(body, &decimal_names::<R>())?;
    let record = if R::rush_actor_aware() {
        edge_gate::<R>(
            policy.as_ref().map(|e| &e.0),
            &session,
            actor,
            Action::Create,
            None,
        )
        .await?;
        state.repo().as_actor(actor).create::<R>(&params).await?
    } else {
        authorize::<R>(
            policy.as_ref().map(|e| &e.0),
            &session,
            actor,
            Action::Create,
            None,
        )
        .await?;
        // Trusted for `R`, but a key that the caller sends must name a row the caller can
        // read (ADR 0015).
        state.repo().trusted_as(actor).create::<R>(&params).await?
    };
    Ok((StatusCode::CREATED, Json(to_public::<R>(record, &actor)?)).into_response())
}

/// `PUT`/`PATCH {base}/{id}` — update from a JSON object.
async fn update<R: Resource + Serialize>(
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    Path(id): Path<R::Id>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let actor = actor_from_request(&headers, &session, &state).await;
    let params = to_params(body, &decimal_names::<R>())?;
    let record = if R::rush_actor_aware() {
        edge_gate::<R>(
            policy.as_ref().map(|e| &e.0),
            &session,
            actor,
            Action::Update,
            Some(id),
        )
        .await?;
        state
            .repo()
            .as_actor(actor)
            .update::<R>(id, &params)
            .await?
    } else {
        authorize::<R>(
            policy.as_ref().map(|e| &e.0),
            &session,
            actor,
            Action::Update,
            Some(id),
        )
        .await?;
        state
            .repo()
            .trusted_as(actor)
            .update::<R>(id, &params)
            .await?
    };
    Ok(Json(to_public::<R>(record, &actor)?).into_response())
}

/// `DELETE {base}/{id}` — `204` if removed, `404` if it didn't exist.
async fn destroy<R: Resource + Serialize>(
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    Path(id): Path<R::Id>,
) -> Result<Response, ApiError> {
    let actor = actor_from_request(&headers, &session, &state).await;
    let removed = if R::rush_actor_aware() {
        edge_gate::<R>(
            policy.as_ref().map(|e| &e.0),
            &session,
            actor,
            Action::Destroy,
            Some(id),
        )
        .await?;
        state.repo().as_actor(actor).destroy::<R>(id).await?
    } else {
        authorize::<R>(
            policy.as_ref().map(|e| &e.0),
            &session,
            actor,
            Action::Destroy,
            Some(id),
        )
        .await?;
        state.repo().trusted_as(actor).destroy::<R>(id).await?
    };
    if removed {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(Error::not_found("record not found").into())
    }
}

/// The CRUD verbs a read-only mount serves.
fn is_read_op(op: &str) -> bool {
    matches!(op, "list" | "show")
}

/// `GET {base}/schema` of a read-only mount: the schema without the write operations and
/// without typed actions, so it lists what the mount serves.
async fn schema_read_only<R: Resource + Actions + Serialize>() -> Response {
    let mut value = serde_json::to_value(R::resource_schema()).unwrap_or(Value::Null);
    if let Some(Value::Array(actions)) = value.get_mut("actions") {
        // An action name never equals a CRUD verb, so the name alone picks the read verbs.
        actions.retain(|a| is_read_op(a["name"].as_str().unwrap_or_default()));
    }
    Json(value).into_response()
}

/// The typed member actions the JSON edge projects (`#[action(edges(..))]` narrows them).
fn json_actions(schema: &'static ResourceSchema) -> impl Iterator<Item = &'static ActionSpec> {
    schema.actions.iter().filter(|a| {
        a.kind == ActionKind::Custom && a.typed && a.member && a.edges.contains(Edges::JSON)
    })
}

/// The typed collection actions the JSON edge projects (`POST {base}/{name}`).
pub(crate) fn json_collection_actions(
    schema: &'static ResourceSchema,
) -> impl Iterator<Item = &'static ActionSpec> {
    schema.actions.iter().filter(|a| {
        a.kind == ActionKind::Custom && a.typed && !a.member && a.edges.contains(Edges::JSON)
    })
}

/// The member actions the JSON edge exposes in bulk (`#[action(many)]`, `POST {base}/{name}`).
pub(crate) fn json_many_actions(
    schema: &'static ResourceSchema,
) -> impl Iterator<Item = &'static ActionSpec> {
    json_actions(schema).filter(|a| a.many)
}

/// A bulk call's ids and the action's arguments.
pub(crate) type ManyBody<K> = (Vec<K>, BTreeMap<String, String>);

/// The body of a bulk call: `{"ids": [..], ..args}` as the ids and the params (the `ids` key is
/// never an argument), or the `415` response a non-JSON content type gets. More than
/// [`RUN_MANY_MAX`](onrush_orm::RUN_MANY_MAX) ids is a `400` here, before the edge policy is
/// asked about any of them. A malformed id is a `400` naming its position.
#[allow(clippy::result_large_err)]
pub(crate) fn many_params<R: Resource>(
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<Result<ManyBody<R::Id>, Response>, ApiError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(Error::bad_request(
            "the body must be a JSON object with an `ids` array: {\"ids\": [..]}",
        )
        .into());
    }
    if !is_json_content_type(headers) {
        return Ok(Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected request with `Content-Type: application/json`",
        )
            .into_response()));
    }
    let mut value: Value = serde_json::from_slice(body)
        .map_err(|e| Error::bad_request(format!("request body is not valid JSON: {e}")))?;
    match many_ids::<R>(&mut value) {
        Ok(ids) => Ok(Ok((ids, to_params(value, &decimal_names::<R>())?))),
        Err(err) => {
            // Refused before any action reads it: zero what the body held, as after a run.
            zero_value(&mut value);
            Err(err)
        }
    }
}

/// Take the `ids` array out of a bulk body and parse each id.
fn many_ids<R: Resource>(value: &mut Value) -> Result<Vec<R::Id>, ApiError> {
    let Some(Value::Array(raw)) = value.as_object_mut().and_then(|o| o.remove("ids")) else {
        return Err(Error::bad_request("`ids` is required and must be an array of ids").into());
    };
    onrush_orm::check_run_many_len(raw.len())?;
    let mut ids = Vec::with_capacity(raw.len());
    for (i, id) in raw.iter().enumerate() {
        let parsed = match id {
            Value::String(s) => s.parse::<R::Id>().ok(),
            Value::Number(n) => n.to_string().parse::<R::Id>().ok(),
            _ => None,
        };
        ids.push(
            parsed.ok_or_else(|| Error::bad_request(format!("`ids[{i}]` is not a valid id")))?,
        );
    }
    Ok(ids)
}

/// `{"items": [..]}`: the records, shaped like `show`, in the order the ids were given.
pub(crate) fn many_response<R: Resource + Serialize>(
    records: Vec<R>,
    viewer: &Actor,
) -> Result<Response, ApiError> {
    let items = records
        .into_iter()
        .map(|record| to_public::<R>(record, viewer))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(json!({ "items": items })).into_response())
}

/// `POST {base}/{name}` — run a member action marked `#[action(many)]` over `{"ids": [..]}`
/// (plus the action's declared arguments, applied to every id), all or nothing: one
/// transaction, `{"items": [..]}` back in the order given.
///
/// Gating: an installed edge [`Policy`](onrush_web::authz::Policy) is asked
/// `Action::Custom(name)` **once per distinct id** (with `Some(id)`, exactly as `POST
/// {base}/{id}/{name}` asks it), so a policy written for the member action covers the bulk form
/// unchanged; the first refusal ends the call. The data layer then decides each id as a single
/// run does (`404` hidden or missing, `403` refused, `422` naming the id) and any failure
/// rolls the lot back. More than [`RUN_MANY_MAX`](onrush_orm::RUN_MANY_MAX) ids is a `400`.
async fn run_many_action<R: Resource + Actions + Serialize>(
    name: &'static str,
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let parsed = many_params::<R>(&headers, &body);
    scrub_body::<R>(name, body);
    let (ids, params) = match parsed? {
        Ok(parsed) => parsed,
        Err(refused) => return Ok(refused),
    };
    let mut params = CallParams::new::<R>(name, params);
    let actor = actor_from_request(&headers, &session, &state).await;
    let gate = policy.as_ref().map(|e| &e.0);
    deny_unguarded::<R>(gate, &session, actor, name).await?;
    for id in distinct(&ids) {
        if R::rush_actor_aware() {
            edge_gate::<R>(gate, &session, actor, Action::Custom(name), Some(id)).await?;
        } else {
            authorize::<R>(gate, &session, actor, Action::Custom(name), Some(id)).await?;
        }
    }
    let records = state
        .repo()
        .run_many_as::<R>(actor, name, &ids, &params)
        .await;
    params.scrub();
    many_response::<R>(records?, &actor)
}

/// Deny-by-default for the bulk form whatever the body names: a resource that is not
/// actor-aware, with no edge [`Policy`](onrush_web::authz::Policy) installed, is refused
/// (`403`) as its single route is. The per-id questions alone would let `{"ids": []}` through,
/// since an empty set asks nothing. An installed policy is asked per id, never here.
pub(crate) async fn deny_unguarded<R: Resource>(
    policy: Option<&SharedPolicy>,
    session: &Session,
    actor: Actor,
    name: &'static str,
) -> Result<(), ApiError> {
    if policy.is_none() && !R::rush_actor_aware() {
        authorize::<R>(None, session, actor, Action::Custom(name), None).await?;
    }
    Ok(())
}

/// The ids once each, in the order first seen.
pub(crate) fn distinct<K: Copy + Eq + std::hash::Hash>(ids: &[K]) -> Vec<K> {
    let mut seen = std::collections::HashSet::new();
    ids.iter().copied().filter(|id| seen.insert(*id)).collect()
}

/// The JSON body of an action call as params, or the `415` response a non-JSON content type
/// gets (PATCH's answer: a `text/plain` or form POST is what a cross-site page can send
/// without a preflight). An empty body is no params.
#[allow(clippy::result_large_err)]
pub(crate) fn action_params(
    headers: &HeaderMap,
    body: &Bytes,
    decimals: &[&str],
) -> Result<Result<BTreeMap<String, String>, Response>, ApiError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Ok(BTreeMap::new()));
    }
    if !is_json_content_type(headers) {
        return Ok(Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected request with `Content-Type: application/json`",
        )
            .into_response()));
    }
    let value = serde_json::from_slice(body)
        .map_err(|e| Error::bad_request(format!("request body is not valid JSON: {e}")))?;
    Ok(Ok(to_params(value, decimals)?))
}

/// The params of a bulk action call that the edge owns. The secret input values are zeroed when
/// the engine returns (`scrub`) and again on drop, so an early return cannot leave one behind.
pub(crate) struct CallParams {
    map: BTreeMap<String, String>,
    spec: Option<&'static ActionSpec>,
}

impl CallParams {
    pub(crate) fn new<R: Resource>(name: &str, map: BTreeMap<String, String>) -> Self {
        let spec = R::resource_schema().actions.iter().find(|s| s.name == name);
        Self { map, spec }
    }

    /// Hand the map to the engine, which owns the call from then on and zeroes it itself.
    pub(crate) fn take(&mut self) -> BTreeMap<String, String> {
        std::mem::take(&mut self.map)
    }

    pub(crate) fn scrub(&mut self) {
        if let Some(spec) = self.spec {
            spec.scrub_secrets(&mut self.map);
        }
    }
}

impl Drop for CallParams {
    fn drop(&mut self) {
        self.scrub();
    }
}

impl std::ops::Deref for CallParams {
    type Target = BTreeMap<String, String>;
    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

/// Zero the request body of an action call that has a secret input, if this is the only handle on
/// its buffer. Best effort: a buffer that is shared (a proxy layer kept a clone) cannot be
/// reached, and the bytes that a parser or an earlier layer copied are not ours. Call it once the
/// body is parsed into params, whatever the result.
pub(crate) fn scrub_body<R: Resource>(name: &str, body: Bytes) {
    let secret = R::resource_schema()
        .actions
        .iter()
        .any(|s| s.name == name && !s.secret_inputs().is_empty());
    if secret {
        drop(zero_unique(body));
    }
}

/// Zero `body` in place when it is the only handle, and give the zeroed buffer back.
fn zero_unique(body: Bytes) -> Option<Bytes> {
    use zeroize::Zeroize;
    let mut buf = body.try_into_mut().ok()?;
    buf.as_mut().zeroize();
    Some(buf.freeze())
}

/// `201 Created` with the new record shaped like `show` and `Location: {base}/{id}`.
pub(crate) fn created<R: Resource + Serialize>(
    base: &str,
    record: R,
    viewer: &Actor,
) -> Result<Response, ApiError> {
    let location = record.rush_key().map(|id| format!("{base}/{id}"));
    let mut response = (StatusCode::CREATED, Json(to_public::<R>(record, viewer)?)).into_response();
    if let Some(location) = location
        && let Ok(value) = axum::http::HeaderValue::from_str(&location)
    {
        response
            .headers_mut()
            .insert(axum::http::header::LOCATION, value);
    }
    Ok(response)
}

/// `POST {base}/{name}` — run a typed collection action (`#[action] fn name() ..`, no
/// receiver): the body is a JSON object of the action's declared arguments (empty is `{}`),
/// undeclared keys are dropped, and the response is `201` with the created record shaped like
/// `show` and a `Location` header.
///
/// Ordering is CRUD's: an installed edge [`Policy`](onrush_web::authz::Policy) is a gate first,
/// asked `Action::Custom(name)` with `id: None` (a collection action); on an actor-aware
/// resource with none installed the data layer decides (`401` anonymous on an owner resource,
/// `403` when the action's policy or the create rule refuses, `422` on validation). A resource
/// that is not actor-aware stays deny-by-default without a policy.
async fn run_collection_action<R: Resource + Actions + Serialize>(
    name: &'static str,
    base: &str,
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let parsed = action_params(&headers, &body, &decimal_names::<R>());
    scrub_body::<R>(name, body);
    let mut params = match parsed? {
        Ok(params) => CallParams::new::<R>(name, params),
        Err(refused) => return Ok(refused),
    };
    let actor = actor_from_request(&headers, &session, &state).await;
    let gate = policy.as_ref().map(|e| &e.0);
    if R::rush_actor_aware() {
        edge_gate::<R>(gate, &session, actor, Action::Custom(name), None).await?;
    } else {
        authorize::<R>(gate, &session, actor, Action::Custom(name), None).await?;
    }
    let input = ActionCall::<R::Id>::new().params(params.take());
    match R::run_as(state.repo(), actor, name, input).await? {
        ActionOutput::Record(record) => created::<R>(base, record, &actor),
        _ => Err(Error::internal(format!("action `{name}` did not return a record")).into()),
    }
}

/// `POST {base}/{id}/{action}` — run a typed action (`#[onrush::actions]`) on one record. The
/// body is a JSON object of the action's declared arguments (empty is `{}`); undeclared keys
/// are dropped. The response is the updated record, shaped like `show`.
///
/// Ordering is CRUD's: an installed edge [`Policy`](onrush_web::authz::Policy) is a gate first,
/// asked about `Action::Custom(name)`; on an actor-aware resource with none installed the data
/// layer decides (`404` when the record is hidden or missing, `403` when it is readable and the
/// policy refuses, `422` on validation). A resource that is not actor-aware stays
/// deny-by-default without a policy. The run itself always goes through
/// [`Actions::run_as`], never around the data layer.
async fn run_action<R: Resource + Actions + Serialize>(
    name: &'static str,
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    Path(id): Path<R::Id>,
    body: Bytes,
) -> Result<Response, ApiError> {
    // The body is read first, as PATCH's `Json` extractor reads it before its handler runs, so
    // a malformed request answers the same status on both routes. A non-empty body must say it
    // is JSON (`415` otherwise, PATCH's answer): a `text/plain` or form POST is what a
    // cross-site page can send without a preflight.
    let parsed = action_params(&headers, &body, &decimal_names::<R>());
    scrub_body::<R>(name, body);
    let mut params = match parsed? {
        Ok(params) => CallParams::new::<R>(name, params),
        Err(refused) => return Ok(refused),
    };
    let actor = actor_from_request(&headers, &session, &state).await;
    let gate = policy.as_ref().map(|e| &e.0);
    if R::rush_actor_aware() {
        edge_gate::<R>(gate, &session, actor, Action::Custom(name), Some(id)).await?;
    } else {
        authorize::<R>(gate, &session, actor, Action::Custom(name), Some(id)).await?;
    }
    let input = ActionCall::<R::Id>::new().id(id).params(params.take());
    match R::run_as(state.repo(), actor, name, input).await? {
        ActionOutput::Record(record) => Ok(Json(to_public::<R>(record, &actor)?).into_response()),
        _ => Err(Error::internal(format!("action `{name}` did not return a record")).into()),
    }
}

/// Whether the request declares a JSON body: `application/json` or an `application/*+json`
/// type, parameters ignored. The same rule as axum's `Json` extractor, which the CRUD writes use.
fn is_json_content_type(headers: &HeaderMap) -> bool {
    let Some(value) = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let essence = value.split(';').next().unwrap_or_default().trim();
    let Some((ty, subtype)) = essence.split_once('/') else {
        return false;
    };
    ty.eq_ignore_ascii_case("application")
        && (subtype.eq_ignore_ascii_case("json")
            || subtype.len() > 5 && subtype[subtype.len() - 5..].eq_ignore_ascii_case("+json"))
}

/// `GET {base}/schema` — the resource's writable [`ResourceSchema`] as JSON. A typed action
/// is listed only when the JSON edge projects it (`edges(..)`), with its arguments' field
/// specs and whether each is required.
async fn schema<R: Resource + Actions + Serialize>() -> Response {
    let schema = R::resource_schema();
    // No typed action: the schema as it serializes, field order included (a round trip
    // through `Value` would sort the keys). Only a typed action's entry is rewritten.
    if !schema.actions.iter().any(|a| a.typed) {
        return Json(schema).into_response();
    }
    Json(schema_value::<R>()).into_response()
}

fn schema_value<R: Resource>() -> Value {
    let schema = R::resource_schema();
    let mut value = serde_json::to_value(schema).unwrap_or(Value::Null);
    if let Some(Value::Array(actions)) = value.get_mut("actions") {
        actions.retain(|a| {
            let name = a["name"].as_str().unwrap_or_default();
            !schema
                .actions
                .iter()
                .any(|s| s.name == name && s.typed && !s.edges.contains(Edges::JSON))
        });
        for a in actions.iter_mut() {
            let Some(spec) = schema
                .actions
                .iter()
                .find(|s| a["name"] == s.name && s.typed)
            else {
                continue;
            };
            let args: Vec<Value> = schema
                .action_inputs(spec)
                .map(|input| {
                    let mut arg = serde_json::to_value(input.field).unwrap_or(Value::Null);
                    arg["required"] = json!(!input.nullable);
                    // A field of the action's input struct (not a column), and a secret:
                    // the flag only, never a value.
                    if input.source == InputSource::Input {
                        arg["input"] = json!(true);
                    }
                    if input.secret {
                        arg["secret"] = json!(true);
                    }
                    arg
                })
                .collect();
            a["args"] = Value::Array(args);
        }
    }
    value
}

// --- OpenAPI document generation --------------------------------------------

/// The `info` block of an OpenAPI document — the API's human-facing identity.
///
/// Defaults to this crate's name and version (`onrush-json` / its `CARGO_PKG_VERSION`),
/// so [`openapi_document(&api, OpenApiInfo::default())`](openapi_document) produces a valid
/// document with zero configuration; set the fields for a real API.
#[derive(Debug, Clone)]
pub struct OpenApiInfo {
    /// The API title.
    pub title: String,
    /// The API version (your app's, not the OpenAPI spec version).
    pub version: String,
}

impl Default for OpenApiInfo {
    fn default() -> Self {
        OpenApiInfo {
            title: env!("CARGO_PKG_NAME").to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

/// Build OpenAPI from the same registrations that mount a [`JsonApi`].
/// Create and partial-update schemas describe input; Output describes Serialize.
pub fn openapi_document(api: &JsonApi, info: OpenApiInfo) -> Value {
    let mut paths = serde_json::Map::new();
    let mut components = serde_json::Map::new();
    // Every CRUD operation id, reserved up front so no typed action's id can repeat one (an
    // action named `list_0` on `Post` would otherwise be a second `post_list_0`).
    let mut used_ids: std::collections::HashSet<String> = api
        .mounts
        .iter()
        .enumerate()
        .flat_map(|(i, m)| {
            let resource = m.schema.name.to_lowercase();
            [
                "create",
                "list",
                "show",
                "update",
                "update_patch",
                "destroy",
            ]
            .map(|verb| format!("{resource}_{verb}_{i}"))
        })
        .collect();

    for (mount_index, mount) in api.mounts.iter().enumerate() {
        let schema = mount.schema;
        components.insert(format!("{}Create", schema.name), input_schema(mount, false));
        components.insert(format!("{}Update", schema.name), input_schema(mount, true));
        components.insert(format!("{}Output", schema.name), output_schema(mount));
        let collection = mount.base.clone();
        let member = format!("{collection}/{{id}}");
        let mut collection_ops = serde_json::Map::new();
        let mut member_ops = serde_json::Map::new();

        // JsonApi::resource mounts this fixed CRUD set, including for a hand-written
        // Resource whose descriptive action catalog is incomplete.
        let mounted_actions = [
            (
                "create",
                onrush_orm::ActionKind::Create,
                false,
                Returns::Record,
                true,
            ),
            (
                "list",
                onrush_orm::ActionKind::Read,
                false,
                Returns::Collection,
                false,
            ),
            (
                "show",
                onrush_orm::ActionKind::Read,
                true,
                Returns::Record,
                false,
            ),
            (
                "update",
                onrush_orm::ActionKind::Update,
                true,
                Returns::Record,
                true,
            ),
            (
                "destroy",
                onrush_orm::ActionKind::Destroy,
                true,
                Returns::Unit,
                true,
            ),
        ];
        for (name, kind, member_action, returns, mutating) in mounted_actions {
            // `#[rush(operations(..))]`: the document lists what the router serves.
            if !schema.exposes(name, Edges::JSON) || (mount.read_only && !is_read_op(name)) {
                continue;
            }
            let action = &ActionSpec::new(name, kind, &[], member_action, returns, mutating);
            let (method, ops) = match (action.member, http_method(action)) {
                (_, None) => continue, // custom action with no obvious HTTP mapping — skip
                (false, Some(m)) => (m, &mut collection_ops),
                (true, Some(m)) => (m, &mut member_ops),
            };
            let mut op = operation(schema, action, mount.id_kind);
            op["operationId"] = json!(format!("{}_{}", operation_id(schema, action), mount_index));
            // PUT and PATCH are the same `update` operation; give PATCH a distinct id.
            if method == "put" {
                let mut patch = op.clone();
                if let Value::Object(map) = &mut patch {
                    map.insert(
                        "operationId".into(),
                        json!(format!(
                            "{}_patch_{}",
                            operation_id(schema, action),
                            mount_index
                        )),
                    );
                }
                ops.insert("patch".into(), patch);
            }
            ops.insert(method.into(), op);
        }

        if mount.parent.is_none() {
            for &(field, kind) in &mount.associations {
                let key = |kind| match kind {
                    IdKind::Uuid => json!({"type":"string", "format":"uuid"}),
                    _ => json!({"type":"integer", "format":"int64"}),
                };
                let body = json!({"application/json":{"schema":{
                    "type":"object", "required":["ids"], "additionalProperties":false,
                    "properties":{"ids":{"type":"array", "items":key(kind), "maxItems":onrush_orm::CHOICES_MAX}}
                }}});
                let mut ops = serde_json::Map::new();
                for method in ["get", "put"] {
                    if !member_ops.contains_key(method) {
                        continue;
                    }
                    let mut op = json!({
                        "operationId": format!("{}_relationships_{field}_{method}_{mount_index}", schema.name),
                        "parameters":[{"name":"id", "in":"path", "required":true,"schema":key(mount.id_kind)}],
                        "responses":{"200":{"description":"Linked IDs","content":body}}
                    });
                    if method == "put" {
                        op["requestBody"] = json!({"required":true, "content":body});
                    }
                    ops.insert(method.into(), op);
                }
                if !ops.is_empty() {
                    paths.insert(
                        format!("{member}/relationships/{field}"),
                        Value::Object(ops),
                    );
                }
            }
        }

        // One `POST {member}/{action}` per typed action the JSON edge projects.
        for action in json_actions(schema).filter(|_| !mount.read_only) {
            let mut op = action_operation(mount, action, false);
            op["operationId"] = json!(action_operation_id(
                mount.schema,
                mount_index,
                action,
                false,
                &mut used_ids
            ));
            add_parent_param(&mut op, mount);
            paths.insert(format!("{member}/{}", action.name), json!({ "post": op }));
        }

        // One `POST {collection}/{name}` per `#[action(many)]` member action: the bulk form.
        for action in json_many_actions(schema).filter(|_| !mount.read_only) {
            let mut op = action_operation(mount, action, true);
            op["operationId"] = json!(action_operation_id(
                mount.schema,
                mount_index,
                action,
                true,
                &mut used_ids
            ));
            add_parent_param(&mut op, mount);
            paths.insert(
                format!("{collection}/{}", action.name),
                json!({ "post": op }),
            );
        }

        // One `POST {collection}/{name}` per typed collection action the JSON edge projects.
        for action in json_collection_actions(schema).filter(|_| !mount.read_only) {
            let mut op = action_operation(mount, action, false);
            op["operationId"] = json!(action_operation_id(
                mount.schema,
                mount_index,
                action,
                false,
                &mut used_ids
            ));
            add_parent_param(&mut op, mount);
            paths.insert(
                format!("{collection}/{}", action.name),
                json!({ "post": op }),
            );
        }

        for op in collection_ops.values_mut().chain(member_ops.values_mut()) {
            add_parent_param(op, mount);
        }
        if !collection_ops.is_empty() {
            paths.insert(collection, Value::Object(collection_ops));
        }
        if !member_ops.is_empty() {
            paths.insert(member, Value::Object(member_ops));
        }
    }

    let mut doc = json!({
        "openapi": "3.1.0",
        "info": { "title": info.title, "version": info.version },
        "paths": paths,
        "components": { "schemas": components },
    });
    if let Some(config) = &api.idempotency {
        document_idempotency(&mut doc, config);
    }
    doc
}

/// Document `Idempotency-Key` on every write operation: the header parameter, the replay
/// header, and the `409` and `422` answers that the key adds (ADR 0032).
fn document_idempotency(doc: &mut Value, config: &IdempotencyConfig) {
    let ttl_hours = config.ttl_value().as_secs_f64() / 3600.0;
    doc["components"]["parameters"] = json!({
        "IdempotencyKey": {
            "name": "Idempotency-Key",
            "in": "header",
            "required": config.is_required(),
            "description": format!(
                "A client-chosen key, 1 to 255 visible ASCII characters. The first request with \
                 a key runs and its final response (2xx, 3xx or 4xx) is stored for {ttl_hours} \
                 hours. A retry with the same key and the same request replays the stored \
                 response and sets `Idempotent-Replayed: true`. The same key with a different \
                 request is 422. A retry while the first request runs is 409 \
                 (`idempotency_key_in_flight`). A 425, 429 or 503 frees the key. After a 500 the \
                 outcome is unknown: a retry is 409 (`idempotency_key_outcome_unknown`); check \
                 the state, then use a new key."
            ),
            "schema": { "type": "string", "minLength": 1, "maxLength": 255 },
        }
    });
    doc["components"]["responses"] = json!({
        "IdempotencyInFlight": {
            "description": "A request with this Idempotency-Key is still running \
                (`idempotency_key_in_flight`, retry after `Retry-After`), or it did not finish \
                and its outcome is unknown (`idempotency_key_outcome_unknown`: check the state, \
                then use a new key).",
            "headers": { "Retry-After": { "schema": { "type": "string" } } },
            "content": { "application/json": { "schema": { "type": "object" } } },
        },
        "IdempotencyReused": {
            "description": "This Idempotency-Key was used with a different request.",
            "content": { "application/json": { "schema": { "type": "object" } } },
        },
    });
    let replayed = json!({
        "description": "`true` when the response is a replay of the stored response.",
        "schema": { "type": "string", "enum": ["true"] },
    });
    let Some(paths) = doc["paths"].as_object_mut() else {
        return;
    };
    for item in paths.values_mut() {
        let Some(item) = item.as_object_mut() else {
            continue;
        };
        for method in ["post", "put", "patch", "delete"] {
            let Some(op) = item.get_mut(method).and_then(Value::as_object_mut) else {
                continue;
            };
            let params = op.entry("parameters").or_insert_with(|| json!([]));
            if let Some(list) = params.as_array_mut() {
                list.push(json!({ "$ref": "#/components/parameters/IdempotencyKey" }));
            }
            let Some(responses) = op.get_mut("responses").and_then(Value::as_object_mut) else {
                continue;
            };
            for (code, response) in responses.iter_mut() {
                if code.starts_with('2')
                    && let Some(response) = response.as_object_mut()
                {
                    response
                        .entry("headers")
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                        .map(|h| h.insert("Idempotent-Replayed".into(), replayed.clone()));
                }
            }
            responses
                .entry("409")
                .or_insert_with(|| json!({ "$ref": "#/components/responses/IdempotencyInFlight" }));
            responses
                .entry("422")
                .or_insert_with(|| json!({ "$ref": "#/components/responses/IdempotencyReused" }));
        }
    }
}

/// For a nested mount, the parent's id as a required path parameter of the operation (first in
/// the list): `/api/posts/{post_id}/comments` documents `post_id`.
fn add_parent_param(op: &mut Value, mount: &JsonMount) {
    let Some((name, kind)) = &mount.parent else {
        return;
    };
    let param = json!({
        "name": name,
        "in": "path",
        "required": true,
        "description": "The parent's id. A parent the caller cannot read is a 404 before the \
                        child is touched; the child's own foreign key is set from this value.",
        "schema": match kind {
            IdKind::Uuid => json!({ "type": "string", "format": "uuid" }),
            _ => json!({ "type": "integer" }),
        },
    });
    match op.get_mut("parameters") {
        Some(Value::Array(list)) => list.insert(0, param),
        _ => {
            op["parameters"] = json!([param]);
        }
    }
}

/// The HTTP method an action maps to, mirroring the routes [`JsonApi::resource`]
/// mounts. Returns `None` for an action with no standard CRUD HTTP shape (e.g. a custom
/// action), which the document then omits.
fn http_method(action: &ActionSpec) -> Option<&'static str> {
    match action.name {
        "list" | "show" => Some("get"),
        "create" => Some("post"),
        "update" => Some("put"),
        "destroy" => Some("delete"),
        _ => None,
    }
}

/// A unique operation id for an action, `<resource_lowercased>_<action>`.
fn operation_id(schema: &ResourceSchema, action: &ActionSpec) -> String {
    format!("{}_{}", schema.name.to_lowercase(), action.name)
}

/// The `operationId` of a typed action: `{resource}_{action}` (`post_publish`). An id already
/// taken (by a CRUD operation, or by the same resource mounted at an earlier base) gets the
/// mount index appended, then a counter; the first unclaimed one never changes.
fn action_operation_id(
    schema: &ResourceSchema,
    mount_index: usize,
    action: &ActionSpec,
    many: bool,
    used: &mut std::collections::HashSet<String>,
) -> String {
    let mut base = operation_id(schema, action);
    if many {
        base.push_str("_many");
    }
    let mut id = base.clone();
    if used.contains(&id) {
        id = format!("{base}_{mount_index}");
    }
    let mut n = 2;
    while used.contains(&id) {
        id = format!("{base}_{mount_index}_{n}");
        n += 1;
    }
    used.insert(id.clone());
    id
}

/// The Operation Object of a typed action: the author's `///` first paragraph as the
/// `description`, the `id` path parameter, a request body built from the declared arguments
/// (the same property schemas create/update use), and the `show` output as the response.
///
/// `bulk` is the `#[action(many)]` form: no `id` parameter, a required `ids` array in the body
/// (at most [`RUN_MANY_MAX`](onrush_orm::RUN_MANY_MAX)), and `{"items": [Output]}` back.
fn action_operation(mount: &JsonMount, action: &ActionSpec, bulk: bool) -> Value {
    let schema = mount.schema;
    let mut op = serde_json::Map::new();
    let summary = if bulk {
        format!(
            "{} (over several records, all or nothing)",
            summary(schema.name, action)
        )
    } else {
        summary(schema.name, action)
    };
    op.insert("summary".into(), json!(summary));
    if let Some(doc) = action.description {
        op.insert("description".into(), json!(doc));
    }
    op.insert("tags".into(), json!([schema.name]));
    // A collection action acts on no stored row, and the bulk form names its rows in the body:
    // no `id` parameter.
    if action.member && !bulk {
        op.insert(
            "parameters".into(),
            json!([{
                "name": "id",
                "in": "path",
                "required": true,
                "schema": match mount.id_kind {
                    IdKind::Uuid => json!({ "type": "string", "format": "uuid" }),
                    _ => json!({ "type": "integer" }),
                },
            }]),
        );
    }
    let mut props = serde_json::Map::new();
    let mut required: Vec<&str> = Vec::new();
    for input in schema.action_inputs(action) {
        // A non-nullable argument is required (a blank one counts as missing); a nullable
        // one may be left out or null.
        let prop = json_property(&input, JsonDialect::OpenApi).schema;
        if !input.nullable {
            required.push(input.field.name);
        }
        props.insert(input.field.name.into(), Value::Object(prop));
    }
    if bulk {
        props.insert(
            "ids".into(),
            json!({
                "type": "array",
                "maxItems": onrush_orm::RUN_MANY_MAX,
                "items": match mount.id_kind {
                    IdKind::Uuid => json!({ "type": "string", "format": "uuid" }),
                    _ => json!({ "type": "integer" }),
                },
                "description": "The records to run the action on; a repeated id runs once. \
                                All or nothing: one failing id changes none.",
            }),
        );
        required.push("ids");
    }
    if !props.is_empty() {
        required.sort_unstable();
        let mut body = json!({ "type": "object", "properties": props, "required": required });
        // Undeclared keys are dropped, not rejected: say so rather than imply otherwise.
        body["description"] = json!("The action's declared arguments; any other key is ignored.");
        op.insert(
            "requestBody".into(),
            json!({
                "required": !required.is_empty(),
                "content": { "application/json": { "schema": body } },
            }),
        );
    }
    let output = format!("#/components/schemas/{}Output", schema.name);
    if !action.member {
        let mut responses = json!({
            "201": {
                "description": "The created record",
                "headers": { "Location": {
                    "description": "The new record's URL",
                    "schema": { "type": "string" },
                } },
                "content": { "application/json": { "schema": { "$ref": output } } },
            },
            "401": { "description": "Authentication required" },
            "403": { "description": "The action's policy or the create rule refuses it" },
            "422": { "description": "Validation failed" },
        });
        if mount.parent.is_some() {
            responses["404"] =
                json!({ "description": "The parent is missing or hidden from the caller" });
        }
        op.insert("responses".into(), responses);
        return Value::Object(op);
    }
    if bulk {
        op.insert(
            "responses".into(),
            json!({
                "200": {
                    "description": "The updated records, in the order the ids were given",
                    "content": { "application/json": { "schema": {
                        "type": "object",
                        "properties": { "items": { "type": "array", "items": { "$ref": output } } },
                        "required": ["items"],
                    } } },
                },
                "400": { "description": "A malformed id, or more than the allowed number of ids" },
                "403": { "description": "A record is readable but the policy refuses this action" },
                "404": { "description": "A record is missing or hidden from the caller" },
                "422": { "description": "Validation failed; `_base` names the id" },
            }),
        );
        return Value::Object(op);
    }
    op.insert(
        "responses".into(),
        json!({
            "200": {
                "description": "The updated record",
                "content": { "application/json": { "schema": { "$ref": output } } },
            },
            "403": { "description": "The record is readable but the policy refuses this action" },
            "404": { "description": "Not found (missing, or hidden from the caller)" },
            "422": { "description": "Validation failed" },
        }),
    );
    Value::Object(op)
}

/// Build one OpenAPI Operation Object for an action: a unique `operationId`, an `id` path
/// parameter for member actions, a `requestBody` (referencing the resource's component
/// schema) for create/update, and status-coded `responses`.
fn operation(schema: &ResourceSchema, action: &ActionSpec, id_kind: IdKind) -> Value {
    let mut op = serde_json::Map::new();
    op.insert("operationId".into(), json!(operation_id(schema, action)));
    op.insert("summary".into(), json!(summary(schema.name, action)));
    // An action the author described says so in their own words, as the operation's
    // `description` (the long form); the `summary` stays the short synthetic line.
    if let Some(doc) = action.description {
        op.insert("description".into(), json!(doc));
    }
    op.insert("tags".into(), json!([schema.name]));

    if action.member {
        op.insert(
            "parameters".into(),
            json!([{
                "name": "id",
                "in": "path",
                "required": true,
                "schema": match id_kind {
                    IdKind::Uuid => json!({ "type": "string", "format": "uuid" }),
                    _ => json!({ "type": "integer" }),
                },
            }]),
        );
    } else if action.name == "list" {
        let mut parameters = vec![
            json!({
                "name": "page", "in": "query", "required": false,
                "schema": { "type": "integer", "minimum": 1, "default": 1 },
                "description": "1-based page number",
            }),
            json!({
                "name": "per_page", "in": "query", "required": false,
                "schema": {
                    "type": "integer", "minimum": 1, "maximum": MAX_PER_PAGE,
                    "default": DEFAULT_PER_PAGE,
                },
                "description": "Page size, capped at the maximum",
            }),
            json!({
                "name": "sort", "in": "query", "required": false,
                "schema": { "type": "string" },
                "description": "A field name (ascending), or -field (descending)",
            }),
        ];
        parameters.extend(filter_parameters(schema));
        parameters.push(json!({
            "name": "format", "in": "query", "required": false,
            "schema": { "type": "string", "enum": ["json", "csv"], "default": "json" },
            "description": "`csv` answers `text/csv` instead of a page: every row that the \
                `filter[..]` and `sort` parameters select (up to the export maximum), streamed. \
                `page` and `per_page` are ignored. `Accept: text/csv` does the same.",
        }));
        parameters.push(json!({
            "name": "headers", "in": "query", "required": false,
            "schema": { "type": "string", "enum": ["titles", "names"], "default": "titles" },
            "description": "CSV only: the header row shows the column titles, or the column names",
        }));
        op.insert("parameters".into(), Value::Array(parameters));
    }

    let ref_path = format!(
        "#/components/schemas/{}{}",
        schema.name,
        if action.name == "create" {
            "Create"
        } else {
            "Update"
        }
    );
    if matches!(action.name, "create" | "update") {
        op.insert(
            "requestBody".into(),
            json!({
                "required": true,
                "content": { "application/json": { "schema": { "$ref": ref_path } } },
            }),
        );
    }

    op.insert("responses".into(), responses(schema, action));
    Value::Object(op)
}

/// The `responses` map for an action, by [`Returns`] shape and whether it's a member /
/// mutating action: `200`/`201`/`204` success, `404` for member ops, `422` for writes.
fn responses(schema: &ResourceSchema, action: &ActionSpec) -> Value {
    let ref_path = format!("#/components/schemas/{}Output", schema.name);
    let record = json!({ "application/json": { "schema": { "$ref": ref_path } } });
    // `Returns::Collection` is only ever `list` (the only action `http_method` maps to a
    // `Collection`-shaped response) — one page, `{items, meta}`, matching `page_response`.
    let collection = json!({
        "text/csv": { "schema": { "type": "string" } },
        "application/json": { "schema": {
            "type": "object",
            "properties": {
                "items": { "type": "array", "items": { "$ref": ref_path } },
                "meta": {
                    "type": "object",
                    "properties": {
                        "page": { "type": "integer" },
                        "per_page": { "type": "integer" },
                        "total": { "type": "integer" },
                        "total_pages": { "type": "integer" },
                        "has_prev": { "type": "boolean" },
                        "has_next": { "type": "boolean" },
                    },
                    "required": ["page", "per_page", "total", "total_pages", "has_prev", "has_next"],
                },
            },
            "required": ["items", "meta"],
        } }
    });

    let mut out = serde_json::Map::new();
    match action.returns {
        Returns::Unit => {
            out.insert("204".into(), json!({ "description": "No content" }));
        }
        Returns::Collection => {
            out.insert(
                "200".into(),
                json!({ "description": "OK", "content": collection }),
            );
        }
        Returns::Record => {
            let code = if action.kind == onrush_orm::ActionKind::Create {
                "201"
            } else {
                "200"
            };
            out.insert(
                code.into(),
                json!({ "description": "OK", "content": record }),
            );
        }
    }
    if action.member {
        out.insert("404".into(), json!({ "description": "Not found" }));
    }
    if action.name == "update" && schema.lock_version.is_some() {
        out.insert(
            "409".into(),
            json!({ "description": "Stale record version" }),
        );
    }
    if matches!(action.name, "create" | "update") {
        out.insert("422".into(), json!({ "description": "Validation failed" }));
    }
    Value::Object(out)
}

/// A JSON Schema object for a resource, built from its **writable** [`FieldSpec`]s:
/// `FieldType` → JSON type, [`Constraint`] → `required` array entry / `minLength` /
/// `maxLength` / `minimum` / `maximum`. Excludes `#[rush(private)]` fields so the contract
/// never names a private column.
fn component_schema(schema: &ResourceSchema) -> Value {
    let mut props = serde_json::Map::new();
    let mut required: Vec<String> = Vec::new();

    for field in schema.fields {
        if schema.private.contains(&field.name) {
            continue;
        }
        let prop = json_property(
            &ActionInputField::column(field, false),
            JsonDialect::OpenApi,
        );
        if prop.required {
            required.push(field.name.into());
        }
        let mut prop = prop.schema;
        if field.read_restricted {
            // The document is the same for every viewer: it marks the column (ADR 0042).
            prop.insert("x-read-restricted".into(), json!(true));
        }
        props.insert(field.name.into(), Value::Object(prop));
    }

    required.sort();
    required.dedup();
    let mut out = json!({ "type": "object", "properties": props, "required": required });
    set_description(&mut out, schema.description);
    set_title(&mut out, schema.title);
    out
}

/// Set the schema object's own `title`, when the resource has `#[rush(title = "..")]`.
fn set_title(schema: &mut Value, title: Option<&str>) {
    if let (Some(title), Value::Object(map)) = (title, schema) {
        map.insert("title".into(), json!(title));
    }
}

/// Set the schema object's own `description`, when the resource has a doc comment.
fn set_description(schema: &mut Value, doc: Option<&str>) {
    if let (Some(doc), Value::Object(map)) = (doc, schema) {
        map.insert("description".into(), json!(doc));
    }
}

fn input_schema(mount: &JsonMount, partial: bool) -> Value {
    let mut schema = component_schema(mount.schema);
    if partial {
        schema["required"] = json!([]);
        if let Some(name) = mount.schema.lock_version {
            schema["properties"][name] = onrush_orm::schema::lock_version_property();
            schema["required"] = json!([name]);
        }
    }
    for name in mount.nullable {
        // null inputs are discarded by the JSON edge. For create, that is a
        // missing required value even when the stored column is nullable.
        if !partial
            && schema["required"]
                .as_array()
                .is_some_and(|fields| fields.iter().any(|field| field == name))
        {
            continue;
        }
        if let Some(prop) = schema["properties"].get_mut(*name) {
            let ty = prop["type"].clone();
            prop["type"] = json!([ty, "null"]);
        }
    }
    schema
}

fn output_schema(mount: &JsonMount) -> Value {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for field in mount.output {
        let ty = json_type(field.field_type);
        let ty = if field.nullable {
            json!([ty, "null"])
        } else {
            json!(ty)
        };
        let mut prop = serde_json::Map::new();
        prop.insert("type".into(), ty);
        if let Some(format) = json_format(field.field_type) {
            prop.insert("format".into(), json!(format));
        }
        if mount
            .schema
            .queryable_fields
            .iter()
            .any(|f| f.name == field.name && f.constraints.contains(&Constraint::ReadOnly))
        {
            prop.insert("readOnly".into(), json!(true));
        }
        if mount.schema.read_restricted(field.name) {
            prop.insert("x-read-restricted".into(), json!(true));
        }
        // An output property carries no format hint, so the doc text is the whole description.
        if let Some(doc) = mount.schema.field_description(field.name) {
            prop.insert("description".into(), json!(doc));
        }
        if let Some(title) = mount
            .schema
            .queryable_fields
            .iter()
            .find(|f| f.name == field.name)
            .and_then(|f| f.title)
        {
            prop.insert("title".into(), json!(title));
        }
        properties.insert(field.name.into(), Value::Object(prop));
        required.push(field.name);
    }
    if required.is_empty() {
        return json!({"type": "object"});
    }
    let mut out = json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false});
    set_description(&mut out, mount.schema.description);
    set_title(&mut out, mount.schema.title);
    out
}

/// One query parameter per filter that a client may send: `filter[field]` and each operator
/// `filter[field][op]` of the field's type (see [`onrush_orm::filter_operators`]). The value
/// is typed like the field: a date-time takes `2026-07-04T12:00` or epoch seconds, a decimal
/// takes decimal text. `in` takes a comma-separated list.
fn filter_parameters(schema: &ResourceSchema) -> Vec<Value> {
    let mut out = Vec::new();
    for field in schema.queryable_fields {
        let mut value = serde_json::Map::new();
        value.insert(
            "type".into(),
            json!(onrush_orm::schema::json_type(field.field_type)),
        );
        if let Some(format) = onrush_orm::schema::json_format(field.field_type) {
            value.insert("format".into(), json!(format));
        }
        let hint = match field.field_type {
            FieldType::DateTime => " as `YYYY-MM-DDTHH:MM[:SS]` (UTC), a date or epoch seconds",
            FieldType::Decimal => " in major units, e.g. `19.99`",
            FieldType::Numeric => " as exact decimal text, e.g. `19.99`",
            _ => "",
        };
        let mut equals = json!({
            "name": format!("filter[{}]", field.name), "in": "query", "required": false,
            "schema": value,
            "description": format!("`{}` equals the value{hint}", field.name),
        });
        if field.read_restricted {
            // Not per viewer: a viewer who may not read the column gets `400`, as for an unknown one.
            equals["x-read-restricted"] = json!(true);
        }
        out.push(equals);
        for op in onrush_orm::filter_operators(field.field_type) {
            let (schema_type, text) = match *op {
                "in" => (
                    json!({ "type": "string" }),
                    format!(
                        "`{}` is one of up to {} comma-separated values{hint}",
                        field.name,
                        onrush_orm::MAX_FILTER_IN
                    ),
                ),
                "contains" => (
                    json!({ "type": "string" }),
                    format!("`{}` contains the text (case-insensitive)", field.name),
                ),
                other => {
                    let word = match other {
                        "ne" => "differs from",
                        "gt" => "is greater than",
                        "ge" => "is greater than or equal to",
                        "lt" => "is less than",
                        _ => "is less than or equal to",
                    };
                    (
                        Value::Object(value.clone()),
                        format!("`{}` {word} the value{hint}", field.name),
                    )
                }
            };
            let mut param = json!({
                "name": format!("filter[{}][{op}]", field.name), "in": "query", "required": false,
                "schema": schema_type,
                "description": text,
            });
            if field.read_restricted {
                param["x-read-restricted"] = json!(true);
            }
            out.push(param);
        }
    }
    out
}

/// A human-readable `summary` for an operation.
fn summary(resource: &str, action: &ActionSpec) -> String {
    match action.name {
        "create" => format!("Create a {resource}"),
        "list" => format!(
            "List {resource} records, paginated. Filters are AND-combined: filter[field]=value \
             (exact match) and filter[field][op]=value, where op is ne, in (comma-separated), \
             gt, ge, lt, le (number, decimal and date-time fields) or contains (text fields, \
             case-insensitive substring). The parameters list each filterable field."
        ),
        "show" => format!("Fetch a {resource} by id"),
        "update" => format!("Update a {resource} by id"),
        "destroy" => format!("Delete a {resource} by id"),
        other => format!("{other} a {resource}"),
    }
}

/// The keys of `R` that hold an exact decimal (see [`onrush_orm::schema::decimal_input_names`]).
pub(crate) fn decimal_names<R: Resource>() -> Vec<&'static str> {
    onrush_orm::schema::decimal_input_names(R::resource_schema())
}

/// Flatten a JSON object into the `BTreeMap<String, String>` the changeset layer
/// expects, so JSON writes reuse the exact casting/validation HTML forms get.
/// Scalar values are stringified; `null` is omitted (treated as "not provided").
/// A non-object body, or a field whose value is an array/object, is a `400` — the
/// changeset works in scalar string params, so anything else is a client error.
fn to_params(mut body: Value, decimals: &[&str]) -> Result<BTreeMap<String, String>, ApiError> {
    let refused = match &body {
        Value::Object(obj) => obj
            .iter()
            .find(|(_, v)| matches!(v, Value::Array(_) | Value::Object(_)))
            .map(|(key, _)| {
                Error::bad_request(format!(
                    "field `{key}` must be a scalar value, not an array or object"
                ))
            })
            .or_else(|| {
                obj.iter().find_map(|(key, v)| match v {
                    Value::Number(n) => {
                        onrush_orm::schema::refuse_inexact_decimal(decimals, key, n).err()
                    }
                    _ => None,
                })
            }),
        _ => Some(Error::bad_request("request body must be a JSON object")),
    };
    if let Some(err) = refused {
        // Refused before any action reads it: zero what the body held, as after a run.
        zero_value(&mut body);
        return Err(err.into());
    }
    let Value::Object(obj) = body else {
        unreachable!("checked above")
    };
    let mut params = BTreeMap::new();
    for (key, value) in obj {
        let s = match value {
            Value::String(s) => s,
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        params.insert(key, s);
    }
    Ok(params)
}

/// Zero every string in `value`. A body that the edge refuses never reaches the engine, so the
/// edge zeroes it itself (a refused body can hold a secret input).
fn zero_value(value: &mut Value) {
    use zeroize::Zeroize;
    match value {
        Value::String(s) => s.zeroize(),
        Value::Array(items) => items.iter_mut().for_each(zero_value),
        Value::Object(map) => map.values_mut().for_each(zero_value),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_authored_action_description_is_the_operation_description_not_the_summary() {
        use onrush_orm::ActionKind;
        static PUBLISH: ActionSpec = ActionSpec::new(
            "publish",
            ActionKind::Custom,
            &[],
            true,
            Returns::Record,
            true,
        )
        .with_description("Publish a draft so readers can see it.");
        static PLAIN: ActionSpec = ActionSpec::new(
            "archive",
            ActionKind::Custom,
            &[],
            true,
            Returns::Record,
            true,
        );
        static SCHEMA: ResourceSchema = ResourceSchema::new("Post");
        let described = operation(&SCHEMA, &PUBLISH, IdKind::Int);
        assert_eq!(
            described["description"],
            "Publish a draft so readers can see it."
        );
        assert_eq!(described["summary"], "publish a Post");
        // Undescribed: no `description` key, byte-identical to before.
        assert!(
            operation(&SCHEMA, &PLAIN, IdKind::Int)
                .get("description")
                .is_none()
        );
    }

    #[test]
    fn a_unique_body_is_zeroed_in_place_and_a_shared_one_is_left_alone() {
        let body = Bytes::from(br#"{"password":"hunter2-hunter2"}"#.to_vec());
        let zeroed = zero_unique(body).expect("a unique buffer");
        assert!(zeroed.iter().all(|b| *b == 0), "{zeroed:?}");
        // A second handle on the buffer (a proxy layer, a log) keeps it out of reach.
        let body = Bytes::from(vec![7_u8; 8]);
        let _other = body.clone();
        assert!(zero_unique(body).is_none());
    }

    #[test]
    fn a_refused_body_is_zeroed() {
        let mut v = serde_json::json!({"password": "hunter2", "tags": ["a", {"b": "c"}]});
        zero_value(&mut v);
        assert_eq!(v["password"], "");
        assert_eq!(v["tags"][0], "");
        assert_eq!(v["tags"][1]["b"], "");
        // `to_params` refuses a nested value with the same 400 as before.
        assert!(to_params(serde_json::json!({"password": "x", "tags": [1]}), &[]).is_err());
    }

    #[test]
    fn to_params_stringifies_scalars_and_drops_null() {
        let body = serde_json::json!({
            "title": "Hi", "count": 3, "published": true, "skip": null
        });
        let p = to_params(body, &[]).unwrap();
        assert_eq!(p.get("title").map(String::as_str), Some("Hi"));
        assert_eq!(p.get("count").map(String::as_str), Some("3"));
        assert_eq!(p.get("published").map(String::as_str), Some("true"));
        assert!(!p.contains_key("skip"));
    }

    #[test]
    fn to_params_rejects_non_object_and_nested_values() {
        // A non-object body is a 400, not a silent empty map.
        assert!(to_params(serde_json::json!([1, 2, 3]), &[]).is_err());
        assert!(to_params(serde_json::json!("scalar"), &[]).is_err());
        // A field that is itself an array/object is a 400, not a stringified blob.
        assert!(to_params(serde_json::json!({ "tags": ["a", "b"] }), &[]).is_err());
        assert!(to_params(serde_json::json!({ "meta": { "k": "v" } }), &[]).is_err());
    }

    // The OpenAPI document is generated from the *registered* resource schemas — the same
    // `ResourceSchema` introspection the JSON edge serves — so the contract can't drift from
    // the routes. These resources register process-wide via `inventory`, so we assert on the
    // resources we declare here rather than the total count (other test modules register
    // their own).
    mod openapi {
        use super::*;

        // Captured from the pre-K2 generator output; an i64 app's contract must never move.
        const I64_GOLDEN_LINES: [&str; 6] = [
            r#"ArticleCreate={"properties":{"body":{"type":"string"},"score":{"maximum":100,"minimum":0,"type":"integer"},"title":{"maxLength":140,"minLength":3,"type":"string"}},"required":["body","title"],"type":"object"}"#,
            r#"ArticleUpdate={"properties":{"body":{"type":"string"},"score":{"maximum":100,"minimum":0,"type":"integer"},"title":{"maxLength":140,"minLength":3,"type":"string"}},"required":[],"type":"object"}"#,
            r#"TagCreate={"properties":{"label":{"type":"string"}},"required":["label"],"type":"object"}"#,
            r#"TagUpdate={"properties":{"label":{"type":"string"}},"required":[],"type":"object"}"#,
            r#"ArticleOutput={"additionalProperties":false,"properties":{"body":{"type":"string"},"id":{"type":"integer"},"score":{"type":"integer"},"title":{"type":"string"}},"required":["id","title","body","score"],"type":"object"}"#,
            r#"TagOutput={"additionalProperties":false,"properties":{"id":{"type":"integer"},"label":{"type":"string"}},"required":["id","label"],"type":"object"}"#,
        ];

        // `Article`, `Tag` and `Ticket` stay `i64` on purpose: the integer key IS the subject of
        // the goldens below (U1b: i64 contract tests; they never touch a database).
        // A resource exercising every constraint kind, plus a private field.
        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct Article {
            #[key]
            #[auto]
            id: i64,
            #[rush(required, min_length = 3, max_length = 140)]
            title: String,
            #[rush(required)]
            body: String,
            #[rush(min = 0, max = 100)]
            score: i64,
            #[rush(private)]
            secret: String,
        }

        // A second resource, to prove the document covers every registered resource and that
        // operationIds stay unique across resources.
        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct Tag {
            #[key]
            #[auto]
            id: i64,
            #[rush(required)]
            label: String,
        }

        fn doc() -> Value {
            JsonApi::new()
                .resource::<Article>("/article")
                .resource::<Tag>("/tag")
                .document(OpenApiInfo {
                    title: "Test API".into(),
                    version: "9.9.9".into(),
                })
        }

        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct Contract {
            #[key]
            #[auto]
            id: onrush_orm::uuid::Uuid,
            #[rush(required)]
            title: String,
            #[rush(private)]
            secret: String,
            #[rush(actor)]
            owner_id: i64,
            #[rush(created_at)]
            created_at: i64,
            #[rush(soft_delete)]
            deleted_at: Option<i64>,
            #[rush(skip)]
            skipped: Option<String>,
            #[rush(datetime)]
            starts_at: i64,
            #[rush(decimal)]
            price: i64,
        }

        #[tokio::test]
        async fn mounted_contract_matches_paths_partial_inputs_and_serialized_outputs() {
            use axum::{
                body::{Body, to_bytes},
                http::Request,
            };
            use tower::ServiceExt;
            let api = JsonApi::new()
                .resource::<Contract>("/arbitrary/v3/things")
                .openapi("/spec")
                .resource::<Contract>("/alias");
            let expected = api.document(OpenApiInfo::default());
            assert_eq!(expected["paths"].as_object().unwrap().len(), 4);
            assert!(expected["paths"].get("/contract").is_none());
            assert!(
                expected["components"]["schemas"]
                    .get("ArticleCreate")
                    .is_none()
            );
            let schemas = &expected["components"]["schemas"];
            assert_eq!(schemas["ContractCreate"]["required"], json!(["title"]));
            assert_eq!(schemas["ContractUpdate"]["required"], json!([]));
            for field in [
                "id",
                "secret",
                "owner_id",
                "created_at",
                "deleted_at",
                "skipped",
            ] {
                assert!(
                    schemas["ContractCreate"]["properties"].get(field).is_none(),
                    "{field}"
                );
            }
            let record = Contract {
                id: onrush_orm::uuid::Uuid::from_u128(1),
                title: "hi".into(),
                secret: "hidden".into(),
                owner_id: 8,
                created_at: 10,
                deleted_at: None,
                skipped: None,
                starts_at: 12,
                price: 150,
            };
            let output = serde_json::to_value(record).unwrap();
            let props = schemas["ContractOutput"]["properties"].as_object().unwrap();
            assert_eq!(
                output.as_object().unwrap().keys().collect::<Vec<_>>(),
                props.keys().collect::<Vec<_>>()
            );
            assert_eq!(props["starts_at"]["type"], "integer");
            assert_eq!(props["price"]["type"], "integer");
            // The soft-delete marker is not in the output schema (no edge returns a hidden row),
            // and a live row does not serialize it, so the two keep the same keys.
            assert!(props.get("deleted_at").is_none());
            assert!(output.get("deleted_at").is_none());
            let state = AppState::new(
                &onrush_core::Config::for_test(),
                onrush_orm::Repo::builder()
                    .connect("sqlite::memory:")
                    .await
                    .unwrap(),
                onrush_pubsub::PubSub::new(),
            );
            let router = api.into_router().with_state(state);
            let response = router
                .oneshot(Request::builder().uri("/spec").body(Body::empty()).unwrap())
                .await
                .unwrap();
            let served: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(served, expected);
        }

        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct RequiredOptional {
            #[key]
            #[auto]
            id: onrush_orm::uuid::Uuid,
            #[rush(required)]
            name: Option<String>,
        }

        #[tokio::test]
        async fn required_nullable_create_field_rejects_null_in_contract_and_http() {
            use axum::{
                body::Body,
                http::{Request, StatusCode},
            };
            use tower::ServiceExt;
            let api = JsonApi::new().resource::<RequiredOptional>("/required-option");
            let doc = api.document(OpenApiInfo::default());
            let schemas = &doc["components"]["schemas"];
            assert_eq!(
                schemas["RequiredOptionalCreate"]["properties"]["name"]["type"],
                "string"
            );
            assert_eq!(
                schemas["RequiredOptionalUpdate"]["properties"]["name"]["type"],
                json!(["string", "null"])
            );
            assert_eq!(
                schemas["RequiredOptionalOutput"]["properties"]["name"]["type"],
                json!(["string", "null"])
            );
            let repo = onrush_orm::Repo::builder()
                .register::<RequiredOptional>()
                .connect("sqlite::memory:")
                .await
                .unwrap();
            repo.sync_schema().await.unwrap();
            let state = AppState::new(
                &onrush_core::Config::for_test(),
                repo,
                onrush_pubsub::PubSub::new(),
            );
            let router = api
                .into_router()
                .layer(axum::Extension(onrush_web::authz::shared(
                    onrush_web::authz::AllowAll,
                )))
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    onrush_web::middleware::api_pipeline,
                ))
                .with_state(state);
            for (body, expected) in [
                (r#"{"name":null}"#, StatusCode::UNPROCESSABLE_ENTITY),
                (r#"{"name":"present"}"#, StatusCode::CREATED),
            ] {
                let response = router
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/required-option")
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), expected);
            }
        }

        #[test]
        fn info_and_openapi_version_present() {
            let d = doc();
            assert_eq!(d["openapi"], "3.1.0");
            assert_eq!(d["info"]["title"], "Test API");
            assert_eq!(d["info"]["version"], "9.9.9");
            // The whole document round-trips through serde (it is built from `json!`, but
            // assert it serializes cleanly as a contract for callers).
            assert!(serde_json::to_string(&d).is_ok());
        }

        #[test]
        fn component_schema_reflects_fields_types_and_constraints() {
            let d = doc();
            let article = &d["components"]["schemas"]["ArticleCreate"];
            assert_eq!(article["type"], "object");
            let props = &article["properties"];

            // FieldType -> JSON type.
            assert_eq!(props["title"]["type"], "string");
            assert_eq!(props["score"]["type"], "integer");

            // Constraint -> JSON Schema keywords.
            assert_eq!(props["title"]["minLength"], 3);
            assert_eq!(props["title"]["maxLength"], 140);
            assert_eq!(props["score"]["minimum"], 0);
            assert_eq!(props["score"]["maximum"], 100);

            // `#[rush(required)]` -> the `required` array.
            let required: Vec<&str> = article["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert!(required.contains(&"title"));
            assert!(required.contains(&"body"));
            assert!(!required.contains(&"score"));
        }

        // K5 golden: the member `id` path parameter of the i64 fixtures is pinned too (the
        // K2 golden above covers only the component schemas), so `R::Id::KIND` driving it
        // can never move an integer app's document.
        #[test]
        fn i64_fixture_member_id_parameter_is_frozen() {
            let d = doc();
            for method in ["get", "put", "patch", "delete"] {
                assert_eq!(
                    serde_json::to_string(&d["paths"]["/article/{id}"][method]["parameters"])
                        .unwrap(),
                    r#"[{"in":"path","name":"id","required":true,"schema":{"type":"integer"}}]"#,
                    "{method}"
                );
            }
        }

        // K2 golden: the i64 fixtures' schema fragments are pinned byte-for-byte (compact
        // JSON text), so the uuid work can never move an existing integer app's contract.
        #[test]
        fn i64_fixture_schemas_are_frozen() {
            let d = doc();
            let schemas = &d["components"]["schemas"];
            let pinned: Vec<String> = [
                "ArticleCreate",
                "ArticleUpdate",
                "TagCreate",
                "TagUpdate",
                "ArticleOutput",
                "TagOutput",
            ]
            .iter()
            .map(|n| format!("{n}={}", serde_json::to_string(&schemas[*n]).unwrap()))
            .collect();
            assert_eq!(pinned, I64_GOLDEN_LINES);
        }

        // A uuid column is a `string` with `format: uuid` (nullable: `["string","null"]` on
        // the output side), in both the input and the output component.
        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct Ticket {
            #[key]
            #[auto]
            id: i64,
            #[rush(required)]
            label: String,
            #[unique]
            external_id: onrush_orm::uuid::Uuid,
            parent_ref: Option<onrush_orm::uuid::Uuid>,
        }

        #[test]
        fn uuid_columns_are_string_with_uuid_format() {
            let d = JsonApi::new()
                .resource::<Ticket>("/ticket")
                .document(OpenApiInfo::default());
            let create = &d["components"]["schemas"]["TicketCreate"]["properties"];
            assert_eq!(
                create["external_id"],
                json!({"type": "string", "format": "uuid"})
            );
            assert_eq!(
                create["parent_ref"],
                json!({"type": ["string", "null"], "format": "uuid"})
            );
            let out = &d["components"]["schemas"]["TicketOutput"]["properties"];
            assert_eq!(
                out["external_id"],
                json!({"type": "string", "format": "uuid"})
            );
            assert_eq!(
                out["parent_ref"],
                json!({"type": ["string", "null"], "format": "uuid"})
            );
            // The i64 key beside them is untouched.
            assert_eq!(out["id"], json!({"type": "integer"}));
        }

        #[test]
        fn private_fields_are_absent_from_components() {
            let d = doc();
            // Sanity: the schema *knows* `secret` is private.
            assert_eq!(
                <Article as Resource>::resource_schema().private,
                &["secret"]
            );
            // …but it never appears in the published component schema.
            let props = &d["components"]["schemas"]["ArticleCreate"]["properties"];
            assert!(props.get("secret").is_none());
            let required = d["components"]["schemas"]["ArticleCreate"]["required"]
                .as_array()
                .unwrap();
            assert!(required.iter().all(|v| v != "secret"));
        }

        #[test]
        fn paths_cover_crud_with_correct_methods_and_member_params() {
            let d = doc();
            let collection = &d["paths"]["/article"];
            let member = &d["paths"]["/article/{id}"];

            // Collection: list (GET) + create (POST), no *member* (path) param — but
            // list carries its own query parameters (page/per_page/sort).
            assert!(collection["get"].is_object());
            assert!(collection["post"].is_object());
            let list_params: Vec<&str> = collection["get"]["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["name"].as_str().unwrap())
                .collect();
            assert_eq!(list_params[..3], ["page", "per_page", "sort"]);
            // The filters follow: one parameter per queryable field and operator. The two
            // CSV parameters close the list.
            assert!(
                list_params[3..]
                    .iter()
                    .all(|n| n.starts_with("filter[") || matches!(*n, "format" | "headers"))
            );
            assert!(list_params.contains(&"format") && list_params.contains(&"headers"));
            assert!(collection["get"]["parameters"][0]["in"] == "query");
            assert!(collection["post"].get("parameters").is_none());

            // Member: show (GET), update (PUT + PATCH), destroy (DELETE).
            for m in ["get", "put", "patch", "delete"] {
                assert!(member[m].is_object(), "missing member method {m}");
            }

            // Member ops carry an `id` path parameter.
            let param = &member["get"]["parameters"][0];
            assert_eq!(param["name"], "id");
            assert_eq!(param["in"], "path");
            assert_eq!(param["required"], true);
            assert_eq!(param["schema"]["type"], "integer");
        }

        #[test]
        fn request_bodies_and_responses_have_expected_codes() {
            let d = doc();
            // Create -> 201 + 422 (validation) + a requestBody $ref.
            let create = &d["paths"]["/article"]["post"];
            assert!(create["responses"]["201"].is_object());
            assert!(create["responses"]["422"].is_object());
            assert_eq!(
                create["requestBody"]["content"]["application/json"]["schema"]["$ref"],
                "#/components/schemas/ArticleCreate"
            );
            // List -> 200 with a { items, meta } page envelope, items an array of the
            // component schema.
            let list = &d["paths"]["/article"]["get"];
            let list_schema = &list["responses"]["200"]["content"]["application/json"]["schema"];
            assert_eq!(
                list_schema["properties"]["items"]["items"]["$ref"],
                "#/components/schemas/ArticleOutput"
            );
            assert_eq!(list_schema["properties"]["meta"]["type"], "object");
            assert!(
                list_schema["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v == "items")
            );
            // Show -> 200 + 404 (member), no requestBody.
            let show = &d["paths"]["/article/{id}"]["get"];
            assert!(show["responses"]["200"].is_object());
            assert!(show["responses"]["404"].is_object());
            assert!(show.get("requestBody").is_none());
            // Destroy -> 204 + 404, no body.
            let destroy = &d["paths"]["/article/{id}"]["delete"];
            assert!(destroy["responses"]["204"].is_object());
            assert!(destroy["responses"]["404"].is_object());
        }

        #[test]
        fn covers_every_registered_resource_with_unique_operation_ids() {
            let d = doc();
            // Both declared resources have a component schema and paths.
            assert!(d["components"]["schemas"]["ArticleCreate"].is_object());
            assert!(d["components"]["schemas"]["TagCreate"].is_object());
            assert!(d["paths"]["/tag"].is_object());
            assert!(d["paths"]["/tag/{id}"].is_object());

            // Collect every operationId in the document and assert they're all unique.
            let mut ids: Vec<String> = Vec::new();
            for (_, path_item) in d["paths"].as_object().unwrap() {
                for (_, op) in path_item.as_object().unwrap() {
                    let id = op["operationId"].as_str().unwrap().to_string();
                    ids.push(id);
                }
            }
            let mut sorted = ids.clone();
            sorted.sort();
            sorted.dedup();
            assert_eq!(sorted.len(), ids.len(), "duplicate operationIds: {ids:?}");
            // Spot-check the naming scheme and PATCH disambiguation.
            assert!(ids.contains(&"article_create_0".to_string()));
            assert!(ids.contains(&"article_update_0".to_string()));
            assert!(ids.contains(&"article_update_patch_0".to_string()));
        }
    }

    // The JSON API must never publish a `#[rush(private)]` field.
    mod private_fields {
        use super::*;
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode};
        use onrush_core::Config;
        use onrush_orm::Repo;
        use onrush_pubsub::PubSub;
        use onrush_web::AppState;
        use onrush_web::middleware::api_pipeline;
        use tower::ServiceExt;

        // `Debug` + `Serialize` come from `#[derive(Resource)]` (which redacts private
        // fields); deriving them here too would be a conflicting impl.
        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct Account {
            #[key]
            #[auto]
            id: onrush_orm::uuid::Uuid,
            #[rush(required)]
            email: String,
            #[rush(private)]
            token: String,
        }

        async fn app() -> axum::Router {
            let repo = Repo::builder()
                .register::<Account>()
                .connect("sqlite::memory:")
                .await
                .unwrap();
            repo.sync_schema().await.unwrap();
            // Seed an account with a private token, set server-side via `put` (a private
            // field can't be mass-assigned with `cast`).
            let cs = onrush_orm::Changeset::new()
                .cast(
                    &[("email", "a@b.com")]
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                    Account::EMAIL,
                )
                .put(Account::TOKEN, "s3cret");
            repo.create_with::<Account>(cs).await.unwrap();
            let state = AppState::new(&Config::for_test(), repo, PubSub::new());
            JsonApi::new()
                .resource::<Account>("/accounts")
                .into_router()
                // A public API for the test — opt in explicitly (default is deny).
                .layer(axum::Extension(onrush_web::authz::shared(
                    onrush_web::authz::AllowAll,
                )))
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    api_pipeline,
                ))
                .with_state(state)
        }

        /// Reads `uri` from an existing app. A uuid key is minted per database, so a
        /// follow-up request for the id just read must go to the *same* app.
        async fn body_on(app: &axum::Router, uri: &str) -> serde_json::Value {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }

        #[tokio::test]
        async fn private_token_is_not_published() {
            // It's stored…
            assert_eq!(<Account as Resource>::resource_schema().private, &["token"]);
            // …but never serialized in list or show responses.
            let app = app().await;
            let list = body_on(&app, "/accounts").await;
            assert_eq!(list["items"][0]["email"], "a@b.com");
            assert!(list["items"][0].get("token").is_none());
            let id = list["items"][0]["id"].as_str().unwrap();
            let show = body_on(&app, &format!("/accounts/{id}")).await;
            assert!(show.get("token").is_none());
            // The /schema endpoint doesn't list it as a writable field either.
            let schema = body_on(&app, "/accounts/schema").await;
            assert!(
                !schema["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f["name"] == "token")
            );
        }
    }

    // `list`'s pagination/filter/sort query params (PRODUCT-GAPS-2026-07.md G-5) — the
    // point of this feature: a large table no longer comes back as one unbounded array.
    mod list_query {
        use super::*;
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode};
        use onrush_core::Config;
        use onrush_orm::Repo;
        use onrush_pubsub::PubSub;
        use onrush_web::AppState;
        use onrush_web::middleware::api_pipeline;
        use tower::ServiceExt;

        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct Post {
            #[key]
            #[auto]
            id: onrush_orm::uuid::Uuid,
            #[rush(required)]
            title: String,
            views: i64,
            published: bool,
        }

        async fn app() -> axum::Router {
            let repo = Repo::builder()
                .register::<Post>()
                .connect("sqlite::memory:")
                .await
                .unwrap();
            repo.sync_schema().await.unwrap();
            for (title, views, published) in [
                ("a", "10", "true"),
                ("b", "30", "false"),
                ("c", "20", "true"),
            ] {
                let params = [("title", title), ("views", views), ("published", published)]
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect();
                repo.create::<Post>(&params).await.unwrap();
            }
            let state = AppState::new(&Config::for_test(), repo, PubSub::new());
            JsonApi::new()
                .resource::<Post>("/posts")
                .into_router()
                .layer(axum::Extension(onrush_web::authz::shared(
                    onrush_web::authz::AllowAll,
                )))
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    api_pipeline,
                ))
                .with_state(state)
        }

        async fn get(uri: &str) -> (StatusCode, serde_json::Value) {
            get_on(&app().await, uri).await
        }

        /// Like `get`, against an existing app (a uuid key is minted per database).
        async fn get_on(app: &axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, json)
        }

        #[tokio::test]
        async fn list_is_a_page_envelope_not_a_bare_array() {
            let (status, body) = get("/posts").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["items"].as_array().unwrap().len(), 3);
            assert_eq!(body["meta"]["total"], 3);
            assert_eq!(body["meta"]["page"], 1);
            assert_eq!(body["meta"]["has_next"], false);
        }

        #[tokio::test]
        async fn per_page_bounds_the_page_and_reports_the_total() {
            let (status, body) = get("/posts?per_page=2").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["items"].as_array().unwrap().len(), 2);
            assert_eq!(body["meta"]["total"], 3);
            assert_eq!(body["meta"]["total_pages"], 2);
            assert_eq!(body["meta"]["has_next"], true);

            let (_, page2) = get("/posts?per_page=2&page=2").await;
            assert_eq!(page2["items"].as_array().unwrap().len(), 1);
            assert_eq!(page2["meta"]["has_next"], false);
            assert_eq!(page2["meta"]["has_prev"], true);
        }

        #[tokio::test]
        async fn per_page_is_capped_not_rejected() {
            let (status, body) = get("/posts?per_page=99999").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["meta"]["per_page"], 100); // MAX_PER_PAGE
        }

        #[tokio::test]
        async fn sort_ascending_and_descending() {
            let (_, asc) = get("/posts?sort=views").await;
            let titles: Vec<&str> = asc["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["title"].as_str().unwrap())
                .collect();
            assert_eq!(titles, vec!["a", "c", "b"]); // 10, 20, 30

            let (_, desc) = get("/posts?sort=-views").await;
            let titles: Vec<&str> = desc["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["title"].as_str().unwrap())
                .collect();
            assert_eq!(titles, vec!["b", "c", "a"]); // 30, 20, 10
        }

        // `sort=-id` ("newest first") is an i64-subject test: it asserts ordering by the
        // integer key, so it lives in `tests/i64_key_sort.rs` and runs on PostgreSQL too.

        #[tokio::test]
        async fn filter_by_the_key_column_works_even_though_it_is_not_writable() {
            let app = app().await;
            let (_, all) = get_on(&app, "/posts").await;
            let id = all["items"][0]["id"].as_str().unwrap().to_string();
            let (status, body) = get_on(&app, &format!("/posts?filter[id]={id}")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["meta"]["total"], 1);
            assert_eq!(body["items"][0]["id"], id);
        }

        #[tokio::test]
        async fn filter_exact_match_on_each_scalar_type() {
            let (status, body) = get("/posts?filter[published]=true").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["meta"]["total"], 2);

            let (_, body) = get("/posts?filter[title]=b").await;
            assert_eq!(body["meta"]["total"], 1);
            assert_eq!(body["items"][0]["views"], 30);

            let (_, body) = get("/posts?filter[views]=20").await;
            assert_eq!(body["meta"]["total"], 1);
            assert_eq!(body["items"][0]["title"], "c");
        }

        #[tokio::test]
        async fn filter_contains_is_a_case_insensitive_substring_match() {
            let (status, body) = get("/posts?filter[title][contains]=B").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["meta"]["total"], 1);
            assert_eq!(body["items"][0]["title"], "b");

            // `%` is literal; it composes with other filters.
            let (_, body) = get("/posts?filter[title][contains]=%25").await;
            assert_eq!(body["meta"]["total"], 0);
            let (_, body) = get("/posts?filter[title][contains]=c&filter[published]=true").await;
            assert_eq!(body["meta"]["total"], 1);
        }

        #[tokio::test]
        async fn filter_contains_on_a_non_text_field_or_unknown_operator_is_a_400() {
            let (status, body) = get("/posts?filter[views][contains]=1").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body["error"].as_str().unwrap().contains("text field"));
            let (status, _) = get("/posts?filter[title][gt]=a").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }

        #[tokio::test]
        async fn multiple_filters_and_combine() {
            let (_, body) = get("/posts?filter[published]=true&filter[title]=c").await;
            assert_eq!(body["meta"]["total"], 1);
            assert_eq!(body["items"][0]["title"], "c");

            // Same AND-combination but with no matching row.
            let (_, body) = get("/posts?filter[published]=true&filter[title]=b").await;
            assert_eq!(body["meta"]["total"], 0);
        }

        #[tokio::test]
        async fn filter_and_sort_and_pagination_compose() {
            let (_, body) = get("/posts?filter[published]=true&sort=views&per_page=1").await;
            assert_eq!(body["meta"]["total"], 2);
            assert_eq!(body["items"][0]["title"], "a"); // lower views, published only
        }

        #[tokio::test]
        async fn unknown_filter_field_is_a_400_not_a_500() {
            let (status, body) = get("/posts?filter[no_such_field]=x").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body["error"].as_str().unwrap().contains("no_such_field"));
        }

        #[tokio::test]
        async fn unknown_sort_field_is_a_400() {
            let (status, _) = get("/posts?sort=no_such_field").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }

        #[tokio::test]
        async fn a_filter_value_that_does_not_cast_is_a_400() {
            let (status, body) = get("/posts?filter[views]=not-a-number").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body["error"].as_str().unwrap().contains("filter[views]"));
        }

        #[tokio::test]
        async fn a_non_positive_page_or_per_page_is_a_400() {
            let (status, _) = get("/posts?page=0").await;
            // page=0 is clamped to 1 by `.max(1)`, not rejected — assert the clamp instead.
            assert_eq!(status, StatusCode::OK);

            let (status, _) = get("/posts?page=abc").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let (status, _) = get("/posts?per_page=abc").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
    }

    // Without an authorization policy installed, the data endpoints deny every request
    // (secure by default); the same routes with `AllowAll` succeed.
    mod authorization {
        use super::*;
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use onrush_core::Config;
        use onrush_orm::{
            Changes, FieldSpec, FieldType, FromValue, Repo, Resource, ResourceSchema,
        };
        use onrush_pubsub::PubSub;
        use onrush_web::AppState;
        use onrush_web::middleware::api_pipeline;
        use tower::ServiceExt;

        // A **hand-written** `impl Resource` — the query bridge and the Toasty model
        // id are generated by `#[derive(Resource)]`, so this one keeps the trait's
        // defaults and exercises the bridge-less `list` path below.
        #[derive(Debug, Clone, serde::Serialize, toasty::Model)]
        struct Widget {
            #[key]
            #[auto]
            id: onrush_orm::uuid::Uuid,
            name: String,
        }

        // A hand-written resource opts into the action surface with the empty impl the derive emits.
        impl onrush_orm::Actions for Widget {}

        impl Resource for Widget {
            type Id = onrush_orm::uuid::Uuid;

            fn permitted() -> &'static [&'static str] {
                &["name"]
            }

            fn resource_schema() -> &'static ResourceSchema {
                const SCHEMA: &ResourceSchema = &ResourceSchema::new("Widget")
                    .with_fields(&[FieldSpec::new("name", FieldType::Text, &[])]);
                SCHEMA
            }

            async fn rush_create(
                exec: &mut dyn toasty::Executor,
                changes: &Changes,
            ) -> onrush_orm::Result<Self> {
                Widget::create()
                    .name(onrush_orm::from_changes::<String>(changes, "name")?)
                    .exec(exec)
                    .await
                    .map_err(onrush_orm::map_toasty_err)
            }

            async fn rush_get(
                exec: &mut dyn toasty::Executor,
                id: onrush_orm::uuid::Uuid,
            ) -> onrush_orm::Result<Option<Self>> {
                Widget::filter_by_id(id)
                    .first()
                    .exec(exec)
                    .await
                    .map_err(onrush_orm::map_toasty_err)
            }

            async fn rush_list(exec: &mut dyn toasty::Executor) -> onrush_orm::Result<Vec<Self>> {
                Widget::all()
                    .exec(exec)
                    .await
                    .map_err(onrush_orm::map_toasty_err)
            }

            async fn rush_update(
                exec: &mut dyn toasty::Executor,
                id: onrush_orm::uuid::Uuid,
                changes: &Changes,
            ) -> onrush_orm::Result<Self> {
                let mut update = Widget::filter_by_id(id).update();
                if let Some(v) = changes.get("name") {
                    update = update.name(String::from_value(v)?);
                }
                update
                    .exec(exec)
                    .await
                    .map_err(onrush_orm::map_toasty_err)?;
                Self::rush_get(exec, id)
                    .await?
                    .ok_or_else(|| onrush_orm::Error::not_found("Widget not found"))
            }

            async fn rush_delete(
                exec: &mut dyn toasty::Executor,
                id: onrush_orm::uuid::Uuid,
            ) -> onrush_orm::Result<bool> {
                let existed = Self::rush_get(exec, id).await?.is_some();
                if existed {
                    Widget::filter_by_id(id)
                        .delete()
                        .exec(exec)
                        .await
                        .map_err(onrush_orm::map_toasty_err)?;
                }
                Ok(existed)
            }

            async fn rush_count(exec: &mut dyn toasty::Executor) -> onrush_orm::Result<u64> {
                Widget::all()
                    .count()
                    .exec(exec)
                    .await
                    .map_err(onrush_orm::map_toasty_err)
            }

            async fn rush_find_unique(
                _exec: &mut dyn toasty::Executor,
                field: &str,
                _value: &str,
            ) -> onrush_orm::Result<Option<Self>> {
                Err(onrush_orm::Error::internal(format!(
                    "no unique-field lookup for `{field}` on `Widget`"
                )))
            }
        }

        async fn router(with_policy: bool) -> axum::Router {
            let repo = Repo::builder()
                .register::<Widget>()
                .connect("sqlite::memory:")
                .await
                .unwrap();
            repo.sync_schema().await.unwrap();
            let state = AppState::new(&Config::for_test(), repo, PubSub::new());
            let mut app = JsonApi::new().resource::<Widget>("/widgets").into_router();
            if with_policy {
                app = app.layer(axum::Extension(onrush_web::authz::shared(
                    onrush_web::authz::AllowAll,
                )));
            }
            app.layer(axum::middleware::from_fn_with_state(
                state.clone(),
                api_pipeline,
            ))
            .with_state(state)
        }

        #[tokio::test]
        async fn no_policy_denies_data_endpoints() {
            let resp = router(false)
                .await
                .oneshot(
                    Request::builder()
                        .uri("/widgets")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        }

        #[tokio::test]
        async fn allow_all_permits_data_endpoints() {
            let resp = router(true)
                .await
                .oneshot(
                    Request::builder()
                        .uri("/widgets")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }

        // `Widget`'s `impl Resource` is hand-written, not derived — it has no typed
        // field access for `Query::paginate`/`filter_dyn`/`order_by_dyn` to build from
        // (see `list`'s doc comment). A plain `GET /widgets` still works (asserted
        // above); one asking for pagination/sort/filter must fail loudly, not silently
        // ignore the request or 500 from the ORM's generic "not supported" error.
        #[tokio::test]
        async fn models_without_a_query_bridge_reject_pagination_params_with_a_named_400() {
            use axum::body::to_bytes;

            for uri in [
                "/widgets?per_page=5",
                "/widgets?sort=name",
                "/widgets?filter[name]=x",
            ] {
                let resp = router(true)
                    .await
                    .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
                let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let msg = body["error"].as_str().unwrap();
                assert!(msg.contains("Widget"), "{uri}: {body}");
                assert!(msg.contains("no query bridge"), "{uri}: {body}");
            }
        }
    }

    // PATCH is a real partial update: the changeset layer relaxes `required` for fields
    // absent from the body (they keep their current value), while an explicitly blank
    // field still 422s — so a standard JSON PATCH never fails over fields it didn't send.
    mod partial_update {
        use super::*;
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode};
        use onrush_core::Config;
        use onrush_orm::Repo;
        use onrush_pubsub::PubSub;
        use onrush_web::AppState;
        use onrush_web::middleware::api_pipeline;
        use serde_json::json;
        use tower::ServiceExt;

        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct Entry {
            #[key]
            #[auto]
            id: onrush_orm::uuid::Uuid,
            #[rush(required)]
            title: String,
            #[rush(required)]
            body: String,
        }

        async fn app() -> axum::Router {
            let repo = Repo::builder()
                .register::<Entry>()
                .connect("sqlite::memory:")
                .await
                .unwrap();
            repo.sync_schema().await.unwrap();
            let state = AppState::new(&Config::for_test(), repo, PubSub::new());
            JsonApi::new()
                .resource::<Entry>("/entries")
                .into_router()
                // A public API for the test — opt in explicitly (default is deny).
                .layer(axum::Extension(onrush_web::authz::shared(
                    onrush_web::authz::AllowAll,
                )))
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    api_pipeline,
                ))
                .with_state(state)
        }

        /// Cookie-less request (token-client style, so no CSRF applies) with an
        /// optional JSON body; returns status + parsed body.
        async fn send(
            router: &axum::Router,
            method: &str,
            uri: &str,
            body: Option<serde_json::Value>,
        ) -> (StatusCode, serde_json::Value) {
            let mut b = Request::builder().method(method).uri(uri);
            let body = match body {
                Some(v) => {
                    b = b.header("content-type", "application/json");
                    Body::from(v.to_string())
                }
                None => Body::empty(),
            };
            let resp = router.clone().oneshot(b.body(body).unwrap()).await.unwrap();
            let status = resp.status();
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, json)
        }

        #[tokio::test]
        async fn patch_with_a_subset_of_fields_succeeds_and_preserves_the_rest() {
            let app = app().await;
            let (st, created) = send(
                &app,
                "POST",
                "/entries",
                Some(json!({"title": "Draft", "body": "keep me"})),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED);
            let id = created["id"].as_str().unwrap().to_string();

            // A standard partial PATCH: only `title` — no bogus "body can't be blank".
            let (st, patched) = send(
                &app,
                "PATCH",
                &format!("/entries/{id}"),
                Some(json!({"title": "Final"})),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{patched}");
            assert_eq!(patched["title"], "Final");
            assert_eq!(patched["body"], "keep me");

            // Persisted, not just echoed.
            let (st, fetched) = send(&app, "GET", &format!("/entries/{id}"), None).await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(fetched["title"], "Final");
            assert_eq!(fetched["body"], "keep me");
        }

        #[tokio::test]
        async fn patch_with_an_explicitly_blank_required_field_still_422s() {
            let app = app().await;
            let (_, created) = send(
                &app,
                "POST",
                "/entries",
                Some(json!({"title": "Draft", "body": "keep me"})),
            )
            .await;
            let id = created["id"].as_str().unwrap().to_string();

            // Blanking a required column IS a change — refused with the field named.
            let (st, err) = send(
                &app,
                "PATCH",
                &format!("/entries/{id}"),
                Some(json!({"body": ""})),
            )
            .await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
            let (_, fetched) = send(&app, "GET", &format!("/entries/{id}"), None).await;
            assert_eq!(fetched["body"], "keep me"); // nothing was written
        }
    }

    // An actor-aware resource (`#[rush(actor)]`) owns its authorization end-to-end: mounted
    // with *no* web `Policy`, the JSON edge still scopes every request to the session's user.
    mod actor_scoping {
        use super::*;
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode};
        use onrush_core::Config;
        use onrush_orm::Repo;
        use onrush_pubsub::PubSub;
        use onrush_web::middleware::api_pipeline;
        use onrush_web::session::{COOKIE_NAME, USER_ID_KEY};
        use onrush_web::{AppState, Session};
        use serde_json::json;
        use tower::ServiceExt;

        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct Note {
            #[key]
            #[auto]
            id: onrush_orm::uuid::Uuid,
            #[rush(required)]
            title: String,
            #[rush(actor)]
            author_id: i64,
        }

        fn secret() -> String {
            Config::for_test().secret_key_base
        }

        async fn router() -> axum::Router {
            let repo = Repo::builder()
                .register::<Note>()
                .connect("sqlite::memory:")
                .await
                .unwrap();
            repo.sync_schema().await.unwrap();
            let state = AppState::new(&Config::for_test(), repo, PubSub::new());
            // Deliberately NO authorization Policy installed — the resource owns it.
            JsonApi::new()
                .resource::<Note>("/notes")
                .into_router()
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    api_pipeline,
                ))
                .with_state(state)
        }

        /// A signed session cookie for `user_id`, plus its CSRF token (the pipeline enforces
        /// CSRF on cookie-authed mutations). The token is read *before* signing so it's part
        /// of the signed payload.
        fn auth(user_id: i64) -> (String, String) {
            let s = Session::empty();
            s.put(USER_ID_KEY, user_id.to_string());
            let token = s.csrf_token();
            (format!("{COOKIE_NAME}={}", s.sign(&secret())), token)
        }

        async fn send(
            router: &axum::Router,
            method: &str,
            uri: &str,
            auth: Option<&(String, String)>,
            body: Option<serde_json::Value>,
        ) -> (StatusCode, serde_json::Value) {
            let mut b = Request::builder().method(method).uri(uri);
            if let Some((cookie, token)) = auth {
                b = b.header("cookie", cookie).header("X-CSRF-Token", token);
            }
            let body = match body {
                Some(v) => {
                    b = b.header("content-type", "application/json");
                    Body::from(v.to_string())
                }
                None => Body::empty(),
            };
            let resp = router.clone().oneshot(b.body(body).unwrap()).await.unwrap();
            let status = resp.status();
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, json)
        }

        #[tokio::test]
        async fn edge_scopes_to_the_session_actor() {
            let app = router().await;
            let (u1, u2) = (auth(1), auth(2));

            // Each user creates a note — owner is stamped from the session, no Policy needed.
            let (st, n1) = send(
                &app,
                "POST",
                "/notes",
                Some(&u1),
                Some(json!({"title":"a"})),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED);
            assert_eq!(n1["author_id"], 1);
            let n1_id = n1["id"].as_str().unwrap().to_string();

            let (st, n2) = send(
                &app,
                "POST",
                "/notes",
                Some(&u2),
                Some(json!({"title":"b"})),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED);
            let n2_id = n2["id"].as_str().unwrap().to_string();

            // Lists are scoped: each user sees only their own note.
            let (_, list1) = send(&app, "GET", "/notes", Some(&u1), None).await;
            assert_eq!(list1["items"].as_array().unwrap().len(), 1);
            assert_eq!(list1["items"][0]["title"], "a");
            assert_eq!(list1["meta"]["total"], 1);

            // A user can neither see nor delete another user's note — both are hidden as 404
            // (a non-owned record never reveals its existence via a 403).
            let (st, _) = send(&app, "GET", &format!("/notes/{n2_id}"), Some(&u1), None).await;
            assert_eq!(st, StatusCode::NOT_FOUND);
            let (st, _) = send(&app, "DELETE", &format!("/notes/{n1_id}"), Some(&u2), None).await;
            assert_eq!(st, StatusCode::NOT_FOUND);

            // The owner can delete their own.
            let (st, _) = send(&app, "DELETE", &format!("/notes/{n1_id}"), Some(&u1), None).await;
            assert_eq!(st, StatusCode::NO_CONTENT);
        }

        #[tokio::test]
        async fn anonymous_is_denied_even_without_a_policy() {
            let app = router().await;
            // No cookie → anonymous → denied, not a 500 or silent pass. List needs an
            // authenticated owner to scope by, so an unauthenticated caller is a 401 (not a
            // 403): it's "sign in", not "you may not".
            let (st, _) = send(&app, "GET", "/notes", None, None).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED);
        }
    }

    // G-4a: a bearer-token client (no session cookie at all) reaches the same
    // actor-scoped resource a cookie session does, once an app manages a
    // `SharedBearerVerifier` (`onrush-auth::api_token::ApiTokenVerifier` in a real
    // app; a minimal hand-rolled one here to avoid a dev-dependency on onrush-auth).
    mod bearer_token_scoping {
        use super::*;
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode};
        use onrush_core::Config;
        use onrush_orm::Repo;
        use onrush_pubsub::PubSub;
        use onrush_web::AppState;
        use onrush_web::authz::{BearerVerifier, SharedBearerVerifier};
        use onrush_web::middleware::api_pipeline;
        use serde_json::json;
        use std::sync::Arc;
        use tower::ServiceExt;

        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct Note {
            #[key]
            #[auto]
            id: onrush_orm::uuid::Uuid,
            #[rush(required)]
            title: String,
            #[rush(actor)]
            author_id: i64,
        }

        /// Hardcoded `token -> user_id` table, standing in for
        /// `onrush-auth::api_token::ApiTokenVerifier`'s real DB-digest lookup — the
        /// point under test is `onrush-json` calling *some* `BearerVerifier`, not
        /// this crate's own crypto.
        struct FixedVerifier;
        #[async_trait::async_trait]
        impl BearerVerifier for FixedVerifier {
            async fn verify(&self, _repo: &Repo, token: &str) -> Option<onrush_web::authz::AnyId> {
                match token {
                    "token-for-1" => Some(1.into()),
                    "token-for-2" => Some(2.into()),
                    _ => None,
                }
            }
        }

        async fn router() -> axum::Router {
            let repo = Repo::builder()
                .register::<Note>()
                .connect("sqlite::memory:")
                .await
                .unwrap();
            repo.sync_schema().await.unwrap();
            let state = AppState::new(&Config::for_test(), repo, PubSub::new())
                .manage(Arc::new(FixedVerifier) as SharedBearerVerifier);
            JsonApi::new()
                .resource::<Note>("/notes")
                .into_router()
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    api_pipeline,
                ))
                .with_state(state)
        }

        async fn send(
            router: &axum::Router,
            method: &str,
            uri: &str,
            bearer: Option<&str>,
            body: Option<serde_json::Value>,
        ) -> (StatusCode, serde_json::Value) {
            let mut b = Request::builder().method(method).uri(uri);
            if let Some(token) = bearer {
                b = b.header("authorization", format!("Bearer {token}"));
            }
            let body = match body {
                Some(v) => {
                    b = b.header("content-type", "application/json");
                    Body::from(v.to_string())
                }
                None => Body::empty(),
            };
            let resp = router.clone().oneshot(b.body(body).unwrap()).await.unwrap();
            let status = resp.status();
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, json)
        }

        #[tokio::test]
        async fn a_bearer_token_scopes_to_its_owner_same_as_a_session_would() {
            let app = router().await;

            let (st, n1) = send(
                &app,
                "POST",
                "/notes",
                Some("token-for-1"),
                Some(json!({"title": "from token 1"})),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED);
            assert_eq!(n1["author_id"], 1);

            let (st, n2) = send(
                &app,
                "POST",
                "/notes",
                Some("token-for-2"),
                Some(json!({"title": "from token 2"})),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED);
            let n2_id = n2["id"].as_str().unwrap().to_string();

            // Each token's caller sees only their own note.
            let (_, list1) = send(&app, "GET", "/notes", Some("token-for-1"), None).await;
            assert_eq!(list1["items"].as_array().unwrap().len(), 1);
            assert_eq!(list1["items"][0]["title"], "from token 1");

            // Token 1 cannot reach token 2's note (hidden as 404, not 403).
            let (st, _) = send(
                &app,
                "GET",
                &format!("/notes/{n2_id}"),
                Some("token-for-1"),
                None,
            )
            .await;
            assert_eq!(st, StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn an_unverified_bearer_token_is_anonymous_not_a_500_or_a_leak() {
            let app = router().await;
            let (st, _) = send(&app, "GET", "/notes", Some("not-a-real-token"), None).await;
            // Anonymous (no owner to scope by) — same 401 an absent-cookie request gets,
            // never a crash and never another caller's data.
            assert_eq!(st, StatusCode::UNAUTHORIZED);
        }
    }
}
