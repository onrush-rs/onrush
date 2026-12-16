//! The rows a `<select>` offers for a reference (ADR 0011).
//!
//! A reference is a `belongs_to` foreign key of a resource, or a `Uuid`/`i64` action input that
//! names a resource with `#[rush(references = Product)]`. The derived forms show it as a
//! `<select>` of the referenced rows when the target declares a `#[rush(label)]` column or a
//! `#[rush(label_with = ..)]` function (ADR 0028).
//!
//! `#[derive(Resource)]` submits one [`RegisteredChoices`] per resource with a monomorphized
//! loader, so the form code finds the target **by name** without a type parameter. The loader
//! reads **as the actor**: an actor-aware target through `ActorRepo::query`, any other target
//! trusted (as its own derived pages are).

use std::future::Future;
use std::pin::Pin;

use onrush_core::{Actor, Error, Result};
use serde::{Serialize, Serializer};

use crate::{FilterNode, Repo, Resource, ResourceSchema};

/// The maximum size of a complete picker. Derived pages can search a longer list by label.
pub const CHOICES_MAX: usize = 200;

/// One option of a reference `<select>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// The key, as the form submits it.
    pub value: String,
    /// The text of the `label_with` function or of the `#[rush(label)]` column, or the key when
    /// that text is blank.
    pub label: String,
}

impl Serialize for Choice {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        (&self.value, &self.label).serialize(s)
    }
}

/// What a loader answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChoiceSet {
    /// The rows the actor may read, sorted by label.
    Rows(Vec<Choice>),
    /// No select: the target has no label, is parent-scoped, the actor may not read it, or it
    /// has more than [`CHOICES_MAX`] rows.
    None,
}

/// The type-erased loader of one resource.
pub type ChoiceLoader =
    for<'a> fn(&'a Repo, Actor) -> Pin<Box<dyn Future<Output = Result<ChoiceSet>> + Send + 'a>>;

/// The type-erased loader that also takes the filter of a referencing field
/// (`#[rush(choices = path::fn)]`). `None` reads like a [`ChoiceLoader`].
pub type FilteredChoiceLoader =
    for<'a> fn(
        &'a Repo,
        Actor,
        Option<FilterNode>,
    ) -> Pin<Box<dyn Future<Output = Result<ChoiceSet>> + Send + 'a>>;

/// The type-erased by-key loader of one resource: the labels of the rows with the given keys
/// (ADR 0017). It reads the rows the actor can read, so a hidden or missing key has no entry.
pub type LabelLoader = for<'a> fn(
    &'a Repo,
    Actor,
    &'a [String],
) -> Pin<Box<dyn Future<Output = Result<ChoiceSet>> + Send + 'a>>;

/// The most keys that one [`LabelLoader`] call reads. A page lists at most 200 rows
/// ([`CHOICES_MAX`]); a longer list is cut, and the cut keys read as hidden.
pub const LABELS_MAX: usize = 200;

/// One resource in the process-wide list of choice sources.
#[doc(hidden)]
pub struct RegisteredChoices {
    /// [`Resource::resource_schema`].
    pub schema: fn() -> &'static ResourceSchema,
    /// The `TypeId` of the resource: two resources can share a schema name, never a type.
    pub type_id: fn() -> std::any::TypeId,
    /// [`Resource::label_field`].
    pub label: fn() -> Option<&'static str>,
    /// Whether the resource names its rows: it has a `#[rush(label)]` column or a
    /// `#[rush(label_with = ..)]` function.
    pub has_label: fn() -> bool,
    /// [`Resource::rush_actor_aware`].
    pub actor_aware: fn() -> bool,
    /// The loader.
    pub load: ChoiceLoader,
    /// The loader with the row filter of a `#[rush(choices = ..)]` field.
    pub load_where: FilteredChoiceLoader,
    /// Search a text label in SQL, keeping the caller's read scope.
    pub search: FilteredChoiceLoader,
    /// The by-key loader of the labels that a show or index page prints.
    pub labels: LabelLoader,
}

inventory::collect!(RegisteredChoices);

/// The choice source of the resource called `name`. `None` when there is none, or when two
/// resources share the name (the match would be a guess).
pub fn choice_source(name: &str) -> Option<&'static RegisteredChoices> {
    let mut found = inventory::iter::<RegisteredChoices>
        .into_iter()
        .filter(|c| (c.schema)().name == name);
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// The loader that `#[derive(Resource)]` submits for `R`. Not public API.
#[doc(hidden)]
pub fn loader<R: Resource + Serialize>(
    repo: &Repo,
    actor: Actor,
) -> Pin<Box<dyn Future<Output = Result<ChoiceSet>> + Send + '_>> {
    Box::pin(async move { load::<R>(repo, actor, None).await })
}

/// The loader with a row filter that `#[derive(Resource)]` submits for `R`. Not public API.
#[doc(hidden)]
pub fn loader_where<R: Resource + Serialize>(
    repo: &Repo,
    actor: Actor,
    filter: Option<FilterNode>,
) -> Pin<Box<dyn Future<Output = Result<ChoiceSet>> + Send + '_>> {
    Box::pin(async move { load::<R>(repo, actor, filter).await })
}

/// Erase the filter that a `#[rush(choices = path::fn)]` function returns. Not public API.
#[doc(hidden)]
pub fn erase_filter<R: Resource>(filter: crate::Filter<R>) -> FilterNode {
    filter.node().clone()
}

