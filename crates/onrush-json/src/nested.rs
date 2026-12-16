//! Nested JSON mounts for parent-scoped resources (`#[rush(parent)]`).
//!
//! `JsonApi::new().resource::<Comment>("/api/posts/{post_id}/comments")` mounts the CRUD and typed
//! action routes of a resource that declares `#[rush(parent)]` under its parent. Every handler
//! does, in this order:
//!
//! 1. the edge gate (an installed [`Policy`](onrush_web::authz::Policy), or deny-by-default for
//!    a resource that is not actor-aware), as the flat routes do;
//! 2. the **parent read**: the `{post_id}` segment is loaded through the parent's own read
//!    scope. A hidden, missing or malformed parent is a `404` before the child is touched;
//! 3. the child operation through the actor's handle **narrowed to that parent**
//!    ([`ActorRepo::under`](onrush_orm::ActorRepo::under)): the parent key is a filter (list), a
//!    match inside the write's own locked transaction (show, update, destroy, actions: another
//!    parent's child is a `404`) or a stamp (create, so the key is never read from the body).
//!    The edge holds no parent logic of its own.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Serialize;
use serde_json::Value;

use onrush_core::{Actor, Error};
use onrush_orm::{ActionCall, ActionOutput, Actions, ActorRepo, Edges, ListQuery, Resource};
use onrush_web::authz::{Action, SharedPolicy, actor_from_request};
use onrush_web::{ApiError, AppState, Params, Session};

use super::{
    CallParams, DEFAULT_PER_PAGE, MAX_PER_PAGE, action_params, authorize, created, decimal_names,
    deny_unguarded, distinct, edge_gate, json_actions, json_collection_actions, json_many_actions,
    many_params, many_response, page_response, schema, scrub_body, to_params, to_public,
};

/// The parent placeholder of a nested base (`/api/posts/{post_id}/comments` -> `post_id`),
/// `None` for a flat base. More than one placeholder, a wildcard, a placeholder named `id`
/// or one in the last segment is a mistake the builder refuses, so it panics with the fix.
pub(crate) fn placeholder(base: &str) -> Option<String> {
    let names: Vec<&str> = base
        .split('/')
        .filter_map(|seg| seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')))
        .collect();
    if !base.contains('{') {
        return None;
    }
    assert!(
        names.len() == 1 && base.matches('{').count() == 1 && !names[0].starts_with('*'),
        "JsonApi::resource({base:?}): a nested base has exactly one `{{parent_id}}` placeholder, \
         naming the parent's id (e.g. \"/api/posts/{{post_id}}/comments\")"
    );
    assert!(
        names[0] != "id" && !base.rsplit('/').next().unwrap_or("").contains('{'),
        "JsonApi::resource({base:?}): the parent placeholder must not be named `id` (the member \
         route's own) and must be followed by the child's segment"
    );
    Some(names[0].to_string())
}

/// What a nested request resolved before touching the child: who is asking and the actor's
/// handle narrowed to the parent (the parent read already happened under the actor's scope).
struct Open<'a> {
    under: ActorRepo<'a>,
}

/// The edge half of a nested route: the installed `Policy` (a coarse gate first; with none, the
/// data layer decides on an actor-aware resource and a trusted one is denied). A child that is
/// not actor-aware is read under its parent's read rule, so `list` and `show` need no `Policy`
/// when that rule exists (ADR 0020). Nothing in the data layer says who may write such a child,
/// so its writes and actions stay deny-by-default.
async fn gate<R: Resource>(
    session: &Session,
    policy: Option<&SharedPolicy>,
    actor: Actor,
    action: Action,
    id: Option<R::Id>,
) -> Result<(), ApiError> {
    let read = matches!(action, Action::List | Action::Show);
    if R::rush_actor_aware() || (read && R::rush_data_layer_gates_reads()) {
        edge_gate::<R>(policy, session, actor, action, id).await
    } else {
        authorize::<R>(policy, session, actor, action, id).await
    }
}

/// The actor's handle narrowed to the parent in the path (read under the actor's scope).
async fn narrow<'a, R: Resource>(
    state: &'a AppState,
    actor: Actor,
    path: &BTreeMap<String, String>,
    param: &str,
) -> Result<Open<'a>, ApiError> {
    let raw = path
        .get(param)
        .ok_or_else(|| Error::internal(format!("the nested route has no `{{{param}}}` segment")))?;
    let under = state
        .repo()
        .as_actor(actor)
        .under_parent_of::<R>(raw)
        .await?;
    Ok(Open { under })
}

