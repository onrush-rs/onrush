//! The label of a reference on the derived show and index pages (ADR 0017).
//!
//! A `belongs_to` foreign key whose target declares `#[rush(label)]` (or a struct-level
//! `#[rush(label_with = ..)]`, ADR 0028) prints that label, not the raw key. The label function
//! runs only on the rows that this read returns. The label links to the target's derived show page when the target has one flat
//! derived mount. The read is the **viewer's**:
//!
//! - an actor-aware target is read through `ActorRepo::query` (owner rule, `#[policy(read)]`);
//! - any other target is read trusted, unless an edge [`Policy`](crate::authz::Policy) is
//!   installed. Then it is asked `Action::Show` for each key, and a refusal hides the key. With
//!   no edge policy, a signed-in viewer reads the label. An anonymous viewer reads it only when
//!   the app mounts the target's derived pages (`show` on the HTML edge): those pages are open
//!   to the same viewer, so the label adds nothing (R4-6; the rule of the `<select>`, ADR 0011);
//! - a key that the viewer may not read, and a key that names no row, both print
//!   [`HIDDEN`]. The page never prints the raw key of a row that it could not read, so a label
//!   never leaks, and the two cases are not told apart;
//! - the labels of one page come from **one query for each reference column** (`key IN (..)`).
//!
//! A target without `#[rush(label)]` or `label_with`, and a parent-scoped target (its read needs `under`), are
//! not resolved: the column prints the raw key, as before. The link needs one flat derived mount
//! of the target, and `show` on its HTML edge. An admin mount resolves the labels too, as its
//! **acting** actor, and links to the one flat admin mount of the target (if any).
//! The record of flat mounts is process-wide, like the route registry (ADR 0017, deviation 4).

use std::collections::BTreeMap;
use std::sync::Mutex;

use onrush_core::{Action, AnyId, Result};
use onrush_orm::{ChoiceSet, FieldType, RelKind, Resource, choice_source};
use serde_json::Value;

use crate::extract::Conn;

/// The flat derived mounts: `(resource name, base path)`.
static FLAT: Mutex<Vec<(&'static str, &'static str)>> = Mutex::new(Vec::new());

/// Record a flat derived mount, so a reference to `name` can link to `{base}/{id}`.
pub(crate) fn register_flat(name: &'static str, base: &'static str) {
    let mut list = FLAT.lock().unwrap_or_else(|e| e.into_inner());
    if !list.contains(&(name, base)) {
        list.push((name, base));
    }
}

/// The flat admin mounts: `(resource name, base path)`.
static ADMIN_FLAT: Mutex<Vec<(&'static str, &'static str)>> = Mutex::new(Vec::new());

/// Record a flat admin mount, so a reference on an admin page can link to `{base}/{id}`.
pub(crate) fn register_admin_flat(name: &'static str, base: &'static str) {
    let mut list = ADMIN_FLAT.lock().unwrap_or_else(|e| e.into_inner());
    if !list.contains(&(name, base)) {
        list.push((name, base));
    }
}

/// The base path of the one flat admin mount of `name` (`None` when there is none or several).
fn admin_flat_base(name: &str) -> Option<&'static str> {
    let list = ADMIN_FLAT.lock().unwrap_or_else(|e| e.into_inner());
    let mut found = list.iter().filter(|(n, _)| *n == name).map(|(_, b)| *b);
    let first = found.next()?;
    found.all(|b| b == first).then_some(first)
}

/// The base path of the one flat derived mount of `name`. `None` when there is none, or when
/// two different bases exist (a link would be a guess).
fn flat_base(name: &str) -> Option<&'static str> {
    let list = FLAT.lock().unwrap_or_else(|e| e.into_inner());
    let mut found = list.iter().filter(|(n, _)| *n == name).map(|(_, b)| *b);
    let first = found.next()?;
    found.all(|b| b == first).then_some(first)
}

/// Whether an anonymous viewer can already open the pages of the trusted target `name`: the
/// target has a derived mount, and `action` is on its HTML edge. The pages of a trusted
/// resource are open to every viewer (unless an edge policy or a layer of the app says
/// otherwise), so its label and its picker add no row that the viewer could not open (R4-6).
pub(crate) fn opens_to_anyone(source: &onrush_orm::RegisteredChoices, action: &str) -> bool {
    let schema = (source.schema)();
    let mounted = FLAT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(n, _)| *n == schema.name);
    mounted && schema.exposes(action, onrush_orm::Edges::HTML)
}

