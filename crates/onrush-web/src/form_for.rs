//! `conn.form_for::<R>(action)` — an HTML form derived from a resource's schema.
//!
//! The form is the resource's **writable surface** ([`ResourceSchema::fields`], the same
//! allowlist `create`/`update` cast) rendered through the ordinary escaped
//! [`Form`](onrush_view::form::Form)/[`Field`](onrush_view::form::Field) builders. Nothing
//! the changeset would drop is rendered: `private`, `actor`, `readonly`, `skip`,
//! `attachment`, the key, timestamps, the soft-delete marker and relation fields are not
//! in the schema's `fields`, and the foreign-key column of a `belongs_to` is removed here
//! (a parent is usually set server-side, from the URL, with `put`) unless [`Conn::choices_for`]
//! has options for it: then it is a `<select>`. (`form_for` itself reads no rows: a form that
//! wants the picker calls `choices_for`, then `form_for_as`, as the derived pages and the
//! built-in `/invite` page do.) Leaving the foreign key
//! out is presentation, not protection: unless it is `#[rush(readonly)]` it is still in the
//! cast allowlist, so a client can submit it to `create`/`update` anyway. An actor's write checks
//! such a key against the read scope of its target (ADR 0015), so the submitted key must name a
//! row the actor can read.
//!
//! Field kinds follow the declared type and rules:
//!
//! | Schema | Input |
//! |---|---|
//! | text | `text` |
//! | text + `#[rush(textarea)]` | `<textarea>` |
//! | text + `email` / `url` | `email` / `url` |
//! | text + `one_of = [..]` | `<select>`: a blank option, then those values |
//! | `bool` | checkbox (an unchecked box submits `false`) |
//! | `i64` | `number` |
//! | `f64` | `number step="any"` |
//! | `Decimal` | text with `inputmode="decimal"` and the declared scale |
//! | `#[rush(decimal)]` | `number step="0.01"`, value shown as `12.34` |
//! | `#[rush(datetime)]` | `datetime-local`, in the app zone (`step="1"` when the value has seconds) |
//! | `Uuid` | `text` |
//! | writable `belongs_to` key, with [`Conn::choices_for`] options | `<select>`: a blank option, then the rows by `#[rush(label)]` or `label_with` |
//! | `Uuid` action input with `#[rush(references = ..)]` | `<select>`, as above |
//! | any future type | `text` |
//!
//! With ICU and a decimal-comma locale, both `Decimal` and `#[rush(decimal)]` use a
//! text input that accepts either separator. Read it with [`Conn::local_input`] or
//! [`Conn::local_input_for`] so the changeset receives canonical decimal text.
//!
//! `required`, `min_length`/`max_length` and `min`/`max` become `required`,
//! `minlength`/`maxlength` and `min`/`max` attributes: a convenience, the server still
//! validates. The label is the column's `#[rush(title = "..")]`, else the humanized column
//! name (ADR 0028), and the field's `///` doc comment is the (escaped) hint under the input.
//! `#[rush(hide(form))]` leaves a column out.

use crate::choices::Choices;
use crate::extract::{Conn, Params};
use onrush_core::time::{LocalTime, TimeZone};
use onrush_orm::schema::{ActionInputField, InputSource};
use onrush_orm::{Constraint, FieldSpec, FieldType, RelKind, Resource, ResourceSchema};
use onrush_view::form::{Field, Form};
use serde::Serialize;
use std::collections::BTreeMap;

/// The label of the submit button a derived form carries until `.submit(..)` /
/// `.actions(..)` replaces it.
const DEFAULT_SUBMIT: &str = "Save";

impl Conn {
    /// A form for a **new** `R`, derived from its schema, posting to `action` with this
    /// request's CSRF token. Inputs are pre-filled from the submitted params, so a form
    /// re-rendered after a failed `create` keeps what the user typed.
    ///
    /// The result is the ordinary [`Form`]: add fields with `.field(..)`, replace the submit
    /// button with `.submit(..)` / `.actions(..)`, show validation errors with
    /// `.errors(&errors)`, and put it straight into a template context
    /// (`context! { form => conn.form_for::<Post>("/posts") }`, printed with `{{ form }}`).
    ///
    /// It has no actor, so it reads as `Anonymous`: a column with a read rule
    /// (`#[rush(read_if = ..)]`) is left out. Use [`form_for_as`](Self::form_for_as) for the
    /// actor of the request.
    ///
    /// ```
    /// use onrush::prelude::*;
    ///
    /// #[derive(Clone, toasty::Model, Resource)]
    /// struct Post {
    ///     #[key] #[auto] id: Uuid,
    ///     #[rush(required, max_length = 140)] title: String,
    ///     published: bool,
    /// }
    ///
    /// fn new_post(conn: &Conn) -> Form {
    ///     conn.form_for::<Post>("/posts")
    /// }
    /// ```
    pub fn form_for<R: Resource + Serialize>(&self, action: &str) -> Form {
        self.form_for_with::<R>(action, &Choices::default())
    }

    /// [`form_for`](Self::form_for) with the options of the reference fields
    /// ([`choices_for`](Self::choices_for)): a writable `belongs_to` key that has options is a
    /// `<select>` of the referenced rows (a blank option first). A key without options is
    /// left out, as in `form_for`.
    ///
    /// A column with a read rule (`#[rush(read_if = ..)]`, ADR 0042) is left out: this form
    /// reads as `Anonymous`, because it has no actor. Use
    /// [`form_for_as`](Self::form_for_as) to show it to a viewer who may read it.
    pub fn form_for_with<R: Resource + Serialize>(&self, action: &str, choices: &Choices) -> Form {
        self.form_for_as::<R>(action, choices, &onrush_core::Actor::Anonymous)
    }