#[allow(clippy::too_many_arguments)]
async fn open<'a, R: Resource>(
    state: &'a AppState,
    session: &Session,
    headers: &HeaderMap,
    policy: Option<&SharedPolicy>,
    path: &BTreeMap<String, String>,
    param: &str,
    action: Action,
    id: Option<R::Id>,
) -> Result<Open<'a>, ApiError> {
    let actor = actor_from_request(headers, session, state).await;
    gate::<R>(session, policy, actor, action, id).await?;
    narrow::<R>(state, actor, path, param).await
}

fn member_id<R: Resource>(path: &BTreeMap<String, String>) -> Result<R::Id, ApiError> {
    path.get("id")
        .and_then(|raw| raw.parse().ok())
        .ok_or_else(|| Error::bad_request("invalid id").into())
}

pub(crate) fn mount<R: Resource + Actions + Serialize>(
    router: Router<AppState>,
    base: &str,
    param: &str,
    read_only: bool,
) -> Router<AppState> {
    assert!(
        R::RUSH_PARENT.is_some(),
        "JsonApi::resource({base:?}): `{}` has no #[rush(parent)] column, so it cannot be mounted \
         under a parent placeholder; add `#[rush(parent)]` to its foreign key",
        R::resource_schema().name
    );
    let param: Arc<str> = Arc::from(param);
    let member_path = format!("{base}/{{id}}");
    let schema_path = format!("{base}/schema");

    let p = param.clone();
    let list_h = move |State(state): State<AppState>,
                       session: Session,
                       headers: HeaderMap,
                       policy: Option<Extension<SharedPolicy>>,
                       Path(path): Path<BTreeMap<String, String>>,
                       Params(params): Params| {
        let p = p.clone();
        async move {
            let o = open::<R>(
                &state,
                &session,
                &headers,
                policy.as_ref().map(|e| &e.0),
                &path,
                &p,
                Action::List,
                None,
            )
            .await?;
            let list_query = ListQuery::parse_as::<R>(
                &params,
                &o.under.actor(),
                DEFAULT_PER_PAGE,
                MAX_PER_PAGE,
            )?;
            if onrush_web::csv::wants_csv(&headers, &params)? {
                // `open` already read the parent through the actor's scope (a hidden parent is a
                // 404); the export narrows to the same parent for every window.
                let actor = actor_from_request(&headers, &session, &state).await;
                let raw = path.get(&*p).cloned().unwrap_or_default();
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
                    onrush_orm::ExportScope::UnderParent { actor, parent: raw },
                    list_query,
                    titles,
                    &viewer,
                )
                .await?);
            }
            let page = list_query
                .apply(o.under.query::<R>()?)
                .paginate(list_query.page, list_query.per_page)
                .await?;
            page_response::<R>(page, &o.under.actor())
        }
    };
    let p = param.clone();
    let create_h = move |State(state): State<AppState>,
                         session: Session,
                         headers: HeaderMap,
                         policy: Option<Extension<SharedPolicy>>,
                         Path(path): Path<BTreeMap<String, String>>,
                         Json(body): Json<Value>| {
        let p = p.clone();
        async move {
            let o = open::<R>(
                &state,
                &session,
                &headers,
                policy.as_ref().map(|e| &e.0),
                &path,
                &p,
                Action::Create,
                None,
            )
            .await?;
            let params = to_params(body, &decimal_names::<R>())?;
            // The parent key comes from the path alone (the handle stamps it): it is outside the
            // changeset's allowlist.
            let record = o.under.create::<R>(&params).await?;
            Ok::<_, ApiError>(
                (
                    StatusCode::CREATED,
                    Json(to_public::<R>(record, &o.under.actor())?),
                )
                    .into_response(),
            )
        }
    };
    let p = param.clone();
    let show_h = move |State(state): State<AppState>,
                       session: Session,
                       headers: HeaderMap,
                       policy: Option<Extension<SharedPolicy>>,
                       Path(path): Path<BTreeMap<String, String>>| {
        let p = p.clone();
        async move {
            let id = member_id::<R>(&path)?;
            let o = open::<R>(
                &state,
                &session,
                &headers,
                policy.as_ref().map(|e| &e.0),
                &path,
                &p,
                Action::Show,
                Some(id),
            )
            .await?;
            let record = o.under.fetch_or_404::<R>(id).await?;
            Ok::<_, ApiError>(Json(to_public::<R>(record, &o.under.actor())?).into_response())
        }
    };
    let p = param.clone();
    let update_h = move |State(state): State<AppState>,
                         session: Session,
                         headers: HeaderMap,
                         policy: Option<Extension<SharedPolicy>>,
                         Path(path): Path<BTreeMap<String, String>>,
                         Json(body): Json<Value>| {
        let p = p.clone();
        async move {
            let id = member_id::<R>(&path)?;
            let o = open::<R>(
                &state,
                &session,
                &headers,
                policy.as_ref().map(|e| &e.0),
                &path,
                &p,
                Action::Update,
                Some(id),
            )
            .await?;
            let params = to_params(body, &decimal_names::<R>())?;
            let record = o.under.update::<R>(id, &params).await?;
            Ok::<_, ApiError>(Json(to_public::<R>(record, &o.under.actor())?).into_response())
        }
    };
    let p = param.clone();
    let destroy_h = move |State(state): State<AppState>,
                          session: Session,
                          headers: HeaderMap,
                          policy: Option<Extension<SharedPolicy>>,
                          Path(path): Path<BTreeMap<String, String>>| {
        let p = p.clone();
        async move {
            let id = member_id::<R>(&path)?;
            let o = open::<R>(
                &state,
                &session,
                &headers,
                policy.as_ref().map(|e| &e.0),
                &path,
                &p,
                Action::Destroy,
                Some(id),
            )
            .await?;
            let removed = o.under.destroy::<R>(id).await?;
            if removed {
                Ok::<_, ApiError>(StatusCode::NO_CONTENT.into_response())
            } else {
                Err(Error::not_found("record not found").into())
            }
        }
    };

    // `#[rush(operations(..))]`: only the CRUD verbs the resource exposes get a route.
    let exposed = |op: &str| {
        R::resource_schema().exposes(op, Edges::JSON) && (!read_only || super::is_read_op(op))
    };
    let mut collection = axum::routing::MethodRouter::new();
    let mut member_ops = axum::routing::MethodRouter::new();
    if exposed("list") {
        collection = collection.get(list_h);
    }
    if exposed("create") {
        collection = collection.post(create_h);
    }
    if exposed("show") {
        member_ops = member_ops.get(show_h);
    }
    if exposed("update") {
        member_ops = member_ops.put(update_h.clone()).patch(update_h);
    }
    if exposed("destroy") {
        member_ops = member_ops.delete(destroy_h);
    }
    let mut router = router;
    if exposed("list") || exposed("create") {
        router = router.route(base, collection);
    }
    if exposed("show") || exposed("update") || exposed("destroy") {
        router = router.route(&member_path, member_ops);
    }
    let mut router = if read_only {
        router.route(&schema_path, get(super::schema_read_only::<R>))
    } else {
        router.route(&schema_path, get(schema::<R>))
    };
    if read_only {
        return router;
    }

    for spec in json_actions(R::resource_schema()) {
        let name: &'static str = spec.name;
        let p = param.clone();
        router = router.route(
            &format!("{member_path}/{name}"),
            post(
                move |State(state): State<AppState>,
                      session: Session,
                      headers: HeaderMap,
                      policy: Option<Extension<SharedPolicy>>,
                      Path(path): Path<BTreeMap<String, String>>,
                      body: Bytes| {
                    let p = p.clone();
                    async move {
                        run_action::<R>(name, &p, state, session, headers, policy, path, body).await
                    }
                },
            ),
        );
    }
    // One `POST {base}/{name}` per `#[action(many)]` member action: the parent is read first,
    // then every id runs through the handle narrowed to it (another parent's child is a `404`).
    for spec in json_many_actions(R::resource_schema()) {
        let name: &'static str = spec.name;
        let p = param.clone();
        router = router.route(
            &format!("{base}/{name}"),
            post(
                move |State(state): State<AppState>,
                      session: Session,
                      headers: HeaderMap,
                      policy: Option<Extension<SharedPolicy>>,
                      Path(path): Path<BTreeMap<String, String>>,
                      body: Bytes| {
                    let p = p.clone();
                    async move {
                        run_many_action::<R>(name, &p, state, session, headers, policy, path, body)
                            .await
                    }
                },
            ),
        );
    }
    // One `POST {base}/{name}` per collection action: the parent is read first, then the action
    // runs through the handle narrowed to it (which stamps the key; a forged one is a `403`).
    for spec in json_collection_actions(R::resource_schema()) {
        let name: &'static str = spec.name;
        let p = param.clone();
        let base: Arc<str> = Arc::from(base);
        router = router.route(
            &format!("{base}/{name}"),
            post(
                move |State(state): State<AppState>,
                      session: Session,
                      headers: HeaderMap,
                      policy: Option<Extension<SharedPolicy>>,
                      Path(path): Path<BTreeMap<String, String>>,
                      body: Bytes| {
                    let (p, base) = (p.clone(), base.clone());
                    async move {
                        run_collection_action::<R>(
                            name, &base, &p, state, session, headers, policy, path, body,
                        )
                        .await
                    }
                },
            ),
        );
    }
    router
}

