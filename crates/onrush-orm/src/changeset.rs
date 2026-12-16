//! Changesets: cast, validate, then persist.
//!
//! [`Changeset<R>`] is the typed changeset of app code; [`RawChangeset`] is the untyped core
//! that it wraps.
//!
//! Borrowed wholesale from Ecto and Ash, a changeset is the funnel every write
//! passes through. You *cast* external params into a known set of allowed fields,
//! pile on *validations*, and only if it's valid does [`crate::Repo`] turn it into
//! an `INSERT`/`UPDATE`. Errors accumulate per-field so a form can render all of
//! them at once instead of one-per-roundtrip.
//!
//! ```
//! # use onrush_orm::RawChangeset;
//! # use std::collections::BTreeMap;
//! let mut params = BTreeMap::new();
//! params.insert("title".to_string(), "Hello".to_string());
//! params.insert("ignored".to_string(), "nope".to_string());
//!
//! let cs = RawChangeset::new()
//!     .cast(&params, &["title", "body"])
//!     .validate_required(&["title"])
//!     .validate_length("title", Some(1), Some(140));
//!
//! assert!(cs.is_valid());
//! assert!(cs.changes().contains_key("title"));
//! assert!(!cs.changes().contains_key("ignored")); // dropped by cast allowlist
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;

use onrush_core::error::ValidationErrors;
use onrush_core::{Error, Result};

use crate::field::{
    CastList, FieldList, FieldRef, PutValue, Ranged, ReadValue, Settable, TextLike,
};
use crate::resource::FieldType;
use crate::value::Value;

/// The translation key [`RawChangeset::validate_required`] records for a missing or blank
/// field. Named as a constant because the update relaxation
/// ([`RawChangeset::relax_required_for_update`]) matches on it to tell requiredness apart
/// from every other error kind.
const REQUIRED_BLANK: &str = "blank";

/// An accumulating set of validated changes bound for the database, addressed by column
/// **name**: today's string API.
///
/// This is the untyped core. App code writes the typed [`Changeset<R>`](Changeset), which
/// wraps it and takes field handles. The engine, the derive and the edges keep the raw type,
/// and code that has only a runtime column name (an attachment column that a request chose)
/// reaches it through [`Changeset::from_raw`] and [`Changeset::into_raw`]. A `RawChangeset`
/// in app code is a smell: say why in a comment. A write still goes through the same
/// guards, rules and hook, so the raw type bypasses only the compile-time checks.
#[derive(Clone, Default)]
pub struct RawChangeset {
    changes: BTreeMap<String, Value>,
    errors: ValidationErrors,
    /// Keys whose value came from external request params via [`cast`](Self::cast) —
    /// i.e. mass-assigned. Tracked so the [`Repo`](crate::Repo) can refuse to write a
    /// `#[rush(private)]` field that was mass-assigned (see
    /// [`drop_external_private`](Self::drop_external_private)). A key set with
    /// [`put`](Self::put) is *not* external (it was set server-side, on purpose).
    external: BTreeSet<String>,
    /// On an update, the stored row's values (see [`value`](Self::value)): the hook sees
    /// the record as it will be after the write, not just the fields the client sent.
    current: Option<BTreeMap<String, Value>>,
    /// Non-nullable columns: a `Null` change on one of these is skipped by the update
    /// bridge (blank input keeps the current value), so the merged view reads the stored
    /// value for it.
    keep_on_null: &'static [&'static str],
    /// The resource's `#[rush(private)]` columns, once a write path (or
    /// [`validated`](Self::validated)) has bound the changeset to its resource: `Debug`
    /// prints their changes as `[redacted]` (a hashed password `put` on a create reaches
    /// the hook, which must not log it).
    redact: &'static [&'static str],
    /// Set by [`skipping_validate_hook`](Self::skipping_validate_hook): the action engine
    /// writes this changeset without the resource's `#[rush(validate)]` hook, for a `System`
    /// run only. Every other write path ignores it.
    skip_validate_hook: bool,
    /// Set by [`Changeset::unchanged`]: an action that finds nothing to do. See
    /// [`is_unchanged`](Self::is_unchanged).
    unchanged: bool,
}

impl std::fmt::Debug for RawChangeset {
    /// Redacts the stored row (`current`): it is a copy of a database record, and a
    /// validation hook that logs `{:?}` of its changeset must not print it. Only the
    /// column names are shown. A change to a `#[rush(private)]` column (a `put` hash) is
    /// printed as `[redacted]` once the changeset is bound to its resource.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        struct Changes<'a>(&'a BTreeMap<String, Value>, &'static [&'static str]);
        impl std::fmt::Debug for Changes<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                let mut map = f.debug_map();
                for (k, v) in self.0 {
                    if self.1.contains(&k.as_str()) {
                        map.entry(k, &format_args!("[redacted]"));
                    } else {
                        map.entry(k, v);
                    }
                }
                map.finish()
            }
        }
        let changes = Changes(&self.changes, self.redact);
        let current = self.current.as_ref().map(|c| {
            format!(
                "[redacted; columns: {}]",
                c.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        });
        f.debug_struct("RawChangeset")
            .field("changes", &changes)
            .field("errors", &self.errors)
            .field("external", &self.external)
            .field("current", &current)
            .field("keep_on_null", &self.keep_on_null)
            .finish()
    }
}

impl RawChangeset {
    /// Start an empty changeset.
    pub fn new() -> Self {
        Self::default()
    }

    /// Copy `params` into the changeset, keeping only keys listed in `allowed`.
    ///
    /// This is the security boundary for mass-assignment: anything not in
    /// `allowed` is silently dropped, so a client can never set columns you didn't
    /// opt in (e.g. `is_admin`). Values arrive as strings (form/query style) and
    /// land as [`Value::Text`]; use the `cast_*` helpers for typed coercion.
    ///
    /// `allowed` is any slice of name-like values: plain `&str`s, or the typed
    /// [`FieldRef`] handles the derive generates — note a Rust slice
    /// is homogeneous, so handles of *different field types* can't share one literal;
    /// mix them via [`FieldRef::name`](crate::FieldRef::name)
    /// (`&[Post::TITLE.name(), Post::PUBLISHED.name()]`).
    pub fn cast(mut self, params: &BTreeMap<String, String>, allowed: &[impl AsRef<str>]) -> Self {
        for field in allowed {
            let field = field.as_ref();
            if let Some(v) = params.get(field) {
                self.changes
                    .insert(field.to_string(), Value::Text(v.clone()));
                // Mark as mass-assigned from external input.
                self.external.insert(field.to_string());
            }
        }
        self
    }

    /// Put a single typed change directly, bypassing the string params path.
    /// Useful for server-set fields like timestamps, derived values, or a hashed
    /// password — anything you set deliberately rather than mass-assign. A `put`
    /// value is *not* treated as external, so it's the way to set a
    /// `#[rush(private)]` field (which mass-assignment refuses).
    ///
    /// A `put` also **clears any error previously recorded against the field**: the
    /// value is now present, deliberately and typed, so earlier verdicts about the
    /// params-supplied value no longer apply. This is what makes the server-side-FK
    /// pattern work on a derived changeset (which validates eagerly): in
    /// `Comment::changeset(&params).put(Comment::POST_ID, post.id)` the required FK
    /// was absent from the form params and already flagged "can't be blank" — the
    /// `put` erases that, instead of the create 422ing on a field the handler
    /// explicitly set. Validations run *after* the `put` see the new value as usual.
    ///
    /// The flip side: *every* earlier verdict on the field is dropped — including a
    /// genuine failure like a [`validate_length`](Self::validate_length) recorded before
    /// the `put`. The repo write paths re-check the written values against the
    /// resource's **declared** per-field rules (`min_length`/`max_length`, `min`/`max`,
    /// `email`, `url`, `one_of`), so a `put` value is held to those. That check runs
    /// again after the `#[rush(validate = ..)]` hook, so a value that the hook `put`s is
    /// also held to them (a refusal is a validation error keyed by the field). Anything else (a
    /// `validate_with` you chained earlier) is not re-run, so chain such a validation
    /// **after** the `put`.
    pub fn put(mut self, field: impl Into<String>, value: impl Into<Value>) -> Self {
        let field = field.into();
        self.external.remove(&field); // server-set, not mass-assigned
        self.errors.remove_field(&field);
        self.changes.insert(field, value.into());
        self
    }

    /// Mark a changeset that a **library** action body returns, so that the action engine
    /// writes it without the resource's `#[rush(validate)]` hook. The per-field rules and the
    /// readonly/private guards still apply, as in
    /// [`update_all_skipping_hook`](crate::Query::update_all_skipping_hook).
    ///
    /// `onrush-auth` uses it for its own writes to the app's user (a password reset, an email
    /// confirmation): an app rule must not lock a user out of a reset. The engine honours the
    /// mark when the actor is [`Actor::System`](crate::Actor::System). For another actor it
    /// honours the mark only on an action whose input struct the library flagged
    /// (`onrush-auth`'s `input::RevokeSessions`, which the admin runs as the acting user).
    /// Every other write path (`Repo::update_with`, `ActorRepo`, a user-run app action) ignores
    /// it and runs the hook. Not public API: an app action must not use it.
    #[doc(hidden)]
    pub fn skipping_validate_hook(mut self) -> Self {
        self.skip_validate_hook = true;
        self
    }

    /// Whether [`skipping_validate_hook`](Self::skipping_validate_hook) marked this changeset.
    pub(crate) fn skips_validate_hook(&self) -> bool {
        self.skip_validate_hook
    }

    /// Whether this changeset is the "nothing to do" answer of an action
    /// ([`Changeset::unchanged`]) and still holds no change and no error. A `put` or a
    /// recorded error after `unchanged()` makes it an ordinary changeset again.
    pub(crate) fn is_unchanged(&self) -> bool {
        self.unchanged && self.changes.is_empty() && self.errors.is_empty()
    }

