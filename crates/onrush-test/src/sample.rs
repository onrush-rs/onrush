//! Sample records built from a resource's own schema: the generated nested-resource tests
//! need a *parent* (any model, whatever its fields) to nest a child under, and the generator
//! cannot know the parent's constraints. [`sample_params`] reads them from
//! [`Resource::resource_schema`] instead, so the parent is valid by construction.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use onrush_core::{Actor, Result};
use onrush_orm::resource::{Constraint, FieldType};
use onrush_orm::{ReferenceLink, Repo, Resource, ResourceSchema};

static SEQ: AtomicU64 = AtomicU64::new(1);

/// A create payload that satisfies every writable field of `R`: required or not, each field gets
/// a value inside its declared length/range/format bounds. Text values carry a process-wide
/// sequence number, so two samples of one resource never collide on a `#[unique]` column.
/// Fields the schema marks read-only are not writable and are left out.
///
/// A `belongs_to` key gets a made-up key here, which names no row: the database refuses it.
/// [`create_sample`] replaces it with the key of a sample row of the target.
pub fn sample_params<R: Resource>() -> BTreeMap<String, String> {
    params_for(R::resource_schema())
}

fn params_for(schema: &ResourceSchema) -> BTreeMap<String, String> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut out = BTreeMap::new();
    for field in schema.fields {
        let has = |f: fn(&Constraint) -> bool| field.constraints.iter().any(f);
        let min = field.constraints.iter().find_map(|c| match c {
            Constraint::Min(v) => Some(*v),
            _ => None,
        });
        let max = field.constraints.iter().find_map(|c| match c {
            Constraint::Max(v) => Some(*v),
            _ => None,
        });
        let min_len = field.constraints.iter().find_map(|c| match c {
            Constraint::MinLen(v) => Some(*v),
            _ => None,
        });
        let max_len = field.constraints.iter().find_map(|c| match c {
            Constraint::MaxLen(v) => Some(*v),
            _ => None,
        });
        let one_of = field.constraints.iter().find_map(|c| match c {
            Constraint::OneOf(values) => values.first().copied(),
            _ => None,
        });
        let number = |default: i64| {
            let mut v = default;
            if let Some(lo) = min {
                v = v.max(lo);
            }
            if let Some(hi) = max {
                v = v.min(hi);
            }
            v
        };
        let value = match field.field_type {
            FieldType::Bool => "true".to_string(),
            FieldType::Integer => number(1).to_string(),
            FieldType::Float => number(1).to_string(),
            FieldType::DateTime => "2026-01-02T03:04".to_string(),
            FieldType::Decimal => {
                let cents = number(1999);
                format!("{}.{:02}", cents / 100, cents % 100)
            }
            // An exact decimal: 19.50, moved onto a bound that it breaks.
            FieldType::Numeric => {
                let bound = |pick: fn(&Constraint) -> Option<&'static str>| {
                    field
                        .constraints
                        .iter()
                        .find_map(pick)
                        .and_then(|t| onrush_core::Decimal::from_str_exact(t).ok())
                };
                let mut v = onrush_core::Decimal::new(1950, 2);
                if let Some(lo) = bound(|c| match c {
                    Constraint::MinNumeric(t) => Some(*t),
                    _ => None,
                }) {
                    v = v.max(lo);
                }
                if let Some(hi) = bound(|c| match c {
                    Constraint::MaxNumeric(t) => Some(*t),
                    _ => None,
                }) {
                    v = v.min(hi);
                }
                v.to_string()
            }
            FieldType::Uuid => onrush_core::uuid::Uuid::from_u128(
                0x018f_4c52_7a3b_7c1e_9a52_3f1d_2b6c_8e00 + u128::from(n),
            )
            .to_string(),
            _ if one_of.is_some() => one_of.unwrap_or_default().to_string(),
            _ if has(|c| matches!(c, Constraint::Email)) => format!("sample{n}@example.com"),
            _ if has(|c| matches!(c, Constraint::Url)) => format!("https://example.com/sample/{n}"),
            _ => {
                let mut text = format!("Sample {} {n}", field.name.replace('_', " "));
                while text.len() < min_len.unwrap_or(0) {
                    text.push('a');
                }
                if let Some(max) = max_len
                    && text.len() > max
                {
                    // Keep the tail: it carries the sequence number that makes it unique.
                    text = text[text.len() - max..].to_string();
                }
                text
            }
        };
        out.insert(field.name.to_string(), value);
    }
    out
}