/// The nested bulk run: the body first (`415`/`400` as the flat route), the edge policy once per
/// distinct id, the parent under the actor's scope, then the whole set through the handle
/// narrowed to it.
#[allow(clippy::too_many_arguments)]
async fn run_many_action<R: Resource + Actions + Serialize>(
    name: &'static str,
    param: &str,
    state: AppState,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    path: BTreeMap<String, String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let parsed = many_params::<R>(&headers, &body);
    scrub_body::<R>(name, body);
    let (ids, params) = match parsed? {
        Ok(parsed) => parsed,
        Err(refused) => return Ok(refused),
    };
    let mut params = CallParams::new::<R>(name, params);
    let policy = policy.as_ref().map(|e| &e.0);
    let actor = actor_from_request(&headers, &session, &state).await;
    // The edge policy is asked once per distinct id, as a single run asks it, before the
    // parent is read.
    deny_unguarded::<R>(policy, &session, actor, name).await?;
    let ids = distinct(&ids);
    for id in &ids {
        gate::<R>(&session, policy, actor, Action::Custom(name), Some(*id)).await?;
    }
    let o = narrow::<R>(&state, actor, &path, param).await?;
    let records = o.under.run_many_named::<R>(name, &ids, &params).await;
    params.scrub();
    many_response::<R>(records?, &actor)
}