    /// Print the changes to `names` as `[redacted]` in `Debug`: the secret fields of an action
    /// input, which the cast keeps as text until the struct is read.
    pub(crate) fn redacting(mut self, names: &'static [&'static str]) -> Self {
        self.redact = names;
        self
    }

    /// Zero the text of the changes to `names`, then drop them: the cast of an action input
    /// calls it on its own copies of a `Secret` once the struct holds the value.
    pub(crate) fn scrub(&mut self, names: &[&str]) {
        use zeroize::Zeroize;
        for name in names {
            if let Some(Value::Text(mut text)) = self.changes.remove(*name) {
                text.zeroize();
            }
        }
    }

    /// Record a keyed error (a translatable key, no args). Crate-private: the typed-action
    /// engine uses it for a missing declared argument.
    pub(crate) fn add_keyed_error(mut self, field: &str, key: &'static str, message: &str) -> Self {
        self.errors.add_keyed(field, key, vec![], message);
        self
    }

    /// Lay this changeset **over** `base`: `base`'s changes and errors stay, except that every
    /// change here wins (as a server-side `put`: not mass-assigned, and clearing the errors
    /// `base` recorded against that field), and this changeset's own errors are kept. This is
    /// how a typed action's returned changeset is combined with its cast arguments.
    pub(crate) fn layered_over(self, mut base: RawChangeset) -> RawChangeset {
        for (field, value) in self.changes {
            base.external.remove(&field);
            if self.external.contains(&field) {
                base.external.insert(field.clone());
            }
            base.errors.remove_field(&field);
            base.changes.insert(field, value);
        }
        base.errors.absorb_new(&self.errors);
        base
    }

    /// Downgrade this (create-kind) changeset to **update** semantics: drop the
    /// "can't be blank" errors [`validate_required`](Self::validate_required) recorded
    /// for fields with no incoming change. On an update the generated bridges write
    /// only the fields present in the changes, so a required field absent from the
    /// params keeps its current database value — failing the whole update over a
    /// field the client never sent made partial (PATCH-style) updates impossible. A
    /// field *explicitly submitted blank* is a change, so its error stays: an update
    /// still can't blank out a required column.
    ///
    /// Crate-internal: the [`Repo`](crate::Repo)/[`ActorRepo`](crate::ActorRepo)
    /// update paths apply it. Only the requiredness recorded by
    /// [`validate_required`](Self::validate_required) is relaxed. A presence rule
    /// enforced through [`add_error`](Self::add_error)/[`validate_with`](Self::validate_with)
    /// is a custom message the framework can't interpret, so it stays strict on
    /// updates — express requiredness through `validate_required`/`#[rush(required)]`
    /// to get partial-update semantics. Typed casts and length/number validations
    /// only ever apply to fields present in the changes, so they need no relaxing.
    pub(crate) fn relax_required_for_update(mut self) -> Self {
        let absent: Vec<String> = self
            .errors
            .iter()
            .map(|(field, _)| field.clone())
            .filter(|field| !self.changes.contains_key(field))
            .collect();
        for field in absent {
            self.errors
                .retain_keyed(&field, |key| key != Some(REQUIRED_BLANK));
        }
        self
    }

    /// Apply the type cast for a column of `field_type` (the same per-type cast that the
    /// derived changeset and the action-input cast use). A no-op for text and for an absent
    /// field.
    pub(crate) fn cast_field_type(self, field: &str, field_type: FieldType) -> Self {
        match field_type {
            FieldType::DateTime => self.cast_datetime(field),
            FieldType::Decimal => self.cast_decimal(field),
            FieldType::Integer => self.cast_int(field),
            FieldType::Float => self.cast_float(field),
            FieldType::Bool => self.cast_bool(field),
            FieldType::Uuid => self.cast_uuid(field),
            FieldType::Numeric => self.cast_numeric(field),
            _ => self,
        }
    }

    /// Coerce an already-cast text field into an integer, three-valued like
    /// [`cast_bool`](Self::cast_bool):
    ///
    /// - a parseable integer → [`Value::Int`];
    /// - **blank** text → [`Value::Null`] (an empty form input is "no value": `None`
    ///   for an `Option` column, the type default on create for a plain one — run
    ///   [`validate_required`](Self::validate_required) *before* this to make blank
    ///   an error instead);
    /// - anything else → a keyed validation error (`is not a valid integer`), so
    ///   `views=abc` re-renders the form like any other validation failure instead
    ///   of surfacing as a raw `400` from the write bridge.
    ///
    /// No-op if the field isn't present.
    pub fn cast_int(mut self, field: impl AsRef<str>) -> Self {
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.changes.get(field).cloned() {
            if s.trim().is_empty() {
                self.changes.insert(field.to_string(), Value::Null);
            } else {
                match s.trim().parse::<i64>() {
                    Ok(n) => {
                        self.changes.insert(field.to_string(), Value::Int(n));
                    }
                    Err(_) => {
                        self.errors.add_keyed(
                            field,
                            "not_an_integer",
                            vec![],
                            "is not a valid integer",
                        );
                    }
                }
            }
        }
        self
    }

    /// Coerce an already-cast text field into a [`Uuid`](onrush_core::uuid::Uuid), three-valued
    /// like [`cast_int`](Self::cast_int):
    ///
    /// - a value `Uuid::from_str` accepts (hyphenated, simple, braced, urn; any case) →
    ///   [`Value::Uuid`];
    /// - **blank** text → [`Value::Null`] (run [`validate_required`](Self::validate_required)
    ///   first to make blank an error);
    /// - anything else → a keyed validation error (`not_a_uuid`, `is not a valid uuid`).
    ///
    /// No-op if the field isn't present.
    pub fn cast_uuid(self, field: impl AsRef<str>) -> Self {
        self.cast_uuid_if(true, field)
    }

    /// [`cast_uuid`](Self::cast_uuid) when `is_uuid`, otherwise a no-op. Emitted by
    /// `#[derive(Resource)]` for field types it can't classify by spelling (an alias such
    /// as `type ExtId = Uuid;`), passing `FieldTypeOf::FIELD_TYPE == FieldType::Uuid`.
    #[doc(hidden)]
    pub fn cast_uuid_if(mut self, is_uuid: bool, field: impl AsRef<str>) -> Self {
        if !is_uuid {
            return self;
        }
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.changes.get(field).cloned() {
            if s.trim().is_empty() {
                self.changes.insert(field.to_string(), Value::Null);
            } else {
                match s.trim().parse::<onrush_core::uuid::Uuid>() {
                    Ok(u) => {
                        self.changes.insert(field.to_string(), Value::Uuid(u));
                    }
                    Err(_) => {
                        self.errors
                            .add_keyed(field, "not_a_uuid", vec![], "is not a valid uuid");
                    }
                }
            }
        }
        self
    }

    /// Coerce an already-cast text field into a boolean, three-valued:
    ///
    /// - a recognized truthy/falsy token (`true`/`false`/`1`/`0`/`on`/`off`/`yes`/`no`/…,
    ///   case-insensitive) → [`Value::Bool`];
    /// - **blank** text → [`Value::Null`] (the "no value" third state, for nullable columns);
    /// - anything else → a validation error, rather than silently becoming `false`.
    ///
    /// No-op if the field isn't present (an unchecked HTML checkbox sends nothing, so the
    /// bridge supplies the column default rather than this seeing a value).
    pub fn cast_bool(mut self, field: impl AsRef<str>) -> Self {
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.changes.get(field).cloned() {
            if s.trim().is_empty() {
                self.changes.insert(field.to_string(), Value::Null);
            } else if let Some(b) = crate::value::parse_bool(&s) {
                self.changes.insert(field.to_string(), Value::Bool(b));
            } else {
                self.errors
                    .add_keyed(field, "not_a_boolean", vec![], "is not a valid boolean");
            }
        }
        self
    }

    /// Coerce an already-cast text field into a **Unix-epoch-seconds** integer —
    /// the `#[rush(datetime)]` cast. Three-valued like [`cast_int`](Self::cast_int)
    /// (blank → [`Value::Null`], junk → a keyed validation error), and accepts the
    /// three shapes a datetime reaches a server as:
    ///
    /// - `YYYY-MM-DD` (an `<input type="date">`) → that day's **UTC midnight**;
    /// - `YYYY-MM-DDTHH:MM` / `…:SS` (an `<input type="datetime-local">`) →
    ///   interpreted as **UTC** (the framework stores UTC; render in the viewer's
    ///   zone at display time);
    /// - a plain integer → taken as epoch seconds verbatim (API clients).
    pub fn cast_datetime(mut self, field: impl AsRef<str>) -> Self {
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.changes.get(field).cloned() {
            let s = s.trim();
            if s.is_empty() {
                self.changes.insert(field.to_string(), Value::Null);
            } else if let Some(epoch) = parse_datetime_utc(s) {
                self.changes.insert(field.to_string(), Value::Int(epoch));
            } else {
                self.errors
                    .add_keyed(field, "not_a_datetime", vec![], "is not a valid date/time");
            }
        }
        self
    }

    /// Coerce an already-cast text field into a fixed-point **minor-units** integer
    /// (cents) — the `#[rush(decimal)]` cast, the exact-money path that keeps `f64`
    /// (and its rounding drift) out of amounts. `"12.34"` → `1234`, `"12"` →
    /// `1200`, `"-0.05"` → `-5`; more than two decimal places is a validation
    /// error, **not** a silent rounding (`"1.005"` is a client mistake or a
    /// currency this convention doesn't fit — either way, say so). Blank → `Null`,
    /// junk → a keyed validation error; no-op if the field isn't present.
    pub fn cast_decimal(mut self, field: impl AsRef<str>) -> Self {
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.changes.get(field).cloned() {
            let s = s.trim();
            if s.is_empty() {
                self.changes.insert(field.to_string(), Value::Null);
            } else if let Some(cents) = parse_decimal_hundredths(s) {
                self.changes.insert(field.to_string(), Value::Int(cents));
            } else if decimal_has_excess_scale(s) {
                self.errors.add_keyed(
                    field,
                    "too_many_decimals",
                    vec![],
                    "has more than two decimal places",
                );
            } else {
                self.errors
                    .add_keyed(field, "not_a_decimal", vec![], "is not a valid amount");
            }
        }
        self
    }

    /// Coerce an already-cast text field into an exact [`Decimal`](onrush_core::Decimal) —
    /// the cast of a `price: Decimal` column. Three-valued like [`cast_int`](Self::cast_int):
    /// parseable → [`Value::Decimal`], blank → [`Value::Null`], anything else → a keyed
    /// validation error (`not_a_decimal`). The text is parsed digit by digit, never through
    /// `f64`, and keeps its scale (`"1.50"` stays `1.50`). More than 28 decimal places or
    /// more than 96 bits of digits is the same error: onrush never rounds. No-op if the
    /// field isn't present.
    pub fn cast_numeric(self, field: impl AsRef<str>) -> Self {
        self.cast_numeric_if(true, field)
    }

    /// [`cast_numeric`](Self::cast_numeric) when `is_numeric`, otherwise a no-op. Emitted by
    /// `#[derive(Resource)]` keyed on `FieldTypeOf::FIELD_TYPE == FieldType::Numeric`.
    #[doc(hidden)]
    pub fn cast_numeric_if(mut self, is_numeric: bool, field: impl AsRef<str>) -> Self {
        if !is_numeric {
            return self;
        }
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.changes.get(field).cloned() {
            if s.trim().is_empty() {
                self.changes.insert(field.to_string(), Value::Null);
            } else if let Some(d) = crate::value::parse_decimal_exact(&s) {
                self.changes.insert(field.to_string(), Value::Decimal(d));
            } else {
                self.errors.add_keyed(
                    field,
                    "not_a_decimal",
                    vec![],
                    "is not a valid decimal number",
                );
            }
        }
        self
    }

    /// Coerce an already-cast text field into a float — same three-valued contract
    /// as [`cast_int`](Self::cast_int): parseable → [`Value::Float`], blank →
    /// [`Value::Null`], anything else → a keyed validation error. No-op if the
    /// field isn't present.
    pub fn cast_float(mut self, field: impl AsRef<str>) -> Self {
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.changes.get(field).cloned() {
            if s.trim().is_empty() {
                self.changes.insert(field.to_string(), Value::Null);
            } else {
                match s.trim().parse::<f64>() {
                    Ok(x) => {
                        self.changes.insert(field.to_string(), Value::Float(x));
                    }
                    Err(_) => {
                        self.errors.add_keyed(
                            field,
                            "not_a_number",
                            vec![],
                            "is not a valid number",
                        );
                    }
                }
            }
        }
        self
    }

    /// The change for `field` if it counts as *present* — not absent, not
    /// [`Value::Null`], and not blank text — or `None` otherwise. Shared by
    /// [`validate_required`](Self::validate_required) and
    /// [`validate_confirmation`](Self::validate_confirmation) so "present" means
    /// the same thing everywhere a field is required to have a real value.
    fn present_value(&self, field: &str) -> Option<&Value> {
        match self.value(field) {
            None | Some(Value::Null) => None,
            Some(Value::Text(s)) if s.trim().is_empty() => None,
            Some(v) => Some(v),
        }
    }

    /// Require that each named field is present and non-blank. Like
    /// [`cast`](Self::cast), `fields` accepts `&str`s or same-typed
    /// [`FieldRef`] handles.
    pub fn validate_required(mut self, fields: &[impl AsRef<str>]) -> Self {
        for field in fields {
            let field = field.as_ref();
            if self.present_value(field).is_none() {
                self.errors
                    .add_keyed(field, REQUIRED_BLANK, vec![], "can't be blank");
            }
        }
        self
    }

    /// Constrain the **character** length of a text field — what a human is told
    /// ("max 10 characters") and what they'd count by eye. `min`/`max` are inclusive
    /// bounds; pass `None` to skip a side. No-op for absent or non-text fields.
    ///
    /// This counts Unicode scalar values, not bytes: ten `é` is 10 here, not the 20
    /// bytes it takes UTF-8-encoded. That's correct for a user-facing limit, but it
    /// means passing this check doesn't guarantee the text fits a **byte**-limited
    /// database column (`VARCHAR(n)`, a byte-limited index) — use
    /// [`validate_byte_length`](Self::validate_byte_length) for that.
    pub fn validate_length(
        mut self,
        field: impl AsRef<str>,
        min: Option<usize>,
        max: Option<usize>,
    ) -> Self {
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.value(field).cloned() {
            let len = s.chars().count();
            if let Some(min) = min
                && len < min
            {
                self.errors.add_keyed(
                    field,
                    "too_short",
                    vec![("count", min.to_string())],
                    format!("should be at least {min} character(s)"),
                );
            }
            if let Some(max) = max
                && len > max
            {
                self.errors.add_keyed(
                    field,
                    "too_long",
                    vec![("count", max.to_string())],
                    format!("should be at most {max} character(s)"),
                );
            }
        }
        self
    }

    /// Constrain the **byte** length of a text field — what a storage layer counts:
    /// a `VARCHAR(n)` column or a byte-limited index. `min`/`max` are inclusive
    /// bounds; pass `None` to skip a side. No-op for absent or non-text fields.
    ///
    /// Ten `é` is 10 characters but 20 UTF-8 bytes, so text that passes
    /// [`validate_length`](Self::validate_length) can still overflow a byte-limited
    /// column. Use this one when the limit you're matching is a database/storage
    /// constraint, not a count a person would recognize.
    pub fn validate_byte_length(
        mut self,
        field: impl AsRef<str>,
        min: Option<usize>,
        max: Option<usize>,
    ) -> Self {
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.value(field).cloned() {
            let len = s.len();
            if let Some(min) = min
                && len < min
            {
                self.errors.add_keyed(
                    field,
                    "too_short_bytes",
                    vec![("count", min.to_string())],
                    format!("should be at least {min} byte(s)"),
                );
            }
            if let Some(max) = max
                && len > max
            {
                self.errors.add_keyed(
                    field,
                    "too_long_bytes",
                    vec![("count", max.to_string())],
                    format!("should be at most {max} byte(s)"),
                );
            }
        }
        self
    }

    /// Constrain an integer field to `[min, max]` (inclusive, each optional).
    ///
    /// Works whether or not the field was already coerced with [`cast_int`](Self::cast_int):
    /// a `Value::Text` that parses as an integer is checked too (so range validation
    /// never silently no-ops just because casting was forgotten). No-op only for
    /// absent fields or text that isn't a number.
    pub fn validate_number(
        mut self,
        field: impl AsRef<str>,
        min: Option<i64>,
        max: Option<i64>,
    ) -> Self {
        let field = field.as_ref();
        let value = match self.value(field) {
            Some(&Value::Int(n)) => Some(n),
            Some(Value::Text(s)) => s.trim().parse::<i64>().ok(),
            _ => None,
        };
        if let Some(n) = value {
            if let Some(min) = min
                && n < min
            {
                self.errors.add_keyed(
                    field,
                    "number_too_small",
                    vec![("min", min.to_string())],
                    format!("must be greater than or equal to {min}"),
                );
            }
            if let Some(max) = max
                && n > max
            {
                self.errors.add_keyed(
                    field,
                    "number_too_large",
                    vec![("max", max.to_string())],
                    format!("must be less than or equal to {max}"),
                );
            }
        }
        self
    }

    /// Constrain an exact-decimal field to `[min, max]` (inclusive, each optional). The
    /// decimal analogue of [`validate_number`](Self::validate_number): it reads a
    /// [`Value::Decimal`], an integer, or decimal text, and compares exactly, scale aside
    /// (`0.010` equals `0.01`). No-op for an absent or non-numeric field (the cast already
    /// recorded that error). The derive and the typed `validate_number` of a `Decimal`
    /// field call it.
    pub fn validate_decimal_range(
        mut self,
        field: impl AsRef<str>,
        min: Option<onrush_core::Decimal>,
        max: Option<onrush_core::Decimal>,
    ) -> Self {
        use onrush_core::Decimal;
        let field = field.as_ref();
        let value = match self.value(field) {
            Some(&Value::Decimal(d)) => Some(d),
            Some(&Value::Int(n)) => Some(Decimal::from(n)),
            Some(Value::Text(s)) => crate::value::parse_decimal_exact(s),
            _ => None,
        };
        if let Some(d) = value {
            if let Some(min) = min
                && d < min
            {
                self.errors.add_keyed(
                    field,
                    "number_too_small",
                    vec![("min", min.to_string())],
                    format!("must be greater than or equal to {min}"),
                );
            }
            if let Some(max) = max
                && d > max
            {
                self.errors.add_keyed(
                    field,
                    "number_too_large",
                    vec![("max", max.to_string())],
                    format!("must be less than or equal to {max}"),
                );
            }
        }
        self
    }

    /// Fix the decimal places of an exact-decimal field (`#[rush(scale = N)]`). A value with
    /// at most `places` significant places is padded to exactly `places` (`2.2` becomes `2.20`,
    /// `1.500` becomes `1.50`). A value with more is a keyed error (`too_many_decimals`):
    /// onrush never rounds a stored amount. It reads a [`Value::Decimal`] or an integer, and
    /// no-ops for an absent, `NULL` or non-numeric field (the cast already recorded that
    /// error). Running it again changes nothing.
    pub fn validate_decimal_scale(mut self, field: impl AsRef<str>, places: u32) -> Self {
        use onrush_core::Decimal;
        let field = field.as_ref();
        let value = match self.changes.get(field) {
            Some(&Value::Decimal(d)) => d,
            Some(&Value::Int(n)) => Decimal::from(n),
            _ => return self,
        };
        match crate::fit_scale(value, places) {
            Some(fitted) => {
                self.changes
                    .insert(field.to_string(), Value::Decimal(fitted));
            }
            None if value.normalize().scale() > places => {
                self.errors.add_keyed(
                    field,
                    "too_many_decimals",
                    vec![("places", places.to_string())],
                    if places == 0 {
                        "must be a whole number".to_string()
                    } else {
                        format!("has more than {places} decimal places")
                    },
                );
            }
            // The value has few places, but padding it would pass the 96-bit range.
            None => {
                self.errors.add_keyed(
                    field,
                    "number_too_large",
                    vec![("places", places.to_string())],
                    format!("is too large to keep {places} decimal places"),
                );
            }
        }
        self
    }

    /// Constrain a floating-point field to `[min, max]` (inclusive, each optional).
    ///
    /// The float analogue of [`validate_number`](Self::validate_number): it accepts a
    /// `Value::Float`, an integer that widens to one, or numeric text — so a `f64` field
    /// with `#[rush(min = …, max = …)]` is range-checked as a float (e.g. `"4.5"` passes)
    /// instead of being wrongly rejected as a non-integer. No-op for absent or
    /// non-numeric fields.
    pub fn validate_number_f64(
        mut self,
        field: impl AsRef<str>,
        min: Option<f64>,
        max: Option<f64>,
    ) -> Self {
        let field = field.as_ref();
        let value = match self.value(field) {
            Some(&Value::Float(x)) => Some(x),
            Some(&Value::Int(n)) => Some(n as f64),
            Some(Value::Text(s)) => s.trim().parse::<f64>().ok(),
            _ => None,
        };
        if let Some(x) = value {
            // Reject NaN/±inf up front: any `<`/`>` comparison with NaN is false, so a
            // non-finite value would otherwise slip past the range check entirely.
            if !x.is_finite() {
                self.errors
                    .add_keyed(field, "not_finite", vec![], "must be a finite number");
            } else {
                if let Some(min) = min
                    && x < min
                {
                    self.errors.add_keyed(
                        field,
                        "number_too_small",
                        vec![("min", min.to_string())],
                        format!("must be greater than or equal to {min}"),
                    );
                }
                if let Some(max) = max
                    && x > max
                {
                    self.errors.add_keyed(
                        field,
                        "number_too_large",
                        vec![("max", max.to_string())],
                        format!("must be less than or equal to {max}"),
                    );
                }
            }
        }
        self
    }

    /// Validate that a text field is an absolute `http`/`https` URL with a host
    /// (`https://example.com/a?b=c`). Intentionally permissive — the scheme (any case),
    /// `//`, a non-empty host, no whitespace or control characters anywhere — not a full
    /// RFC 3986 parse: host and path syntax are not checked, and userinfo
    /// (`https://user@host`) is accepted. Every other scheme (`javascript:`, `data:`) is
    /// rejected, so a passing value is safe in an autoescaped `href`. A blank value is
    /// invalid; `#[rush(url)]` skips blank input (requiredness is `required`'s job).
    pub fn validate_url(mut self, field: impl AsRef<str>) -> Self {
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.value(field).cloned() {
            let ok = ["http://", "https://"]
                .iter()
                .find_map(|scheme| {
                    s.get(..scheme.len())
                        .filter(|p| p.eq_ignore_ascii_case(scheme))
                        .map(|_| &s[scheme.len()..])
                })
                .is_some_and(|rest| {
                    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
                    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
                    !host.is_empty()
                        && !host.starts_with(':')
                        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
                });
            if !ok {
                self.errors
                    .add_keyed(field, "invalid_url", vec![], "must be a valid URL");
            }
        }
        self
    }

    /// Validate that a text field is exactly one of `allowed` (case-sensitive). Backs
    /// `#[rush(one_of = [..])]`, which skips blank input (requiredness is `required`'s
    /// job).
    pub fn validate_one_of(mut self, field: impl AsRef<str>, allowed: &[&str]) -> Self {
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.value(field).cloned()
            && !allowed.contains(&s.as_str())
        {
            self.errors.add_keyed(
                field,
                "inclusion",
                vec![("allowed", allowed.join(", "))],
                format!("must be one of: {}", allowed.join(", ")),
            );
        }
        self
    }

    /// Validate that a text field looks like an email address. Intentionally
    /// permissive (one `@`, a dot in the domain, no whitespace or control characters) —
    /// strict RFC checking belongs at confirmation time, not on every form submit.
    /// `#[rush(email)]` skips blank input (requiredness is `required`'s job).
    pub fn validate_email(mut self, field: impl AsRef<str>) -> Self {
        let field = field.as_ref();
        if let Some(Value::Text(s)) = self.value(field).cloned() {
            let ok = match s.split_once('@') {
                // No whitespace/control characters: `a@b.com\r\nBcc: …` must not pass
                // into a mail header.
                Some(_) if s.chars().any(|c| c.is_whitespace() || c.is_control()) => false,
                Some((local, domain)) => {
                    !local.is_empty()
                        // Exactly one `@`: `split_once` keeps only the first, so a second
                        // would otherwise hide in `domain` (e.g. `a@@b.com` passing).
                        && !domain.contains('@')
                        && domain.contains('.')
                        && !domain.starts_with('.')
                        && !domain.ends_with('.')
                        // No empty domain labels (`a@b..com`).
                        && !domain.contains("..")
                }
                None => false,
            };
            if !ok {
                self.errors
                    .add_keyed(field, "invalid_email", vec![], "must be a valid email");
            }
        }
        self
    }

    /// Confirm that two fields match (e.g. `password` and `password_confirmation`).
    ///
    /// Both must be present: a comparison against an absent
    /// field is not a pass, even though `None == None` in the `Option` these are
    /// read through — two blank fields don't "match" any more than one blank field
    /// matches a filled one. And the match itself is by rendered value, not by
    /// `Value` variant: a prior `cast_int` on one field but not the other would
    /// otherwise compare `Int(1)` against `Text("1")` and call equal input a mismatch.
    ///
    /// Note where that leaves the comparison: it runs *after* any cast, so the cast's
    /// own normalization is inside the match. `cast_int` on one side turns `"007"` into
    /// `7`, which then matches a plain `"7"` on the other. That is not new — casting
    /// both sides always did it — but it is worth knowing before reaching for this on a
    /// field where the literal characters matter.
    pub fn validate_confirmation(
        mut self,
        field: impl AsRef<str>,
        confirmation: impl AsRef<str>,
    ) -> Self {
        let confirmation = confirmation.as_ref();
        let matches = match (
            self.present_value(field.as_ref()),
            self.present_value(confirmation),
        ) {
            (Some(a), Some(b)) => a.to_display_string() == b.to_display_string(),
            _ => false,
        };
        if !matches {
            self.errors.add_keyed(
                confirmation,
                "confirmation_mismatch",
                vec![],
                "does not match",
            );
        }
        self
    }

    /// Run an arbitrary predicate, recording `message` against `field` on failure.
    /// The closure receives [`value`](Self::value) for `field`: the change, or — inside
    /// the validation hook on an update — the stored value when the field wasn't sent;
    /// `None` when neither exists.
    pub fn validate_with<F>(mut self, field: impl AsRef<str>, message: &str, predicate: F) -> Self
    where
        F: FnOnce(Option<&Value>) -> bool,
    {
        let field = field.as_ref();
        if !predicate(self.value(field)) {
            self.errors.add(field.to_string(), message.to_string());
        }
        self
    }

    /// Record a custom error against a field without a predicate (for cross-field
    /// or external checks).
    pub fn add_error(mut self, field: impl Into<String>, message: impl Into<String>) -> Self {
        self.errors.add(field.into(), message.into());
        self
    }

    /// [`add_error`](Self::add_error) with a translatable message (see
    /// [`MessageKey`](onrush_core::error::MessageKey)).
    pub fn add_message(
        mut self,
        field: impl Into<String>,
        message: onrush_core::error::MessageKey,
    ) -> Self {
        self.errors.add_message(field.into(), message);
        self
    }

    /// Drop any `private` field that was **mass-assigned** (set via [`cast`](Self::cast)
    /// from request params), so it can't be written through the public input surface.
    ///
    /// This is the mass-assignment boundary for `#[rush(private)]` columns (password
    /// hashes, tokens). A private field set deliberately with [`put`](Self::put) is kept;
    /// one that arrived in external params is silently dropped — exactly like a column
    /// left out of a `cast` allowlist. [`Repo`](crate::Repo) calls this with the
    /// resource's private fields before every write, so even a hand-built changeset (via
    /// `create_with`/`update_with`) that mistakenly casts a private field can't set it.
    pub fn drop_external_private(mut self, private: &[&str]) -> Self {
        for &field in private {
            if self.external.remove(field) {
                self.changes.remove(field);
            }
        }
        self
    }

    /// The repo write paths' mass-assignment boundary: drop every mass-assigned
    /// ([`cast`](Self::cast)) key that names a `#[rush(private)]`, `#[rush(readonly)]`,
    /// `#[rush(actor)]` (owner) or `#[rush(attachment)]` column of `R`, so a hand-built
    /// `cast` allowlist that names one can't write it — only [`put`](Self::put) can.
    pub(crate) fn drop_external_guarded<R: crate::Resource>(self) -> Self {
        let schema = R::resource_schema();
        let readonly: Vec<&str> = schema
            .queryable_fields
            .iter()
            .filter(|f| f.constraints.contains(&crate::Constraint::ReadOnly))
            .map(|f| f.name)
            .collect();
        // The owner column and the attachment columns are server-set too: the repo stamps
        // the owner from the actor, and the upload helper writes the storage key.
        let mut server_set: Vec<&str> = R::attachment_fields().to_vec();
        server_set.extend(R::owner_field());
        self.drop_external_private(schema.private)
            .drop_external_private(&readonly)
            .drop_external_private(&server_set)
    }

    /// Run `validate` unless `field`'s change is blank text. The derive wraps the format
    /// rules (`email`, `url`, `one_of`) in it so an optional field left empty in a form is
    /// not a format error, and a required one reports only "can't be blank". Not public
    /// API.
    #[doc(hidden)]
    pub fn unless_blank(self, field: &str, validate: impl FnOnce(Self) -> Self) -> Self {
        match self.changes.get(field) {
            Some(Value::Text(s)) if s.trim().is_empty() => self,
            _ => validate(self),
        }
    }

    /// The resource's validation hook (`#[rush(validate = path::to::fn)]`), if any, run
    /// over this changeset. Crate-private: the write paths call it through
    /// [`finish_create`](Self::finish_create)/[`finish_update`](Self::finish_update).
    fn run_resource_hook<R: crate::Resource>(self) -> Self {
        match R::RUSH_VALIDATE {
            Some((_, hook)) => {
                let mut hooked = hook(self);
                // The hook may `put` a field, and `put` clears the errors recorded against
                // it. Judge the final values against the declared per-field rules again, so
                // a hook cannot write a value that the rules refuse. The stored row is set
                // aside: only the values being written are judged, as before the hook.
                let stored = hooked.current.take();
                let mut hooked = hooked.run_field_rules::<R>();
                hooked.current = stored;
                hooked
            }
            None => self,
        }
    }

    /// A **dry preview** of what the write path will judge: this changeset with `R`'s
    /// declared per-field rules re-checked (as the write paths do, so a hand-built
    /// changeset previews them too; never doubled) and its `#[rush(validate = …)]` hook
    /// run over it, so a form can show the cross-field errors before saving
    /// (`Post::changeset(&params).validated()`). The write paths
    /// (`create`/`update`/`create_with`/`update_with`) run the hook themselves, **exactly
    /// once**, so don't call this before handing the changeset to them — it would run the
    /// hook twice and double its errors.
    ///
    /// The preview has no stored row. On a create that is the whole story; on an
    /// **update** the hook sees only what was sent, so a rule that reads a field the
    /// client left out judges it as absent — the real update judges the stored value.
    pub fn validated<R: crate::Resource>(self) -> Self {
        self.run_field_rules::<R>().run_resource_hook::<R>()
    }

    /// `R`'s declared per-field rules (`min_length`/`max_length`, `min`/`max`, `email`,
    /// `url`, `one_of`) re-run over the values being written, so they hold on a
    /// hand-built changeset (`Changeset::new().cast(..)`, a `put` value) as they do on the
    /// derived one. Only messages not yet recorded are added: a changeset built by the
    /// derived `changeset` has already been through these rules, and nothing is doubled.
    /// Runs before the stored row is attached, so it judges what is written, never a
    /// stored value the write leaves alone.
    fn run_field_rules<R: crate::Resource>(mut self) -> Self {
        self.redact = R::resource_schema().private;
        let had = std::mem::take(&mut self.errors);
        let mut checked = R::rush_validate_fields(self);
        let found = std::mem::replace(&mut checked.errors, had);
        checked.errors.absorb_new(&found);
        checked
    }

    /// The one finisher every **create** path calls (`Repo`/`TxRepo`/`ActorRepo`,
    /// `create`/`create_with`), in order: the mass-assignment guard, the
    /// `#[rush(default = ..)]` fill, the per-field rules over the values written, then the hook.
    pub(crate) fn finish_create<R: crate::Resource>(self) -> Self {
        // The guard runs first: a cast value on a `readonly` column is dropped, and then the
        // column takes its default (not the zero of its type).
        self.drop_external_guarded::<R>()
            .apply_create_defaults::<R>()
            .require_on_create::<R>()
            .run_field_rules::<R>()
            .run_resource_hook::<R>()
            // The hook's `put` clears the errors of its field: a blank `put` must not hide
            // the presence rule. A field with an error keeps it (no double).
            .require_on_create::<R>()
    }

    /// Fill each `#[rush(default = ..)]` column that the request left out, so the field rules
    /// and the hook judge the row as it will be written. A column counts as left out when:
    ///
    /// - its key is absent. This also clears the "can't be blank" that `required` recorded for
    ///   it, because the default is the value; or
    /// - it holds `null` on a non-`Option` column and no error is recorded against it (a blank
    ///   number input casts to `null`). A blank value that `required` refused keeps its error.
    ///
    /// A text value, even `""`, is a value: it stays. The fill goes through [`put`](Self::put),
    /// so it is a server-side value and never mass-assigned input.
    fn apply_create_defaults<R: crate::Resource>(mut self) -> Self {
        for default in R::rush_defaults() {
            let fill = match self.changes.get(default.field) {
                None => true,
                Some(Value::Null) => !default.nullable && self.errors.get(default.field).is_none(),
                Some(_) => false,
            };
            if fill {
                self = self.put(default.field, default.literal.to_value());
            }
        }
        self
    }

    /// Refuse a create that leaves out a `#[rush(required)]` column. The derived `changeset`
    /// records "can't be blank" itself. A hand-built changeset (`create_with`) has not been
    /// through it, and without this the column would take the zero of its type (`""`, which
    /// can break an `one_of` rule). A column with a `default` is filled before this runs. A
    /// field that already has an error keeps it. It runs again after the hook.
    fn require_on_create<R: crate::Resource>(mut self) -> Self {
        for field in R::rush_required() {
            if self.errors.get(field).is_none() && self.present_value(field).is_none() {
                self.errors
                    .add_keyed(*field, REQUIRED_BLANK, vec![], "can't be blank");
            }
        }
        self
    }

    /// The one finisher every **update** path calls, in order: the mass-assignment guard;
    /// the per-field rules over the values written; the stored row (`current`, loaded by the caller — `None` for a resource without a
    /// hook); the requiredness relaxation for fields the client did not send; then the
    /// hook, which therefore sees the merged record and whose own `validate_required`
    /// is not relaxed away.
    pub(crate) fn finish_update<R: crate::Resource>(
        mut self,
        current: Option<BTreeMap<String, Value>>,
    ) -> Self {
        self = self.drop_external_guarded::<R>().run_field_rules::<R>();
        if let Some(current) = current {
            self.current = Some(current);
            self.keep_on_null = R::rush_keep_on_null();
        }
        self.relax_required_for_update().run_resource_hook::<R>()
    }

    /// The finisher for a bulk write (`update_all`): the guard, the relaxation, and the
    /// per-field rules re-run over the values being written. No hook (no single row). The
    /// action engine also uses it for a changeset marked
    /// [`skipping_validate_hook`](Self::skipping_validate_hook) when it honours the mark.
    pub(crate) fn finish_bulk<R: crate::Resource>(self) -> Self {
        self.drop_external_guarded::<R>()
            .run_field_rules::<R>()
            .relax_required_for_update()
    }

    /// The value `field` will have once this changeset is written: the received change
    /// when there is one, otherwise — on an update, inside the validation hook — the
    /// stored value. `None` when the field is neither received nor stored (a create that
    /// didn't send it). The built-in `validate_*` helpers read this same view.
    pub fn value(&self, field: impl AsRef<str>) -> Option<&Value> {
        let field = field.as_ref();
        let stored = self.current.as_ref().and_then(|c| c.get(field));
        match self.changes.get(field) {
            // Blank input on a non-nullable column is skipped by the update bridge: the
            // stored value is what stays.
            Some(Value::Null) if stored.is_some() && self.keep_on_null.contains(&field) => stored,
            Some(v) => Some(v),
            None => stored,
        }
    }

    /// The change for `field` when it came from client input (`cast`), not from a `put`:
    /// what the reference check of an actor's write judges (ADR 0015).
    pub(crate) fn external_value(&self, field: &str) -> Option<&Value> {
        if self.external.contains(field) {
            self.changes.get(field)
        } else {
            None
        }
    }

    /// The change **received** for `field`, ignoring stored values; `None` when the field
    /// was not sent.
    pub fn change(&self, field: impl AsRef<str>) -> Option<&Value> {
        self.changes.get(field.as_ref())
    }

    /// [`value`](Self::value) when it is text; `None` when absent or not text.
    pub fn text(&self, field: impl AsRef<str>) -> Option<&str> {
        match self.value(field) {
            Some(Value::Text(s)) => Some(s),
            _ => None,
        }
    }

    /// [`value`](Self::value) when it is an integer — after a `cast_int`, which the derived
    /// changeset applies to `i64` columns; `None` when absent or not an integer.
    pub fn int(&self, field: impl AsRef<str>) -> Option<i64> {
        match self.value(field) {
            Some(Value::Int(n)) => Some(*n),
            _ => None,
        }
    }

    /// [`value`](Self::value) when it is a float (after a `cast_float`); `None` when
    /// absent or not a float.
    pub fn float(&self, field: impl AsRef<str>) -> Option<f64> {
        match self.value(field) {
            Some(Value::Float(x)) => Some(*x),
            _ => None,
        }
    }

    /// [`value`](Self::value) when it is an exact decimal (after a `cast_numeric`, or a
    /// `put` of a `Decimal`); `None` when absent or not a decimal. Reads the merged view like
    /// the other accessors, so a `validate` hook can compare `ends > starts` exactly.
    pub fn decimal(&self, field: impl AsRef<str>) -> Option<onrush_core::Decimal> {
        match self.value(field) {
            Some(Value::Decimal(d)) => Some(*d),
            _ => None,
        }
    }

    /// [`value`](Self::value) when it is a boolean (after a `cast_bool`); `None` when
    /// absent or not a boolean.
    pub fn bool(&self, field: impl AsRef<str>) -> Option<bool> {
        match self.value(field) {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    /// `true` when no validation errors have accumulated.
    pub fn is_valid(&self) -> bool {
        self.errors.is_empty()
    }

    /// The validated changes, keyed by column name.
    pub fn changes(&self) -> &BTreeMap<String, Value> {
        &self.changes
    }

    /// The accumulated errors.
    pub fn errors(&self) -> &ValidationErrors {
        &self.errors
    }

    /// Consume the changeset, yielding the changes if valid or an
    /// [`Error::Validation`] otherwise. [`crate::Repo`] calls this before touching
    /// the database.
    ///
    /// An empty changeset (no field ended up with a change to apply — e.g. every
    /// submitted field got filtered out by the `cast` allowlist, or nothing changed)
    /// is treated as a form-wide (`ValidationErrors::BASE`) validation error, not a
    /// separate `400`: the two used to render very differently (a generic "go home"
    /// page vs. the form-friendly re-render every other changeset failure gets), which
    /// was a jarring, inconsistent experience for what a user just sees as "my edit
    /// didn't take."
    pub fn apply(mut self) -> Result<BTreeMap<String, Value>> {
        if self.errors.is_empty() && self.changes.is_empty() {
            self.errors.add_base("no changes to apply");
        }
        if self.errors.is_empty() {
            Ok(self.changes)
        } else {
            Err(Error::Validation(self.errors))
        }
    }
}

// ---------------------------------------------------------------------------------------
// The typed changeset (ADR 0005)
// ---------------------------------------------------------------------------------------

/// A changeset for the model `R`: a resource, or an action input struct.
///
/// `Changeset<R>` is the changeset that app code writes. It is a thin wrapper over the
/// untyped [`RawChangeset`] and adds no state. Its API takes field handles
/// ([`FieldRef<R, T>`](crate::FieldRef)), not names: a handle of another model, or a value
/// of the wrong type, is a compile error.
///
/// ```
/// # use onrush_orm::{Changeset, FieldRef};
/// struct Post;
/// impl Post {
///     const TITLE: FieldRef<Post, String> = FieldRef::new("title");
///     const VIEWS: FieldRef<Post, i64> = FieldRef::new("views");
/// }
///
/// let cs = Changeset::new().put(Post::TITLE, "Hello").put(Post::VIEWS, 3);
/// assert!(cs.is_valid());
/// assert_eq!(cs.changes().len(), 2);
/// ```
///
/// The model comes from the handles, from the return type of an action, or from the repo
/// verb that takes the changeset (`repo.create_with(cs)`). When nothing names it, write the
/// parameter: `Changeset::<Post>::new()`.
///
/// Code that has only a runtime name (a column that a request chose) uses [`RawChangeset`]
/// through [`from_raw`](Self::from_raw) and [`into_raw`](Self::into_raw). It is a smell in
/// app code: say why in a comment.
#[repr(transparent)]
pub struct Changeset<R> {
    raw: RawChangeset,
    _model: PhantomData<fn() -> R>,
}

impl<R> Clone for Changeset<R> {
    fn clone(&self) -> Self {
        Self::from_raw(self.raw.clone())
    }
}

impl<R> Default for Changeset<R> {
    fn default() -> Self {
        Self::new()
    }
}

impl<R> std::fmt::Debug for Changeset<R> {
    /// The same output, and the same redaction, as [`RawChangeset`].
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.raw, f)
    }
}