    /// [`form_for_with`](Self::form_for_with) for `viewer`: a column with a read rule
    /// (`#[rush(read_if = ..)]`) is in the form only when `viewer` may read it. Pass the actor of
    /// the request: `conn.form_for_as::<R>(url, &Choices::default(), &conn.actor().await)`.
    pub fn form_for_as<R: Resource + Serialize>(
        &self,
        action: &str,
        choices: &Choices,
        viewer: &onrush_core::Actor,
    ) -> Form {
        derive_form_in(
            self.form(action),
            R::resource_schema(),
            None,
            self.params(),
            choices,
            false,
            &self.time_zone(),
            Some(self.locale()),
            viewer,
        )
    }

    /// [`form_for_with`](Self::form_for_with) for a derived page (ADR 0017): a `required`
    /// `belongs_to` key without options stays in the form as a plain input.
    pub(crate) fn form_for_derived<R: Resource + Serialize>(
        &self,
        action: &str,
        choices: &Choices,
        viewer: &onrush_core::Actor,
    ) -> Form {
        derive_form_in(
            self.form(action),
            R::resource_schema(),
            None,
            self.params(),
            choices,
            true,
            &self.time_zone(),
            Some(self.locale()),
            viewer,
        )
    }

    /// [`form_for_record_with`](Self::form_for_record_with) for a derived page (see
    /// [`form_for_derived`](Self::form_for_derived)).
    pub(crate) fn form_for_record_derived<R: Resource + Serialize>(
        &self,
        action: &str,
        record: &R,
        choices: &Choices,
        viewer: &onrush_core::Actor,
    ) -> Form {
        let record = serde_json::to_value(record).unwrap_or(serde_json::Value::Null);
        let none = BTreeMap::new();
        let params = if self.submitted { self.params() } else { &none };
        derive_form_in(
            self.form(action).method("patch"),
            R::resource_schema(),
            Some(&record),
            params,
            choices,
            true,
            &self.time_zone(),
            Some(self.locale()),
            viewer,
        )
    }

    /// A form for an **existing** record, for an edit page: the inputs hold `record`'s
    /// current values (then anything submitted in this request's body, so a failed update
    /// keeps the user's input), and the method is `PATCH` (sent as a `POST` with
    /// `_method=PATCH`). On a `GET` the record's values are shown as stored: a query string
    /// (`/posts/1/edit?title=..`) never replaces them.
    ///
    /// A `#[rush(private)]` column is not in the form even though the record has it. Nor is a
    /// column with a read rule (`#[rush(read_if = ..)]`): this form reads as `Anonymous`. Use
    /// [`form_for_record_as`](Self::form_for_record_as) for the actor of the request.
    pub fn form_for_record<R: Resource + Serialize>(&self, action: &str, record: &R) -> Form {
        self.form_for_record_with(action, record, &Choices::default())
    }

    /// [`form_for_record`](Self::form_for_record) with the options of the reference fields (see
    /// [`form_for_with`](Self::form_for_with)).
    pub fn form_for_record_with<R: Resource + Serialize>(
        &self,
        action: &str,
        record: &R,
        choices: &Choices,
    ) -> Form {
        self.form_for_record_as(action, record, choices, &onrush_core::Actor::Anonymous)
    }

    /// [`form_for_record_with`](Self::form_for_record_with) for `viewer`: a column with a read
    /// rule (`#[rush(read_if = ..)]`) is in the form, with its stored value, only when `viewer`
    /// may read it.
    pub fn form_for_record_as<R: Resource + Serialize>(
        &self,
        action: &str,
        record: &R,
        choices: &Choices,
        viewer: &onrush_core::Actor,
    ) -> Form {
        let record = serde_json::to_value(record).unwrap_or(serde_json::Value::Null);
        let none = BTreeMap::new();
        let params = if self.submitted { self.params() } else { &none };
        derive_form_in(
            self.form(action).method("patch"),
            R::resource_schema(),
            Some(&record),
            params,
            choices,
            false,
            &self.time_zone(),
            Some(self.locale()),
            viewer,
        )
    }
}

impl Conn {
    /// The submitted params, with each zone-less `#[rush(datetime)]` value of `R` read as local
    /// time in the app zone ([`Conn::time_zone`]). Pass the result to `create` when the form
    /// came from [`form_for`](Self::form_for): that form shows a date-time in the app zone, and
    /// the changeset alone reads a zone-less value as UTC.
    ///
    /// A `datetime-local` value (`2026-07-04T14:00`) becomes its epoch seconds. A local time
    /// that a clock change skips is a field error (`Error::Validation`, so the usual re-render
    /// arm shows it). A time that happens twice takes the earlier instant. A plain number, or a
    /// value with an offset or a `Z`, passes unchanged. In `UTC`, date-times pass unchanged.
    ///
    /// With ICU, a locale that prints `1,5` also accepts decimal commas and space-grouped
    /// digits for `Decimal` and `#[rush(decimal)]` fields, in every time zone.
    /// The derived pages do this themselves.
    ///
    /// ```
    /// use onrush::prelude::*;
    ///
    /// #[onrush::resource]
    /// struct Shift {
    ///     #[key] #[auto] id: Uuid,
    ///     #[rush(datetime)] starts_at: i64,
    /// }
    ///
    /// async fn create(conn: Conn) -> Result<Response> {
    ///     let made = match conn.local_input::<Shift>() {
    ///         Ok(input) => conn.repo().create::<Shift>(&input).await,
    ///         Err(e) => Err(e),
    ///     };
    ///     match made {
    ///         Ok(_) => Ok(conn.redirect("/shifts")),
    ///         Err(Error::Validation(errors)) => {
    ///             let form = conn.form_for::<Shift>("/shifts").errors(&errors);
    ///             Ok(conn.render_invalid("shifts_form.html", context! { form => form }))
    ///         }
    ///         Err(other) => Err(other),
    ///     }
    /// }
    /// ```
    pub fn local_input<R: Resource>(&self) -> onrush_core::Result<Params> {
        localize::<R>(self.params(), None, &self.time_zone(), self.locale().tag()).map(Params)
    }

