//! The Resource-CRUD bridge: expose an onrush ORM [`Resource`]'s actions
//! as MCP [`ToolDef`]s.
//!
//! This is the engine behind [`Mcp::resource`](crate::Mcp::resource) (`Mcp::new(..).resource::<R>()`). Each action (the
//! standard CRUD plus any typed action of `#[onrush::actions]`) becomes one tool whose input schema is
//! derived from the resource's writable fields and their constraints, and whose handler runs
//! the action through [`Actions::run_as`].
//!
//! **Authorization.** A `tools/call` is checked against the edge
//! [`Policy`](onrush_web::authz::Policy) (via [`McpCtx::authorize`]) *before* the action runs —
//! and a missing policy denies, so the endpoint is never an unauthenticated write primitive.
//! An **actor-aware** resource (`#[rush(actor)]` or declared `#[policy]` fns) has its *standard
//! CRUD* tools authorize themselves in the data layer through `run_as` (scoped to the actor), so
//! a missing edge policy does not deny those; an installed one is still checked first, as a
//! coarse gate. The typed actions of `#[onrush::actions]` run through `run_as` the same way.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use serde::Serialize;
use serde_json::{Map, Value, json};

use onrush_core::{Actor, AnyId, Error, IdKind, RecordId, Result};
use onrush_orm::schema::{JsonDialect, json_format, json_property, json_type};
use onrush_orm::{
    ActionCall, ActionKind, ActionOutput, ActionSpec, Actions, Edges, FieldType, ListQuery, Page,
    Repo, Resource, ResourceSchema,
};
use onrush_web::authz::Action;

use crate::ctx::McpCtx;
use crate::macro_support::tool_error_result;
use crate::protocol::{ToolAnnotations, ToolResult};
use crate::tool::ToolDef;

/// A type-erased action dispatcher: run `action` on a fixed resource type *as `actor`* and
/// serialize the (private-redacted) result to JSON. One per exposed resource (built by
/// [`erase`]).
type Dispatcher = fn(
    Repo,
    Actor,
    String,
    ActionCall<AnyId>,
    Option<String>,
) -> Pin<Box<dyn Future<Output = Result<Value>> + Send>>;

/// The bulk twin of [`Dispatcher`] (`#[action(many)]`): run `action` over `ids` as `actor` in one
/// transaction and serialize the records as `{"items": [..]}`. Built by [`erase_many`].
type ManyDispatcher = fn(
    Repo,
    Actor,
    String,
    Vec<AnyId>,
    BTreeMap<String, String>,
    Option<String>,
) -> Pin<Box<dyn Future<Output = Result<Value>> + Send>>;

/// The tools [`Mcp::resource`](crate::Mcp::resource) registers for `R`: one [`ToolDef`] per action (CRUD + any
/// typed action). `R` must be runnable ([`Actions`]) and serializable (for output).
///
/// A **parent-scoped** resource (`#[rush(parent)] post_id`) takes the parent's id as an explicit,
/// required argument named after the key column (`post_id`) on every tool. The parent is read
/// first under the parent's own read scope (a hidden or missing parent is a tool error, the
/// same as a missing record), then the child is listed with the key as a filter, matched on it
/// (show/update/destroy/actions: another parent's child is "not found"), or created with the key
/// stamped from the argument. The key is never taken from the child's own writable fields.
pub(crate) fn tools_for_resource<R>(keep: impl Fn(&ActionSpec) -> bool) -> Vec<ToolDef>
where
    R: Actions + Resource + Serialize,
{
    onrush_orm::policy::assert_sign_in_enforced::<R>("Mcp::resource");
    onrush_orm::warn_hidden_but_served::<R>("MCP");
    let schema = R::resource_schema();
    let actor_aware = R::rush_actor_aware();
    let has_bridge = R::rush_model_id().is_some();
    let dispatch: Dispatcher = erase::<R>;
    let dispatch_many: ManyDispatcher = erase_many::<R>;
    let kind = <R::Id as RecordId>::KIND;
    let resource = onrush_web::authz::ResourceRef::of::<R>();

    let parent = R::RUSH_PARENT.map(|link| {
        let uuid = schema
            .queryable_fields
            .iter()
            .any(|f| f.name == link.field && f.field_type == FieldType::Uuid);
        (link, uuid)
    });

    refuse_secret_tools(schema.name, schema.actions);

    schema
        .actions
        .iter()
        .filter(|a| a.enabled_on(Edges::MCP))
        // A narrowed mount (`resource_read_only`, `resource_without`) drops the rest.
        .filter(|a| keep(a))
        .flat_map(|action| {
            // `#[action(many)]` adds the bulk twin `{resource}_{action}_many` beside the tool.
            let bulk = (action.typed && action.member && action.many).then(|| {
                many_tool_for(
                    resource,
                    schema,
                    action,
                    actor_aware,
                    has_bridge,
                    kind,
                    dispatch_many,
                    parent,
                )
            });
            std::iter::once(tool_for(
                resource,
                schema,
                action,
                actor_aware,
                has_bridge,
                kind,
                dispatch,
                parent,
            ))
            .chain(bulk)
            .chain(
                R::associations()
                    .iter()
                    .filter(|_| {
                        parent.is_none()
                            && !action.typed
                            && matches!(action.name, "show" | "update")
                    })
                    .map(move |field| association_tool::<R>(field, action.name == "update")),
            )
        })
        .collect()
}