/// One resolved reference: the label, and the target's page when it has one.
#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    pub label: String,
    pub url: Option<String>,
}

/// The references of the rows of one page, by column and key. A key that maps to `None` is
/// hidden.
#[derive(Default)]
pub(crate) struct Refs {
    /// The zone that date-time cells print in (`UTC` unless a page sets it).
    pub(crate) zone: onrush_core::time::TimeZone,
    /// The locale of the request: the words of a table and its column titles. `None` is English.
    pub(crate) locale: Option<std::sync::Arc<crate::error::ErrorLocale>>,
    /// Who reads the page: a column with a read rule (`#[rush(read_if = ..)]`) shows only when
    /// this actor may read it. `Anonymous` unless a page sets it (fail closed).
    pub(crate) viewer: onrush_core::Actor,
    cols: BTreeMap<&'static str, BTreeMap<String, Option<Resolved>>>,
}

/// How a cell prints.
pub(crate) enum Shown<'a> {
    /// Not a resolved reference: print the value.
    Plain,
    /// The label, and its link.
    Label(&'a Resolved),
    /// A reference that the viewer cannot read.
    Hidden,
}

impl std::fmt::Debug for Refs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Refs")
            .field("cols", &self.cols)
            .finish_non_exhaustive()
    }
}

impl Refs {
    /// No references, and date-times printed in `zone`.
    pub(crate) fn in_zone(zone: &onrush_core::time::TimeZone) -> Self {
        Refs {
            zone: zone.clone(),
            ..Refs::default()
        }
    }

    /// Print the words of the page in `locale`.
    pub(crate) fn in_locale(mut self, locale: &std::sync::Arc<crate::error::ErrorLocale>) -> Self {
        self.locale = Some(locale.clone());
        self
    }

    /// The language tag that dates and numbers print in: the locale of the page, when the app
    /// installed a locale resolver. `None` keeps the English output (`2026-12-03`, `12.34`).
    /// Without the `icu` feature of onrush-view this is `None`: nothing changes.
    pub(crate) fn format_tag(&self) -> Option<&str> {
        self.locale
            .as_deref()
            .filter(|l| onrush_view::localize::ENABLED && l.is_resolved())
            .map(crate::error::ErrorLocale::tag)
    }

    /// A built-in text, in the locale of the page.
    pub(crate) fn t(&self, key: &str) -> String {
        match &self.locale {
            Some(locale) => crate::copy::text(locale, key, &[]),
            None => crate::copy::english(key).unwrap_or(key).to_string(),
        }
    }

    /// The title of a column, in the locale of the page.
    pub(crate) fn label(&self, schema: &onrush_orm::ResourceSchema, name: &str) -> String {
        crate::form_for::column_label_in(self.locale.as_deref(), schema, name)
    }

    /// How the cell `column` with `value` prints.
    pub(crate) fn shown(&self, column: &str, value: &Value) -> Shown<'_> {
        let Some(keys) = self.cols.get(column) else {
            return Shown::Plain;
        };
        let Some(key) = key_text(value) else {
            return Shown::Plain;
        };
        match keys.get(&key) {
            Some(Some(found)) => Shown::Label(found),
            _ => Shown::Hidden,
        }
    }
}

pub(crate) fn key_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn any_id(key: &str) -> Option<AnyId> {
    if let Ok(n) = key.parse::<i64>() {
        return Some(AnyId::Int(n));
    }
    key.parse::<onrush_orm::uuid::Uuid>().ok().map(AnyId::Uuid)
}