    /// [`local_input`](Self::local_input) for an edit form from
    /// [`form_for_record`](Self::form_for_record): a value that the user did not change keeps
    /// the stored instant. This matters for the hour that happens twice when the clocks go
    /// back: `02:30` names two instants, and an unchanged input must not move the second one
    /// to the first.
    ///
    /// ```
    /// use onrush::prelude::*;
    ///
    /// #[onrush::resource]
    /// struct Shift {
    ///     #[key] #[auto] id: Uuid,
    ///     #[rush(datetime)] starts_at: i64,
    /// }
    ///
    /// async fn update(conn: Conn) -> Result<Response> {
    ///     let id = conn.id_for::<Shift>()?;
    ///     let record: Shift = conn.record().await?;
    ///     let updated = match conn.local_input_for(&record) {
    ///         Ok(input) => conn.repo().update::<Shift>(id, &input).await,
    ///         Err(e) => Err(e),
    ///     };
    ///     match updated {
    ///         Ok(_) => Ok(conn.redirect("/shifts")),
    ///         Err(Error::Validation(errors)) => {
    ///             let form = conn.form_for_record("/shifts", &record).errors(&errors);
    ///             Ok(conn.render_invalid("shifts_form.html", context! { form => form }))
    ///         }
    ///         Err(other) => Err(other),
    ///     }
    /// }
    /// ```
    pub fn local_input_for<R: Resource + Serialize>(
        &self,
        record: &R,
    ) -> onrush_core::Result<Params> {
        let stored = serde_json::to_value(record).unwrap_or(serde_json::Value::Null);
        localize::<R>(
            self.params(),
            Some(&stored),
            &self.time_zone(),
            self.locale().tag(),
        )
        .map(Params)
    }
}

impl Params {
    /// Read one exact decimal from a hand-written form or a row from [`Params::rows`].
    /// Pass `conn.locale().tag()`. Blanks are absent. A malformed value returns a
    /// validation error on this field. Spaces can separate groups of three digits in comma locales.
    pub fn local_decimal(
        &self,
        name: &str,
        tag: &str,
    ) -> onrush_core::Result<Option<onrush_core::Decimal>> {
        let Some(value) = self.get(name).filter(|s| !s.trim().is_empty()) else {
            return Ok(None);
        };
        parse_decimal(value, tag)
            .map(Some)
            .map_err(|e| e.in_field(name))
    }
}
pub(crate) fn parse_decimal(value: &str, tag: &str) -> onrush_core::Result<onrush_core::Decimal> {
    let mut text = value.to_owned();
    // Polish forms support comma input even in a small build without ICU.
    if tag
        .split('-')
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case("pl"))
        || onrush_view::localize::uses_decimal_comma(tag)
    {
        normalize_decimal(&mut text);
    }
    match onrush_orm::cast_scalar(FieldType::Numeric, &text) {
        Ok(onrush_orm::Value::Decimal(number)) => Ok(number),
        _ => {
            let mut errors = onrush_core::error::ValidationErrors::new();
            errors.add_keyed(
                onrush_core::error::ValidationErrors::BASE,
                "not_a_decimal",
                vec![],
                "is not a valid decimal number",
            );
            Err(onrush_core::Error::Validation(errors))
        }
    }
}
// No floating point conversion. Only remove spaces when every group is
// complete. Mixed punctuation is invalid and left for the normal field error.
fn normalize_decimal(text: &mut String) {
    const SPACES: [char; 3] = [' ', '\u{a0}', '\u{202f}'];
    let trimmed = text.trim();
    let unsigned = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    let (whole, fraction) = unsigned.split_once([',', '.']).unwrap_or((unsigned, ""));
    if fraction.contains(SPACES) {
        return;
    }
    if whole.contains(SPACES) {
        let mut groups = whole.split(SPACES);
        let first = groups.next().unwrap_or_default();
        if !(1..=3).contains(&first.len())
            || !first.bytes().all(|b| b.is_ascii_digit())
            || !groups.all(|g| g.len() == 3 && g.bytes().all(|b| b.is_ascii_digit()))
        {
            return;
        }
        text.retain(|c| !SPACES.contains(&c));
    }
    if let Some(pos) = text.find(',') {
        text.replace_range(pos..pos + 1, ".");
    }
}

/// Adapt only the declared fields of an HTML form before ordinary casting.
pub(crate) fn localize<R: Resource>(
    params: &BTreeMap<String, String>,
    stored: Option<&serde_json::Value>,
    zone: &TimeZone,
    tag: &str,
) -> onrush_core::Result<BTreeMap<String, String>> {
    let mut out = params.clone();
    localize_fields(&mut out, R::resource_schema().fields, stored, zone, tag)?;
    Ok(out)
}

/// Read the zone-less value of each `fields` entry in `params` as local time in `zone`, and
/// write its epoch seconds back. `stored` is the record an edit form showed: an input that
/// still shows the stored instant keeps it. A skipped local time is a field error.
/// A decimal comma is normalized only for exact decimal fields in a comma locale.
pub(crate) fn localize_fields<'a>(
    params: &mut BTreeMap<String, String>,
    fields: impl IntoIterator<Item = &'a FieldSpec>,
    stored: Option<&serde_json::Value>,
    zone: &TimeZone,
    tag: &str,
) -> onrush_core::Result<()> {
    let comma = onrush_view::localize::uses_decimal_comma(tag);
    if zone.is_utc() && !comma {
        return Ok(());
    }
    let mut errors = onrush_core::error::ValidationErrors::new();
    for spec in fields {
        if comma
            && matches!(spec.field_type, FieldType::Numeric | FieldType::Decimal)
            && let Some(text) = params.get_mut(spec.name)
        {
            normalize_decimal(text);
        }
        if zone.is_utc() || spec.field_type != FieldType::DateTime {
            continue;
        }
        let Some(text) = params.get(spec.name) else {
            continue;
        };
        let kept = stored
            .and_then(|r| r.get(spec.name))
            .and_then(serde_json::Value::as_i64)
            .filter(|epoch| zone.format_input(*epoch) == text.trim());
        let epoch = match (kept, zone.read_local(text)) {
            (Some(epoch), _) => epoch,
            (None, Some(LocalTime::At(epoch))) => epoch,
            (None, Some(_)) => {
                errors.add_keyed(
                    spec.name,
                    "skipped_local_time",
                    vec![("zone", zone.name().to_string())],
                    format!(
                        "does not exist in {}: the clocks skip this time",
                        zone.name()
                    ),
                );
                continue;
            }
            // Not zone-less (a number, an offset, junk): the changeset decides.
            (None, None) => continue,
        };
        params.insert(spec.name.to_string(), epoch.to_string());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(onrush_core::Error::Validation(errors))
    }
}