/// The text of one option (`picker`) or of one printed label: the picker function (options only),
/// the label function, else the `#[rush(label)]` column, else the key.
/// A blank text falls back to the key.
fn label_text<R: Resource + Serialize>(
    row: &R,
    key: &str,
    label: Option<&str>,
    picker: bool,
) -> String {
    let function = if picker {
        R::picker_label_fn().or_else(R::label_fn)
    } else {
        R::label_fn()
    };
    let text = if let Some(f) = function {
        f(row)
    } else {
        // Read the label from the serialized row: `private` columns are not in it.
        let value = serde_json::to_value(row).unwrap_or(serde_json::Value::Null);
        label
            .and_then(|l| value.get(l))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let text = text.trim();
    if text.is_empty() {
        key.to_string()
    } else {
        text.to_string()
    }
}

/// The by-key loader that `#[derive(Resource)]` submits for `R`. Not public API.
#[doc(hidden)]
pub fn label_loader<'a, R: Resource + Serialize>(
    repo: &'a Repo,
    actor: Actor,
    keys: &'a [String],
) -> Pin<Box<dyn Future<Output = Result<ChoiceSet>> + Send + 'a>> {
    Box::pin(async move { load_labels::<R>(repo, actor, keys).await })
}

/// One query with `key IN (keys)`, read as `actor` (an actor-aware target through
/// `ActorRepo::query`, any other target trusted). A key that does not parse as the target's key
/// is skipped; an unreadable, soft-deleted or missing row has no entry. At most [`LABELS_MAX`]
/// keys are read. [`ChoiceSet::None`] means "not resolved": the target has no label, or it is
/// parent-scoped (its read needs `under`, which a reference does not carry).
async fn load_labels<R: Resource + Serialize>(
    repo: &Repo,
    actor: Actor,
    keys: &[String],
) -> Result<ChoiceSet> {
    use crate::query::FilterNode;
    if R::label_field().is_none() && R::label_fn().is_none() {
        return Ok(ChoiceSet::None);
    }
    let label = R::label_field();
    if R::parent_field().is_some() {
        return Ok(ChoiceSet::None);
    }
    let Some(key_field) = R::primary_key_fields().first().copied() else {
        return Ok(ChoiceSet::None);
    };
    let mut values = Vec::new();
    for k in keys.iter().take(LABELS_MAX) {
        if let Ok(id) = k.parse::<R::Id>() {
            values.push(id.into());
        }
    }
    if values.is_empty() {
        return Ok(ChoiceSet::Rows(Vec::new()));
    }
    let node = FilterNode::InList {
        field: key_field,
        values,
        not: false,
    };
    let rows = if R::rush_actor_aware() {
        match repo.as_actor(actor).query::<R>() {
            Ok(q) => q.filter_dyn(node).all().await,
            Err(e) => Err(e),
        }
    } else {
        repo.query::<R>().filter_dyn(node).all().await
    };
    let rows = match rows {
        Ok(rows) => rows,
        // The actor reads none of them (an id kind that does not match the owner column).
        Err(Error::Unauthorized(_) | Error::Forbidden(_) | Error::ForbiddenKey(_)) => {
            return Ok(ChoiceSet::Rows(Vec::new()));
        }
        Err(e) => return Err(e),
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(key) = row.rush_key() else { continue };
        let key = key.to_string();
        let text = label_text(row, &key, label, false);
        out.push(Choice {
            value: key,
            label: text,
        });
    }
    Ok(ChoiceSet::Rows(out))
}

/// Fetch one bounded page of label matches for a large relationship.
#[doc(hidden)]
pub fn search<R: Resource + Serialize>(
    repo: &Repo,
    actor: Actor,
    filter: Option<FilterNode>,
) -> Pin<Box<dyn Future<Output = Result<ChoiceSet>> + Send + '_>> {
    Box::pin(async move { load_page::<R>(repo, actor, filter, true).await })
}

async fn load<R: Resource + Serialize>(
    repo: &Repo,
    actor: Actor,
    filter: Option<FilterNode>,
) -> Result<ChoiceSet> {
    load_page::<R>(repo, actor, filter, false).await
}

async fn load_page<R: Resource + Serialize>(
    repo: &Repo,
    actor: Actor,
    filter: Option<FilterNode>,
    search: bool,
) -> Result<ChoiceSet> {
    let label = R::label_field();
    if (label.is_none() && (search || R::label_fn().is_none())) || R::parent_field().is_some() {
        return Ok(ChoiceSet::None);
    }
    let query = if R::rush_actor_aware() {
        repo.as_actor(actor).query::<R>()
    } else {
        Ok(repo.query::<R>())
    };
    let rows = match query {
        Ok(mut q) => {
            if let Some(node) = filter {
                q = q.filter_dyn(node);
            }
            if search {
                q.order_by_dyn(label.expect("checked above"), crate::SortDir::Asc)
                    .order_by_dyn("id", crate::SortDir::Asc)
                    .limit(30)
                    .all()
                    .await
            } else {
                q.limit(CHOICES_MAX + 1).all().await
            }
        }
        Err(e) => Err(e),
    };
    let rows = match rows {
        Ok(rows) => rows,
        // An anonymous or foreign actor sees no row, so there is nothing to choose from.
        Err(Error::Unauthorized(_) | Error::Forbidden(_) | Error::ForbiddenKey(_)) => {
            return Ok(ChoiceSet::None);
        }
        Err(e) => return Err(e),
    };
    if rows.len() > CHOICES_MAX {
        return Ok(ChoiceSet::None);
    }
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(key) = row.rush_key() else { continue };
        let key = key.to_string();
        let text = label_text(row, &key, label, true);
        out.push(Choice {
            value: key,
            label: text,
        });
    }
    out.sort_by(|a, b| {
        a.label
            .to_lowercase()
            .cmp(&b.label.to_lowercase())
            .then_with(|| a.value.cmp(&b.value))
    });
    Ok(ChoiceSet::Rows(out))
}