impl<R> Changeset<R> {
    /// Start an empty changeset.
    pub fn new() -> Self {
        Self::from_raw(RawChangeset::new())
    }

    /// The answer of an action that finds **nothing to do**: the row is already as the
    /// action would leave it. The engine returns the stored row. It writes nothing, does not
    /// move `updated_at`, runs no validation hook and sends no change notice. Use it to make an
    /// action idempotent:
    ///
    /// ```
    /// # use onrush::prelude::*;
    /// # #[onrush::resource]
    /// # struct Order {
    /// #     #[key] #[auto] id: Uuid,
    /// #     #[rush(readonly)] paid: bool,
    /// # }
    /// # #[onrush::actions]
    /// # impl Order {
    /// /// Mark the order as paid. A repeat call changes nothing.
    /// #[action]
    /// fn mark_paid(&self) -> Result<Changeset<Self>> {
    ///     if self.paid {
    ///         return Ok(Changeset::unchanged());
    ///     }
    ///     Ok(Changeset::new().put(Order::PAID, true))
    /// }
    /// # }
    /// ```
    ///
    /// Only a member action (`&self`) may return it. A plain `apply()` of an empty changeset
    /// stays a `422` with the `_base` message "no changes to apply": a form that changes
    /// nothing is an error. A collection action creates a row, so it refuses `unchanged()`
    /// the same way. A `put` after `unchanged()` makes the changeset an ordinary one again.
    /// The declared column arguments of the action (`#[action(args(..))]`) are not written
    /// either. The transaction commits, so `after_commit` callbacks and enqueued jobs run.
    pub fn unchanged() -> Self {
        let mut raw = RawChangeset::new();
        raw.unchanged = true;
        Self::from_raw(raw)
    }