// Build these alongside show/update so narrowed mounts and OAuth scopes
// apply to the relationship tools too. Only the endpoint IDs cross the wire.
fn association_tool<R: Resource>(
    field: &'static onrush_orm::Association<R>,
    write: bool,
) -> ToolDef {
    use onrush_orm::SelectionRequest;
    let resource = onrush_web::authz::ResourceRef::of::<R>();
    let model = R::resource_schema().name;
    let verb = if write { "sync" } else { "show" };
    let name = format!("{}_{verb}_{}", snake_case(model), field.name);
    let kind = <R::Id as RecordId>::KIND;
    let key = |kind| match kind {
        IdKind::Uuid => json!({"type":"string","format":"uuid"}),
        _ => json!({"type":"integer"}),
    };
    let mut schema = json!({"type":"object","properties":{"id":key(kind)},"required":["id"],"additionalProperties":false});
    if write {
        schema["properties"]["ids"] = json!({"type":"array","items":key(field.target_kind),"maxItems":onrush_orm::CHOICES_MAX});
        schema["required"] = json!(["id", "ids"]);
    }
    let handler_name = name.clone();
    let handler = move |ctx: McpCtx, args: Value| {
        let name = handler_name.clone();
        async move {
            let (request, args) = if write {
                match take_ids(args, field.target_kind) {
                    Ok((ids, rest)) => (SelectionRequest::Replace(ids), rest),
                    Err(message) => return Ok(ToolResult::error(message)),
                }
            } else {
                (SelectionRequest::Read, args)
            };
            let id = match build_input(&args, true, kind, &[]) {
                Ok(ActionCall {
                    id: Some(id),
                    params,
                }) if params.is_empty() => id,
                _ => return Ok(ToolResult::error("expected a single record id")),
            };
            let action = if write { Action::Update } else { Action::Show };
            if (!R::rush_actor_aware() || ctx.policy().is_some())
                && let Err(e) = ctx.authorize(resource, action, Some(id)).await
            {
                return Ok(tool_error_result(&name, &e));
            }
            let Ok(key) = R::Id::try_from(id) else {
                return Ok(ToolResult::error("invalid id"));
            };
            match (field.run)(ctx.repo(), ctx.actor(), key, request).await {
                Ok(set) => Ok(ToolResult::json(json!({"ids":set.ids}))),
                Err(e) => Ok(tool_error_result(&name, &e)),
            }
        }
    };
    let description = if write {
        format!(
            "Replace all {} links on this {model}. An empty ids array removes all links.",
            field.name
        )
    } else {
        format!("Show the linked {} IDs on this {model}.", field.name)
    };
    ToolDef::from_handler(name, description, schema, handler)
        .with_annotations(ToolAnnotations {
            title: None,
            read_only_hint: Some(!write),
            destructive_hint: Some(write),
            idempotent_hint: Some(true),
        })
        .with_scope(scope_of(if write { "update" } else { "show" }, false))
}

/// The bulk tool of a `#[action(many)]` member action: `{resource}_{action}_many` with
/// `ids: [..]` (and the parent key on a parent-scoped resource) plus the action's arguments.
/// Its annotations are the member tool's; the edge `Policy` is asked `Custom(action)` once per
/// distinct id, as the member tool asks it, so a policy written for one covers the other.
#[allow(clippy::too_many_arguments)]
fn many_tool_for(
    resource: onrush_web::authz::ResourceRef,
    schema: &'static ResourceSchema,
    action: &'static ActionSpec,
    actor_aware: bool,
    has_bridge: bool,
    kind: IdKind,
    dispatch: ManyDispatcher,
    parent: Option<(onrush_orm::ParentLink, bool)>,
) -> ToolDef {
    let action_name: &'static str = action.name;
    // A bulk action writes, so a child that is not actor-aware has no rule for it (ADR 0020).
    let data_layer_decides = actor_aware;
    let tool_name = format!("{}_{}_many", snake_case(schema.name), action.name);
    let handler_name = tool_name.clone();
    let handler = move |ctx: McpCtx, args: Value| {
        let tool_name = handler_name.clone();
        async move {
            let (args, raw_parent) = match parent {
                Some((link, _)) => match take_parent_arg(args, link.field) {
                    Ok((args, raw)) => (args, Some(raw)),
                    Err(message) => return Ok(ToolResult::error(message)),
                },
                None => (args, None),
            };
            let (ids, rest) = match take_ids(args, kind) {
                Ok(parsed) => parsed,
                Err(message) => return Ok(ToolResult::error(message)),
            };
            if let Err(e) = onrush_orm::check_run_many_len(ids.len()) {
                return Ok(tool_error_result(&tool_name, &e));
            }
            let params = match build_input(
                &rest,
                false,
                kind,
                &onrush_orm::schema::decimal_input_names(schema),
            ) {
                Ok(input) => input.params,
                Err(message) => return Ok(ToolResult::error(message)),
            };
            // Deny-by-default whatever `ids` names: with no edge policy, a resource the data
            // layer does not decide is refused even for `[]`, which asks nothing per id.
            if !data_layer_decides
                && ctx.policy().is_none()
                && let Err(e) = ctx
                    .authorize(resource, Action::Custom(action_name), None)
                    .await
            {
                return Ok(tool_error_result(&tool_name, &e));
            }
            if !data_layer_decides || ctx.policy().is_some() {
                let mut asked: Vec<AnyId> = Vec::with_capacity(ids.len());
                for id in &ids {
                    if asked.contains(id) {
                        continue;
                    }
                    asked.push(*id);
                    if let Err(e) = ctx
                        .authorize(resource, Action::Custom(action_name), Some(*id))
                        .await
                    {
                        return Ok(tool_error_result(&tool_name, &e));
                    }
                }
            }
            match dispatch(
                ctx.repo().clone(),
                ctx.actor(),
                action_name.to_string(),
                ids,
                params,
                raw_parent,
            )
            .await
            {
                Ok(value) => Ok(ToolResult::json(value)),
                Err(e) => Ok(tool_error_result(&tool_name, &e)),
            }
        }
    };
    let mut description = describe(schema, action);
    description.push_str(&format!(
        " Runs on several records at once, all or nothing (at most {} ids; a repeated id runs once).",
        onrush_orm::RUN_MANY_MAX
    ));
    ToolDef::from_handler(
        tool_name,
        description,
        input_schema(schema, action, has_bridge, kind, parent, true),
        handler,
    )
    .with_annotations(ToolAnnotations {
        title: None,
        read_only_hint: Some(!action.mutating),
        destructive_hint: Some(action.mutating),
        idempotent_hint: Some(false),
    })
    // A bulk run is a write whatever the action's own hints say.
    .with_scope(crate::tool::ToolScope::Write)
}

