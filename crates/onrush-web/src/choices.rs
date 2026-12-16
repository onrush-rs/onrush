//! The rows of a reference `<select>` (ADR 0011).
//!
//! A derived form offers a `<select>` for a writable `belongs_to` foreign key, and the form of an
//! action does for an input that names a resource (`#[rush(references = Product)]`) or is such a
//! foreign key column. This module reads the options **as the viewer**:
//!
//! - the target needs a `#[rush(label)]` column or a `#[rush(label_with = ..)]` function: that is
//!   the opt-in, and the text of an option;
//! - the `#[rush(choices = path::fn)]` of the referencing field narrows the rows (ADR 0028);
//! - an actor-aware target is read through `ActorRepo::query` (owner rule, `#[policy(read)]`);
//! - any other target is read trusted, like its own derived pages, unless an edge
//!   [`Policy`](crate::authz::Policy) is installed: it is asked `Action::List` and a refusal
//!   hides the select. With no edge policy, an anonymous viewer gets no select, unless the app
//!   mounts the derived pages of the target (its index lists the same rows);
//! - parent-scoped targets need an explicit scope. A derived page searches long lists by
//!   text label. An admin mount reads the options as its **acting** actor.
//!
//! The write path enforces the same rule (ADR 0015): a key that an actor sends must name a row
//! that the actor can read, else the write is a `422` on the field. The select only helps the
//! user pick.

use std::collections::BTreeMap;

use onrush_core::{Action, Result};
use onrush_orm::{
    ActionSpec, ChoiceSet, ChoicesFn, Constraint, FieldType, RelKind, Resource, ResourceSchema,
    choice_source,
};
pub use onrush_orm::{CHOICES_MAX, Choice};

use crate::extract::Conn;

/// The options of the reference inputs of one form, by field name.
#[derive(Debug, Clone, Default)]
pub struct Choices {
    searches: BTreeMap<&'static str, Search>,
    pub(crate) by_field: BTreeMap<&'static str, Vec<Choice>>,
}

#[derive(Debug, Clone)]
pub(crate) struct Search {
    pub url: String,
    pub selected: Option<String>,
}

impl Choices {
    pub(crate) fn search(&self, name: &str) -> Option<&Search> {
        self.searches.get(name)
    }

    /// The options of the field `name`, if it is a reference that shows as a select.
    pub fn get(&self, name: &str) -> Option<&[Choice]> {
        self.by_field.get(name).map(Vec::as_slice)
    }

    /// `true` when no field shows as a select.
    pub fn is_empty(&self) -> bool {
        self.by_field.is_empty()
    }
}

impl Conn {
    /// The options of the foreign keys of `R` that a derived form shows as a `<select>`: each
    /// writable `belongs_to` key whose target has a `#[rush(label)]` column or a
    /// `#[rush(label_with = ..)]` function, read as this request's actor, narrowed by the
    /// `#[rush(choices = ..)]` filter of the key. Pass the result to [`form_for_with`](Self::form_for_with) or
    /// [`form_for_record_with`](Self::form_for_record_with).
    ///
    /// # Errors
    ///
    /// A database error while it reads the rows.
    pub async fn choices_for<R: Resource>(&self) -> Result<Choices> {
        self.page_choices::<R>(None, None).await
    }

    pub(crate) async fn page_choices<R: Resource>(
        &self,
        url: Option<&str>,
        record: Option<&R>,
    ) -> Result<Choices> {
        self.choices_except::<R>(url, record, &[]).await
    }