    /// Wrap an untyped changeset. The escape hatch of [`RawChangeset`]: the compile-time
    /// checks end here, and the write path still applies every guard, rule and hook.
    pub fn from_raw(raw: RawChangeset) -> Self {
        Changeset {
            raw,
            _model: PhantomData,
        }
    }

    /// The untyped changeset, for the engine and for code with runtime column names.
    pub fn into_raw(self) -> RawChangeset {
        self.raw
    }

    /// A reference to the untyped changeset.
    pub fn as_raw(&self) -> &RawChangeset {
        &self.raw
    }

    /// Put a single typed change directly, bypassing the string params path. Useful for
    /// server-set fields like timestamps, derived values, or a hashed password: anything
    /// you set deliberately rather than mass-assign. A `put` value is *not* treated as
    /// external, so it is the way to set a `#[rush(private)]` field (which mass-assignment
    /// refuses).
    ///
    /// The value must fit the field: see [`PutValue`] for the table. A handle of another
    /// model does not compile. Neither does a `Managed` handle (the key, `created_at`,
    /// `updated_at`, `soft_delete`, `skip`): the framework writes those columns itself.
    ///
    /// A `put` also **clears any error previously recorded against the field**: the value
    /// is now present, deliberately and typed, so earlier verdicts about the
    /// params-supplied value no longer apply. This is what makes the server-side-FK pattern
    /// work on a derived changeset (which validates eagerly): in
    /// `Comment::changeset(&params).put(Comment::POST_ID, post.id)` the required FK was
    /// absent from the form params and already flagged "can't be blank". The `put` erases
    /// that.
    ///
    /// The flip side: *every* earlier verdict on the field is dropped, including a genuine
    /// failure like a length rule recorded before the `put`. The repo write paths re-check
    /// the written values against the resource's **declared** per-field rules
    /// (`min_length`/`max_length`, `min`/`max`, `email`, `url`, `one_of`), so a `put` value
    /// is held to those. A `validate_with` that you chained earlier is not re-run, so chain
    /// such a validation **after** the `put`.
    pub fn put<T, W: Settable, V: PutValue<T>>(self, field: FieldRef<R, T, W>, value: V) -> Self {
        Self::from_raw(self.raw.put(field.name(), value.into_value()))
    }