/// Take the `ids` array out of a bulk tool call's `arguments`, each in the resource's key kind
/// (a uuid string, or an integer), with the message naming what is wrong.
fn take_ids(mut args: Value, kind: IdKind) -> std::result::Result<(Vec<AnyId>, Value), String> {
    let Some(obj) = args.as_object_mut() else {
        return Err("`arguments` must be a JSON object".to_string());
    };
    let Some(Value::Array(raw)) = obj.remove("ids") else {
        return Err("`ids` is required and must be an array of ids".to_string());
    };
    let mut ids = Vec::with_capacity(raw.len());
    for (i, v) in raw.iter().enumerate() {
        ids.push(match kind {
            IdKind::Uuid => v
                .as_str()
                .and_then(|s| s.parse::<onrush_core::uuid::Uuid>().ok())
                .map(AnyId::from)
                .ok_or_else(|| format!("`ids[{i}]` must be a UUID string"))?,
            _ => v
                .as_i64()
                .map(AnyId::from)
                .ok_or_else(|| format!("`ids[{i}]` must be an integer"))?,
        });
    }
    Ok((ids, args))
}

/// Monomorphize the bulk dispatcher for `R`: [`Repo::run_many_as`] (or the same through the
/// handle narrowed to the parent), the records redacted and humanized as `erase` does.
fn erase_many<R>(
    repo: Repo,
    actor: Actor,
    action: String,
    ids: Vec<AnyId>,
    params: BTreeMap<String, String>,
    raw_parent: Option<String>,
) -> Pin<Box<dyn Future<Output = Result<Value>> + Send>>
where
    R: Actions + Resource + Serialize,
{
    Box::pin(async move {
        let ids = ids
            .into_iter()
            .map(R::Id::try_from)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| Error::bad_request(e.to_string()))?;
        let records = match (R::RUSH_PARENT, raw_parent) {
            (Some(_), Some(raw)) => {
                let under = repo.as_actor(actor).under_parent_of::<R>(&raw).await?;
                under.run_many_named::<R>(&action, &ids, &params).await?
            }
            (Some(_), None) => {
                return Err(Error::internal(
                    "a parent-scoped resource was dispatched without its parent",
                ));
            }
            (None, _) => repo.run_many_as::<R>(actor, &action, &ids, &params).await?,
        };
        let value = serde_json::to_value(records).map_err(|e| Error::internal(e.to_string()))?;
        let items = humanize::<R>(onrush_orm::project(R::resource_schema(), value, &actor));
        Ok(json!({ "items": items }))
    })
}

/// Build the single tool for one action on a resource.
#[allow(clippy::too_many_arguments)]
fn tool_for(
    resource: onrush_web::authz::ResourceRef,
    schema: &'static ResourceSchema,
    action: &'static ActionSpec,
    actor_aware: bool,
    has_bridge: bool,
    kind: IdKind,
    dispatch: Dispatcher,
    parent: Option<(onrush_orm::ParentLink, bool)>,
) -> ToolDef {
    let action_name: &'static str = action.name;
    let member = action.member;
    // The data layer decides the CRUD actions `run_as` itself gates + scopes on an actor-aware
    // resource, so a missing edge policy does not deny them (an installed one still gates them).
    // A typed custom action is decided there too (`run_as` scopes and authorizes it).
    // A child that is not actor-aware is read under its parent's read rule, so `list` and `show`
    // are decided there when that rule exists (ADR 0020). No rule covers its writes: they stay
    // deny-by-default without an edge policy.
    let read_tool = !action.typed && matches!(action.name, "list" | "show");
    let data_layer_decides =
        actor_aware || (read_tool && parent.is_some_and(|(link, _)| (link.parent_gated)()));
    // A typed action says what it does in `mutating`: it is destructive when it writes and
    // read-only when it does not, and it is never idempotent (it computes from the stored
    // record, so running it twice need not equal once). The CRUD tools keep their hints.
    let read_only = !action.mutating;
    // A collection action only adds a record (like `create`): it never overwrites or removes.
    let destructive = if action.typed {
        action.mutating && action.member
    } else {
        action.name == "destroy"
    };
    let idempotent = action.typed.then_some(false);

    let tool_name = format!("{}_{}", snake_case(schema.name), action.name);
    let handler_name = tool_name.clone();
    let handler = move |ctx: McpCtx, args: Value| {
        let tool_name = handler_name.clone();
        async move {
            let args = if action_name == "list" {
                match flatten_list_filter(args) {
                    Ok(args) => args,
                    Err(message) => return Ok(ToolResult::error(message)),
                }
            } else {
                args
            };
            // A parent-scoped resource names its parent in the call: take the key argument out
            // first, so it never reaches the child's own fields.
            let (args, raw_parent) = match parent {
                Some((link, _)) => match take_parent_arg(args, link.field) {
                    Ok((args, raw)) => (args, Some(raw)),
                    Err(message) => return Ok(ToolResult::error(message)),
                },
                None => (args, None),
            };
            let input = match build_input(
                &args,
                member,
                kind,
                &onrush_orm::schema::decimal_input_names(schema),
            ) {
                Ok(input) => input,
                Err(message) => return Ok(ToolResult::error(message)),
            };
            let id = input.id;

            // Authorize before running. An actor-aware resource owns this action's authz in the
            // data layer (owner rule or declared `#[policy]`), so without an installed edge
            // policy the data layer alone decides; an installed one is still a gate in front of
            // it, never replaced by it. A denial is a tool error, not a JSON-RPC error.
            if (!data_layer_decides || ctx.policy().is_some())
                && let Err(e) = ctx.authorize(resource, authz_action(action_name), id).await
            {
                return Ok(tool_error_result(&tool_name, &e));
            }

            match dispatch(
                ctx.repo().clone(),
                ctx.actor(),
                action_name.to_string(),
                input,
                raw_parent,
            )
            .await
            {
                Ok(value) => Ok(ToolResult::json(value)),
                Err(e) => Ok(tool_error_result(&tool_name, &e)),
            }
        }
    };

    ToolDef::from_handler(
        tool_name,
        describe(schema, action),
        input_schema(schema, action, has_bridge, kind, parent, false),
        handler,
    )
    .with_annotations(ToolAnnotations {
        title: None,
        read_only_hint: Some(read_only),
        destructive_hint: Some(destructive),
        idempotent_hint: idempotent,
    })
    .with_scope(scope_of(action_name, action.typed))
}