#[allow(clippy::too_many_arguments)]
async fn run_collection_action<R: Resource + Actions + Serialize>(
    name: &'static str,
    base: &str,
    param: &str,
    state: AppState,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    path: BTreeMap<String, String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let parsed = action_params(&headers, &body, &decimal_names::<R>());
    scrub_body::<R>(name, body);
    let mut params = match parsed? {
        Ok(params) => CallParams::new::<R>(name, params),
        Err(refused) => return Ok(refused),
    };
    let o = open::<R>(
        &state,
        &session,
        &headers,
        policy.as_ref().map(|e| &e.0),
        &path,
        param,
        Action::Custom(name),
        None,
    )
    .await?;
    let input = ActionCall::<R::Id>::new().params(params.take());
    match o.under.run_scoped::<R>(name, input).await? {
        ActionOutput::Record(record) => {
            // The base with the parent's key filled in, spelled as the created row stores it
            // (a uuid canonical and hyphenated), not as the client wrote it in the path:
            // `Uuid::from_str` also takes the uppercase, simple, braced and `urn:` forms.
            let key = stored_parent_key::<R>(&record).or_else(|| path.get(param).cloned());
            let at = base.replace(&format!("{{{param}}}"), key.as_deref().unwrap_or_default());
            created::<R>(&at, record, &o.under.actor())
        }
        _ => Err(Error::internal(format!("action `{name}` did not return a record")).into()),
    }
}

/// The created child's `#[rush(parent)]` column as a path segment (a uuid in its canonical
/// hyphenated form, an integer key as digits).
fn stored_parent_key<R: Resource + Serialize>(record: &R) -> Option<String> {
    let field = R::RUSH_PARENT?.field;
    match serde_json::to_value(record).ok()?.get(field)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_action<R: Resource + Actions + Serialize>(
    name: &'static str,
    param: &str,
    state: AppState,
    session: Session,
    headers: HeaderMap,
    policy: Option<Extension<SharedPolicy>>,
    path: BTreeMap<String, String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let id = member_id::<R>(&path)?;
    // As the flat action route: the body is read (and a non-JSON content type refused) first.
    let parsed = action_params(&headers, &body, &decimal_names::<R>());
    scrub_body::<R>(name, body);
    let mut params = match parsed? {
        Ok(params) => CallParams::new::<R>(name, params),
        Err(refused) => return Ok(refused),
    };
    let o = open::<R>(
        &state,
        &session,
        &headers,
        policy.as_ref().map(|e| &e.0),
        &path,
        param,
        Action::Custom(name),
        Some(id),
    )
    .await?;
    let input = ActionCall::<R::Id>::new().id(id).params(params.take());
    match o.under.run_scoped::<R>(name, input).await? {
        ActionOutput::Record(record) => {
            Ok(Json(to_public::<R>(record, &o.under.actor())?).into_response())
        }
        _ => Err(Error::internal(format!("action `{name}` did not return a record")).into()),
    }
}