/// Create one sample `R`: [`sample_params`] through `repo`. A resource that scopes by actor (an
/// owner column or declared policies) is created as `owner`; any other is a trusted create.
///
/// A writable `belongs_to` key must name a row (the database holds a `FOREIGN KEY`), so each
/// one gets a new sample row of its target first, created the same way, up to
/// [`MAX_SAMPLE_DEPTH`] levels. A self reference is left out (it stays `NULL`).
///
/// ```ignore
/// // `ignore`: needs an app's models and a connected repo.
/// let post = create_sample::<Post>(state.repo(), Actor::user(1i64)).await;
/// ```
///
/// # Panics
///
/// When the create is refused: a resource whose valid input is not derivable from its schema
/// (a custom `#[rush(validate = …)]` hook, a required field with a format the schema does not
/// declare) needs its own fixture.
pub async fn create_sample<R: Resource>(repo: &Repo, owner: Actor) -> R {
    try_sample::<R>(repo, owner)
        .await
        .unwrap_or_else(|failure| panic!("onrush-test: {failure}"))
}

/// A refused sample create: the model that failed (a reference target or the sample itself),
/// the references that led to it, and the reason.
struct Failure {
    model: &'static str,
    /// Innermost first: `while creating the sample Customer for Order.customer_id`.
    chain: Vec<String>,
    reason: String,
    error: onrush_core::Error,
}

impl Failure {
    fn new(
        model: &'static str,
        error: onrush_core::Error,
        sent: &BTreeMap<String, String>,
    ) -> Self {
        Self {
            model,
            chain: Vec::new(),
            reason: describe_failure(&error, sent),
            error,
        }
    }
}

impl Failure {
    /// Record that this failure happened while creating the sample `target` for `owner.field`.
    fn through(mut self, target: &str, owner: &str, field: &str) -> Self {
        self.chain.push(format!(
            "while creating the sample {target} for {owner}.{field}"
        ));
        self
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not create a sample {}", self.model)?;
        if !self.chain.is_empty() {
            write!(f, " ({})", self.chain.join(", "))?;
        }
        write!(
            f,
            ": {}. `create_sample` builds its input from the resource's schema; write a fixture \
             by hand for a model whose rules the schema does not declare",
            // A message that ends with its own full stop must not print `..`.
            self.reason.trim_end_matches('.')
        )
    }
}

async fn try_sample<R: Resource>(repo: &Repo, owner: Actor) -> std::result::Result<R, Failure> {
    let name = R::resource_schema().name;
    let mut params = sample_params::<R>();
    fill_references(repo, owner, name, R::RUSH_REFERENCES, &mut params, 0).await?;
    create_from::<R>(repo, owner, &params)
        .await
        .map_err(|e| Failure::new(name, e, &params))
}

/// The error of a refused sample create, in words a test author can act on. A validation
/// failure names each field with its messages and the value that the sample sent for it
/// (`status: is not a known status (sent "sample status")`), and a form-wide message by its
/// key. Any other error is its own text.
fn describe_failure(error: &onrush_core::Error, sent: &BTreeMap<String, String>) -> String {
    let onrush_core::Error::Validation(errors) = error else {
        return error.to_string();
    };
    let lines: Vec<String> = errors
        .iter()
        .map(|(field, messages)| match sent.get(field.as_str()) {
            Some(value) => format!("{field}: {} (sent {value:?})", messages.join("; ")),
            None => format!("{field}: {}", messages.join("; ")),
        })
        .collect();
    if lines.is_empty() {
        return error.to_string();
    }
    format!("validation failed on {}", lines.join(", "))
}