    /// Mark a changeset that a **library** action body returns, so that the action engine
    /// writes it without the resource's `#[rush(validate)]` hook. Not public API: an app
    /// action must not use it. See [`RawChangeset::skipping_validate_hook`].
    #[doc(hidden)]
    pub fn skipping_validate_hook(self) -> Self {
        Self::from_raw(self.raw.skipping_validate_hook())
    }

    /// `true` when no validation errors have accumulated.
    pub fn is_valid(&self) -> bool {
        self.raw.is_valid()
    }

    /// The validated changes, keyed by column name (for tests and logs).
    pub fn changes(&self) -> &BTreeMap<String, Value> {
        self.raw.changes()
    }

    /// The accumulated errors.
    pub fn errors(&self) -> &ValidationErrors {
        self.raw.errors()
    }

    fn map(self, f: impl FnOnce(RawChangeset) -> RawChangeset) -> Self {
        Self::from_raw(f(self.raw))
    }

    // --- typed reads ------------------------------------------------------------------

    /// The value `field` will have once this changeset is written: the received change
    /// when there is one, otherwise (on an update, inside the validation hook) the stored
    /// value. `None` means "no value": the field is absent, or `NULL`, or still unparsed text
    /// that is not a valid value of the field type. An `Option<T>` field reads as `T`.
    ///
    /// The built-in rules read this same merged view. A `#[rush(validate = ..)]` hook that
    /// compares two fields reads both with `get`, so it holds when a client sends only one.
    ///
    /// On an update, the view also holds the stored key and the managed columns
    /// (`created_at`, `updated_at`, `soft_delete`, `skip`), read-only: `cs.get(Post::ID)`
    /// reads the row's key. [`change`](Self::change) and [`has_change`](Self::has_change)
    /// stay empty for them, and the write never touches them. A `#[rush(private)]` column
    /// reads `None`. On a create, the key and the stamps do not exist yet, so they read `None`.
    ///
    /// ```
    /// # use onrush_orm::{Changeset, FieldRef};
    /// # struct Event;
    /// # impl Event { const STARTS_AT: FieldRef<Event, i64> = FieldRef::new("starts_at"); }
    /// let cs = Changeset::new().put(Event::STARTS_AT, 10);
    /// assert_eq!(cs.get(Event::STARTS_AT), Some(10));
    /// ```
    ///
    /// A nullable column is already flattened: an `Option<String>` column gives
    /// `Option<String>`, not `Option<Option<String>>`. `None` means "no value".
    ///
    /// ```
    /// # use onrush_orm::{Changeset, FieldRef};
    /// # struct Event;
    /// # impl Event { const NOTE: FieldRef<Event, Option<String>> = FieldRef::new("note"); }
    /// let cs = Changeset::new().put(Event::NOTE, "hi");
    /// assert_eq!(cs.get(Event::NOTE), Some("hi".to_string()));
    /// let none: Changeset<Event> = Changeset::new();
    /// assert_eq!(none.get(Event::NOTE), None);
    /// ```
    pub fn get<T: ReadValue, W>(&self, field: FieldRef<R, T, W>) -> Option<T::Inner> {
        self.raw.value(field.name()).and_then(T::read)
    }