    // A nested editor loads dependent selects after the driver is known.
    pub(crate) async fn choices_except<R: Resource>(
        &self,
        url: Option<&str>,
        record: Option<&R>,
        skip: &[&str],
    ) -> Result<Choices> {
        let mut out = Choices::default();
        let schema = R::resource_schema();
        for rel in schema
            .relationships
            .iter()
            .filter(|r| r.kind == RelKind::BelongsTo)
        {
            let Some(fk) = rel.foreign_key else { continue };
            if skip.contains(&fk) {
                continue;
            }
            // Only a key in the writable surface: a `readonly`, `parent` or `actor` key is set by
            // the server.
            let Some(field) = schema
                .fields
                .iter()
                .find(|f| f.name == fk && !f.constraints.contains(&Constraint::ReadOnly))
            else {
                continue;
            };
            if let Some(rows) =
                options(self, rel.target, field.field_type, field.choices, None).await?
            {
                out.by_field.insert(field.name, rows);
            } else if let Some(url) = url
                && search_enabled()
            {
                let term = self.input().single(&format!("_rush_find_{fk}"))?;
                if let Some(mut rows) = options(
                    self,
                    rel.target,
                    field.field_type,
                    field.choices,
                    Some(term.unwrap_or_default()),
                )
                .await?
                {
                    // An htmx GET includes only the picker being searched. Preserve
                    // that selection without prefilling other fields from query text.
                    let selected = if term.is_some()
                        && self.session().is_htmx()
                        && self.request_head().method == axum::http::Method::GET
                    {
                        self.input().single(fk)?.map(String::from)
                    } else {
                        self.params()
                            .get(fk)
                            .map(String::from)
                            .filter(|_| self.submitted)
                    };
                    let key = selected.clone().or_else(|| {
                        record
                            .and_then(|r| r.rush_column_value(fk))
                            .filter(|v| !v.is_null())
                            .map(|v| v.to_display_string())
                    });
                    if let Some(key) = key {
                        retain_labels(self, rel.target, &mut rows, &[&key]).await?;
                    }
                    out.searches.insert(
                        fk,
                        Search {
                            url: url.to_owned(),
                            selected,
                        },
                    );
                    out.by_field.insert(fk, rows);
                }
            }
        }
        Ok(out)
    }
}

/// The options of the reference inputs of one action: an input with
/// `#[rush(references = ..)]`, or a column argument that is a foreign key.
pub(crate) async fn for_action(
    conn: &Conn,
    schema: &'static ResourceSchema,
    spec: &'static ActionSpec,
) -> Result<Choices> {
    let mut out = Choices::default();
    for input in schema.action_inputs(spec) {
        let field = input.field;
        let target = field
            .constraints
            .iter()
            .find_map(|c| match c {
                Constraint::References(t) => Some(*t),
                _ => None,
            })
            .or_else(|| {
                schema
                    .relationships
                    .iter()
                    .find(|r| r.kind == RelKind::BelongsTo && r.foreign_key == Some(field.name))
                    .map(|r| r.target)
            });
        let Some(target) = target else { continue };
        if let Some(rows) = options(conn, target, field.field_type, field.choices, None).await? {
            out.by_field.insert(field.name, rows);
        }
    }
    Ok(out)
}

/// Use the same target policy, public-mount check, label and size limit as
/// the single foreign-key picker. The caller also checks this on submission.
pub(crate) async fn association_options<R: Resource>(
    conn: &Conn,
    field: &onrush_orm::Association<R>,
    search: Option<&str>,
) -> Result<Option<Vec<Choice>>> {
    let kind = match field.target_kind {
        onrush_orm::IdKind::Uuid => FieldType::Uuid,
        _ => FieldType::Integer,
    };
    options(conn, field.target, kind, None, search).await
}

pub(crate) fn search_enabled() -> bool {
    !matches!(
        onrush_view::assets::current().htmx,
        onrush_view::assets::HtmxChoice::None
    )
}

// Keep visible selections even when a new search returns a different page.
pub(crate) async fn retain_labels(
    conn: &Conn,
    target: &str,
    options: &mut Vec<Choice>,
    ids: &[&str],
) -> Result<()> {
    let missing = ids
        .iter()
        .filter(|id| !id.is_empty() && !options.iter().any(|o| o.value == **id))
        .map(|id| id.to_string())
        .collect::<Vec<_>>();
    if !missing.is_empty()
        && let Some(source) = choice_source(target)
        && let ChoiceSet::Rows(rows) =
            (source.labels)(conn.repo(), conn.actor().await, &missing).await?
    {
        options.extend(rows);
    }
    Ok(())
}