/// The label of a column, the one rule of every derived surface (ADR 0017): a `belongs_to`
/// foreign key is named by its relation (`customer_id` of `customer: BelongsTo<Customer>` is
/// "Customer"); any other column is its humanized name ("Unit price"), and a `*_id` column
/// without a relation (an owner) drops the `_id` ("Cashier"). A `#[rush(title)]` wins.
#[cfg(test)]
pub(crate) fn column_label(schema: &ResourceSchema, name: &str) -> String {
    column_label_in(None, schema, name)
}

/// [`column_label`], where the catalogue of `locale` may name the column. The lookup order is:
///
/// 1. `resource_<name>_field_<relation>`, for a `belongs_to` key: the name that the page prints
///    (`category` for `category_id`),
/// 2. `resource_<name>_field_<column>` (see [`crate::copy::resource_key`]),
/// 3. `field_<column>`, one name for every resource (`onrush-field-created-at`),
/// 4. the default of [`column_label`].
pub(crate) fn column_label_in(
    locale: Option<&crate::error::ErrorLocale>,
    schema: &ResourceSchema,
    name: &str,
) -> String {
    let Some(l) = locale else {
        return column_label_default(schema, name);
    };
    let relation = schema
        .relationships
        .iter()
        .find(|r| r.kind == RelKind::BelongsTo && r.foreign_key == Some(name))
        .map(|r| r.name);
    let relation_key =
        relation.map(|r| crate::copy::resource_key(schema.name, &format!("field_{r}")));
    let column_key = crate::copy::resource_key(schema.name, &format!("field_{name}"));
    // The probes report no miss. Only the first key (the name that the page prints) is
    // reported once, when no key gives a name: one development warning for each column.
    relation_key
        .as_deref()
        .and_then(|k| l.try_t(k))
        .or_else(|| l.try_t(&column_key))
        .or_else(|| l.try_t(&format!("field_{name}")))
        .unwrap_or_else(|| {
            l.t(
                relation_key.as_deref().unwrap_or(&column_key),
                &column_label_default(schema, name),
            )
        })
}

fn column_label_default(schema: &ResourceSchema, name: &str) -> String {
    // `#[rush(title = "..")]` wins over the derived names (ADR 0028).
    if let Some(title) = schema.field_title(name) {
        return title.to_string();
    }
    schema
        .relationships
        .iter()
        .find(|r| r.kind == RelKind::BelongsTo && r.foreign_key == Some(name))
        .map_or_else(
            // A key column with no relation (an owner, a claim column): "Cashier id" is
            // "Cashier". The column `id` itself keeps its name.
            || {
                humanize(
                    name.strip_suffix("_id")
                        .filter(|b| !b.is_empty())
                        .unwrap_or(name),
                )
            },
            |r| humanize(r.name),
        )
}

/// The label of an action input: the column rule, and an input with `references = Target` is
/// named by the target (`product_id` is "Product"). With `locale`, the catalogue names a column
/// argument (as on the other pages: it wins over a `title`) and the target of a reference
/// (`resource_<target>_title`). A field of an input struct is not a column: it keeps its own
/// name.
pub(crate) fn input_label(
    locale: Option<&crate::error::ErrorLocale>,
    schema: &ResourceSchema,
    input: &ActionInputField,
) -> String {
    let spec = input.field;
    let target = spec.constraints.iter().find_map(|c| match c {
        Constraint::References(t) => Some(*t),
        _ => None,
    });
    if let (Some(l), InputSource::Column, None) = (locale, input.source, target) {
        return column_label_in(Some(l), schema, spec.name);
    }
    if let Some(title) = spec.title {
        return title.to_string();
    }
    match (target, locale) {
        (Some(t), Some(l)) => l.t(
            &crate::copy::resource_key(t, "title"),
            &crate::crud::singular_label(t),
        ),
        (Some(t), None) => crate::crud::singular_label(t),
        (None, _) => column_label_default(schema, spec.name),
    }
}

fn humanize(name: &str) -> String {
    crate::crud::humanize(name)
}

/// Every schema field a form should offer, in declaration order. A foreign key is offered only
/// when `choices` has its options.
fn form_fields<'c>(
    schema: &'c ResourceSchema,
    choices: &'c Choices,
    plain_fks: bool,
    viewer: &'c onrush_core::Actor,
) -> impl Iterator<Item = &'static FieldSpec> + 'c {
    let foreign_keys: Vec<&'static str> = schema
        .relationships
        .iter()
        .filter(|r| r.kind == RelKind::BelongsTo)
        .filter_map(|r| r.foreign_key)
        .collect();
    schema.fields.iter().filter(move |f| {
        (!foreign_keys.contains(&f.name)
            || choices.get(f.name).is_some()
            // A derived page keeps a `required` key as a plain input: the form must not drop a
            // field that the write needs (ADR 0017).
            || (plain_fks && f.constraints.contains(&Constraint::Required)))
            && !f.constraints.contains(&Constraint::ReadOnly)
            && !schema.is_hidden_in(f.name, onrush_orm::DisplayPage::Form)
            // A viewer who may not read a column may not write it either (ADR 0042).
            && schema.can_read(f.name, viewer)
    })
}

/// [`derive_form_in`] in `UTC`.
#[cfg(test)]
pub(crate) fn derive_form(
    base: Form,
    schema: &ResourceSchema,
    record: Option<&serde_json::Value>,
    params: &BTreeMap<String, String>,
    choices: &Choices,
    plain_fks: bool,
) -> Form {
    derive_form_in(
        base,
        schema,
        record,
        params,
        choices,
        plain_fks,
        &TimeZone::utc(),
        None,
        &onrush_core::Actor::System,
    )
}