    /// The change the server **received** for `field`, ignoring stored values. `None` when
    /// the field was not sent, or was sent with no value. A rule that judges only an edit
    /// reads this. To tell "not sent" from "sent empty", add [`has_change`](Self::has_change).
    pub fn change<T: ReadValue, W>(&self, field: FieldRef<R, T, W>) -> Option<T::Inner> {
        self.raw.change(field.name()).and_then(T::read)
    }

    /// `true` when the changeset holds a change for `field`, even one that clears it.
    pub fn has_change<T, W>(&self, field: FieldRef<R, T, W>) -> bool {
        self.raw.change(field.name()).is_some()
    }

    // --- typed rules ------------------------------------------------------------------

    /// Require that each field is present and non-blank. `fields` is one handle, a tuple of
    /// handles, or a list of [`AnyField<R>`](crate::AnyField).
    pub fn validate_required(self, fields: impl FieldList<R>) -> Self {
        let names = fields.names();
        self.map(|c| c.validate_required(&names))
    }

    /// Constrain the **character** length of a text field (see
    /// [`RawChangeset::validate_length`]). `min` and `max` are inclusive; `None` skips a side.
    pub fn validate_length<T: TextLike, W: Settable>(
        self,
        field: FieldRef<R, T, W>,
        min: Option<usize>,
        max: Option<usize>,
    ) -> Self {
        self.map(|c| c.validate_length(field.name(), min, max))
    }

    /// Constrain the **byte** length of a text field (see [`RawChangeset::validate_byte_length`]).
    pub fn validate_byte_length<T: TextLike, W: Settable>(
        self,
        field: FieldRef<R, T, W>,
        min: Option<usize>,
        max: Option<usize>,
    ) -> Self {
        self.map(|c| c.validate_byte_length(field.name(), min, max))
    }

    /// Constrain a numeric field to `[min, max]` (inclusive, each optional). The bounds have
    /// the type of the field: `i64`, `f64` or `Decimal`.
    ///
    /// ```
    /// # use onrush_orm::{Changeset, FieldRef};
    /// # struct Post;
    /// # impl Post { const VIEWS: FieldRef<Post, i64> = FieldRef::new("views"); }
    /// let cs = Changeset::new().put(Post::VIEWS, -1).validate_number(Post::VIEWS, Some(0), None);
    /// assert!(!cs.is_valid());
    /// ```
    pub fn validate_number<T: Ranged, W: Settable>(
        self,
        field: FieldRef<R, T, W>,
        min: Option<T::Bound>,
        max: Option<T::Bound>,
    ) -> Self {
        self.map(|c| T::check(c, field.name(), min, max))
    }

    /// Validate that a text field is an absolute `http` or `https` URL with a host (see
    /// [`RawChangeset::validate_url`]).
    pub fn validate_url<T: TextLike, W: Settable>(self, field: FieldRef<R, T, W>) -> Self {
        self.map(|c| c.validate_url(field.name()))
    }

    /// Validate that a text field is exactly one of `allowed` (case-sensitive).
    pub fn validate_one_of<T: TextLike, W: Settable>(
        self,
        field: FieldRef<R, T, W>,
        allowed: &[&str],
    ) -> Self {
        self.map(|c| c.validate_one_of(field.name(), allowed))
    }

    /// Validate that a text field looks like an email address (see
    /// [`RawChangeset::validate_email`]).
    pub fn validate_email<T: TextLike, W: Settable>(self, field: FieldRef<R, T, W>) -> Self {
        self.map(|c| c.validate_email(field.name()))
    }

    /// Confirm that two fields of the same type match (`PASSWORD` and `PASSWORD_CONFIRMATION`).
    /// The error goes on `confirmation`. See [`RawChangeset::validate_confirmation`].
    pub fn validate_confirmation<T, W1: Settable, W2: Settable>(
        self,
        field: FieldRef<R, T, W1>,
        confirmation: FieldRef<R, T, W2>,
    ) -> Self {
        self.map(|c| c.validate_confirmation(field.name(), confirmation.name()))
    }

    /// Run a predicate over the merged value of `field` (see [`get`](Self::get)) and record
    /// `message` against it when the predicate is false. The predicate gets `None` when the
    /// field has no value.
    pub fn validate_with<T: ReadValue, W: Settable>(
        self,
        field: FieldRef<R, T, W>,
        message: &str,
        predicate: impl FnOnce(Option<T::Inner>) -> bool,
    ) -> Self {
        let value = self.get(field);
        self.map(|c| {
            if predicate(value) {
                c
            } else {
                c.add_error(field.name(), message)
            }
        })
    }

    // --- typed errors -----------------------------------------------------------------

    /// Record a custom error against a field (a cross-field or an external check).
    pub fn add_error<T, W>(self, field: FieldRef<R, T, W>, message: impl Into<String>) -> Self {
        self.map(|c| c.add_error(field.name(), message))
    }

    /// [`add_error`](Self::add_error) with a translatable message: a
    /// [`MessageKey`](onrush_core::error::MessageKey) holds the catalogue key, the English
    /// default and the arguments. A derived page and the admin show the translation in the
    /// request locale. JSON and MCP print the English default.
    pub fn add_error_key<T, W>(
        self,
        field: FieldRef<R, T, W>,
        message: onrush_core::error::MessageKey,
    ) -> Self {
        self.map(|c| c.add_message(field.name(), message))
    }

    /// [`add_form_error`](Self::add_form_error) with a translatable message.
    pub fn add_form_error_key(self, key: &str, message: onrush_core::error::MessageKey) -> Self {
        self.map(|c| c.add_message(key, message))
    }

    /// [`add_base_error`](Self::add_base_error) with a translatable message.
    pub fn add_base_error_key(self, message: onrush_core::error::MessageKey) -> Self {
        self.map(|c| c.add_message(ValidationErrors::BASE, message))
    }

    /// Record an error against a key that is **not a column**: a form-only input, such as
    /// `password_confirmation` in a hand-written handler. For a column, use
    /// [`add_error`](Self::add_error).
    pub fn add_form_error(self, key: &str, message: impl Into<String>) -> Self {
        self.map(|c| c.add_error(key, message))
    }

    /// Record an error against the whole form (no field).
    pub fn add_base_error(self, message: impl Into<String>) -> Self {
        self.map(|c| c.add_error(ValidationErrors::BASE, message))
    }

    /// The messages recorded against `field` (empty when there are none).
    pub fn errors_on<T, W>(&self, field: FieldRef<R, T, W>) -> &[String] {
        self.raw.errors().get(field.name()).unwrap_or(&[])
    }
}

impl<R: crate::Resource> Changeset<R> {
    /// Copy `params` into the changeset, keeping only the keys of `fields`, then cast each
    /// copied value to the type that `R` declares for the column (an `i64` column reads
    /// text as an integer, a `#[rush(datetime)]` column reads a date, and so on). A value
    /// that does not parse is a validation error on the field.
    ///
    /// This is the security boundary for mass-assignment: anything not in `fields` is
    /// silently dropped, so a client can never set columns you did not opt in (for example
    /// `is_admin`). It applies no `required` and no rule: the derived
    /// [`Resource::changeset`](crate::Resource::changeset) does, and the write path
    /// re-runs the rules.
    ///
    /// `fields` is one handle, a tuple of handles (`(Post::TITLE, Post::PUBLISHED)`), or
    /// an array, slice or `Vec` of [`AnyField<R>`](crate::AnyField). A handle of another
    /// model does not compile. Neither does a handle that is not `Writable`: set a `readonly`,
    /// `private`, `actor`, `parent` or attachment column with [`put`](Self::put).
    pub fn cast(self, params: &BTreeMap<String, String>, fields: impl CastList<R>) -> Self {
        let names = fields.names();
        let schema = R::resource_schema();
        let mut raw = self.raw.cast(params, &names);
        for name in names {
            if !params.contains_key(name) {
                continue;
            }
            let declared = schema
                .queryable_fields
                .iter()
                .chain(schema.fields.iter())
                .find(|f| f.name == name)
                .map(|f| f.field_type);
            if let Some(field_type) = declared {
                raw = raw.cast_field_type(name, field_type);
            }
        }
        Self::from_raw(raw)
    }

    /// A **dry preview** of what the write path will judge: this changeset with `R`'s
    /// declared per-field rules re-checked and its `#[rush(validate = ..)]` hook run over
    /// it, so a form can show the cross-field errors before saving
    /// (`Post::changeset(&params).validated()`). The write paths run the hook themselves,
    /// **exactly once**, so do not call this before handing the changeset to them.
    pub fn validated(self) -> Self {
        Self::from_raw(self.raw.validated::<R>())
    }
}

/// Parse the datetime shapes [`RawChangeset::cast_datetime`] accepts into Unix epoch
/// seconds (UTC). Dependency-free on purpose — the framework's timestamp
/// convention is plain epoch seconds, so pulling in a date library for two fixed
/// input formats would be all cost.
pub(crate) fn parse_datetime_utc(s: &str) -> Option<i64> {
    // Plain epoch seconds (API clients round-tripping stored values).
    if let Ok(epoch) = s.parse::<i64>() {
        return Some(epoch);
    }
    let (date, time) = match s.split_once(['T', ' ']) {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let mut parts = date.split('-');
    let (y, m, d) = (
        parts.next()?.parse::<i64>().ok()?,
        parts.next()?.parse::<u32>().ok()?,
        parts.next()?.parse::<u32>().ok()?,
    );
    if parts.next().is_some() || !(1..=12).contains(&m) {
        return None;
    }
    // Impossible dates ("2026-02-31") are junk, not a silent roll into March —
    // browsers never submit them, so one reaching us is an API client's mistake.
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days_in_month = match m {
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1..=days_in_month).contains(&d) {
        return None;
    }
    let tod = match time {
        None => 0,
        Some(t) => {
            // `HH:MM` or `HH:MM:SS` — what datetime-local submits; a trailing `Z`
            // is tolerated (same instant: we already read the value as UTC).
            let t = t.strip_suffix('Z').unwrap_or(t);
            let mut hms = t.split(':');
            let h = hms.next()?.parse::<i64>().ok()?;
            let min = hms.next()?.parse::<i64>().ok()?;
            let sec = match hms.next() {
                Some(sec) => sec.parse::<i64>().ok()?,
                None => 0,
            };
            if hms.next().is_some()
                || !(0..24).contains(&h)
                || !(0..60).contains(&min)
                || !(0..60).contains(&sec)
            {
                return None;
            }
            h * 3600 + min * 60 + sec
        }
    };
    // Days-from-civil (Howard Hinnant's algorithm) — correct across leap years.
    let (y, m, d) = (y, i64::from(m), i64::from(d));
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + tod)
}

/// Parse a decimal amount string into **hundredths** (minor units): `"12.34"` →
/// `1234`, `"12"` → `1200`, `"-0.05"` → `-5`. `None` for anything else —
/// including more than two decimal places (see [`decimal_has_excess_scale`]).
pub(crate) fn parse_decimal_hundredths(s: &str) -> Option<i64> {
    let (sign, s) = match s.strip_prefix('-') {
        Some(rest) => (-1_i64, rest),
        None => (1, s),
    };
    let (whole, frac) = match s.split_once('.') {
        Some((w, f)) => (w, f),
        None => (s, ""),
    };
    if whole.is_empty() && frac.is_empty() {
        return None;
    }
    if !whole.chars().all(|c| c.is_ascii_digit()) || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if frac.len() > 2 {
        return None;
    }
    let whole: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let frac: i64 = match frac.len() {
        0 => 0,
        1 => frac.parse::<i64>().ok()? * 10,
        _ => frac.parse().ok()?,
    };
    // Sum in `i128`: `-92233720368547758.08` is `i64::MIN`, but its magnitude does not fit in
    // an `i64` before the sign goes on.
    let cents = i128::from(sign) * (i128::from(whole) * 100 + i128::from(frac));
    i64::try_from(cents).ok()
}