/// The scope class of a generated tool. Only the two built-in reads, `list` and `show`, are
/// `Read`. Everything else is `Write`: create, update, destroy and every typed action, even one
/// that declares itself non-mutating (the hint is advice to a client, not a security claim).
fn scope_of(name: &str, typed: bool) -> crate::tool::ToolScope {
    if !typed && matches!(name, "list" | "show") {
        crate::tool::ToolScope::Read
    } else {
        crate::tool::ToolScope::Write
    }
}

/// Monomorphize a dispatcher for `R`: run the action (via [`Actions::run_as`], so an
/// actor-aware resource is authorized + scoped in the data layer) and serialize its output,
/// stripping `#[rush(private)]` fields.
fn erase<R>(
    repo: Repo,
    actor: Actor,
    action: String,
    input: ActionCall<AnyId>,
    raw_parent: Option<String>,
) -> Pin<Box<dyn Future<Output = Result<Value>> + Send>>
where
    R: Actions + Resource + Serialize,
{
    Box::pin(async move {
        // The erased id back to the resource's own key type. `build_input` already
        // produced the right kind, so a mismatch is a framework bug; refuse it anyway.
        let ActionCall { id, params } = input;
        let id = id
            .map(R::Id::try_from)
            .transpose()
            .map_err(|e| Error::bad_request(e.to_string()))?;
        let input = ActionCall::<R::Id> { id, params };
        // A parent-scoped resource: the parent is read under its own scope first (a hidden,
        // missing or malformed one is the same "not found" tool error), and every operation on
        // the child then goes through the actor's handle narrowed to that parent, which matches
        // the key on members and stamps it on create.
        let under = match (R::RUSH_PARENT, raw_parent) {
            (Some(_), Some(raw)) => Some(repo.as_actor(actor).under_parent_of::<R>(&raw).await?),
            (Some(_), None) => {
                return Err(Error::internal(
                    "a parent-scoped resource was dispatched without its parent",
                ));
            }
            (None, _) => None,
        };
        // A resource with a query bridge lists through `Query::paginate` (pushed-down
        // filter, sort and window, ordered by the primary key as a tiebreaker). A
        // hand-written `impl Resource` has no bridge to build a spec against, so it
        // falls through to `run_as("list")` below — every record, as a single page.
        if action == "list" && R::rush_model_id().is_some() {
            let list =
                ListQuery::parse_as::<R>(&input.params, &actor, DEFAULT_PER_PAGE, MAX_PER_PAGE)?;
            let query = match &under {
                Some(u) => u.query::<R>()?,
                None if R::rush_actor_aware() => repo.as_actor(actor).query::<R>()?,
                None => repo.query::<R>(),
            };
            let page = list.apply(query).paginate(list.page, list.per_page).await?;
            return page_value::<R>(page, &actor);
        }
        if action == "list" {
            // Mirrors onrush-json: asking a bridge-less resource for a window, sort or
            // filter is a clear error rather than a silently ignored argument.
            let asks_for_query_features = input.params.keys().any(|k| {
                k == "page"
                    || k == "per_page"
                    || k == "sort"
                    || (k.starts_with("filter[") && k.ends_with(']'))
            });
            if asks_for_query_features {
                return Err(Error::bad_request(format!(
                    "`{}` does not support `page`/`per_page`/`sort`/`filter` — it provides no \
                     query bridge, which is generated by #[derive(Resource)] from the \
                     model's fields; declare the model with #[derive(Resource)] to use them",
                    R::resource_schema().name
                )));
            }
            if let ActionOutput::Collection(items) =
                run_as_or_under::<R>(&repo, actor, under.as_ref(), &action, input).await?
            {
                let total = items.len() as u64;
                return page_value::<R>(
                    Page {
                        items,
                        total,
                        page: 1,
                        per_page: (total as usize).max(1),
                    },
                    &actor,
                );
            }
            return Err(Error::internal("list action did not return a collection"));
        }
        let value = match run_as_or_under::<R>(&repo, actor, under.as_ref(), &action, input).await?
        {
            ActionOutput::Record(r) => serde_json::to_value(r),
            ActionOutput::Collection(v) => serde_json::to_value(v),
            ActionOutput::Unit => return Ok(Value::Null),
        }
        .map_err(|e| Error::internal(e.to_string()))?;
        Ok(humanize::<R>(onrush_orm::project(
            R::resource_schema(),
            value,
            &actor,
        )))
    })
}

/// [`Actions::run_as`], or the same dispatch through the handle narrowed to the parent for a
/// parent-scoped resource.
async fn run_as_or_under<R: Actions + Resource>(
    repo: &Repo,
    actor: Actor,
    under: Option<&onrush_orm::ActorRepo<'_>>,
    action: &str,
    input: ActionCall<R::Id>,
) -> Result<ActionOutput<R>> {
    match under {
        Some(u) => u.run_scoped::<R>(action, input).await,
        None => R::run_as(repo, actor, action, input).await,
    }
}