/// The choice source of the target `target` of the foreign key `fk`, when the key shows a label:
/// the target names its rows (`#[rush(label)]` or `label_with`) and its key has the type of the
/// column, so the column text names a row.
pub(crate) fn labelled_target(
    schema: &onrush_orm::ResourceSchema,
    fk: &str,
    target: &str,
) -> Option<&'static onrush_orm::RegisteredChoices> {
    let source = choice_source(target)?;
    if !(source.has_label)() {
        return None;
    }
    let key_type = schema
        .queryable_fields
        .iter()
        .chain(schema.fields)
        .find(|f| f.name == fk)
        .map(|f| f.field_type);
    let target_key = (source.schema)()
        .queryable_fields
        .iter()
        .find(|f| f.name == "id")
        .map(|f| f.field_type);
    if !matches!(key_type, Some(FieldType::Uuid | FieldType::Integer))
        || target_key.is_some_and(|k| Some(k) != key_type)
    {
        return None;
    }
    Some(source)
}

/// Resolve the reference columns of `R` for the serialized `rows` of one page. `known` is the
/// viewer when the page already resolved it. Otherwise the viewer is resolved once, and only
/// when a column has a labelled target (`Conn::actor` is a revocation-checked session read,
/// deliberately unmemoized).
///
/// # Errors
///
/// A database error while it reads the labels.
pub(crate) async fn load<R: Resource>(
    conn: &Conn,
    rows: &[Value],
    known: Option<onrush_core::Actor>,
) -> Result<Refs> {
    let mut refs = Refs::in_zone(&conn.time_zone()).in_locale(conn.locale_arc());
    refs.viewer = match known {
        Some(actor) => actor,
        None if R::resource_schema().read_rules.is_empty() => onrush_core::Actor::System,
        None => conn.actor().await,
    };
    if rows.is_empty() {
        return Ok(refs);
    }
    let admin = conn.mount.as_ref().is_some_and(|m| m.admin);
    let schema = R::resource_schema();
    let mut viewer = known;
    let shown: Vec<&str> = R::output_fields().iter().map(|f| f.name).collect();
    // The foreign keys that name a labelled target, and the owner column (`#[rush(actor)]`),
    // which names a row of the user model when the app names it (R9-18).
    let mut columns: Vec<(
        &'static str,
        &'static str,
        &'static onrush_orm::RegisteredChoices,
    )> = Vec::new();
    for rel in schema
        .relationships
        .iter()
        .filter(|r| r.kind == RelKind::BelongsTo)
    {
        let Some(fk) = rel.foreign_key else { continue };
        if !shown.contains(&fk) {
            continue;
        }
        let Some(source) = labelled_target(schema, fk, rel.target) else {
            continue;
        };
        columns.push((fk, rel.target, source));
    }
    if let Some(owner) = R::owner_field()
        && shown.contains(&owner)
        && !columns.iter().any(|(fk, _, _)| *fk == owner)
        && let Some(target) = conn.repo().actor_model_name()
        && let Some(source) = labelled_target(schema, owner, target)
    {
        columns.push((owner, target, source));
    }
    for (fk, target, source) in columns {
        let mut keys: Vec<String> = Vec::new();
        for row in rows {
            if let Some(k) = row.get(fk).and_then(key_text)
                && !keys.contains(&k)
            {
                keys.push(k);
            }
        }
        let actor = match viewer {
            Some(a) => a,
            None => *viewer.insert(conn.actor().await),
        };
        let mut found: BTreeMap<String, Option<Resolved>> =
            keys.iter().map(|k| (k.clone(), None)).collect();
        let readable = readable_keys(conn, actor, source, &keys).await;
        // An empty key list reads nothing, and still answers whether the target resolves.
        match (source.labels)(conn.repo(), actor, &readable).await? {
            ChoiceSet::Rows(rows) => {
                // A link only to a page that exists: one flat derived mount, and the target
                // keeps `show` on its HTML edge (`#[rush(operations(..))]`).
                let base = if admin {
                    admin_flat_base(target)
                } else {
                    flat_base(target)
                }
                .filter(|_| (source.schema)().exposes("show", onrush_orm::Edges::HTML));
                for row in rows {
                    let url = base
                        .map(|b| format!("{b}/{}", onrush_view::path::encode_segment(&row.value)));
                    found.insert(
                        row.value,
                        Some(Resolved {
                            label: row.label,
                            url,
                        }),
                    );
                }
            }
            // Not resolved (a parent-scoped target): the column prints the raw key, as before.
            _ => continue,
        }
        refs.cols.insert(fk, found);
    }
    Ok(refs)
}