/// Build `base` into a form for `schema`. `record` is the serialized record (edit forms);
/// `params` are the submitted values, which win over the record. A date-time shows in `zone`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn derive_form_in(
    mut base: Form,
    schema: &ResourceSchema,
    record: Option<&serde_json::Value>,
    params: &BTreeMap<String, String>,
    choices: &Choices,
    plain_fks: bool,
    zone: &TimeZone,
    locale: Option<&crate::error::ErrorLocale>,
    viewer: &onrush_core::Actor,
) -> Form {
    // A failed submission must keep the original version even if another editor
    // has saved since. Replacing it with a fresh version would defeat the check.
    if let (Some(row), Some(name)) = (record, schema.lock_version)
        && let Some(version) = row.get(name).and_then(serde_json::Value::as_i64)
    {
        base = base.field(
            Field::hidden(name)
                .value(version.to_string())
                .value_from(params),
        );
    }
    // A column that the form leaves out is still named by its title in the error list.
    for display in schema.display {
        if let Some(title) = display.title {
            base = base.field_title(display.name, title);
        }
    }
    let comma = locale.is_some_and(|l| onrush_view::localize::uses_decimal_comma(l.tag()));
    for spec in form_fields(schema, choices, plain_fks, viewer) {
        let stored = record.and_then(|r| r.get(spec.name)).and_then(|v| match v {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
        let label = column_label_in(locale, schema, spec.name);
        let mut selected = None;
        if let Some(search) = choices.search(spec.name) {
            let placeholder = locale
                .map(|l| l.t("onrush-search", "Search"))
                .unwrap_or_else(|| "Search".into());
            base = base.html(crate::choices::search_input(
                &search.url,
                &format!("_rush_find_{}", spec.name),
                &format!("field_{}", spec.name),
                &placeholder,
                &label,
            ));
            selected = search
                .selected
                .as_deref()
                .or_else(|| params.get(spec.name).map(String::as_str));
        }
        let mut field = select_or_field(spec, choices, selected.or(stored.as_deref())).label(label);
        if let Some(text) = spec.description {
            field = field.hint(text);
        } else if choices.get(spec.name).is_none()
            && let Some(rel) = schema
                .relationships
                .iter()
                .find(|r| r.kind == RelKind::BelongsTo && r.foreign_key == Some(spec.name))
        {
            // A key with no list of rows to pick from (ADR 0017).
            let resource = humanize(rel.name).to_lowercase();
            field = field.hint(match locale {
                Some(l) => crate::copy::text(l, "fk_hint", &[("resource", &resource)]),
                None => format!("The key of an existing {resource}."),
            });
        }
        if let Some(value) = record.and_then(|r| r.get(spec.name)) {
            field = prefill(field, spec, value, zone);
        } else if record.is_none()
            && let Some(literal) = spec.constraints.iter().find_map(|c| match c {
                Constraint::Default(literal) => Some(*literal),
                _ => None,
            })
        {
            // A new-record form starts at the declared default. An edit form never does: the
            // record holds the value, and a cleared `Option` must stay cleared.
            field = prefill(field, spec, &literal.to_json(), zone);
        }
        if let Some(value) = selected {
            field = field.value(value);
        }
        base = base.field(decimal_field(field, spec, comma).value_from(params));
    }
    base.default_submit(match locale {
        Some(l) => crate::copy::text(l, "save", &[]),
        None => DEFAULT_SUBMIT.to_string(),
    })
}

/// Apply after prefilling the stored amount and before echoing submitted text.
pub(crate) fn decimal_field(field: Field, spec: &FieldSpec, comma: bool) -> Field {
    if !comma {
        return field;
    }
    match spec.field_type {
        FieldType::Numeric => field.decimal_comma(),
        FieldType::Decimal => field.places(2).decimal_comma(),
        _ => field,
    }
}

/// The input for one column, constraints applied, as a `<select>` of the referenced rows when
/// `choices` has them.
pub(crate) fn field_for_with(spec: &FieldSpec, choices: &Choices) -> Field {
    select_or_field(spec, choices, None)
}

/// [`field_for_with`] for an edit form: `stored` is the key that the record holds now. When the
/// viewer cannot read that row (or it is gone), the select still offers it, labelled by its key,
/// so saving the form unchanged keeps the reference. Without it the browser would submit the
/// blank option, and the update would clear the key or fail as blank. The key is already in the
/// record that the page shows, so the option reveals nothing new.
fn select_or_field(spec: &FieldSpec, choices: &Choices, stored: Option<&str>) -> Field {
    let name = spec.name;
    if let Some(rows) = choices.get(name) {
        let kept = stored.filter(|v| !v.is_empty() && !rows.iter().any(|c| c.value == *v));
        // The blank option comes first: a required field then makes the user pick (the
        // browser's `required`), where a first real row would be submitted untouched.
        let mut field = Field::select(
            name,
            std::iter::once(("", ""))
                .chain(kept.map(|v| (v, v)))
                .chain(rows.iter().map(|c| (c.value.as_str(), c.label.as_str()))),
        );
        if spec.constraints.contains(&Constraint::Required) {
            field = field.required(true);
        }
        return field;
    }
    let has = |c: &Constraint| spec.constraints.contains(c);
    let one_of = spec.constraints.iter().find_map(|c| match c {
        Constraint::OneOf(values) => Some(*values),
        _ => None,
    });
    let required = has(&Constraint::Required);
    let mut field = match spec.field_type {
        FieldType::Bool => Field::checkbox(name),
        FieldType::Integer => Field::number(name),
        FieldType::Float => Field::decimal(name),
        FieldType::Decimal => Field::decimal(name).step("0.01"),
        FieldType::DateTime => Field::datetime_local(name),
        // Text, never a number input: the browser must not round the typed digits.
        FieldType::Numeric => Field::exact_decimal(name),
        FieldType::Uuid => Field::text(name),
        // `Text`, and any scalar a later release adds (`FieldType` is non-exhaustive):
        // a text input always submits something the changeset can read.
        _ => match one_of {
            // The blank option first: an optional column can be cleared (a blank `one_of`
            // is no value), and a required one gets no silent default — the browser's
            // `required` makes the user pick, where a first real option would be submitted
            // untouched.
            Some(values) => Field::select(
                name,
                std::iter::once(("", "")).chain(values.iter().map(|v| (*v, *v))),
            ),
            None if has(&Constraint::Textarea) => Field::textarea(name),
            None if has(&Constraint::Email) => Field::email(name),
            None if has(&Constraint::Url) => Field::url(name),
            None => Field::text(name),
        },
    };
    // `required` on a checkbox is meaningless (an unchecked box submits `false`).
    if required && spec.field_type != FieldType::Bool {
        field = field.required(true);
    }
    for c in spec.constraints {
        field = match (c, spec.field_type) {
            (Constraint::MinLen(n), FieldType::Text) => field.min_length(*n),
            (Constraint::MaxLen(n), FieldType::Text) => field.max_length(*n),
            // Money bounds are minor units; the input's value is major units.
            (Constraint::Min(n), FieldType::Decimal) => field.min(onrush_orm::format_decimal(*n)),
            (Constraint::Max(n), FieldType::Decimal) => field.max(onrush_orm::format_decimal(*n)),
            // A datetime bound is epoch seconds, the input's is a datetime string: the
            // changeset alone enforces it.
            (Constraint::Min(_) | Constraint::Max(_), FieldType::DateTime) => field,
            (Constraint::Scale(n), FieldType::Numeric) => field.places(*n),
            // The input shows no `min` attribute; the pattern reads it to drop the minus sign.
            (Constraint::MinNumeric(m), FieldType::Numeric) => field.min(*m),
            (Constraint::Min(n), FieldType::Integer | FieldType::Float) => field.min(n.to_string()),
            (Constraint::Max(n), FieldType::Integer | FieldType::Float) => field.max(n.to_string()),
            _ => field,
        };
    }
    field
}

/// The input for one action input. A [`Secret`](onrush_core::Secret) is a password field, which
/// never echoes a value; every other input is its column-style field.
pub(crate) fn field_for_input_with(
    schema: &ResourceSchema,
    input: &ActionInputField,
    choices: &Choices,
    locale: Option<&crate::error::ErrorLocale>,
) -> Field {
    if !input.secret {
        return field_for_with(input.field, choices).label(input_label(locale, schema, input));
    }
    let mut field = Field::password(input.field.name);
    if input.field.constraints.contains(&Constraint::Required) {
        field = field.required(true);
    }
    for c in input.field.constraints {
        field = match c {
            Constraint::MinLen(n) => field.min_length(*n),
            Constraint::MaxLen(n) => field.max_length(*n),
            _ => field,
        };
    }
    field
}

/// Pre-fill `field` from the record's serialized column, in the input's own representation. A
/// date-time shows in `zone`.
pub(crate) fn prefill(
    field: Field,
    spec: &FieldSpec,
    value: &serde_json::Value,
    zone: &TimeZone,
) -> Field {
    use serde_json::Value;
    match (spec.field_type, value) {
        (_, Value::Null) => field,
        (FieldType::Bool, Value::Bool(b)) => field.checked(*b),
        (FieldType::DateTime, Value::Number(n)) => match n.as_i64() {
            // Minutes are the input's default granularity; a value with seconds keeps them
            // (and `step="1"`, which the browser needs to accept them), or saving the edit
            // form unchanged would truncate the stored time.
            Some(epoch) => {
                let text = zone.format_input(epoch);
                if text.len() == 19 {
                    field.value(text).step("1")
                } else {
                    field.value(text)
                }
            }
            None => field,
        },
        (FieldType::Decimal, Value::Number(n)) => match n.as_i64() {
            Some(cents) => field.value(onrush_orm::format_decimal(cents)),
            None => field,
        },
        (_, Value::String(s)) => field.value(s.clone()),
        (_, Value::Number(n)) => field.value(n.to_string()),
        _ => field,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_core::error::ValidationErrors;
    use onrush_orm::RelationshipSpec;
    use serde_json::json;

    const MODES: &[&str] = &["draft", "live"];
    const FIELDS: &[FieldSpec] = &[
        FieldSpec::new(
            "title",
            FieldType::Text,
            &[
                Constraint::Required,
                Constraint::MinLen(2),
                Constraint::MaxLen(9),
            ],
        )
        .with_description("Shown in lists."),
        FieldSpec::new("body", FieldType::Text, &[Constraint::Textarea]),
        FieldSpec::new("contact", FieldType::Text, &[Constraint::Email]),
        FieldSpec::new("site", FieldType::Text, &[Constraint::Url]),
        FieldSpec::new("mode", FieldType::Text, &[Constraint::OneOf(MODES)]),
        FieldSpec::new("published", FieldType::Bool, &[]),
        FieldSpec::new(
            "views",
            FieldType::Integer,
            &[Constraint::Min(0), Constraint::Max(99)],
        ),
        FieldSpec::new("ratio", FieldType::Float, &[]),
        FieldSpec::new("price", FieldType::Decimal, &[Constraint::Min(100)]),
        FieldSpec::new("starts_at", FieldType::DateTime, &[Constraint::Min(0)]),
        FieldSpec::new("ref_code", FieldType::Uuid, &[]),
        FieldSpec::new("owner_id", FieldType::Uuid, &[Constraint::Required]),
        FieldSpec::new("locked", FieldType::Text, &[Constraint::ReadOnly]),
    ];
    const RELS: &[RelationshipSpec] = &[RelationshipSpec::new(
        "owner",
        RelKind::BelongsTo,
        "User",
        Some("owner_id"),
    )];
    const SCHEMA: ResourceSchema = ResourceSchema::new("Post")
        .with_fields(FIELDS)
        .with_relationships(RELS);

    fn render(record: Option<serde_json::Value>, params: &[(&str, &str)]) -> String {
        let params = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        derive_form(
            Form::new("/posts").csrf("tok"),
            &SCHEMA,
            record.as_ref(),
            &params,
            &Choices::default(),
            false,
        )
        .render()
        .to_string()
    }

    #[test]
    fn field_kind_table() {
        let html = render(None, &[]);
        for expected in [
            r#"<input type="text" id="field_title" name="title" minlength="2" maxlength="9" required>"#,
            r#"<textarea id="field_body" name="body"></textarea>"#,
            r#"<input type="email" id="field_contact" name="contact">"#,
            r#"<input type="url" id="field_site" name="site">"#,
            r#"<select id="field_mode" name="mode"><option value=""></option><option value="draft">draft</option><option value="live">live</option></select>"#,
            r#"<input type="checkbox" id="field_published" name="published" value="true">"#,
            r#"<input type="number" id="field_views" name="views" min="0" max="99">"#,
            r#"<input type="number" id="field_ratio" name="ratio" step="any">"#,
            r#"<input type="number" id="field_price" name="price" step="0.01" min="1.00">"#,
            r#"<input type="datetime-local" id="field_starts_at" name="starts_at">"#,
            r#"<input type="text" id="field_ref_code" name="ref_code">"#,
        ] {
            assert!(html.contains(expected), "missing {expected}\n{html}");
        }
        assert!(html.contains("<label for=\"field_starts_at\">Starts at</label>"));
        assert!(html.contains(r#"<small class="hint">Shown in lists.</small>"#));
        assert!(html.contains(r#"<button type="submit">Save</button>"#));
    }

    #[test]
    fn only_the_writable_surface_renders() {
        let html = render(None, &[]);
        assert!(
            !html.contains("owner_id"),
            "belongs_to foreign key rendered: {html}"
        );
        assert!(!html.contains("locked"), "readonly rendered: {html}");
        assert!(!html.contains(r#"type="hidden" name="owner_id""#));
    }

    #[test]
    fn failed_edit_keeps_the_submitted_version_even_if_the_record_changed() {
        let schema = SCHEMA.with_lock_version(Some("revision"));
        let html = derive_form(
            Form::new("/posts/1"),
            &schema,
            Some(&json!({"revision": 8})),
            &BTreeMap::from([("revision".into(), "7".into())]),
            &Choices::default(),
            false,
        )
        .render()
        .to_string();
        assert!(html.contains(r#"name="revision" value="7""#), "{html}");
    }

    #[test]
    fn params_prefill_and_win_over_the_record() {
        let record = json!({"title": "Old", "body": "Body", "published": true, "views": 3,
            "price": 1234, "starts_at": 86400, "mode": "live", "locked": "x", "owner_id": "u"});
        let html = render(Some(record), &[("title", "New")]);
        assert!(html.contains(r#"name="title" value="New""#), "{html}");
        assert!(html.contains(">Body</textarea>"), "{html}");
        assert!(html.contains(r#"value="true" checked"#), "{html}");
        assert!(html.contains(r#"value="3""#));
        assert!(html.contains(r#"value="12.34""#));
        assert!(html.contains(r#"value="1970-01-02T00:00""#));
        assert!(html.contains(r#"<option value="live" selected>live</option>"#));
        assert!(!html.contains(r#"value="x""#));
    }

    #[test]
    fn a_new_form_starts_at_the_declared_default_and_an_edit_form_does_not() {
        use onrush_orm::DefaultLit;
        const FIELDS: &[FieldSpec] = &[
            FieldSpec::new(
                "on",
                FieldType::Bool,
                &[Constraint::Default(DefaultLit::Bool(true))],
            ),
            FieldSpec::new(
                "qty",
                FieldType::Integer,
                &[Constraint::Default(DefaultLit::Int(5))],
            ),
            FieldSpec::new(
                "mode",
                FieldType::Text,
                &[
                    Constraint::OneOf(&["draft", "live"]),
                    Constraint::Default(DefaultLit::Text("live")),
                ],
            ),
            FieldSpec::new(
                "cents",
                FieldType::Decimal,
                &[Constraint::Default(DefaultLit::Int(550))],
            ),
        ];
        let schema = ResourceSchema::new("Item").with_fields(FIELDS);
        let draw = |record: Option<serde_json::Value>, params: &[(&str, &str)]| {
            let params = params
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            derive_form(
                Form::new("/items"),
                &schema,
                record.as_ref(),
                &params,
                &Choices::default(),
                false,
            )
            .render()
            .to_string()
        };
        let new = draw(None, &[]);
        assert!(new.contains(r#"value="true" checked"#), "{new}");
        assert!(new.contains(r#"name="qty" value="5""#), "{new}");
        assert!(
            new.contains(r#"<option value="live" selected>live</option>"#),
            "{new}"
        );
        assert!(new.contains(r#"value="5.50""#), "{new}");
        // What the request sent wins over the default.
        let sent = draw(None, &[("qty", "9")]);
        assert!(sent.contains(r#"name="qty" value="9""#), "{sent}");
        // An edit form shows the record: a cleared value does not return to the default.
        let edit = draw(
            Some(json!({"on": false, "qty": null, "mode": "draft", "cents": 100})),
            &[],
        );
        assert!(!edit.contains("checked"), "{edit}");
        assert!(!edit.contains(r#"name="qty" value"#), "{edit}");
        assert!(
            edit.contains(r#"<option value="draft" selected>draft</option>"#),
            "{edit}"
        );
    }

    #[test]
    fn a_datetime_with_seconds_keeps_them_and_steps_by_one() {
        let html = render(Some(json!({"starts_at": 86_430})), &[]);
        assert!(
            html.contains(r#"name="starts_at" value="1970-01-02T00:00:30" step="1">"#),
            "{html}"
        );
        // Whole minutes stay in the input's default shape.
        let html = render(Some(json!({"starts_at": 86_460})), &[]);
        assert!(
            html.contains(r#"name="starts_at" value="1970-01-02T00:01">"#),
            "{html}"
        );
    }

    #[test]
    fn a_date_time_shows_in_the_zone_and_reads_back_in_it() {
        let warsaw = TimeZone::parse("Europe/Warsaw").unwrap();
        let record = json!({"starts_at": 1_783_166_400});
        let html = derive_form_in(
            Form::new("/posts"),
            &SCHEMA,
            Some(&record),
            &BTreeMap::new(),
            &Choices::default(),
            false,
            &warsaw,
            None,
            &onrush_core::Actor::System,
        )
        .render()
        .to_string();
        assert!(
            html.contains(r#"name="starts_at" value="2026-07-04T14:00">"#),
            "{html}"
        );
        let read = |value: &str, stored: Option<&serde_json::Value>, zone: &TimeZone| {
            let mut params = BTreeMap::from([
                ("starts_at".to_string(), value.to_string()),
                ("title".to_string(), "2026-07-04T14:00".to_string()),
            ]);
            localize_fields(&mut params, FIELDS, stored, zone, "en").map(|()| params)
        };
        let p = read("2026-07-04T14:00", None, &warsaw).unwrap();
        assert_eq!(p["starts_at"], "1783166400");
        // A text column that looks like a date-time is not touched.
        assert_eq!(p["title"], "2026-07-04T14:00");
        // A number, an offset and junk pass to the changeset unchanged.
        for kept in [
            "1783166400",
            "2026-07-04T14:00Z",
            "2026-07-04T14:00+02:00",
            "soon",
        ] {
            assert_eq!(read(kept, None, &warsaw).unwrap()["starts_at"], kept);
        }
        // UTC changes nothing: the changeset reads a zone-less value as UTC already.
        assert_eq!(
            read("2026-07-04T14:00", None, &TimeZone::utc()).unwrap()["starts_at"],
            "2026-07-04T14:00"
        );
        // A skipped time is a keyed field error.
        let Err(onrush_core::Error::Validation(e)) = read("2026-03-29T02:30", None, &warsaw) else {
            panic!("a skipped time is a validation error");
        };
        assert!(e.get("starts_at").unwrap()[0].contains("Europe/Warsaw"));
        // The repeated hour: a new value is the earlier instant, an unchanged one keeps the
        // stored (later) instant.
        assert_eq!(
            read("2026-10-25T02:30", None, &warsaw).unwrap()["starts_at"],
            "1792888200"
        );
        let stored = json!({"starts_at": 1_792_891_800});
        assert_eq!(
            read("2026-10-25T02:30", Some(&stored), &warsaw).unwrap()["starts_at"],
            "1792891800"
        );
    }

    #[test]
    fn description_and_values_are_escaped() {
        const F: &[FieldSpec] = &[FieldSpec::new("t", FieldType::Text, &[])
            .with_description(r#""><script>alert(1)</script>"#)];
        let schema = ResourceSchema::new("X").with_fields(F);
        let params = BTreeMap::from([("t".to_string(), r#""><script>x</script>"#.to_string())]);
        let html = derive_form(
            Form::new("/x"),
            &schema,
            None,
            &params,
            &Choices::default(),
            false,
        )
        .render()
        .to_string();
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn errors_render_inline_and_base_above() {
        let mut e = ValidationErrors::new();
        e.add("title", "can't be blank");
        e.add(ValidationErrors::BASE, "nothing changed");
        let html = derive_form(
            Form::new("/x").csrf("t"),
            &SCHEMA,
            None,
            &BTreeMap::new(),
            &Choices::default(),
            false,
        )
        .errors(&e)
        .render()
        .to_string();
        assert!(
            html.contains(r#"<ul class="field-errors"><li>can't be blank</li></ul>"#),
            "{html}"
        );
        assert!(html.contains("form-errors"), "{html}");
        assert!(html.contains("nothing changed"));
    }

    #[test]
    fn a_title_wins_and_hide_form_leaves_the_field_out_and_both_are_escaped() {
        const FIELDS: &[FieldSpec] = &[
            FieldSpec::new("sku", FieldType::Text, &[]),
            FieldSpec::new("note", FieldType::Text, &[]),
            FieldSpec::new("name", FieldType::Text, &[]),
        ];
        const DISPLAY: &[onrush_orm::FieldDisplay] = &[
            onrush_orm::FieldDisplay::new("sku").with_title("SKU <b>"),
            onrush_orm::FieldDisplay::new("note").hidden_in(true, true, true),
        ];
        let schema = ResourceSchema::new("Item")
            .with_fields(FIELDS)
            .with_display(DISPLAY);
        assert_eq!(column_label(&schema, "sku"), "SKU <b>");
        assert_eq!(column_label(&schema, "name"), "Name");
        let html = derive_form(
            Form::new("/items"),
            &schema,
            None,
            &BTreeMap::new(),
            &Choices::default(),
            false,
        )
        .render()
        .to_string();
        assert!(html.contains("SKU &lt;b&gt;"), "{html}");
        assert!(!html.contains("<b>"), "{html}");
        assert!(html.contains(r#"name="name""#), "{html}");
        assert!(!html.contains(r#"name="note""#), "{html}");
    }

    #[test]
    fn a_foreign_key_is_labelled_by_its_relation() {
        assert_eq!(column_label(&SCHEMA, "owner_id"), "Owner");
        assert_eq!(column_label(&SCHEMA, "starts_at"), "Starts at");
    }

    #[test]
    fn a_derived_page_keeps_a_required_key_as_a_plain_input() {
        let derived = |plain| {
            derive_form(
                Form::new("/x"),
                &SCHEMA,
                None,
                &BTreeMap::new(),
                &Choices::default(),
                plain,
            )
            .render()
            .to_string()
        };
        let hand_written = derived(false);
        assert!(!hand_written.contains("owner_id"), "{hand_written}");
        let page = derived(true);
        assert!(page.contains(r#"name="owner_id""#), "{page}");
        assert!(page.contains(">Owner</label>"), "{page}");
        assert!(page.contains("The key of an existing owner."), "{page}");
    }
}