/// Serialize a [`Page`] as `{items, meta}`, redacting and humanizing the records while
/// preserving the pagination metadata.
fn page_value<R>(page: Page<R>, viewer: &Actor) -> Result<Value>
where
    R: Resource + Serialize,
{
    let value = serde_json::to_value(page).map_err(|e| Error::internal(e.to_string()))?;
    let items = onrush_orm::project(R::resource_schema(), value["items"].clone(), viewer);
    Ok(json!({ "items": humanize::<R>(items), "meta": value["meta"] }))
}

/// Say in the description of a property that its field has a read rule (`#[rush(read_if = ..)]`,
/// ADR 0042). A tool schema is the same for every viewer, and a model API can refuse a keyword
/// that it does not know, so the note is text, not an extension keyword.
fn restrict_note(prop: &mut Map<String, Value>, note: &str) {
    let text = match prop.get("description").and_then(Value::as_str) {
        Some(old) => format!("{old} {note}"),
        None => note.to_string(),
    };
    prop.insert("description".into(), json!(text));
}

/// What a filter value of `ty` looks like, for the list tool's input schema.
fn filter_value_hint(ty: FieldType) -> Option<&'static str> {
    match ty {
        FieldType::DateTime => Some(
            "ISO-8601 UTC date-time or date, e.g. \"2026-07-04T12:00:00Z\"; epoch seconds also work",
        ),
        FieldType::Decimal => Some("Amount in major units as a string, e.g. \"19.99\""),
        FieldType::Numeric => Some("Exact decimal as a string, e.g. \"19.99\""),
        _ => None,
    }
}

/// Default/maximum page size for the generated `list` tool.
const DEFAULT_PER_PAGE: usize = 50;
const MAX_PER_PAGE: usize = 100;

/// Rewrite a serialized record (or array of records) so decimal and datetime columns come
/// out in the same shape the tool's input accepts: `"19.99"` major units and an ISO-8601
/// UTC string instead of the stored minor-unit / epoch-second integers. Without this an
/// agent that reads `1999` and writes it back would store 199900.
fn humanize<R: Resource>(mut value: Value) -> Value {
    let mut kinds: Vec<(&str, FieldType)> = R::resource_schema()
        .fields
        .iter()
        .map(|f| (f.name, f.field_type))
        .collect();
    kinds.extend(R::output_fields().iter().map(|f| (f.name, f.field_type)));
    kinds.retain(|(_, ty)| matches!(ty, FieldType::Decimal | FieldType::DateTime));
    if kinds.is_empty() {
        return value;
    }
    let rewrite = |obj: &mut Map<String, Value>| {
        for (name, ty) in &kinds {
            let Some(raw) = obj.get(*name).and_then(Value::as_i64) else {
                continue; // null / already rewritten
            };
            let text = match ty {
                FieldType::Decimal => onrush_orm::format_decimal(raw),
                _ => format_iso8601(raw),
            };
            obj.insert((*name).to_string(), Value::String(text));
        }
    };
    match &mut value {
        Value::Object(obj) => rewrite(obj),
        Value::Array(items) => {
            for item in items {
                if let Value::Object(obj) = item {
                    rewrite(obj);
                }
            }
        }
        _ => {}
    }
    value
}

/// Epoch seconds as `YYYY-MM-DDTHH:MM:SSZ` (UTC) — lossless, and accepted back by the
/// datetime cast.
fn format_iso8601(epoch_secs: i64) -> String {
    let minute = epoch_secs - epoch_secs.rem_euclid(60);
    format!(
        "{}:{:02}Z",
        onrush_orm::format_datetime_local(minute),
        epoch_secs.rem_euclid(60)
    )
}

/// Map a CRUD action name to its authorization [`Action`]; a non-CRUD action becomes
/// `Custom(name)` so a policy can gate per custom action.
fn authz_action(action: &'static str) -> Action {
    match action {
        "list" => Action::List,
        "show" => Action::Show,
        "create" => Action::Create,
        "update" => Action::Update,
        "destroy" => Action::Destroy,
        other => Action::Custom(other),
    }
}

/// Remove the parent-key argument `field` (`post_id`) from a tool call's `arguments` and return
/// it as text (a uuid string or an integer), or the message naming what is missing. Required
/// on every tool of a parent-scoped resource.
fn take_parent_arg(mut args: Value, field: &str) -> std::result::Result<(Value, String), String> {
    let Some(obj) = args.as_object_mut() else {
        return Ok((args, String::new())); // `build_input` reports the shape error
    };
    match obj.remove(field) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok((args, s)),
        Some(Value::Number(n)) => Ok((args, n.to_string())),
        _ => Err(format!(
            "`{field}` is required: the id of the parent this record belongs to"
        )),
    }
}

/// A secret never reaches a model: `#[onrush::actions]` refuses the combination at compile time,
/// and this refuses a hand-built spec at boot (ADR 0004, section 4.3).
fn refuse_secret_tools(resource: &str, actions: &[ActionSpec]) {
    for action in actions.iter().filter(|a| a.enabled_on(Edges::MCP)) {
        assert!(
            !action.input.is_some_and(|i| i.has_secret),
            "action `{}` of `{}` reads a `Secret`, so it cannot be on the `mcp` edge: declare it \
             with `edges(html, json)`, or `edges(none)` when only Rust runs it",
            action.name,
            resource
        );
    }
}