/// The keys that the edge may be asked to read at all: an actor-aware target decides in the
/// data layer, so every key passes. Any other target needs an edge policy that allows `Show`
/// of the key, or a signed-in viewer when none is installed.
async fn readable_keys(
    conn: &Conn,
    actor: onrush_core::Actor,
    source: &onrush_orm::RegisteredChoices,
    keys: &[String],
) -> Vec<String> {
    let ctx = crate::crud::policy_ctx(conn, actor);
    readable_keys_with(conn.policy.as_ref(), &ctx, actor, source, keys).await
}

/// [`readable_keys`] with the policy and the context of the caller (the admin chrome has no
/// `Conn`).
async fn readable_keys_with(
    policy: Option<&crate::authz::SharedPolicy>,
    ctx: &crate::authz::AuthzContext<'_>,
    actor: onrush_core::Actor,
    source: &onrush_orm::RegisteredChoices,
    keys: &[String],
) -> Vec<String> {
    if (source.actor_aware)() {
        return keys.to_vec();
    }
    match policy {
        Some(policy) => {
            let mut out = Vec::new();
            for k in keys {
                let Some(id) = any_id(k) else { continue };
                if policy
                    .authorize(
                        ctx,
                        crate::authz::ResourceRef::typed((source.schema)(), (source.type_id)()),
                        Action::Show,
                        Some(id),
                    )
                    .await
                    .is_ok()
                {
                    out.push(k.clone());
                }
            }
            out
        }
        None if actor.is_authenticated() || opens_to_anyone(source, "show") => keys.to_vec(),
        None => Vec::new(),
    }
}

/// The labelled user model of the app: the one that `Repo::builder().actor_model::<User>()` or
/// `claims_from::<User>` names, when it has a `#[rush(label)]` or `label_with`.
pub(crate) fn actor_source(
    repo: &onrush_orm::Repo,
) -> Option<&'static onrush_orm::RegisteredChoices> {
    repo.actor_model_name()
        .and_then(choice_source)
        .filter(|s| (s.has_label)())
}

/// The labels of the users that an audit trail names, by user id. `None` when the app did not
/// name its user model ([`onrush_orm::RepoBuilder::actor_model`]) or the model has no label:
/// the page prints the id. In the map, an id that is missing is a user the viewer may not read.
pub(crate) async fn actor_labels(
    conn: &Conn,
    ids: &[String],
) -> Result<Option<BTreeMap<String, String>>> {
    let viewer = conn.actor().await;
    let ctx = crate::crud::policy_ctx(conn, viewer);
    user_labels(conn.repo(), conn.policy.as_ref(), &ctx, viewer, ids).await
}

/// [`actor_labels`] for a caller with no `Conn` (the admin chrome): the labels of the users
/// `ids`, read as `viewer`, through the edge policy of the request.
#[doc(hidden)]
pub async fn admin_user_labels(
    state: &crate::state::AppState,
    parts: &axum::http::request::Parts,
    session: &crate::session::Session,
    viewer: onrush_core::Actor,
    ids: &[String],
) -> Result<Option<BTreeMap<String, String>>> {
    let policy = parts.extensions.get::<crate::authz::SharedPolicy>();
    let ctx = crate::authz::AuthzContext::with_actor(session, viewer);
    user_labels(state.repo(), policy, &ctx, viewer, ids).await
}

async fn user_labels(
    repo: &onrush_orm::Repo,
    policy: Option<&crate::authz::SharedPolicy>,
    ctx: &crate::authz::AuthzContext<'_>,
    viewer: onrush_core::Actor,
    ids: &[String],
) -> Result<Option<BTreeMap<String, String>>> {
    let Some(source) = actor_source(repo) else {
        return Ok(None);
    };
    if ids.is_empty() {
        return Ok(Some(BTreeMap::new()));
    }
    let readable = readable_keys_with(policy, ctx, viewer, source, ids).await;
    match (source.labels)(repo, viewer, &readable).await? {
        ChoiceSet::Rows(rows) => Ok(Some(rows.into_iter().map(|r| (r.value, r.label)).collect())),
        _ => Ok(None),
    }
}