pub(crate) fn search_input(
    url: &str,
    name: &str,
    target: &str,
    placeholder: &str,
    label: &str,
) -> onrush_view::SafeHtml {
    use onrush_view::{SafeHtml, escape_html};
    let placeholder = escape_html(placeholder);
    let label = escape_html(label);
    let url = escape_html(url);
    // The form action and every piece of translated text are escaped. The
    // target and name come from the resource's Rust field identifiers.
    SafeHtml::from_trusted(format!(
        r##"<input type="search" aria-label="{placeholder} {label}" placeholder="{placeholder}" name="{name}" hx-get="{url}" hx-trigger="input changed delay:250ms" hx-include="#{target}" hx-target="#{target}" hx-select="#{target}" hx-swap="outerHTML">"##
    ))
}

async fn options(
    conn: &Conn,
    target: &str,
    key_type: FieldType,
    choices: Option<ChoicesFn>,
    search: Option<&str>,
) -> Result<Option<Vec<Choice>>> {
    filtered_options(conn, target, key_type, choices, search, None).await
}

pub(crate) async fn filtered_options(
    conn: &Conn,
    target: &str,
    key_type: FieldType,
    choices: Option<ChoicesFn>,
    search: Option<&str>,
    constraint: Option<onrush_orm::FilterNode>,
) -> Result<Option<Vec<Choice>>> {
    if !matches!(key_type, FieldType::Uuid | FieldType::Integer) {
        return Ok(None);
    }
    let Some(source) = choice_source(target) else {
        return Ok(None);
    };
    if !(source.has_label)() {
        return Ok(None);
    }
    // The input must hold the target's key: a `Uuid` input that names an `i64`-keyed resource
    // would submit a value that it cannot cast.
    let target_key = (source.schema)()
        .queryable_fields
        .iter()
        .find(|f| f.name == "id")
        .map(|f| f.field_type);
    if target_key.is_some_and(|k| k != key_type) {
        return Ok(None);
    }
    // Resolved: `Conn::actor` fills the claims, so a role rule of the target decides.
    let actor = conn.actor().await;
    if !(source.actor_aware)() {
        match &conn.policy {
            Some(policy) => {
                let ctx = crate::crud::policy_ctx(conn, actor);
                if policy
                    .authorize(
                        &ctx,
                        crate::authz::ResourceRef::typed((source.schema)(), (source.type_id)()),
                        Action::List,
                        None,
                    )
                    .await
                    .is_err()
                {
                    return Ok(None);
                }
            }
            // A trusted target with no edge policy: a signed-in viewer reads it as its own
            // derived pages do. An anonymous viewer gets no select, so a public form never
            // lists the rows of a resource that the app has not opened (ADR 0011, 3.5).
            // The exception: the app mounts the derived pages of the target, which list the
            // same rows to the same viewer (R4-6).
            None if !actor.is_authenticated()
                && !crate::references::opens_to_anyone(source, "list") =>
            {
                return Ok(None);
            }
            None => {}
        }
    }
    // The row filter of `#[rush(choices = ..)]` narrows the list. It is presentation only: the
    // write path checks the key as before (ADR 0028).
    let filter = match (choices.map(|f| f(&actor)), constraint) {
        (Some(a), Some(b)) => Some(onrush_orm::FilterNode::All(vec![a, b])),
        (a, b) => a.or(b),
    };
    let (loader, filter) = if let Some(term) = search {
        let Some(label) = (source.label)() else {
            return Ok(None);
        };
        if term.len() > 256 {
            return Err(onrush_core::Error::bad_request("search term too long"));
        }
        let term = term.trim();
        let needle = (!term.is_empty()).then(|| {
            onrush_orm::FilterNode::Cmp(onrush_orm::FilterSpec {
                field: label,
                op: onrush_orm::FilterOp::LikeEscaped,
                value: onrush_orm::Value::Text(format!("%{}%", onrush_orm::escape_like(term))),
            })
        });
        let filters = filter.into_iter().chain(needle).collect::<Vec<_>>();
        (
            source.search,
            (!filters.is_empty()).then_some(onrush_orm::FilterNode::All(filters)),
        )
    } else {
        (source.load_where, filter)
    };
    match loader(conn.repo(), actor, filter).await? {
        ChoiceSet::Rows(rows) => Ok(Some(rows)),
        _ => Ok(None),
    }
}