/// Build an [`ActionCall`] from a tool call's JSON `arguments`: `id` (for member actions) plus
/// scalar params for the changeset. Rejects a non-object `arguments`, an `id` of the wrong kind for
/// the resource's key (a JSON integer for an `i64` key, a uuid string for a `Uuid` one), a member
/// action with no `id` at all (it must never reach the `Policy` looking like a collection action),
/// or a non-scalar field value with a message (surfaced as a tool error the model can act on)
/// rather than silently dropping it; a `null` field is treated as absent.
fn build_input(
    args: &Value,
    member: bool,
    kind: IdKind,
    decimals: &[&str],
) -> std::result::Result<ActionCall<AnyId>, String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "`arguments` must be a JSON object".to_string())?;
    let mut input = ActionCall::new();
    let mut params = BTreeMap::new();
    for (k, v) in obj {
        if k == "id" {
            if member {
                input.id = Some(match kind {
                    IdKind::Uuid => {
                        // Lenient like a URL segment: any form `Uuid::from_str` accepts.
                        let uuid = v
                            .as_str()
                            .and_then(|s| s.parse::<onrush_core::uuid::Uuid>().ok())
                            .ok_or_else(|| "`id` must be a UUID string".to_string())?;
                        AnyId::from(uuid)
                    }
                    _ => AnyId::from(
                        v.as_i64()
                            .ok_or_else(|| "`id` must be an integer".to_string())?,
                    ),
                });
            }
            continue; // an `id` on a non-member action is simply ignored
        }
        let s = match v {
            Value::String(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => {
                // An exact decimal arrives as a string: a float number has lost its digits.
                onrush_orm::schema::refuse_inexact_decimal(decimals, k, n)
                    .map_err(|e| e.to_string())?;
                n.to_string()
            }
            // A model filling unused optional fields with null means "not provided".
            Value::Null => continue,
            _ => {
                return Err(format!(
                    "field `{k}` must be a scalar (string, number, or boolean)"
                ));
            }
        };
        params.insert(k.clone(), s);
    }
    // A member action without an `id` must never reach the Policy: `None` means a collection
    // action there, so approving it would let a member action pass as a collection one.
    if member && input.id.is_none() {
        return Err("`id` is required".to_string());
    }
    input.params = params;
    Ok(input)
}

/// Turn the list tool's `filter: {field: value}` object into the `filter[field]` keys that
/// [`ListQuery::parse`] reads (the same shape the JSON API takes), so both edges share one
/// parser: `{field: {contains: value}}` becomes `filter[field][contains]`, and `{field: {gt: 5}}`
/// `filter[field][gt]`. An operator object with no operator, or an operator whose value is `null`, is an error rather than
/// no filter. Any other argument passes through untouched.
fn flatten_list_filter(mut args: Value) -> std::result::Result<Value, String> {
    let Some(obj) = args.as_object_mut() else {
        return Ok(args); // `build_input` reports the shape error
    };
    match obj.remove("filter") {
        None | Some(Value::Null) => {}
        Some(Value::Object(filters)) => {
            for (field, value) in filters {
                match value {
                    // `{"title": {"contains": "x"}}` -> `filter[title][contains]`.
                    Value::Object(ops) => {
                        if ops.is_empty() {
                            return Err(format!(
                                "`filter.{field}` names no operator: write a value, or an \
                                 operator object such as {{\"gt\": \"…\"}}"
                            ));
                        }
                        for (op, v) in ops {
                            if v.is_null() {
                                return Err(format!("`filter.{field}.{op}` needs a value"));
                            }
                            // `{"in": ["a", "b"]}` is the comma list the shared parser reads.
                            let v = match v {
                                Value::Array(items) if op == "in" => {
                                    let mut parts = Vec::with_capacity(items.len());
                                    for item in items {
                                        match item {
                                            // The shared parser splits at commas, so a
                                            // comma would split one value in two.
                                            Value::String(s) if s.contains(',') => {
                                                return Err(format!(
                                                    "`filter.{field}.in` cannot match a value \
                                                     that contains a comma (got {s:?})"
                                                ));
                                            }
                                            Value::String(s) => parts.push(s),
                                            Value::Number(n) => parts.push(n.to_string()),
                                            Value::Bool(b) => parts.push(b.to_string()),
                                            _ => {
                                                return Err(format!(
                                                    "`filter.{field}.in` takes a list of \
                                                     scalar values"
                                                ));
                                            }
                                        }
                                    }
                                    Value::String(parts.join(","))
                                }
                                other => other,
                            };
                            obj.insert(format!("filter[{field}][{op}]"), v);
                        }
                    }
                    value => {
                        obj.insert(format!("filter[{field}]"), value);
                    }
                }
            }
        }
        Some(_) => return Err("`filter` must be an object of field to value".to_string()),
    }
    Ok(args)
}