/// Whether `s` is a well-formed decimal whose only problem is scale (three or
/// more fractional digits) — so [`RawChangeset::cast_decimal`] can name the actual
/// mistake instead of a generic "not a valid amount".
pub(crate) fn decimal_has_excess_scale(s: &str) -> bool {
    let s = s.strip_prefix('-').unwrap_or(s);
    match s.split_once('.') {
        Some((w, f)) => {
            f.len() > 2
                && w.chars().all(|c| c.is_ascii_digit())
                && f.chars().all(|c| c.is_ascii_digit())
                && !(w.is_empty() && f.is_empty())
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn cast_drops_unlisted_fields() {
        let cs = RawChangeset::new().cast(&params(&[("a", "1"), ("evil", "x")]), &["a"]);
        assert!(cs.changes().contains_key("a"));
        assert!(!cs.changes().contains_key("evil"));
    }

    #[test]
    fn required_flags_blank_and_missing() {
        let cs = RawChangeset::new()
            .cast(
                &params(&[("name", "  "), ("present", "ok")]),
                &["name", "present"],
            )
            .validate_required(&["name", "present", "absent"]);
        assert!(!cs.is_valid());
        assert!(cs.errors().get("name").is_some());
        assert!(cs.errors().get("absent").is_some());
        assert!(cs.errors().get("present").is_none());
    }

    #[test]
    fn length_bounds() {
        let cs = RawChangeset::new()
            .cast(&params(&[("t", "hello")]), &["t"])
            .validate_length("t", Some(10), None);
        assert!(!cs.is_valid());
    }

    #[test]
    fn length_counts_characters_not_bytes() {
        // Pinned: `validate_length` is the character-counting validator — ten `é`
        // is 10 here (a user-facing "max 10 characters" means what a user sees),
        // even though it's 20 UTF-8 bytes.
        let ten_e_acute = "é".repeat(10);
        let cs = RawChangeset::new()
            .cast(&params(&[("t", &ten_e_acute)]), &["t"])
            .validate_length("t", None, Some(10));
        assert!(cs.is_valid(), "{:?}", cs.errors());
    }

    #[test]
    fn byte_length_counts_bytes_not_characters() {
        // The same ten `é` is 20 bytes — over a byte-limited max even though it
        // passed the character-counting validator above.
        let ten_e_acute = "é".repeat(10);
        let cs = RawChangeset::new()
            .cast(&params(&[("t", &ten_e_acute)]), &["t"])
            .validate_byte_length("t", None, Some(10));
        assert!(!cs.is_valid());
        assert_eq!(
            cs.errors().get("t"),
            Some(&["should be at most 10 byte(s)".to_string()][..])
        );

        // Plain ASCII: character count and byte count agree, so both validators
        // draw the same line.
        let cs = RawChangeset::new()
            .cast(&params(&[("t", "hello")]), &["t"])
            .validate_byte_length("t", Some(10), None);
        assert!(!cs.is_valid());

        let cs = RawChangeset::new()
            .cast(&params(&[("t", "hello")]), &["t"])
            .validate_byte_length("t", Some(3), Some(10));
        assert!(cs.is_valid(), "{:?}", cs.errors());
    }

    #[test]
    fn cast_int_typed_and_bounds() {
        let ok = RawChangeset::new()
            .cast(&params(&[("age", "30")]), &["age"])
            .cast_int("age")
            .validate_number("age", Some(0), Some(150));
        assert!(ok.is_valid());
        assert_eq!(ok.changes().get("age"), Some(&Value::Int(30)));

        let bad = RawChangeset::new()
            .cast(&params(&[("age", "notnum")]), &["age"])
            .cast_int("age");
        assert!(!bad.is_valid());
    }

    #[test]
    fn cast_uuid_is_three_valued() {
        let u = "0190aaaa-0000-7000-8000-000000000001";
        let cs = RawChangeset::new()
            .cast(
                &params(&[("a", u), ("b", " "), ("c", "junk")]),
                &["a", "b", "c"],
            )
            .cast_uuid("a")
            .cast_uuid("b")
            .cast_uuid("c")
            .cast_uuid("absent");
        assert_eq!(
            cs.changes().get("a"),
            Some(&Value::Uuid(u.parse().unwrap()))
        );
        assert_eq!(cs.changes().get("b"), Some(&Value::Null));
        assert_eq!(
            cs.errors().get("c").unwrap(),
            &["is not a valid uuid".to_string()]
        );
        assert!(cs.changes().get("absent").is_none());
    }

    #[test]
    fn cast_bool_is_three_valued() {
        // Recognized truthy/falsy tokens parse.
        let cs = RawChangeset::new()
            .cast(&params(&[("a", "yes"), ("b", "off")]), &["a", "b"])
            .cast_bool("a")
            .cast_bool("b");
        assert!(cs.is_valid());
        assert_eq!(cs.changes().get("a"), Some(&Value::Bool(true)));
        assert_eq!(cs.changes().get("b"), Some(&Value::Bool(false)));

        // Blank → Null (the third state), not a silent `false`.
        let cs = RawChangeset::new()
            .cast(&params(&[("a", "  ")]), &["a"])
            .cast_bool("a");
        assert!(cs.is_valid());
        assert_eq!(cs.changes().get("a"), Some(&Value::Null));

        // Unrecognized input is a validation error, not `false`.
        let cs = RawChangeset::new()
            .cast(&params(&[("a", "ture")]), &["a"])
            .cast_bool("a");
        assert!(!cs.is_valid());
        assert!(cs.errors().get("a").is_some());
    }

    #[test]
    fn email_validation() {
        assert!(
            RawChangeset::new()
                .cast(&params(&[("e", "a@b.com")]), &["e"])
                .validate_email("e")
                .is_valid()
        );
        assert!(
            !RawChangeset::new()
                .cast(&params(&[("e", "nope")]), &["e"])
                .validate_email("e")
                .is_valid()
        );
        assert!(
            !RawChangeset::new()
                .cast(&params(&[("e", "a@b")]), &["e"])
                .validate_email("e")
                .is_valid()
        );
        // Multiple `@` and empty domain labels are rejected (regressions).
        for bad in ["a@@b.com", "a@b@c.com", "a@b..com", "a@.com", "@b.com"] {
            assert!(
                !RawChangeset::new()
                    .cast(&params(&[("e", bad)]), &["e"])
                    .validate_email("e")
                    .is_valid(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn confirmation_must_match() {
        let p = params(&[("pw", "secret"), ("pw_confirm", "secret")]);
        assert!(
            RawChangeset::new()
                .cast(&p, &["pw", "pw_confirm"])
                .validate_confirmation("pw", "pw_confirm")
                .is_valid()
        );
        let p2 = params(&[("pw", "secret"), ("pw_confirm", "different")]);
        assert!(
            !RawChangeset::new()
                .cast(&p2, &["pw", "pw_confirm"])
                .validate_confirmation("pw", "pw_confirm")
                .is_valid()
        );
    }

    #[test]
    fn confirmation_requires_both_fields_present() {
        // Both absent used to pass: `None != None` is `false` in Rust, so the old
        // `a != b` on two `Option<&Value>` read as "no mismatch."
        let cs = RawChangeset::new().validate_confirmation("pw", "pw_confirm");
        assert!(!cs.is_valid());

        // One present, one absent: still a mismatch (not a special case — it
        // already worked before this fix, pinned here alongside the new case).
        let p = params(&[("pw", "secret")]);
        let cs = RawChangeset::new()
            .cast(&p, &["pw"])
            .validate_confirmation("pw", "pw_confirm");
        assert!(!cs.is_valid());

        // Blank counts as absent, same as validate_required.
        let p = params(&[("pw", ""), ("pw_confirm", "")]);
        let cs = RawChangeset::new()
            .cast(&p, &["pw", "pw_confirm"])
            .validate_confirmation("pw", "pw_confirm");
        assert!(!cs.is_valid());
    }

    #[test]
    fn confirmation_compares_by_value_not_by_value_variant() {
        // A field cast to `Int` and its confirmation left as `Text` used to fail
        // even when they mean the same thing.
        let p = params(&[("age", "30"), ("age_confirm", "30")]);
        let cs = RawChangeset::new()
            .cast(&p, &["age", "age_confirm"])
            .cast_int("age") // only one side cast: Int(30) vs Text("30")
            .validate_confirmation("age", "age_confirm");
        assert!(cs.is_valid(), "{:?}", cs.errors());

        // Still catches a genuine mismatch across variants.
        let p = params(&[("age", "30"), ("age_confirm", "31")]);
        let cs = RawChangeset::new()
            .cast(&p, &["age", "age_confirm"])
            .cast_int("age")
            .validate_confirmation("age", "age_confirm");
        assert!(!cs.is_valid());
    }

    #[test]
    fn drop_external_private_blocks_mass_assignment_but_keeps_put() {
        // A private field mass-assigned via `cast` is dropped.
        let cs = RawChangeset::new()
            .cast(
                &params(&[("a", "1"), ("secret", "leaked")]),
                &["a", "secret"],
            )
            .drop_external_private(&["secret"]);
        assert!(cs.changes().contains_key("a"));
        assert!(!cs.changes().contains_key("secret"));

        // A private field set deliberately with `put` is kept.
        let cs = RawChangeset::new()
            .put("secret", "real")
            .drop_external_private(&["secret"]);
        assert_eq!(
            cs.changes().get("secret"),
            Some(&Value::Text("real".into()))
        );

        // `put` after `cast` makes it server-set (internal), so it's kept.
        let cs = RawChangeset::new()
            .cast(&params(&[("secret", "leaked")]), &["secret"])
            .put("secret", "real")
            .drop_external_private(&["secret"]);
        assert_eq!(
            cs.changes().get("secret"),
            Some(&Value::Text("real".into()))
        );
    }

    #[test]
    fn put_clears_the_fields_previously_recorded_errors() {
        // The eager-validation shape: `required` flagged the absent FK, then the
        // handler `put`s it server-side — the error must go away (H-5).
        let cs = RawChangeset::new()
            .cast(&params(&[("body", "first!")]), &["body", "post_id"])
            .validate_required(&["body", "post_id"])
            .put("post_id", 7i64);
        assert!(cs.is_valid(), "{:?}", cs.errors());
        assert_eq!(cs.changes().get("post_id"), Some(&Value::Int(7)));

        // Non-required error kinds are cleared too: the typed put supersedes the
        // unparseable params text.
        let cs = RawChangeset::new()
            .cast(&params(&[("age", "not-a-number")]), &["age"])
            .cast_int("age")
            .put("age", 30i64);
        assert!(cs.is_valid());
    }

    #[test]
    fn put_leaves_other_fields_and_later_errors_alone() {
        // Only the put field's errors are dropped; a sibling's stay.
        let cs = RawChangeset::new()
            .validate_required(&["body", "post_id"])
            .put("post_id", 7i64);
        assert!(cs.errors().get("post_id").is_none());
        assert!(cs.errors().get("body").is_some());

        // An error recorded *after* the put is kept — put only erases the past.
        let cs = RawChangeset::new()
            .put("x", 1i64)
            .add_error("x", "still bad");
        assert!(!cs.is_valid());
        assert!(cs.errors().get("x").is_some());
    }

    #[test]
    fn put_rebuild_keeps_survivors_translation_keys() {
        // Clearing one field's errors re-materializes the set; the survivors must
        // keep their i18n keys (here: `required`'s "blank") so `localized` still
        // translates them.
        let cs = RawChangeset::new()
            .validate_required(&["a", "b"])
            .put("a", 1i64);
        let localized = cs
            .errors()
            .localized(|key, _| (key == "blank").then(|| "requis".to_string()));
        assert_eq!(localized.get("b"), Some(&["requis".to_string()][..]));
        assert!(localized.get("a").is_none());
    }

    #[test]
    fn update_relaxation_drops_only_absent_required_errors() {
        // A required field absent from the params keeps its current value on an
        // update, so its "can't be blank" is dropped (H-14).
        let cs = RawChangeset::new()
            .cast(&params(&[("title", "ok")]), &["title", "body"])
            .validate_required(&["title", "body"])
            .relax_required_for_update();
        assert!(cs.is_valid(), "{:?}", cs.errors());

        // An explicitly blank submission IS a change: still an error.
        let cs = RawChangeset::new()
            .cast(&params(&[("body", "   ")]), &["title", "body"])
            .validate_required(&["body"])
            .relax_required_for_update();
        assert_eq!(
            cs.errors().get("body"),
            Some(&["can't be blank".to_string()][..])
        );

        // Non-required validations on present fields are untouched.
        let cs = RawChangeset::new()
            .cast(&params(&[("t", "hello")]), &["t"])
            .validate_length("t", Some(10), None)
            .relax_required_for_update();
        assert!(!cs.is_valid());

        // A custom error on an absent field is NOT relaxed — only the framework's
        // requiredness key is.
        let cs = RawChangeset::new()
            .add_error("gone", "must be handled elsewhere")
            .relax_required_for_update();
        assert!(cs.errors().get("gone").is_some());
    }

    #[test]
    fn apply_requires_validity_and_changes() {
        let empty = RawChangeset::new().apply().unwrap_err();
        // An empty changeset is a validation error (422, form-friendly rendering),
        // not a separate 400 — same status a field-level failure below gets.
        assert_eq!(empty.status_code(), 422);
        assert!(matches!(empty, Error::Validation(_)));

        let valid = RawChangeset::new().put("x", 1i64).apply();
        assert!(valid.is_ok());
        let invalid = RawChangeset::new()
            .put("x", 1i64)
            .add_error("x", "bad")
            .apply();
        assert!(matches!(invalid, Err(Error::Validation(_))));
    }

    #[test]
    fn cast_datetime_accepts_the_three_input_shapes() {
        // Known anchors, all UTC: the epoch itself, a datetime-local value, and a
        // leap-day date-only value (day 60 of 2024).
        for (input, epoch) in [
            ("1970-01-01", 0),
            ("1970-01-01T00:00", 0),
            ("2026-07-04T12:00", 1_783_166_400),
            ("2026-07-04 12:00", 1_783_166_400), // space separator variant
            ("2026-07-04T12:00:30", 1_783_166_430),
            ("2026-07-04T12:00Z", 1_783_166_400), // tolerated trailing Z
            ("2024-02-29", 1_709_164_800),        // date-only → UTC midnight
            ("1783166400", 1_783_166_400),        // epoch passthrough (API clients)
            ("-86400", -86_400),                  // pre-1970 instants are instants
        ] {
            let cs = RawChangeset::new()
                .cast(&params(&[("at", input)]), &["at"])
                .cast_datetime("at");
            assert!(cs.is_valid(), "{input:?}: {:?}", cs.errors());
            assert_eq!(
                cs.changes().get("at"),
                Some(&Value::Int(epoch)),
                "{input:?}"
            );
        }
    }

    #[test]
    fn cast_datetime_is_three_valued() {
        // Blank → Null (the "no value" state), same contract as cast_int.
        let cs = RawChangeset::new()
            .cast(&params(&[("at", "  ")]), &["at"])
            .cast_datetime("at");
        assert!(cs.is_valid());
        assert_eq!(cs.changes().get("at"), Some(&Value::Null));

        // Junk → a keyed field error, not a silent drop or a panic.
        let cs = RawChangeset::new()
            .cast(&params(&[("at", "next tuesday")]), &["at"])
            .cast_datetime("at");
        assert_eq!(
            cs.errors().get("at"),
            Some(&["is not a valid date/time".to_string()][..])
        );

        // Absent field → no-op.
        let cs = RawChangeset::new()
            .cast(&params(&[]), &["at"])
            .cast_datetime("at");
        assert!(cs.is_valid());
        assert!(cs.changes().get("at").is_none());
    }

    #[test]
    fn cast_datetime_rejects_malformed_and_impossible_values() {
        for bad in [
            "2026-13-01",             // month 13
            "2026-00-10",             // month 0
            "2026-02-30",             // impossible day (not a silent roll into March)
            "2023-02-29",             // Feb 29 outside a leap year
            "1900-02-29",             // century non-leap (mod-100 rule)
            "2026-04-31",             // 30-day month
            "2026-07-04T24:00",       // hour 24
            "2026-07-04T12:60",       // minute 60
            "2026-07-04T12:00:60",    // second 60
            "2026-07-04T12:00:00:00", // extra time part
            "2026-07-04-05",          // extra date part
            "2026-07",                // missing day
            "07/04/2026",             // wrong format entirely
        ] {
            let cs = RawChangeset::new()
                .cast(&params(&[("at", bad)]), &["at"])
                .cast_datetime("at");
            assert_eq!(
                cs.errors().get("at"),
                Some(&["is not a valid date/time".to_string()][..]),
                "{bad:?} should be rejected"
            );
        }
        // The leap-day exceptions to the exceptions: 2000 (mod-400) is a leap year.
        assert_eq!(parse_datetime_utc("2000-02-29"), Some(951_782_400));
    }

    #[test]
    fn format_datetime_local_inverts_the_cast() {
        assert_eq!(crate::format_datetime_local(0), "1970-01-01T00:00");
        assert_eq!(
            crate::format_datetime_local(1_783_166_400),
            "2026-07-04T12:00"
        );
        // Round-trip across leap years, month boundaries, and pre-1970 instants
        // (minute-aligned, since the datetime-local string drops seconds).
        for epoch in [
            0,
            60,
            -86_400,
            951_782_400,   // 2000-02-29
            1_709_164_800, // 2024-02-29
            1_783_166_400,
            4_102_444_740, // 2099-12-31T23:59
        ] {
            let s = crate::format_datetime_local(epoch);
            assert_eq!(parse_datetime_utc(&s), Some(epoch), "{epoch} → {s:?}");
        }
    }

    #[test]
    fn cast_decimal_parses_minor_units_exactly() {
        for (input, cents) in [
            ("12.34", 1234),
            ("12", 1200),
            ("12.", 1200), // trailing dot: zero fractional digits
            (".5", 50),    // leading dot: zero whole digits
            ("0.05", 5),
            ("-0.05", -5),
            ("-12.34", -1234),
            ("0", 0),
            (" 19.99 ", 1999), // cast() trims, but cast_decimal trims again
            ("92233720368547758.07", i64::MAX),
            ("-92233720368547758.08", i64::MIN), // the magnitude alone overflows an `i64`
        ] {
            let cs = RawChangeset::new()
                .cast(&params(&[("price", input)]), &["price"])
                .cast_decimal("price");
            assert!(cs.is_valid(), "{input:?}: {:?}", cs.errors());
            assert_eq!(
                cs.changes().get("price"),
                Some(&Value::Int(cents)),
                "{input:?}"
            );
        }
    }

    #[test]
    fn cast_decimal_refuses_an_amount_out_of_range() {
        for input in ["92233720368547758.08", "-92233720368547758.09", "1e3"] {
            assert_eq!(parse_decimal_hundredths(input), None, "{input:?}");
        }
    }

    #[test]
    fn cast_numeric_is_exact_and_keeps_the_scale() {
        use onrush_core::Decimal;
        for (input, text) in [
            ("19.99", "19.99"),
            ("1.50", "1.50"),
            ("  7 ", "7"),
            ("-0.05", "-0.05"),
            ("+3", "3"),
            (
                "0.0000000000000000000000000001",
                "0.0000000000000000000000000001",
            ),
            (
                "79228162514264337593543950335",
                "79228162514264337593543950335",
            ),
            // 0.1 + 0.2 style digits are kept as typed, not rounded through an f64.
            ("0.30000000000000004", "0.30000000000000004"),
        ] {
            let cs = RawChangeset::new()
                .cast(&params(&[("price", input)]), &["price"])
                .cast_numeric("price");
            assert!(cs.is_valid(), "{input:?}: {:?}", cs.errors());
            let d: Decimal = cs.decimal("price").unwrap_or_else(|| panic!("{input:?}"));
            assert_eq!(d.to_string(), text, "{input:?}");
        }
    }

    #[test]
    fn cast_numeric_refuses_instead_of_rounding() {
        for bad in [
            "abc",
            "1e3",
            "1E-2",
            "1.2.3",
            "NaN",
            "inf",
            "--1",
            "1,5",
            "1 000",
            ".",
            "-",
            "0x1F",
            "79228162514264337593543950336", // one past the 96-bit mantissa
            "0.00000000000000000000000000001", // 29 places
        ] {
            let cs = RawChangeset::new()
                .cast(&params(&[("price", bad)]), &["price"])
                .cast_numeric("price");
            assert!(!cs.is_valid(), "{bad:?} must not parse");
            assert_eq!(
                cs.errors().get("price"),
                Some(&["is not a valid decimal number".to_string()][..]),
                "{bad:?}"
            );
        }
        // Blank is no value, like every cast.
        let cs = RawChangeset::new()
            .cast(&params(&[("price", "  ")]), &["price"])
            .cast_numeric("price");
        assert!(cs.is_valid());
        assert_eq!(cs.changes().get("price"), Some(&Value::Null));
    }

    #[test]
    fn validate_decimal_range_compares_exactly() {
        let check = |input: &str| {
            RawChangeset::new()
                .cast(&params(&[("n", input)]), &["n"])
                .cast_numeric("n")
                .validate_decimal_range(
                    "n",
                    Some(onrush_core::Decimal::ZERO),
                    Some(onrush_core::Decimal::TEN),
                )
                .is_valid()
        };
        assert!(check("0"));
        assert!(check("10"));
        assert!(!check("-0.0000000000000000000000000001"));
        assert!(!check("10.0000000000000000000000000001"));
        assert!(check("9.999999999999999999999999999"));
    }

    #[test]
    fn cast_decimal_names_the_actual_mistake() {
        // Excess scale is its own error — "1.005" is not "not a valid amount",
        // it's two-decimal money with a third decimal.
        let cs = RawChangeset::new()
            .cast(&params(&[("price", "1.005")]), &["price"])
            .cast_decimal("price");
        assert_eq!(
            cs.errors().get("price"),
            Some(&["has more than two decimal places".to_string()][..])
        );

        for junk in ["abc", "12.3.4", "-", ".", "--5", "1,50", "$5", "1e3"] {
            let cs = RawChangeset::new()
                .cast(&params(&[("price", junk)]), &["price"])
                .cast_decimal("price");
            assert_eq!(
                cs.errors().get("price"),
                Some(&["is not a valid amount".to_string()][..]),
                "{junk:?}"
            );
        }

        // Blank → Null; absent → no-op (the shared three-valued contract).
        let cs = RawChangeset::new()
            .cast(&params(&[("price", "")]), &["price"])
            .cast_decimal("price");
        assert!(cs.is_valid());
        assert_eq!(cs.changes().get("price"), Some(&Value::Null));

        // An amount that overflows i64 cents is junk, not a wrapped negative.
        let cs = RawChangeset::new()
            .cast(&params(&[("price", "92233720368547758080")]), &["price"])
            .cast_decimal("price");
        assert!(!cs.is_valid());
    }

    #[test]
    fn format_decimal_inverts_the_cast() {
        assert_eq!(crate::format_decimal(1234), "12.34");
        assert_eq!(crate::format_decimal(-5), "-0.05");
        assert_eq!(crate::format_decimal(0), "0.00");
        assert_eq!(crate::format_decimal(1200), "12.00");
        for cents in [0, 1, -1, 99, 100, -12345, i64::MAX, i64::MIN + 1] {
            let s = crate::format_decimal(cents);
            assert_eq!(parse_decimal_hundredths(&s), Some(cents), "{cents} → {s:?}");
        }
    }
}