/// [`create_sample`] returning the error instead of panicking. The error of a reference target
/// that could not be created is an internal error that names the target and the chain.
pub async fn try_create_sample<R: Resource>(repo: &Repo, owner: Actor) -> Result<R> {
    try_sample::<R>(repo, owner).await.map_err(|failure| {
        if failure.chain.is_empty() {
            failure.error
        } else {
            onrush_core::Error::internal(failure.to_string())
        }
    })
}

/// How many levels of reference targets [`create_sample`] creates above the sample.
pub const MAX_SAMPLE_DEPTH: u8 = 4;

type FillFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = std::result::Result<(), Failure>> + Send + 'a>,
>;

/// Point each reference key in `params` at a new sample row of its target (the target's own
/// keys first). A self reference, a target that is not a `Resource` and a level past
/// [`MAX_SAMPLE_DEPTH`] are left out of `params`.
fn fill_references<'a>(
    repo: &'a Repo,
    owner: Actor,
    name: &'static str,
    links: &'static [ReferenceLink],
    params: &'a mut BTreeMap<String, String>,
    depth: u8,
) -> FillFuture<'a> {
    Box::pin(async move {
        for link in links {
            if !params.contains_key(link.field) {
                continue;
            }
            let ops = (link.ops)();
            let Some(ops) = ops.filter(|o| (o.schema)().name != name && depth < MAX_SAMPLE_DEPTH)
            else {
                params.remove(link.field);
                continue;
            };
            let schema = (ops.schema)();
            let mut target = params_for(schema);
            fill_references(
                repo,
                owner,
                schema.name,
                (ops.references)(),
                &mut target,
                depth + 1,
            )
            .await
            .map_err(|f| f.through(schema.name, name, link.field))?;
            let key = (ops.create)(repo, owner, &target).await.map_err(|e| {
                Failure::new(schema.name, e, &target).through(schema.name, name, link.field)
            })?;
            params.insert(link.field.to_string(), key);
        }
        Ok(())
    })
}

async fn create_from<R: Resource>(
    repo: &Repo,
    owner: Actor,
    params: &BTreeMap<String, String>,
) -> Result<R> {
    if onrush_orm::is_actor_aware::<R>() {
        repo.as_actor(owner).create::<R>(params).await
    } else {
        repo.create::<R>(params).await
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;

    #[test]
    fn a_validation_failure_names_each_field_and_the_value_sent() {
        let mut errors = onrush_core::error::ValidationErrors::new();
        errors.add("status", "is not a known status");
        errors.add_base("the order is closed");
        let sent = BTreeMap::from([("status".to_string(), "sample status 3".to_string())]);
        let text = describe_failure(&onrush_core::Error::Validation(errors), &sent);
        assert!(
            text.contains(r#"status: is not a known status (sent "sample status 3")"#),
            "{text}"
        );
        assert!(text.contains("the order is closed"), "{text}");
    }

    #[test]
    fn a_reason_with_a_full_stop_does_not_print_two() {
        let mut errors = onrush_core::error::ValidationErrors::new();
        errors.add_base("The order is closed.");
        let failure = Failure::new(
            "Order",
            onrush_core::Error::Validation(errors),
            &BTreeMap::new(),
        );
        let text = failure.to_string();
        assert!(
            text.contains("The order is closed. `create_sample`"),
            "{text}"
        );
        assert!(!text.contains(".."), "{text}");
    }

    #[test]
    fn another_error_is_its_own_text() {
        let text = describe_failure(&onrush_core::Error::internal("boom"), &BTreeMap::new());
        assert!(text.contains("boom"), "{text}");
    }
}