/// The JSON-Schema input for a tool, from the action's accepted fields + constraints.
fn input_schema(
    schema: &ResourceSchema,
    action: &ActionSpec,
    has_bridge: bool,
    kind: IdKind,
    parent: Option<(onrush_orm::ParentLink, bool)>,
    bulk: bool,
) -> Value {
    let mut props = Map::new();
    let mut required: Vec<String> = Vec::new();

    // A parent-scoped resource's every tool names its parent, in the key column's own type.
    if let Some((link, uuid)) = parent {
        let prop = if uuid {
            json!({
                "type": "string", "format": "uuid",
                "description": format!(
                    "The id of the parent {} this record belongs to; a parent you cannot read is not found",
                    link.parent
                ),
            })
        } else {
            json!({
                "type": "integer",
                "description": format!(
                    "The id of the parent {} this record belongs to; a parent you cannot read is not found",
                    link.parent
                ),
            })
        };
        props.insert(link.field.into(), prop);
        required.push(link.field.into());
    }

    // A resource without a query bridge lists every record as one page and rejects
    // `page`/`per_page`, so its tool must not advertise them.
    if action.name == "list" && has_bridge {
        props.insert(
            "page".into(),
            json!({"type": "integer", "minimum": 1, "default": 1}),
        );
        props.insert(
            "per_page".into(),
            json!({"type": "integer", "minimum": 1, "maximum": MAX_PER_PAGE, "default": DEFAULT_PER_PAGE}),
        );
        // Sort and filter only name queryable columns (never `#[rush(private)]` ones);
        // a bridge-less resource has none, so it offers neither.
        let names: Vec<&str> = schema.queryable_fields.iter().map(|f| f.name).collect();
        if !names.is_empty() {
            let sort_values: Vec<String> = names
                .iter()
                .flat_map(|n| [n.to_string(), format!("-{n}")])
                .collect();
            props.insert(
                "sort".into(),
                json!({
                    "type": "string",
                    "enum": sort_values,
                    "description": if schema.queryable_fields.iter().any(|f| f.read_restricted) {
                        "Field to sort by; prefix with `-` for descending. Ties break by primary key, so paging is stable. A field with a read rule is an unknown field (400) for a viewer who may not read it."
                    } else {
                        "Field to sort by; prefix with `-` for descending. Ties break by primary key, so paging is stable."
                    },
                }),
            );
            let filter_props: Map<String, Value> = schema
                .queryable_fields
                .iter()
                .map(|f| {
                    let mut prop = Map::new();
                    prop.insert("type".into(), json!(json_type(f.field_type)));
                    if let Some(format) = json_format(f.field_type) {
                        prop.insert("format".into(), json!(format));
                    }
                    if let Some(hint) = filter_value_hint(f.field_type) {
                        prop.insert("description".into(), json!(hint));
                    }
                    if f.read_restricted {
                        restrict_note(&mut prop, "Only a viewer who may read this field can filter on it; for another viewer it is an unknown field (400).");
                    }
                    let exact = Value::Object(prop.clone());
                    // Every field takes `ne` and `in`. Number, decimal and date-time fields
                    // take ranges, and text fields take `contains`.
                    let mut ops = Map::new();
                    for op in onrush_orm::filter_operators(f.field_type) {
                        let value = match *op {
                            "in" => json!({
                                "type": "array",
                                "items": Value::Object(prop.clone()),
                                "minItems": 1,
                                "maxItems": onrush_orm::MAX_FILTER_IN,
                                "description": "Matches any of the values.",
                            }),
                            "contains" => json!({
                                "type": "string",
                                "description": "Case-insensitive substring match (ASCII-only case folding on SQLite).",
                            }),
                            _ => Value::Object(prop.clone()),
                        };
                        ops.insert((*op).to_string(), value);
                    }
                    let with_ops = json!({
                        "type": "object",
                        "properties": ops,
                        "minProperties": 1,
                        "additionalProperties": false,
                        "description": "Operators, ANDed: ne, in, gt, ge, lt, le (number, decimal and date-time fields), contains (text fields).",
                    });
                    (f.name.to_string(), json!({"anyOf": [exact, with_ops]}))
                })
                .collect();
            props.insert(
                "filter".into(),
                json!({
                    "type": "object",
                    "properties": filter_props,
                    "additionalProperties": false,
                    "description": "Filters, ANDed together: {field: value} is an exact match; {field: {op: value}} applies an operator: ne, in (a list), gt, ge, lt, le on number, decimal and date-time fields (a range is {gt: 5, lt: 10}), contains on text fields (case-insensitive substring).",
                }),
            );
        }
    }
    if bulk {
        let item = match kind {
            IdKind::Uuid => json!({ "type": "string", "format": "uuid" }),
            _ => json!({ "type": "integer" }),
        };
        props.insert(
            "ids".into(),
            json!({
                "type": "array",
                "items": item,
                "maxItems": onrush_orm::RUN_MANY_MAX,
                "description": "The records to run the action on; a repeated id runs once. All or nothing: one failing id changes none",
            }),
        );
        required.push("ids".into());
    } else if action.member {
        let id_schema = match kind {
            IdKind::Uuid => {
                json!({ "type": "string", "format": "uuid", "description": "The record id" })
            }
            _ => json!({ "type": "integer", "description": "The record id" }),
        };
        props.insert("id".into(), id_schema);
        required.push("id".into());
    }

    for input in schema.action_inputs(action) {
        let field = input.field;
        if action.name == "update" && schema.lock_version == Some(field.name) {
            props.insert(
                field.name.into(),
                onrush_orm::schema::lock_version_property(),
            );
            required.push(field.name.into());
            continue;
        }
        let prop = json_property(&input, JsonDialect::Mcp);
        // A typed action's argument is required unless the column is nullable (the same rule
        // the engine and the JSON edge apply), whatever its own constraints say. The other
        // actions follow their CRUD verb: `required` counts, except on a partial update, which
        // requires no writable field (the data layer validates what is sent).
        let is_required = if action.typed {
            !input.nullable
        } else {
            prop.required && action.kind != ActionKind::Update
        };
        if is_required {
            required.push(field.name.into());
        }
        let mut schema_prop = prop.schema;
        if field.read_restricted {
            restrict_note(
                &mut schema_prop,
                "Only a viewer who may read this field can write it; for another viewer the value is ignored.",
            );
        }
        props.insert(field.name.into(), Value::Object(schema_prop));
    }

    required.sort();
    required.dedup();
    json!({ "type": "object", "properties": props, "required": required })
}

/// A human-readable tool description.
fn describe(schema: &ResourceSchema, action: &ActionSpec) -> String {
    let resource = schema.name;
    // An action the author described replaces the synthetic text outright.
    if let Some(doc) = action.description {
        return doc.to_string();
    }
    let base = match action.name {
        "create" => format!("Create a {resource}"),
        "list" => format!("List {resource} records"),
        "show" => format!("Fetch a {resource} by id"),
        "update" => format!(
            "Update a {resource} by id (partial update: fields you leave out keep their stored value)"
        ),
        "destroy" => format!("Delete a {resource} by id"),
        other if action.typed && !action.member => {
            format!("Run the `{other}` collection action on {resource} (creates a record)")
        }
        other => format!("{other} a {resource} (custom action)"),
    };
    // The resource's own doc comment says what the thing *is*; the synthetic verb
    // text says what the tool does to it.
    match schema.description {
        Some(doc) => format!("{base}. {doc}"),
        None => base,
    }
}

/// `CamelCase` → `snake_case` for tool names (`BlogPost` → `blog_post`).
fn snake_case(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() {
            if i != 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_orm::Constraint;

    #[test]
    fn an_operator_object_without_an_operator_or_a_value_is_refused() {
        let empty = flatten_list_filter(json!({"filter": {"title": {}}})).unwrap_err();
        assert!(empty.contains("names no operator"), "{empty}");
        let null =
            flatten_list_filter(json!({"filter": {"title": {"contains": null}}})).unwrap_err();
        assert!(
            null.contains("`filter.title.contains` needs a value"),
            "{null}"
        );
        let ok = flatten_list_filter(json!({"filter": {"title": {"contains": "x"}, "views": 3}}))
            .unwrap();
        assert_eq!(ok["filter[title][contains]"], "x");
        assert_eq!(ok["filter[views]"], 3);
    }

    #[test]
    fn an_in_list_joins_scalars_and_refuses_a_comma_inside_a_value() {
        let ok = flatten_list_filter(json!({"filter": {"views": {"in": [1, "2", true]}}})).unwrap();
        assert_eq!(ok["filter[views][in]"], "1,2,true");
        let comma = flatten_list_filter(json!({"filter": {"title": {"in": ["a,b"]}}})).unwrap_err();
        assert!(comma.contains("contains a comma"), "{comma}");
        let nested =
            flatten_list_filter(json!({"filter": {"title": {"in": [["a"]]}}})).unwrap_err();
        assert!(nested.contains("list of scalar values"), "{nested}");
    }
    use onrush_orm::{FieldSpec, Returns};

    #[derive(onrush_orm::ActionInput)]
    #[allow(dead_code)]
    struct Pw {
        password: onrush_orm::Secret,
    }

    static PW: onrush_orm::InputSchema = <Pw as onrush_orm::ActionInput>::SCHEMA;

    fn set_pw(edges: Edges) -> ActionSpec {
        ActionSpec::new(
            "set_pw",
            ActionKind::Custom,
            &[],
            true,
            Returns::Record,
            true,
        )
        .typed(edges)
        .with_input(&PW)
    }

    #[test]
    #[should_panic(expected = "reads a `Secret`, so it cannot be on the `mcp` edge")]
    fn a_hand_built_secret_spec_on_the_mcp_edge_is_refused_at_boot() {
        refuse_secret_tools("Account", &[set_pw(Edges::ALL)]);
    }

    #[test]
    fn a_secret_spec_off_the_mcp_edge_is_kept_out_quietly() {
        refuse_secret_tools("Account", &[set_pw(Edges::HTML.union(Edges::JSON))]);
    }

    #[test]
    fn snake_case_handles_camel() {
        assert_eq!(snake_case("Post"), "post");
        assert_eq!(snake_case("BlogPost"), "blog_post");
    }

    #[test]
    fn build_input_validates_shape() {
        let ok = build_input(
            &json!({ "id": 7, "title": "T", "n": 3, "b": true }),
            true,
            IdKind::Int,
            &[],
        )
        .unwrap();
        assert_eq!(ok.id, Some(AnyId::from(7)));
        assert_eq!(ok.params.get("title").map(String::as_str), Some("T"));
        assert_eq!(ok.params.get("n").map(String::as_str), Some("3"));

        // Bad shapes are errors, not silently dropped; null is absent.
        assert!(build_input(&json!([1, 2]), false, IdKind::Int, &[]).is_err());
        assert!(build_input(&json!({ "tags": ["a"] }), false, IdKind::Int, &[]).is_err());
        assert!(build_input(&json!({ "id": "abc" }), true, IdKind::Int, &[]).is_err());
        // A member action without an `id` is refused before any policy sees it.
        assert!(build_input(&json!({}), true, IdKind::Int, &[]).is_err());
        assert!(build_input(&json!({ "title": "T" }), true, IdKind::Uuid, &[]).is_err());
        assert!(build_input(&json!({}), false, IdKind::Int, &[]).is_ok());
        let nulled = build_input(
            &json!({ "title": "T", "sub": null }),
            false,
            IdKind::Int,
            &[],
        )
        .unwrap();
        assert!(!nulled.params.contains_key("sub"));
    }

    #[test]
    fn an_authored_action_description_replaces_the_synthetic_text() {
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
        static SCHEMA: ResourceSchema =
            ResourceSchema::new("Post").with_description("A blog post.");
        assert_eq!(
            describe(&SCHEMA, &PUBLISH),
            "Publish a draft so readers can see it."
        );
        // No doc on the action: the synthetic text stays, followed by the resource doc.
        assert_eq!(
            describe(&SCHEMA, &PLAIN),
            "archive a Post (custom action). A blog post."
        );
    }

    #[test]
    fn input_schema_includes_id_and_constraints() {
        static FIELDS: &[FieldSpec] = &[FieldSpec::new(
            "title",
            FieldType::Text,
            &[Constraint::Required, Constraint::MaxLen(140)],
        )];
        static UPDATE: ActionSpec = ActionSpec::new(
            "update",
            ActionKind::Update,
            &["title"],
            true,
            Returns::Record,
            true,
        );
        static SCHEMA: ResourceSchema = ResourceSchema::new("Post").with_fields(FIELDS);
        let s = input_schema(&SCHEMA, &UPDATE, true, IdKind::Int, None, false);
        assert_eq!(s["properties"]["id"]["type"], "integer");
        assert_eq!(s["properties"]["title"]["maxLength"], 140);
        // Update is a partial update: only `id` is required.
        assert_eq!(s["required"], json!(["id"]));
    }
}
