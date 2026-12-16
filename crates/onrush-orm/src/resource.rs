//! Resources — the Ash-inspired top layer, now bridged onto Toasty.
//!
//! A rush [`Resource`] is a Toasty `#[derive(Model)]` struct that also knows how to
//! be driven from a bag of string params: which attributes are writable, how to
//! build its [`Changeset`], and how to translate validated changes into Toasty's
//! *typed* create/update builders. That last part is the bridge that keeps rush's
//! `repo.create::<Post>(&params)` ergonomics alive on top of a typed ORM — you
//! don't write it by hand, `#[derive(Resource)]` generates it.
//!
//! The async `rush_*` methods are an implementation detail of that bridge; call the
//! friendly wrappers on [`Repo`](crate::Repo) (`create`, `fetch`, `list`, …) instead.

use std::collections::BTreeMap;
use std::future::Future;

use serde::Serialize;
use toasty::Executor;

use onrush_core::{Action, Actor, AnyId, Error, RecordId, Result};

use crate::changeset::{Changeset, RawChangeset};
use crate::field::IntoFieldValue;
use crate::schema::ActionInputField;
use crate::value::{FindKey, FromValue, Value};

/// The validated changes produced by [`RawChangeset::apply`]: attribute → value.
pub type Changes = BTreeMap<String, Value>;

/// Guard used by the generated create/update bridges: every key in `changes` must name
/// a writable column, otherwise the write fails loudly instead of silently dropping
/// the key.
///
/// Keys reach `changes` either from `cast` (already restricted to the permitted
/// allowlist) or from [`Changeset::put`] — so an unknown key here is a server-side
/// bug (typically a `put` of a `#[rush(skip)]` column, or a hand-built handle or a
/// `RawChangeset` key with a typo, e.g. `raw.put("publised", true)`), and the error is
/// an **internal** 500 that names the key, never a public 4xx leaking field names.
pub fn ensure_writable_fields(
    changes: &Changes,
    writable: &[&str],
    managed: &[(&str, &str)],
    model: &str,
) -> Result<()> {
    for key in changes.keys() {
        if writable.contains(&key.as_str()) {
            continue;
        }
        if let Some((_, class)) = managed.iter().find(|(name, _)| *name == key.as_str()) {
            return Err(managed_column_error(key, class, model));
        }
        return Err(Error::internal(format!(
            "`{key}` is not a writable column on `{model}` (writable: {writable:?}) — \
             a `Changeset::put`/`cast` key doesn't match any declared column; this is a \
             bug in the calling code (check for a typo or a relation field)"
        )));
    }
    Ok(())
}

/// The internal error for a write that names a framework-managed column (the key, a
/// timestamp, the soft-delete marker or a `skip` column). A programmer error: a 500 that
/// names the column and its class, never a public 4xx.
pub(crate) fn managed_column_error(column: &str, class: &str, model: &str) -> Error {
    let what = match class {
        "primary key" => "the primary key".to_string(),
        "skip" => "a `#[rush(skip)]` column".to_string(),
        other => format!("a `#[rush({other})]` column"),
    };
    let why = match class {
        "primary key" => "the key never changes after create",
        "skip" => "the database or the server owns it",
        "soft_delete" => "`destroy` and `restore` set it",
        _ => "the server stamps it",
    };
    Error::internal(format!(
        "`{column}` is a managed column of `{model}` ({what}): {why}, and no changeset may set it"
    ))
}

/// The scalar kind of a writable attribute, as seen by the changeset/cast layer.
/// This is the introspection that extension crates (e.g. `onrush-json`) read to
/// describe a resource — the seed of an Ash-style, spec-driven ecosystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FieldType {
    /// `String`.
    Text,
    /// `i64`.
    Integer,
    /// `f64`.
    Float,
    /// `bool`.
    Bool,
    /// An `i64` column marked `#[rush(datetime)]`: Unix epoch **seconds**, UTC.
    /// Stored as an integer; the changeset casts `YYYY-MM-DD` and
    /// `YYYY-MM-DDTHH:MM[:SS]` form input (see
    /// [`RawChangeset::cast_datetime`](crate::RawChangeset::cast_datetime)).
    #[serde(rename = "datetime")]
    DateTime,
    /// An `i64` column marked `#[rush(decimal)]`: a fixed-point amount in
    /// **hundredths** (minor units — cents), the exact-money convention. The
    /// changeset casts `"12.34"` form input to `1234` (see
    /// [`RawChangeset::cast_decimal`](crate::RawChangeset::cast_decimal)).
    Decimal,
    /// An exact [`Decimal`](onrush_core::Decimal) column (`price: Decimal`): any scale up to
    /// 28 places, never an `f64`. A native `numeric` on PostgreSQL, `TEXT` on SQLite. JSON
    /// and MCP carry it as a string (`"19.99"`). Not the `i64` minor-units
    /// [`FieldType::Decimal`].
    Numeric,
    /// A [`Uuid`](onrush_core::uuid::Uuid): a `BLOB` (16 bytes) on SQLite, a native `uuid` on
    /// PostgreSQL. JSON and MCP carry it as a hyphenated string.
    Uuid,
}

/// Maps a Rust field type to its [`FieldType`]. Implemented for the scalar types
/// rush resources support; `#[derive(Resource)]` uses it to read a field's kind from
/// its declared type with no extra annotation.
pub trait FieldTypeOf {
    /// The scalar kind for this Rust type.
    const FIELD_TYPE: FieldType;
}
impl FieldTypeOf for String {
    const FIELD_TYPE: FieldType = FieldType::Text;
}
impl FieldTypeOf for i64 {
    const FIELD_TYPE: FieldType = FieldType::Integer;
}
impl FieldTypeOf for f64 {
    const FIELD_TYPE: FieldType = FieldType::Float;
}
impl FieldTypeOf for bool {
    const FIELD_TYPE: FieldType = FieldType::Bool;
}
impl FieldTypeOf for onrush_core::Decimal {
    const FIELD_TYPE: FieldType = FieldType::Numeric;
}
impl FieldTypeOf for onrush_core::uuid::Uuid {
    const FIELD_TYPE: FieldType = FieldType::Uuid;
}
/// A nullable column reports the *inner* scalar kind — a `bool` field and an
/// `Option<bool>` field are both `Bool`-typed for casting/introspection; what differs is
/// that the `Option` one can hold `NULL` (see [`FromValue`] for
/// `Option<T>`). This is what lets `#[derive(Resource)]` accept `Option<bool>` columns.
impl<T: FieldTypeOf> FieldTypeOf for Option<T> {
    const FIELD_TYPE: FieldType = T::FIELD_TYPE;
}

/// A validation constraint on a writable attribute. Declared once (on the field) and
/// used in *two* places: the generated [`Changeset`] enforces it, and the
/// [`ResourceSchema`] exposes it — so extensions (forms, OpenAPI, AI tool schemas) see
/// the same rules the server enforces. Populated by `#[derive(Resource)]`; a
/// hand-written `impl Resource` that validates imperatively inside
/// [`Resource::changeset`] leaves it empty.
///
/// `#[non_exhaustive]`: a `match` on it needs a `_` arm, so a later rule is not a breaking
/// change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Constraint {
    /// The attribute must be present and non-empty.
    Required,
    /// Minimum string length.
    MinLen(usize),
    /// Maximum string length.
    MaxLen(usize),
    /// Minimum numeric value.
    Min(i64),
    /// Maximum numeric value.
    Max(i64),
    /// Minimum value of a `Decimal` field: exact decimal text such as `"0.01"`. A string
    /// on the wire, like the value that it bounds.
    #[serde(rename = "min")]
    MinNumeric(&'static str),
    /// Maximum value of a `Decimal` field: exact decimal text such as `"999.99"`.
    #[serde(rename = "max")]
    MaxNumeric(&'static str),
    /// The text must look like an email address (`#[rush(email)]`; JSON Schema
    /// `format: email`).
    Email,
    /// The text must be an absolute `http`/`https` URL (`#[rush(url)]`; JSON Schema
    /// `format: uri`).
    Url,
    /// The text must be exactly one of the listed values (`#[rush(one_of = [..])]`; JSON
    /// Schema `enum`).
    OneOf(&'static [&'static str]),
    /// The column is **read-only** (`#[rush(readonly)]`): it is serialized and queryable but
    /// never accepted from client input — only server code can write it, via
    /// [`Changeset::put`]. Appears on [`ResourceSchema::queryable_fields`] (not on the
    /// writable `fields`); JSON Schema `readOnly: true`.
    ReadOnly,
    /// A `Decimal` field has exactly this many decimal places (`#[rush(scale = N)]`). A
    /// write with more places is a validation error. A write with fewer is padded with zeros,
    /// and the serialized value always has `N` places. JSON Schema and MCP carry it as a
    /// `pattern`. `conn.form_for` carries it as the `pattern` of the input.
    Scale(u8),
    /// The text is long-form (`#[rush(textarea)]`): `conn.form_for` renders a multi-line
    /// `<textarea>` instead of a one-line input. A display hint only — nothing is validated
    /// and JSON Schema / MCP ignore it.
    Textarea,
    /// The input names a row of the resource called here (`#[rush(references = Product)]` on
    /// an action input). The derived forms offer a `<select>` of its rows when it has a
    /// `#[rush(label)]` column (ADR 0011).
    References(&'static str),
    /// The value of the column when a create does not send it (`#[rush(default = ..)]`).
    /// JSON Schema and MCP carry it as `default`, and `conn.form_for` pre-fills the new-record
    /// form with it. It never applies to an update.
    Default(DefaultLit),
}

/// The literal of a `#[rush(default = ..)]`, checked at compile time against the field type.
/// Floats and decimals keep their source text, so the value stays exact and the type stays
/// `Eq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DefaultLit {
    /// A `bool` column.
    Bool(bool),
    /// An integer column (also a `datetime` in epoch seconds and a `decimal` in minor units).
    Int(i64),
    /// An `f64` column: the text of a number such as `"1.5"`.
    Number(&'static str),
    /// A text column.
    Text(&'static str),
    /// A `Decimal` column: exact decimal text such as `"19.99"`, already padded to its `scale`.
    Decimal(&'static str),
}

impl DefaultLit {
    /// The value that a create writes for this default.
    pub fn to_value(self) -> Value {
        match self {
            DefaultLit::Bool(b) => Value::Bool(b),
            DefaultLit::Int(n) => Value::Int(n),
            DefaultLit::Number(t) => Value::Float(t.parse().unwrap_or_default()),
            DefaultLit::Text(t) => Value::Text(t.to_string()),
            DefaultLit::Decimal(t) => t
                .parse()
                .map_or_else(|_| Value::Text(t.to_string()), Value::Decimal),
        }
    }

    /// The literal as a JSON value, in the shape of its column on the wire: a decimal is a
    /// string.
    pub fn to_json(self) -> serde_json::Value {
        match self {
            DefaultLit::Bool(b) => serde_json::json!(b),
            DefaultLit::Int(n) => serde_json::json!(n),
            DefaultLit::Number(t) => serde_json::json!(t.parse::<f64>().unwrap_or_default()),
            DefaultLit::Text(t) | DefaultLit::Decimal(t) => serde_json::json!(t),
        }
    }

    /// The literal as the text of an HTML input value.
    pub fn to_input_text(self) -> String {
        match self {
            DefaultLit::Bool(b) => b.to_string(),
            DefaultLit::Int(n) => n.to_string(),
            DefaultLit::Number(t) | DefaultLit::Text(t) | DefaultLit::Decimal(t) => t.to_string(),
        }
    }
}

impl Serialize for DefaultLit {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

/// One `#[rush(default = ..)]` of a resource: the column, its literal, and whether the Rust
/// type is an `Option`. Not public API beyond [`Resource::rush_defaults`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnDefault {
    /// The column name.
    pub field: &'static str,
    /// The value that a create writes when the request does not send the column.
    pub literal: DefaultLit,
    /// Whether the field is an `Option`. A nullable column keeps an explicit `null`; a plain
    /// one reads `null` (a blank number input) as "not sent".
    pub nullable: bool,
}

/// A resource's validation hook as `(path, fn)`; see `Resource::RUSH_VALIDATE`. Not public API.
#[doc(hidden)]
pub type RushValidate = (&'static str, fn(RawChangeset) -> RawChangeset);

/// One writable attribute in a [`ResourceSchema`].
///
/// `#[non_exhaustive]`: build one with [`FieldSpec::new`] (+ [`with_description`](Self::with_description)),
/// never a struct literal, so new metadata can be added without breaking callers.
#[derive(Debug, Clone, Copy, Serialize)]
#[non_exhaustive]
pub struct FieldSpec {
    /// The attribute name.
    pub name: &'static str,
    /// Its scalar kind.
    #[serde(rename = "type")]
    pub field_type: FieldType,
    /// Declared validation constraints (empty unless built by `#[derive(Resource)]`).
    pub constraints: &'static [Constraint],
    /// The field's doc comment (`/// Headline shown in lists.`), when it has one.
    /// Flows into the JSON `/schema` + OpenAPI property descriptions and the MCP
    /// tool input schemas.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<&'static str>,
    /// The display name from `#[rush(title = "..")]`. It is the JSON Schema `title` of the
    /// field in `/schema`, OpenAPI and the MCP input schemas. Derived pages read the same name
    /// from [`ResourceSchema::field_title`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<&'static str>,
    /// The filter that narrows the rows of the `<select>` for this reference, from
    /// `#[rush(choices = path::fn)]`. It is a presentation filter: the write path does not apply
    /// it (ADR 0028).
    #[doc(hidden)]
    #[serde(skip)]
    pub choices: Option<ChoicesFn>,
    /// `true` for a column with `#[rush(read_if = ..)]`: some viewers do not get it. The schema
    /// documents are the same for every viewer, so they mark the column with
    /// `"x-read-restricted": true` instead of leaving it out (ADR 0042).
    #[serde(
        rename = "x-read-restricted",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub read_restricted: bool,
}

/// The erased form of a `#[rush(choices = path::fn)]` function: it takes the viewer and
/// returns the filter of the target rows that the picker offers.
pub type ChoicesFn = fn(&onrush_core::Actor) -> crate::FilterNode;

impl FieldSpec {
    /// A field with no description.
    pub const fn new(
        name: &'static str,
        field_type: FieldType,
        constraints: &'static [Constraint],
    ) -> Self {
        Self {
            name,
            field_type,
            constraints,
            description: None,
            title: None,
            choices: None,
            read_restricted: false,
        }
    }

    /// Generated code calls this for `#[rush(read_if = ..)]`.
    #[doc(hidden)]
    pub const fn with_read_restricted(mut self) -> Self {
        self.read_restricted = true;
        self
    }

    /// Attach the display name of the field (`#[rush(title = "..")]`).
    pub const fn with_title(mut self, title: &'static str) -> Self {
        self.title = Some(title);
        self
    }

    /// Generated code calls this for `#[rush(choices = path::fn)]`.
    #[doc(hidden)]
    pub const fn with_choices(mut self, choices: ChoicesFn) -> Self {
        self.choices = Some(choices);
        self
    }

    /// Attach the field's human-readable description.
    pub const fn with_description(mut self, description: &'static str) -> Self {
        self.description = Some(description);
        self
    }
}

/// A page of the derived HTML that a column can be hidden from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DisplayPage {
    /// The table of the index page.
    Index,
    /// The details of the show page.
    Show,
    /// The new and edit forms.
    Form,
}

/// The presentation of one column in the derived pages: a display name and the pages that
/// leave it out. Built from `#[rush(title = "..")]` and `#[rush(hide(..))]`. It never changes
/// what the JSON and MCP edges serialize.
///
/// `#[non_exhaustive]`: build one with [`FieldDisplay::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct FieldDisplay {
    /// The column name.
    pub name: &'static str,
    /// The display name, or `None` for the humanized column name.
    pub title: Option<&'static str>,
    /// The index table leaves the column out.
    pub hide_index: bool,
    /// The show page leaves the column out.
    pub hide_show: bool,
    /// The forms leave the column out.
    pub hide_form: bool,
}

impl FieldDisplay {
    /// A column with the default presentation.
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            title: None,
            hide_index: false,
            hide_show: false,
            hide_form: false,
        }
    }

    /// Set the display name.
    pub const fn with_title(mut self, title: &'static str) -> Self {
        self.title = Some(title);
        self
    }

    /// Leave the column out of the given pages.
    pub const fn hidden_in(mut self, index: bool, show: bool, form: bool) -> Self {
        self.hide_index = index;
        self.hide_show = show;
        self.hide_form = form;
        self
    }
}

/// The erased form of a `#[rush(read_if = path::fn)]` function: it takes the viewer and
/// says whether that viewer may read the column.
pub type ReadIfFn = fn(&onrush_core::Actor) -> bool;

/// A read rule of one column, from `#[rush(read_if = path::fn)]` (ADR 0042).
///
/// `#[non_exhaustive]`: the derive builds one with [`ReadRule::new`].
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct ReadRule {
    /// The column name.
    pub field: &'static str,
    /// Whether the viewer may read the column. It is never asked for `System`.
    pub allow: ReadIfFn,
}

impl ReadRule {
    /// A rule for the column `field`.
    pub const fn new(field: &'static str, allow: ReadIfFn) -> Self {
        Self { field, allow }
    }

    /// Whether `viewer` may read the column. `System` always may. A rule that reads a role of
    /// an actor whose claims are unresolved answers `false` (fail closed): it cannot decide,
    /// and a rule such as `!actor.has_role("guest")` would otherwise show the column.
    pub fn allows(&self, viewer: &onrush_core::Actor) -> bool {
        if viewer.is_system() {
            return true;
        }
        let (allowed, unresolved) =
            onrush_core::actor::track_unresolved_reads(|| (self.allow)(viewer));
        if unresolved {
            tracing::error!(
                field = self.field,
                "a `#[rush(read_if = ..)]` rule asked for the role of an actor whose claims are \
                 unresolved, so the column is hidden. Resolve them first: \
                 `repo.resolve_actor(actor).await?` (an actor from `conn.actor()` is already \
                 resolved). Resolution needs a claims source: \
                 `Repo::builder().claims_from::<User>(|user| ..)`"
            );
            return false;
        }
        allowed
    }
}

impl std::fmt::Debug for ReadRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadRule")
            .field("field", &self.field)
            .finish_non_exhaustive()
    }
}

/// One scalar emitted by the resource's Serialize implementation.
///
/// `#[non_exhaustive]`: build one with [`OutputFieldSpec::new`], never a struct literal.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct OutputFieldSpec {
    pub name: &'static str,
    pub field_type: FieldType,
    pub nullable: bool,
}

impl OutputFieldSpec {
    /// An output scalar.
    pub const fn new(name: &'static str, field_type: FieldType, nullable: bool) -> Self {
        Self {
            name,
            field_type,
            nullable,
        }
    }
}

/// The category of an [`ActionSpec`] — the verb shape extensions map to a protocol
/// (HTTP method, MCP tool kind, …). Phase A covers the standard CRUD set; custom
/// actions arrive with the derive macro (see ADR 0001).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// Insert a new record.
    Create,
    /// Read one or many records (non-mutating).
    Read,
    /// Update an existing record.
    Update,
    /// Delete a record.
    Destroy,
    /// An app-defined action beyond CRUD, declared with `#[onrush::actions]`.
    Custom,
}

/// The shape of a [`RelationshipSpec`] — how one resource references another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelKind {
    /// This resource holds the foreign key (e.g. `Post` → `User` via `author_id`).
    BelongsTo,
    /// The other resource holds the foreign key, one per record.
    HasOne,
    /// The other resource holds the foreign key, many per record.
    HasMany,
    /// Distinct targets reached through an explicit join resource.
    ManyToMany,
}

/// A declared relationship to another resource, by **name** (so the schema stays a flat,
/// cycle-free, introspectable value; the registry resolves the target). Descriptive
/// metadata for extensions (admin links, OpenAPI `$ref`s, AI tool context) — it doesn't
/// itself load related records.
///
/// `#[non_exhaustive]`: build one with [`RelationshipSpec::new`], never a struct literal.
#[derive(Debug, Clone, Copy, Serialize)]
#[non_exhaustive]
pub struct RelationshipSpec {
    /// The relationship name (e.g. `"author"` for a `belongs_to`).
    pub name: &'static str,
    /// Its shape.
    pub kind: RelKind,
    /// The related resource's name (e.g. `"User"`).
    pub target: &'static str,
    /// The foreign-key column, when this resource holds it (`belongs_to`).
    pub foreign_key: Option<&'static str>,
    /// Name of the join resource for a many-to-many relation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub through: Option<&'static str>,
}

impl RelationshipSpec {
    /// A relationship to the resource named `target`.
    pub const fn new(
        name: &'static str,
        kind: RelKind,
        target: &'static str,
        foreign_key: Option<&'static str>,
    ) -> Self {
        Self {
            name,
            kind,
            target,
            foreign_key,
            through: None,
        }
    }

    /// The resource that holds the two foreign keys.
    pub const fn through(mut self, join: &'static str) -> Self {
        self.through = Some(join);
        self
    }
}

/// A uniqueness constraint (read from Toasty's `#[unique]`). Lets extensions build
/// lookups/upserts and (for `onrush-auth`) find a user by `email`. Single-field for now.
///
/// `#[non_exhaustive]`: build one with [`IdentitySpec::new`], never a struct literal.
#[derive(Debug, Clone, Copy, Serialize)]
#[non_exhaustive]
pub struct IdentitySpec {
    /// The identity name (the field name, e.g. `"email"`).
    pub name: &'static str,
    /// The columns that together must be unique.
    pub fields: &'static [&'static str],
}

impl IdentitySpec {
    /// A uniqueness constraint over `fields`.
    pub const fn new(name: &'static str, fields: &'static [&'static str]) -> Self {
        Self { name, fields }
    }
}

/// What an action returns, so a generator knows the response shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Returns {
    /// A single record.
    Record,
    /// A list of records.
    Collection,
    /// No body (e.g. a delete).
    Unit,
}

/// The edges (surfaces) a typed action is projected onto: `html`, `json` and `mcp`.
/// `#[action(edges(json, mcp))]` narrows an action to those; the default is all of them.
/// `#[action(edges(none))]` is [`Edges::NONE`]: only Rust code runs the action.
///
/// `html` is read by the derived HTML surface: `routes!`'s `derived R { actions … }` mounts
/// only an action whose edges include it (a compile error otherwise).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Edges(u8);

impl Edges {
    /// No edge.
    pub const NONE: Edges = Edges(0);
    /// The derived HTML edge (`routes!`'s `derived`).
    pub const HTML: Edges = Edges(1);
    /// The JSON API edge (`onrush-json`).
    pub const JSON: Edges = Edges(2);
    /// The MCP edge (`onrush-mcp`).
    pub const MCP: Edges = Edges(4);
    /// Every edge: the default of a typed action.
    pub const ALL: Edges = Edges(7);

    /// Every edge of `self` and of `other`.
    pub const fn union(self, other: Edges) -> Edges {
        Edges(self.0 | other.0)
    }

    /// Whether every edge of `other` is also in `self`.
    pub const fn contains(self, other: Edges) -> bool {
        self.0 & other.0 == other.0
    }

    /// The edge names, in a fixed order (`["html", "json", "mcp"]` for [`ALL`](Self::ALL)).
    pub fn names(self) -> Vec<&'static str> {
        [
            (Self::HTML, "html"),
            (Self::JSON, "json"),
            (Self::MCP, "mcp"),
        ]
        .into_iter()
        .filter(|(edge, _)| self.contains(*edge))
        .map(|(_, name)| name)
        .collect()
    }
}

impl Serialize for Edges {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        self.names().serialize(s)
    }
}

/// A machine-readable description of one operation on a resource. This is the
/// abstraction extensions enumerate: map `kind` to a verb, build an input schema from
/// `accepts`, flag read-only tools via `mutating`, route member actions via `member`.
/// It describes the standard CRUD actions and the typed actions of `#[onrush::actions]`.
///
/// `#[non_exhaustive]`: build one with [`ActionSpec::new`] (+ [`with_description`](Self::with_description)),
/// never a struct literal, so new metadata can be added without breaking callers. `Copy` and
/// `const`-buildable.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct ActionSpec {
    /// The action name, e.g. `"create"`, `"list"`, `"show"`, `"update"`, `"destroy"`.
    pub name: &'static str,
    /// Its category.
    pub kind: ActionKind,
    /// The attributes this action casts from input (its mass-assignment allowlist).
    pub accepts: &'static [&'static str],
    /// Whether it operates on a single existing record (needs an id).
    pub member: bool,
    /// The response shape.
    pub returns: Returns,
    /// Whether it mutates state (read-only actions are safe to cache / expose as
    /// read-only AI tools).
    pub mutating: bool,
    /// What the action does, in the author's words. When set it replaces the synthetic
    /// text in MCP tool descriptions and is the OpenAPI operation's `description` (the
    /// operation's `summary` stays the short synthetic line).
    pub description: Option<&'static str>,
    /// Declared with `#[onrush::actions]` (a typed action). The built-in CRUD descriptions
    /// have `false`. A typed action runs through the data layer's scope, policy and
    /// validation. Set by [`typed`](Self::typed).
    pub typed: bool,
    /// The edges that project this action ([`Edges::ALL`] unless narrowed). A typed action
    /// narrows itself with `#[action(edges(..))]`. A built-in CRUD action is [`Edges::NONE`]
    /// when the resource leaves it out of `#[rush(operations(..))]`.
    pub edges: Edges,
    /// Opted in to the bulk form on the edges with `#[action(many)]`: JSON `POST {base}/{name}`
    /// with `{"ids": [..]}`, the MCP tool `{resource}_{name}_many`, and the derived index page's
    /// checkboxes. `false` otherwise: the action is reachable in bulk only through
    /// [`ActorRepo::run_many`](crate::ActorRepo::run_many). A member action only.
    pub many: bool,
    /// Declared `#[action(prepare = path)]`: the engine runs that async function before it opens
    /// the write transaction, and the body reads its value with `ctx.prepared::<T>()`.
    pub prepare: bool,
    /// The action's input struct (`input: &T`, `#[derive(ActionInput)]`): values the body reads
    /// that are not columns. `None` for an action with only column arguments.
    pub input: Option<&'static crate::input::InputSchema>,
    /// Declared `#[action(available = path)]`: a cosmetic predicate on the stored row. The
    /// derived HTML pages hide the action's button when it answers `false`. The argument is the
    /// row as `&dyn Any` (the macro downcasts it to the model). No edge, policy or engine
    /// reads it: the action still runs when something calls it. Always `None` for a built-in
    /// CRUD action and for a collection action. See [`available_for`](Self::available_for).
    pub available: Option<fn(&dyn std::any::Any) -> bool>,
    /// Declared `#[action(done = "..")]`: the flash message of the derived pages after the
    /// action succeeds. `None` uses the default (`"Done: {action}."`).
    pub done: Option<&'static str>,
}

impl ActionSpec {
    /// An action with no description.
    pub const fn new(
        name: &'static str,
        kind: ActionKind,
        accepts: &'static [&'static str],
        member: bool,
        returns: Returns,
        mutating: bool,
    ) -> Self {
        Self {
            name,
            kind,
            accepts,
            member,
            returns,
            mutating,
            description: None,
            typed: false,
            edges: Edges::ALL,
            many: false,
            prepare: false,
            input: None,
            available: None,
            done: None,
        }
    }

    /// Whether the action's button shows for `row`: `true` unless `#[action(available = ..)]`
    /// answers `false`. Cosmetic (HTML pages only); the engine and the policies decide every run.
    pub fn available_for<R: std::any::Any>(&self, row: &R) -> bool {
        self.available.is_none_or(|f| f(row))
    }

    /// The names of the secret fields (`Secret`) of the action's input struct. Empty when the
    /// action has none.
    pub fn secret_inputs(&self) -> &'static [&'static str] {
        self.input.map_or(&[], |i| i.secret_names)
    }

    /// Zero the values of the secret input fields in `params`, a map that an edge owns (a form
    /// map, a JSON object turned into params). A repeated key (`name[0]`) is zeroed too. The keys
    /// stay, with an empty value. Returns the number of values zeroed, and emits a `debug` event
    /// on the target `onrush::secret_scrub` with that number (never a value).
    ///
    /// Every edge calls this when the run ends, on success and on error, so one rule holds for
    /// all of them. A no-op for an action without a secret input.
    pub fn scrub_secrets(&self, params: &mut std::collections::BTreeMap<String, String>) -> usize {
        use zeroize::Zeroize;
        let names = self.secret_inputs();
        if names.is_empty() {
            return 0;
        }
        let mut zeroed = 0;
        for (key, value) in params.iter_mut() {
            let base = key.split_once('[').map_or(key.as_str(), |(b, _)| b);
            if names.contains(&base) && !value.is_empty() {
                value.zeroize();
                zeroed += 1;
            }
        }
        if zeroed > 0 {
            tracing::debug!(
                target: "onrush::secret_scrub",
                action = self.name,
                zeroed,
                "zeroed the secret input values of a call"
            );
        }
        zeroed
    }

    /// Attach the action's human-readable description.
    pub const fn with_description(mut self, description: &'static str) -> Self {
        self.description = Some(description);
        self
    }

    /// Mark the action as typed (`#[onrush::actions]`), projected onto `edges`.
    pub const fn typed(mut self, edges: Edges) -> Self {
        self.typed = true;
        self.edges = edges;
        self
    }

    /// Opt the (typed, member) action in to the bulk form on the edges (`#[action(many)]`).
    pub const fn many(mut self) -> Self {
        self.many = true;
        self
    }

    /// Mark the action as one that declares a `prepare` function (`#[action(prepare = path)]`).
    pub const fn with_prepare(mut self) -> Self {
        self.prepare = true;
        self
    }

    /// Set the cosmetic availability predicate (`#[action(available = path)]`).
    pub const fn with_available(mut self, available: fn(&dyn std::any::Any) -> bool) -> Self {
        self.available = Some(available);
        self
    }

    /// Set the flash message of a successful run on the derived pages (`#[action(done = "..")]`).
    pub const fn with_done(mut self, done: &'static str) -> Self {
        self.done = Some(done);
        self
    }

    /// Set the action's input struct (`input: &T` in the signature).
    pub const fn with_input(mut self, input: &'static crate::input::InputSchema) -> Self {
        self.input = Some(input);
        self
    }

    /// Whether any edge projects this action. A typed action that declares `edges(none)` is
    /// run from Rust only; the public `/schema`, OpenAPI and MCP listings leave it out.
    pub const fn projected(&self) -> bool {
        self.edges.0 != 0
    }

    /// Whether `edge` projects this action: a typed action narrows by edge
    /// (`#[action(edges(..))]`), a CRUD action by `#[rush(operations(..))]`.
    pub const fn enabled_on(&self, edge: Edges) -> bool {
        self.edges.contains(edge)
    }

    /// Take a built-in CRUD action off every edge (`#[rush(operations(..))]` leaves it out).
    /// Rust code still runs it: `repo.destroy` is not an edge.
    pub const fn not_exposed(mut self) -> Self {
        self.edges = Edges::NONE;
        self
    }
}

impl Serialize for ActionSpec {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = s.serialize_map(None)?;
        m.serialize_entry("name", self.name)?;
        m.serialize_entry("kind", &self.kind)?;
        m.serialize_entry("accepts", self.accepts)?;
        m.serialize_entry("member", &self.member)?;
        m.serialize_entry("returns", &self.returns)?;
        m.serialize_entry("mutating", &self.mutating)?;
        if let Some(d) = self.description {
            m.serialize_entry("description", d)?;
        }
        if self.typed {
            m.serialize_entry("typed", &true)?;
            m.serialize_entry("edges", &self.edges)?;
            if self.many {
                m.serialize_entry("many", &true)?;
            }
            if let Some(input) = self.input {
                m.serialize_entry("input", input)?;
            }
        }
        m.end()
    }
}

/// A machine-readable description of a resource: its name, writable attributes (with
/// types), and the operations it supports. Extensions read this to generate behavior —
/// JSON endpoints, an OpenAPI document, MCP tools — without hand-written glue.
///
/// `fields` covers the *writable* attributes (the mass-assignment allowlist) with their
/// [`Constraint`]s; record output goes through `Serialize`, which includes the key and
/// any non-writable columns. `relationships`, `identities`, and custom `actions` are
/// declared on the model with `#[derive(Resource)]` (relationships/identities read from
/// Toasty's `#[belongs_to]`/`#[has_many]`/`#[has_one]`/`#[unique]`).
///
/// Construct it through `#[derive(Resource)]`, or [`ResourceSchema::new`] for a
/// hand-written `impl Resource`. The struct is `#[non_exhaustive]`: new metadata
/// (like [`description`](Self::description)) is added without breaking callers, but a
/// struct literal is no longer possible outside this crate.
#[derive(Debug, Clone, Copy, Serialize)]
#[non_exhaustive]
pub struct ResourceSchema {
    /// The resource (model) name, e.g. `"Post"`.
    pub name: &'static str,
    /// The struct's doc comment, when it has one. Flows into the JSON `/schema`,
    /// the OpenAPI component schemas and the MCP tool descriptions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<&'static str>,
    /// The display name of the resource from the struct-level `#[rush(title = "Order line")]`.
    /// The derived pages use it as the singular name (headings, "Order line created."), and
    /// OpenAPI uses it as the `title` of the component schema.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<&'static str>,
    /// The presentation of the columns that declare `title` or `hide(..)`. Derived pages read
    /// it. Not serialized: the `title` of a field is in its [`FieldSpec`].
    #[serde(skip)]
    pub display: &'static [FieldDisplay],
    /// The permitted (mass-assignable) attributes, in declaration order.
    pub fields: &'static [FieldSpec],
    /// Every column [`Repo::query`](crate::Repo::query) can sort/filter on — a
    /// **superset** of [`fields`](Self::fields) that additionally includes the
    /// `#[key]` column, `#[rush(actor)]`'s owner column, and framework-managed
    /// timestamp columns (none of those are mass-assignable, but "sort by id/
    /// created_at descending" is still a real query). Excludes
    /// `#[rush(private)]`/`#[rush(skip)]`/`#[rush(attachment)]` columns — those
    /// stay unreachable from anything client-facing, including implicitly through
    /// response ordering — and the `#[rush(soft_delete)]` marker: every spec-based
    /// read auto-excludes soft-deleted rows unless the caller opts into
    /// `with_trashed()`, so filtering on the marker itself would validate and then
    /// always return zero rows. A hand-written `impl Resource` leaves this empty: with
    /// no typed field access there is no query bridge to run a spec against at all —
    /// see [`Repo::query`](crate::Repo::query)'s docs.
    pub queryable_fields: &'static [FieldSpec],
    /// Declared relationships to other resources, read from Toasty's
    /// `#[belongs_to]`/`#[has_many]`/`#[has_one]` (empty when none are declared).
    pub relationships: &'static [RelationshipSpec],
    /// Uniqueness constraints, read from Toasty's `#[unique]` (empty when none are
    /// declared).
    pub identities: &'static [IdentitySpec],
    /// The operations the resource supports: the standard CRUD set, plus any
    /// typed action of `#[onrush::actions]`. Serialized without the actions that declare
    /// `edges(none)` (see [`ActionSpec::projected`]).
    #[serde(serialize_with = "serialize_projected_actions")]
    pub actions: &'static [ActionSpec],
    /// Names of `#[rush(private)]` fields — settable internally but stripped from
    /// serialized output (see [`redact`]). Not serialized: it's only needed
    /// server-side, and exposing it would leak the private field *names*.
    #[serde(skip)]
    pub private: &'static [&'static str],
    /// Names of the writable fields that accept `null` (the `Option` columns), in
    /// declaration order. [`action_inputs`](Self::action_inputs) reads it, and it is the
    /// default of [`Resource::nullable_input_fields`]. Not serialized.
    #[serde(skip)]
    pub nullable_inputs: &'static [&'static str],
    /// The read rules of the columns that declare `#[rush(read_if = ..)]` (ADR 0042). Not
    /// serialized: a rule is a function. The schema document marks each such column with
    /// `x-read-restricted` instead (see [`read_restricted`](Self::read_restricted)).
    #[serde(skip)]
    pub read_rules: &'static [ReadRule],
    /// Required precondition on updates, separate from the writable fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_version: Option<&'static str>,
}

fn serialize_projected_actions<S: serde::Serializer>(
    actions: &&'static [ActionSpec],
    s: S,
) -> std::result::Result<S::Ok, S::Error> {
    s.collect_seq(actions.iter().filter(|a| a.projected()))
}

impl ResourceSchema {
    /// An empty schema named `name`: no fields, relationships, identities, actions or
    /// description. Fill it with the named `with_*` methods (all `const`), so the slices
    /// can never be swapped by position:
    ///
    /// ```ignore
    /// const SCHEMA: &ResourceSchema = &ResourceSchema::new("Post")
    ///     .with_fields(&[/* writable */])
    ///     .with_queryable_fields(&[/* a superset of the writable fields */])
    ///     .with_actions(&[/* ActionSpec::new(..) */]);
    /// ```
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            description: None,
            title: None,
            display: &[],
            fields: &[],
            queryable_fields: &[],
            relationships: &[],
            identities: &[],
            actions: &[],
            private: &[],
            nullable_inputs: &[],
            read_rules: &[],
            lock_version: None,
        }
    }

    /// Set the optimistic locking column for edit forms and API schemas.
    pub const fn with_lock_version(mut self, name: Option<&'static str>) -> Self {
        self.lock_version = name;
        self
    }

    /// Set the writable attributes ([`fields`](Self::fields)).
    pub const fn with_fields(mut self, fields: &'static [FieldSpec]) -> Self {
        self.fields = fields;
        self
    }

    /// Set the sortable/filterable columns ([`queryable_fields`](Self::queryable_fields)).
    pub const fn with_queryable_fields(mut self, fields: &'static [FieldSpec]) -> Self {
        self.queryable_fields = fields;
        self
    }

    /// Set the declared relationships.
    pub const fn with_relationships(mut self, relationships: &'static [RelationshipSpec]) -> Self {
        self.relationships = relationships;
        self
    }

    /// Set the uniqueness constraints.
    pub const fn with_identities(mut self, identities: &'static [IdentitySpec]) -> Self {
        self.identities = identities;
        self
    }

    /// Whether the generated `edge` projects the built-in CRUD operation `name` (`"list"`,
    /// `"show"`, `"create"`, `"update"` or `"destroy"`) of this resource. `true` unless
    /// `#[rush(operations(..))]` left it out. A schema without that action (a hand-written
    /// `impl Resource` that declares no catalog) exposes every operation.
    pub fn exposes(&self, name: &str, edge: Edges) -> bool {
        self.actions
            .iter()
            .find(|a| !a.typed && a.name == name)
            .is_none_or(|a| a.enabled_on(edge))
    }

    /// Set the operations the resource supports.
    pub const fn with_actions(mut self, actions: &'static [ActionSpec]) -> Self {
        self.actions = actions;
        self
    }

    /// The inputs of an action, in declaration order: the writable fields it names in
    /// `#[action(args(..))]`, then the fields of its input struct, with their types and
    /// constraints. A name is never both (`#[onrush::actions]` refuses it). This is the one list every
    /// edge (JSON, MCP, the derived forms) builds the action's input from; map an entry to a
    /// JSON Schema property with [`schema::json_property`](crate::schema::json_property).
    ///
    /// An input is nullable when its column is in [`nullable_inputs`](Self::nullable_inputs)
    /// and the action is typed. The built-in update also accepts the locking column as
    /// a precondition. All other column inputs must be writable.
    pub fn action_inputs(&self, action: &ActionSpec) -> impl Iterator<Item = ActionInputField> {
        let fields = self.fields;
        let version = self
            .lock_version
            .filter(|_| action.name == "update" && !action.typed);
        let queryable = self.queryable_fields;
        let nullable = self.nullable_inputs;
        let typed = action.typed;
        let columns = action.accepts.iter().filter_map(move |name| {
            let source = if version == Some(*name) {
                queryable
            } else {
                fields
            };
            let field = source.iter().find(|f| f.name == *name)?;
            Some(ActionInputField::column(
                field,
                typed && nullable.contains(&field.name),
            ))
        });
        let input = action
            .input
            .into_iter()
            .flat_map(|schema| schema.fields.iter().map(ActionInputField::input));
        columns.chain(input)
    }

    /// Set the names of the nullable writable fields ([`nullable_inputs`](Self::nullable_inputs)).
    pub const fn with_nullable_inputs(mut self, names: &'static [&'static str]) -> Self {
        self.nullable_inputs = names;
        self
    }

    /// Set the names of the `#[rush(private)]` fields.
    pub const fn with_private(mut self, private: &'static [&'static str]) -> Self {
        self.private = private;
        self
    }

    /// Attach the resource's human-readable description.
    pub const fn with_description(mut self, description: &'static str) -> Self {
        self.description = Some(description);
        self
    }

    /// Set the display name of the resource.
    pub const fn with_title(mut self, title: &'static str) -> Self {
        self.title = Some(title);
        self
    }

    /// Set the read rules of the columns ([`read_rules`](Self::read_rules)).
    pub const fn with_read_rules(mut self, rules: &'static [ReadRule]) -> Self {
        self.read_rules = rules;
        self
    }

    /// Whether the column `name` has a read rule (`#[rush(read_if = ..)]`). The schema
    /// documents mark such a column, because they are not per viewer.
    pub fn read_restricted(&self, name: &str) -> bool {
        self.read_rules.iter().any(|r| r.field == name)
    }

    /// Look up a field for a viewer-scoped query, including on an empty result.
    pub fn readable_field(&self, name: &str, viewer: &onrush_core::Actor) -> Option<&FieldSpec> {
        self.queryable_fields
            .iter()
            .find(|f| f.name == name && self.can_read(name, viewer))
    }

    /// Whether `viewer` may read the column `name`. `true` for a column with no read rule and
    /// for `System`. A `private` column is a different rule: nobody reads it.
    ///
    /// A rule that asks for a role of a user whose claims are unresolved (an `Actor::user(id)`
    /// built by hand, or an app with no claims source) cannot decide: the column is hidden (fail
    /// closed), whatever the rule returned, and onrush logs an error.
    pub fn can_read(&self, name: &str, viewer: &onrush_core::Actor) -> bool {
        viewer.is_system()
            || self
                .read_rules
                .iter()
                .filter(|r| r.field == name)
                .all(|r| r.allows(viewer))
    }

    /// The columns that `viewer` may not read, by the read rules. Empty for `System`. See
    /// [`can_read`](Self::can_read) for a rule that reads an unresolved role.
    pub fn hidden_for(&self, viewer: &onrush_core::Actor) -> Vec<&'static str> {
        if viewer.is_system() {
            return Vec::new();
        }
        self.read_rules
            .iter()
            .filter(|r| !r.allows(viewer))
            .map(|r| r.field)
            .collect()
    }

    /// Set the presentation of the columns ([`display`](Self::display)).
    pub const fn with_display(mut self, display: &'static [FieldDisplay]) -> Self {
        self.display = display;
        self
    }

    /// The display name of the column `name` (`#[rush(title = "..")]`), if it has one.
    pub fn field_title(&self, name: &str) -> Option<&'static str> {
        self.display
            .iter()
            .find(|d| d.name == name)
            .and_then(|d| d.title)
    }

    /// The columns that `#[rush(hide(index, show))]` leaves out of **both** read pages of the
    /// derived HTML, but that the JSON, MCP and CSV edges still serve to each reader of the row.
    /// No page shows such a column, so it looks like a secret, and `hide` is a layout setting:
    /// a secret needs `read_if` or `private`. A column with either is not in this list. A column
    /// that one read page still shows (`hide(index)` on a long text) is layout, and is not in it.
    pub fn hidden_but_served(&self) -> Vec<&'static str> {
        self.display
            .iter()
            .filter(|d| d.hide_index && d.hide_show)
            .map(|d| d.name)
            .filter(|n| !self.private.contains(n))
            .filter(|n| !self.read_rules.iter().any(|r| r.field == *n))
            .collect()
    }

    /// Whether the column `name` is left out of `page` (`#[rush(hide(..))]`).
    pub fn is_hidden_in(&self, name: &str, page: DisplayPage) -> bool {
        self.display
            .iter()
            .find(|d| d.name == name)
            .is_some_and(|d| match page {
                DisplayPage::Index => d.hide_index,
                DisplayPage::Show => d.hide_show,
                DisplayPage::Form => d.hide_form,
            })
    }

    /// The description of the writable or queryable field `name`, if it has one.
    pub fn field_description(&self, name: &str) -> Option<&'static str> {
        self.fields
            .iter()
            .chain(self.queryable_fields.iter())
            .find(|f| f.name == name)
            .and_then(|f| f.description)
    }
}

/// Remove a resource's `#[rush(private)]` fields from a serialized record (or an array
/// of records) before it's published — so secrets like a password hash never leave the
/// server. A no-op when the schema has no private fields.
///
/// As of the structural-redaction change, `#[derive(Resource)]` generates a `Serialize`
/// impl that already omits private fields, so serializing a model never includes them in
/// the first place — that is the real guarantee, including for **nested/embedded** records
/// (each model redacts itself when serialized).
///
/// This function is a **shallow, secondary guard**, kept for back-compat and applied by
/// output-producing extensions (`onrush-json`, `onrush-mcp`) as defense-in-depth. It strips the
/// schema's private keys from a **top-level object, or an array of objects, only** — it
/// does **not** recurse into nested objects, and it knows just the one schema's private
/// names, not those of any embedded resource. So it is *not* a substitute for structural
/// redaction: don't rely on it to scrub a hand-built `serde_json::Value` that nests records
/// (serialize the models instead, which is safe by construction).
pub fn redact(schema: &ResourceSchema, mut value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    if schema.private.is_empty() {
        return value;
    }
    let strip = |obj: &mut serde_json::Map<String, Value>| {
        for key in schema.private {
            obj.remove(*key);
        }
    };
    match &mut value {
        Value::Object(obj) => strip(obj),
        Value::Array(items) => {
            for item in items {
                if let Value::Object(obj) = item {
                    strip(obj);
                }
            }
        }
        _ => {}
    }
    value
}

/// [`redact`], and also drop the columns that `viewer` may not read (`#[rush(read_if = ..)]`).
/// A hidden column is **absent** from the object, never `null`. `System` sees every column that
/// is not `private`. Every onrush edge calls this on each row that it serializes. Call it in a
/// hand-written endpoint too: a plain `Serialize` of the model cannot know the viewer.
///
/// Like [`redact`], it handles a top-level object or an array of objects only.
pub fn project(
    schema: &ResourceSchema,
    value: serde_json::Value,
    viewer: &onrush_core::Actor,
) -> serde_json::Value {
    use serde_json::Value;
    let mut value = redact(schema, value);
    let hidden = schema.hidden_for(viewer);
    if hidden.is_empty() {
        return value;
    }
    let strip = |obj: &mut serde_json::Map<String, Value>| {
        for key in &hidden {
            obj.remove(*key);
        }
    };
    match &mut value {
        Value::Object(obj) => strip(obj),
        Value::Array(items) => {
            for item in items {
                if let Value::Object(obj) = item {
                    strip(obj);
                }
            }
        }
        _ => {}
    }
    value
}

/// The JSON object of `row` as `viewer` may read it: [`project`] of the serialized row. Use it
/// for any template or hand-written response that prints a model: a plain `Serialize` of the
/// model cannot know the viewer, so `context! { order => order }` prints a `#[rush(read_if)]`
/// column to every viewer (ADR 0061). In a request, [`Conn::view`] reads the viewer for you.
///
/// The result has no `private` column, and none that `viewer` may not read. A hidden column is
/// absent, never `null`. `System` sees every column that is not `private`. A bare
/// `Actor::user(id)` has no resolved roles, so a rule that asks a role hides its column (fail
/// closed): resolve it first with `repo.resolve_actor(actor).await?`.
///
/// [`Conn::view`]: https://docs.rs/onrush-web
pub fn project_for<R: Resource + serde::Serialize>(
    row: &R,
    viewer: &onrush_core::Actor,
) -> serde_json::Value {
    project(
        R::resource_schema(),
        serde_json::to_value(row).unwrap_or(serde_json::Value::Null),
        viewer,
    )
}

/// [`project_for`] for a list of rows: a JSON array.
pub fn project_all_for<R: Resource + serde::Serialize>(
    rows: &[R],
    viewer: &onrush_core::Actor,
) -> serde_json::Value {
    serde_json::Value::Array(rows.iter().map(|r| project_for(r, viewer)).collect())
}

/// The `params` of a client write without the columns that `actor` may not read
/// (`#[rush(read_if = ..)]`, ADR 0042). A viewer who cannot read a column cannot write it: the
/// key is dropped, as a mass-assignment key outside `cast` is. `System` and a resource with no
/// read rule borrow `params` as they are.
pub(crate) fn writable_params<'p, R: Resource>(
    params: &'p std::collections::BTreeMap<String, String>,
    actor: &onrush_core::Actor,
) -> std::borrow::Cow<'p, std::collections::BTreeMap<String, String>> {
    let hidden = R::resource_schema().hidden_for(actor);
    if hidden.is_empty() || !params.keys().any(|k| hidden.contains(&k.as_str())) {
        return std::borrow::Cow::Borrowed(params);
    }
    std::borrow::Cow::Owned(
        params
            .iter()
            .filter(|(k, _)| !hidden.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    )
}

/// `changeset` without the client input (`cast`) of the columns that `actor` may not read
/// (`#[rush(read_if = ..)]`, ADR 0042): the same drop as [`writable_params`], for a write from a
/// pre-built changeset. A [`put`](crate::Changeset::put) is server code and stays.
pub(crate) fn drop_hidden_input<R: Resource>(
    changeset: crate::RawChangeset,
    actor: &onrush_core::Actor,
) -> crate::RawChangeset {
    let hidden = R::resource_schema().hidden_for(actor);
    if hidden.is_empty() {
        return changeset;
    }
    changeset.drop_external_private(&hidden)
}

/// One registered resource, collected process-wide via [`inventory`] so extensions can
/// *discover* every resource without the app enumerating them (admin UIs, an aggregate
/// schema/OpenAPI document, an MCP tool list) — and so
/// [`Repo::builder().register_all()`](crate::RepoBuilder::register_all) can register
/// every declared model with the database in one call. `#[derive(Resource)]` submits one
/// of these per resource.
pub struct Registered {
    /// Returns the resource's schema.
    pub schema: fn() -> &'static ResourceSchema,
    /// Registers the model (and its relations) with a Toasty [`ModelSet`] — a
    /// monomorphized `<M as toasty::schema::Model>::register`, which is what lets
    /// `register_all` work without the app naming each model.
    ///
    /// [`ModelSet`]: toasty::schema::ModelSet
    pub register: fn(&mut toasty::schema::ModelSet),
    /// Returns the model's [`TypeId`](std::any::TypeId), used by
    /// [`Repo`](crate::Repo) to track which models this process registered (the basis
    /// of the "did you forget `.register::<T>()`" diagnostic).
    pub type_id: fn() -> std::any::TypeId,
    /// Whether the resource has a `#[rush(sequence)]` column: the repo then also registers the
    /// counter table that onrush owns ([`RushSequence`](crate::sequence::RushSequence)).
    pub sequenced: fn() -> bool,
}

inventory::collect!(Registered);

/// Model facts the i64 -> uuid migrator ([`migrate_ids`](crate::migrate_ids)) needs and
/// [`Registered`] does not carry: the toasty model id, the actor owner column and the
/// `#[rush(created_at)]` column. `#[derive(Resource)]` submits one per resource beside its
/// [`Registered`] entry; a plain toasty model registered without the derive has none.
#[doc(hidden)]
pub struct RegisteredMeta {
    /// The toasty model id (`<M as toasty::schema::Model>::id`).
    pub model_id: fn() -> toasty::schema::app::ModelId,
    /// [`Resource::owner_field`].
    pub owner_field: fn() -> Option<&'static str>,
    /// [`Resource::created_at_field`].
    pub created_at_field: fn() -> Option<&'static str>,
    /// [`Resource::parent_field`]: the `#[rush(parent)]` column. A cascade delete reads it
    /// from the child model, which it knows only by id, to name the parent in a notice.
    pub parent_field: fn() -> Option<&'static str>,
    /// [`Resource::soft_delete_field`]: tells a cascade which kind of notice the child gets.
    pub soft_delete_field: fn() -> Option<&'static str>,
    /// [`Resource::resource_schema`]: a cascade that detaches the children leaves their
    /// `#[rush(private)]` key columns out of the notice, as an update does.
    pub schema: fn() -> &'static ResourceSchema,
    /// [`Resource::rush_defaults`]: `rush db diff` adds a column with its declared default.
    pub defaults: fn() -> &'static [ColumnDefault],
    /// [`Resource::rush_data_layer_gates_reads`]: a refused delete counts the rows of a blocking
    /// table only when no read rule hides some of them (the count would leak them).
    pub gates_reads: fn() -> bool,
    /// [`Resource::rush_reads_all`]: a refused delete counts the rows of a read-gated blocking
    /// table for an actor whose read rule matches every one of them (the count leaks nothing).
    pub reads_all: fn(&onrush_core::Actor, u8) -> bool,
    /// [`Resource::RUSH_AUDITED`]: a cascade that deletes or detaches rows of an audited table
    /// writes an audit row for each, and the repo registers the audit table.
    pub audited: bool,
    /// Follow only the declared parent when attributing an audit entry.
    pub parent_model: fn() -> Option<toasty::schema::app::ModelId>,
    /// The stable table key when this model is a workspace root.
    pub workspace: fn() -> Option<&'static str>,
}

/// The [`RegisteredMeta`] of the `#[derive(Resource)]` model `model`, if there is one.
pub(crate) fn registered_meta(
    model: toasty::schema::app::ModelId,
) -> Option<&'static RegisteredMeta> {
    inventory::iter::<RegisteredMeta>
        .into_iter()
        .find(|meta| (meta.model_id)() == model)
}

inventory::collect!(RegisteredMeta);

/// Every resource registered in this binary, sorted by name (so the output is
/// deterministic). The basis for discovery-driven extensions.
pub fn schemas() -> Vec<&'static ResourceSchema> {
    let mut out: Vec<&'static ResourceSchema> = inventory::iter::<Registered>
        .into_iter()
        .map(|r| (r.schema)())
        .collect();
    out.sort_by_key(|s| s.name);
    out
}

/// The full JSON description of one resource schema — fields (with constraints),
/// relationships, identities, actions, *and* the private column names.
///
/// This is the shape **introspection** surfaces share: `onrush-introspect`'s
/// `describe_resource` MCP tool and the app binary's `schema --json` CLI dump (see
/// [`migrations::maybe_run_cli`](crate::migrations::maybe_run_cli)) both return it.
/// `ResourceSchema::private` is `#[serde(skip)]` (the data edges must not leak private
/// field *names*), but for introspection knowing which columns are private is the
/// point — so it's added back here.
pub fn schema_json(schema: &ResourceSchema) -> serde_json::Value {
    let mut v = serde_json::to_value(schema).unwrap_or_else(|_| serde_json::json!({}));
    if let serde_json::Value::Object(map) = &mut v {
        map.insert("private".into(), serde_json::json!(schema.private));
    }
    v
}

/// Convert an actor's erased id to an owner column's type `K`. A kind mismatch is a 401
/// (logged at debug with both kinds), never a 500 and never a silently empty scope.
/// Used by the code `#[derive(Resource)]` generates for an `#[rush(actor)]` column.
#[doc(hidden)]
pub fn owner_as<K: RecordId>(owner: AnyId) -> Result<K> {
    K::try_from(owner).map_err(Error::from)
}

/// The [`Value`] of an actor's id for an owner column of type `K`, after the kind check of
/// [`owner_as`]. Used by the generated [`Resource::rush_owner_value`].
#[doc(hidden)]
pub fn owner_value<K: RecordId>(owner: AnyId) -> Result<Value> {
    let id: AnyId = owner_as::<K>(owner)?.into();
    if let Some(n) = id.as_i64() {
        Ok(Value::Int(n))
    } else if let Some(u) = id.as_uuid() {
        Ok(Value::Uuid(u))
    } else {
        Err(Error::internal("unsupported owner id kind"))
    }
}

/// What a [`Resource::Id`] must be: a [`RecordId`] that the ORM can
/// also read out of a [`Value`], turn into one, parse from a URL or tool argument, and name
/// the [`FieldType`] of. A blanket alias: `i64` and `uuid::Uuid` satisfy it, and so will an
/// app newtype declared with `#[onrush::id]`.
// No `#[diagnostic::on_unimplemented]` here: as a blanket alias, rustc always reports the
// failing inner bound (`RecordId`'s message) instead.
pub trait ResourceId:
    onrush_core::RecordId
    + FromValue
    + Into<Value>
    + FindKey
    + FieldTypeOf
    + IntoFieldValue<Self>
    + crate::PutValue<Self>
{
}

impl<T> ResourceId for T where
    T: onrush_core::RecordId
        + FromValue
        + Into<Value>
        + FindKey
        + FieldTypeOf
        + IntoFieldValue<T>
        + crate::PutValue<T>
{
}

/// Whether `R` is **actor-aware**: it declares an `#[rush(actor)]` owner column or a
/// `#[policy]`. Then [`Repo::as_actor`](crate::Repo::as_actor) scopes and authorizes it. Else
/// `as_actor` refuses it for every non-`System` actor, and the plain [`Repo`](crate::Repo) is
/// the trusted path.
///
/// The derive decides this. Read it here, for example in a test or to pick a UX path.
pub fn is_actor_aware<R: Resource>() -> bool {
    R::rush_actor_aware()
}

/// Log a warning for each column of `R` that `hide(index, show)` leaves out of both read pages
/// of the derived HTML and that the machine edge `edge` (`"JSON"`, `"MCP"`) still serves
/// ([`ResourceSchema::hidden_but_served`]).
///
/// A mount calls it once at build time. `hide` is layout: a secret column needs `read_if` or
/// `private` (R8-4).
#[doc(hidden)]
pub fn warn_hidden_but_served<R: Resource>(edge: &str) {
    let schema = R::resource_schema();
    for column in schema.hidden_but_served() {
        tracing::warn!(
            resource = schema.name,
            column,
            edge,
            "`{column}` of `{}` has `hide(index, show)`, which is layout only: the {edge} edge still \
             serves it to each reader of the row. If it is a secret, use `#[rush(read_if = ..)]` or \
             `#[rush(private)]`",
            schema.name
        );
    }
}

/// A domain entity rush can persist and query through high-level actions.
///
/// Implement it with `#[derive(Resource)]` — declare validations as per-field
/// `#[rush(...)]` attributes and the derive generates the whole impl, so you don't write
/// these methods by hand. Writing one by hand is supported (the required methods are the
/// `rush_*` bridges without a default), but such a resource gets no query bridge: see
/// [`rush_query`](Self::rush_query).
pub trait Resource: Sized + Send + Sync + 'static {
    /// The type of the `#[key] id` field: `i64` (the default) or `uuid::Uuid`.
    /// `#[derive(Resource)]` sets it from the field's declared type. A hand-written impl
    /// writes `type Id = i64;`.
    type Id: ResourceId;

    /// The attributes a client may set — the mass-assignment allowlist. Anything
    /// outside it is dropped during casting, so a request can never write columns
    /// you didn't list.
    fn permitted() -> &'static [&'static str];

    /// A machine-readable description of this resource's writable attributes (name and
    /// type). Generated by `#[derive(Resource)]`; the basis for spec-driven extensions.
    /// See [`ResourceSchema`].
    fn resource_schema() -> &'static ResourceSchema;

    /// Many-to-many fields that opt into editing through generated endpoints.
    fn associations() -> &'static [crate::Association<Self>] {
        &[]
    }

    /// Exact scalar output metadata generated alongside Serialize. Hand-written
    /// implementations may leave this empty (an unconstrained output object).
    fn output_fields() -> &'static [OutputFieldSpec] {
        &[]
    }

    /// Nullable writable fields, generated from Option types. Defaults to
    /// [`ResourceSchema::nullable_inputs`], so the engine and the edges read one list.
    fn nullable_input_fields() -> &'static [&'static str] {
        Self::resource_schema().nullable_inputs
    }

    /// Build the changeset for a create/update from raw string params. Defaults to
    /// casting the permitted attributes.
    ///
    /// `#[derive(Resource)]` writes this method itself and it applies the **per-field**
    /// `#[rush(...)]` rules only. The struct-level `#[rush(validate = path::to::fn)]` hook
    /// does **not** run here: it runs once, at the repo write path
    /// (`create`/`update`/`create_with`/`update_with`, also through `TxRepo` and
    /// `ActorRepo`), over the record as it will be written. For a dry preview of the hook
    /// use [`Changeset::validated`]. A derived resource cannot override this method; only
    /// a hand-written `impl Resource` writes `changeset` by hand.
    fn changeset(params: &BTreeMap<String, String>) -> Changeset<Self> {
        Changeset::from_raw(RawChangeset::new().cast(params, Self::permitted()))
    }

    /// The struct-level `#[rush(validate = path::to::fn)]` hook as `(path, fn)`, or `None`
    /// for a resource without one. The repo write paths run it **exactly once per write**
    /// (see `Changeset::validated` for a dry preview), after the per-field rules and, on
    /// an update, over the stored row merged with what was sent. Generated by the derive.
    #[doc(hidden)]
    const RUSH_VALIDATE: Option<RushValidate> = None;

    /// Whether the struct carries `#[rush(audited)]`: every write appends an audit row in the
    /// same transaction (ADR 0033). Generated by the derive. Not public API.
    #[doc(hidden)]
    const RUSH_AUDITED: bool = false;
    #[doc(hidden)]
    const RUSH_HISTORY: bool = false;
    #[doc(hidden)]
    fn rush_snapshot(&self) -> crate::Result<Option<crate::audit::Snapshot>> {
        Ok(None)
    }

    /// A signed-in, owner-scoped root declared with `#[rush(workspace)]`.
    const RUSH_WORKSPACE: bool = false;

    /// Table of the workspace whose key this resource stores as its parent.
    #[doc(hidden)]
    fn rush_workspace_parent() -> Option<&'static str> {
        None
    }

    /// The `#[rush(parent)]` link, `Some` for a **parent-scoped** resource (see
    /// [`ParentLink`](crate::ParentLink)). `const` so `routes!` can refuse a flat mount of one
    /// at compile time. Generated by the derive.
    #[doc(hidden)]
    const RUSH_PARENT: Option<crate::ParentLink> = None;

    /// Public columns unique in combination with the parent key.
    #[doc(hidden)]
    const RUSH_PARENT_UNIQUE: &'static [&'static str] = &[];

    /// Name of the managed optimistic locking column, if declared.
    const RUSH_LOCK_VERSION: Option<&'static str> = None;

    /// The version a client must return when editing this record.
    fn rush_lock_version(&self) -> Option<i64> {
        None
    }

    /// The reference columns (`belongs_to` keys) that an actor's client input is checked
    /// against (ADR 0015). Generated by the derive. Not public API.
    #[doc(hidden)]
    const RUSH_REFERENCES: &'static [crate::ReferenceLink] = &[];

    /// The stored value of a reference column of this row, for the check that skips a key
    /// that an update leaves as it is. Generated by the derive. Not public API.
    #[doc(hidden)]
    fn rush_reference_value(&self, _field: &str) -> Option<crate::value::Value> {
        None
    }

    /// The value of a public scalar column of this row, by name (`None` for a `private`
    /// column, a relation or an unknown name): the cursor of a streamed export (ADR 0034).
    /// Generated by the derive. Not public API.
    #[doc(hidden)]
    fn rush_column_value(&self, _field: &str) -> Option<crate::value::Value> {
        None
    }

    /// The scalar columns that are nullable (`Option`). Generated by the derive. Not public
    /// API.
    #[doc(hidden)]
    fn rush_nullable_columns() -> &'static [&'static str] {
        &[]
    }

    /// This row's `#[rush(parent)]` key, `None` for a resource without one: what
    /// [`load_parent`](crate::load_parent) follows up a chain of parent-scoped parents.
    /// Generated by the derive.
    #[doc(hidden)]
    fn rush_parent_key(&self) -> Option<crate::value::Value> {
        None
    }

    /// The `#[rush(parent)]` foreign-key column (`"post_id"`), `None` for a resource without
    /// one. Such a resource is mounted only nested under its parent, on every edge.
    fn parent_field() -> Option<&'static str> {
        match Self::RUSH_PARENT {
            Some(link) => Some(link.field),
            None => None,
        }
    }

    /// The per-field rules (`min_length`/`max_length`/`min`/`max`/`email`/`url`/`one_of`)
    /// re-run over the values already in `changeset` — no casts, no `required`. Every
    /// write path (`create_with`/`update_with`/`update_all`, …) uses it so a hand-built
    /// or `put` value is held to the same rules as a form value. Generated by the
    /// derive; the default is a no-op.
    #[doc(hidden)]
    fn rush_validate_fields(changeset: RawChangeset) -> RawChangeset {
        changeset
    }

    /// This record's column values, for the validation hook's merged view on an update
    /// (see [`Changeset::validated`]). Generated by the derive.
    #[doc(hidden)]
    fn rush_current_values(&self) -> Changes {
        Changes::new()
    }

    /// Non-nullable writable columns: a `Null` change on one is skipped by the update
    /// bridge (blank input keeps the stored value). Generated by the derive.
    #[doc(hidden)]
    fn rush_keep_on_null() -> &'static [&'static str] {
        &[]
    }

    /// Whether this resource has opted into actor-based authorization. When `false`,
    /// [`Repo::as_actor`](crate::Repo::as_actor) **denies** every operation for a
    /// non-[`System`](onrush_core::Actor::System) actor — secure by default; use the plain
    /// [`Repo`](crate::Repo) for trusted, unscoped access.
    ///
    /// `#[derive(Resource)]` sets this to `true` for a resource with an `#[rush(actor)]` field
    /// or a `#[policy]`. Generated by the derive: do not override it.
    #[doc(hidden)]
    fn rush_actor_aware() -> bool {
        false
    }

    /// Whether a rule in the data layer gates the **reads** of this resource on a generated edge
    /// (JSON, MCP): it is [`rush_actor_aware`](Self::rush_actor_aware), or it is
    /// **parent-scoped** (`#[rush(parent)]`) under a parent whose reads are gated, up the chain,
    /// so the parent's own read rule decides who reads the child (ADR 0020). The edges then
    /// skip their "no edge `Policy` installed, so deny" rule for `list` and `show`. The writes of
    /// a child that is not actor-aware have no rule of their own, so they stay deny-by-default.
    /// A chain with no actor-aware link stays deny-by-default for every operation. An installed
    /// `Policy` still gates first. Not public API.
    #[doc(hidden)]
    fn rush_data_layer_gates_reads() -> bool {
        Self::rush_actor_aware() || Self::RUSH_PARENT.is_some_and(|link| (link.parent_gated)())
    }

    /// Whether `actor`'s read rule matches **every** row of this resource, so a count of the
    /// rows tells the actor nothing that it cannot read. It holds when the read rule (a
    /// `#[policy(read)]`, else the owner rule) is `Filter::always()` for the actor, and the same
    /// holds for the parent chain of a child. A resource that no rule gates reads all. `depth`
    /// ends a cyclic parent chain. Not public API.
    #[doc(hidden)]
    fn rush_reads_all(actor: &Actor, depth: u8) -> bool {
        if depth > crate::parent::MAX_PARENT_DEPTH {
            return false;
        }
        let own = if actor.is_system() || !Self::rush_actor_aware() {
            true
        } else {
            crate::policy::reads_all::<Self>(actor)
        };
        own && Self::RUSH_PARENT.is_none_or(|link| (link.parent_reads_all)(actor, depth + 1))
    }

    /// Whether `#[rush(sign_in_required)]` is set: an [`Actor::Anonymous`] is refused with
    /// `401` on every actor-scoped path of this resource (list, count, show, create, writes,
    /// actions), whatever the read policy would return. Generated by the derive. Not public API.
    #[doc(hidden)]
    fn rush_sign_in_required() -> bool {
        false
    }

    /// The policies declared with `#[policy(..)]` inside `#[onrush::actions]`, if any.
    /// Generated by the derive (through an autoref probe); a resource that declares policies is
    /// [`rush_actor_aware`](Self::rush_actor_aware) and is decided by them. Not public API.
    #[doc(hidden)]
    fn rush_policies() -> Option<&'static crate::policy::PolicySet<Self>> {
        None
    }

    /// The invariants declared with `#[invariant(..)]` inside `#[onrush::actions]`, if any. They
    /// bind every writer, `System` included (ADR 0053). Generated by the derive. Not public API.
    #[doc(hidden)]
    fn rush_invariants() -> Option<&'static crate::invariant::InvariantSet<Self>> {
        None
    }

    /// This record's primary key, for the policy engine (a created row is re-read by it).
    /// Generated by the derive; a hand-written resource has no policies and returns `None`.
    #[doc(hidden)]
    fn rush_key(&self) -> Option<Self::Id> {
        None
    }

    /// Whether loading this resource pulls an **actor-aware** model in through *eager*
    /// (non-[`Deferred`](toasty::Deferred)) relation fields, transitively. Returns the field
    /// path of the first such relation (`"items"`, or `"drawers.notes"` when the eager model is
    /// itself only plain and reaches an actor-aware one one hop later), `None` when there is
    /// none.
    ///
    /// An eager relation is loaded by *every* query of this resource, and the related rows are
    /// not owner-scoped, so an [`ActorRepo`](crate::ActorRepo) read of this resource would
    /// return another owner's rows. `ActorRepo` therefore **refuses** reads (and a `preload`
    /// of a relation to) such a resource, naming this path; [`Actor::System`] and the plain
    /// [`Repo`](crate::Repo) are unaffected. `#[derive(Resource)]` generates it from the
    /// relation fields. An eager relation cycle is rejected by toasty when the repo connects;
    /// before that the walk is bounded and reports a cycle as an exposure (fail closed). A
    /// hand-written impl defaults to `None` and **must** override it if it declares eager
    /// relations to actor-aware models, or `ActorRepo` cannot see them.
    fn eager_actor_exposure() -> Option<String> {
        None
    }

    /// The **owner column** relating a record to its owning actor (e.g. `"author_id"`),
    /// declared with `#[rush(actor)]`. The repo stamps it with the actor's id on create and
    /// filters reads by it. `None` means there is no single owner column: either the resource
    /// isn't actor-aware, or it gates access with `#[policy]` only. With `None` and no
    /// `#[policy(read)]`, [`Repo::as_actor`](crate::Repo::as_actor) **refuses** `list`/`count`
    /// (it has nothing to scope by, so it fails closed).
    fn owner_field() -> Option<&'static str> {
        None
    }

    /// The `#[rush(created_at)]` column (an `i64` of epoch seconds the server stamps once on
    /// create), if any. `#[derive(Resource)]` generates it. Read by
    /// [`migrate_ids`](crate::migrate_ids) as the default source of a table's uuid v7
    /// timestamps.
    fn created_at_field() -> Option<&'static str> {
        None
    }

    /// The `#[rush(sequence)]` column, if any (ADR 0034): the server numbers each new row 1, 2,
    /// 3, ... (for each value of the `scope` column, when one is set), in the transaction of the
    /// create. `#[derive(Resource)]` generates it.
    fn rush_sequence() -> Option<crate::sequence::SequenceSpec> {
        None
    }

    /// The **soft-delete marker** column (`#[rush(soft_delete)]`, e.g. `"deleted_at"`),
    /// if any. When `Some`, [`Repo::destroy`](crate::Repo::destroy) hides a row by stamping
    /// the column instead of issuing a `DELETE`, every default read filters it out, and the
    /// row can be brought back with [`Repo::restore`](crate::Repo::restore) or removed for good
    /// with [`Repo::purge`](crate::Repo::purge). `None` means destroy is a hard delete.
    /// Generated by `#[derive(Resource)]`.
    fn soft_delete_field() -> Option<&'static str> {
        None
    }

    /// The `#[rush(label)]` column, if any: the text that names a row in a `<select>` of this
    /// resource (ADR 0011). `#[derive(Resource)]` generates it.
    fn label_field() -> Option<&'static str> {
        None
    }

    /// The label function of `#[rush(label_with = path::fn)]`, if any: it builds the text that
    /// names a row in a `<select>` and in a link (ADR 0028). It reads the whole row, so it can
    /// join several columns. `#[derive(Resource)]` generates it.
    fn label_fn() -> Option<fn(&Self) -> String> {
        None
    }

    /// The function of `#[rush(picker_label_with = path::fn)]`, if any: it builds the text of an
    /// option in a `<select>`. The pages (index, show, links) keep [`label_fn`](Self::label_fn)
    /// or the `#[rush(label)]` column. `#[derive(Resource)]` generates it.
    fn picker_label_fn() -> Option<fn(&Self) -> String> {
        None
    }

    /// The `#[key]` column name(s): exactly one (`id`) for a derived resource; a hand-written `impl` may list several for a composite key. [`Query::paginate`]
    /// and [`Query::first`] append them (ascending) as the final sort so a page boundary is
    /// deterministic. Default: none (a hand-written `impl Resource` has no query bridge).
    /// Generated by `#[derive(Resource)]`.
    ///
    /// [`Query::paginate`]: crate::Query::paginate
    /// [`Query::first`]: crate::Query::first
    fn primary_key_fields() -> &'static [&'static str] {
        &[]
    }

    /// The names of this resource's `#[rush(attachment)]` columns (storage keys).
    /// Default: none. The derive overrides this when attachments exist.
    fn attachment_fields() -> &'static [&'static str] {
        &[]
    }

    /// The current storage key held in attachment column `field` for this record,
    /// or `None` if unset / not an attachment field. Default: `None`.
    fn attachment_key(&self, field: &str) -> Option<&str> {
        let _ = field;
        None
    }

    /// The `#[rush(updated_at)]` columns (usually zero or one) — the write bridges
    /// stamp them on every update, and
    /// [`Query::update_all`](crate::Query::update_all) stamps them on bulk updates
    /// too. No changeset may set them. Generated by
    /// `#[derive(Resource)]`.
    fn updated_at_fields() -> &'static [&'static str] {
        &[]
    }

    /// The columns that no changeset may set, as `(column, class)` pairs: the primary key,
    /// the `created_at` and `updated_at` columns, the `soft_delete` column and the `skip`
    /// columns. The bulk write ([`Query::update_all`](crate::Query::update_all)) refuses
    /// them, because it has no bridge that drops them. Generated by `#[derive(Resource)]`.
    #[doc(hidden)]
    fn rush_managed_columns() -> &'static [(&'static str, &'static str)] {
        &[]
    }

    /// The `#[rush(required)]` columns. Every create path refuses a row that leaves one out
    /// (blank counts as out), after the defaults fill. Generated by `#[derive(Resource)]`.
    #[doc(hidden)]
    fn rush_required() -> &'static [&'static str] {
        &[]
    }

    /// The `#[rush(default = ..)]` columns. Every create path fills the ones that the request
    /// leaves out, before the field rules and the hook run. Generated by
    /// `#[derive(Resource)]`.
    #[doc(hidden)]
    fn rush_defaults() -> &'static [ColumnDefault] {
        &[]
    }

    /// The derived owner rule: authorize `action` by `actor` on this resource. `record` is
    /// `Some` for member actions (show/update/destroy/custom). The repo loads it first, so
    /// the rule needs no database access (hence this is sync).
    ///
    /// The default **denies** (secure by default). `#[derive(Resource)]` with an
    /// `#[rush(actor)]` field generates an ownership rule (create: any authenticated
    /// actor; member actions: the owner only). Generated by the derive: do not override it.
    /// Write other rules (role-based, org-based) with `#[policy]`.
    #[doc(hidden)]
    fn rush_authorize(actor: &Actor, action: Action, record: Option<&Self>) -> Result<()> {
        let _ = (actor, action, record);
        Err(Error::forbidden("not permitted"))
    }

    /// Bridge: the owner column's [`Value`] for `owner` (an actor's user id), after a kind
    /// check. Every owner stamp, filter and compare (the create stamp, the owner seed of
    /// [`ActorRepo::query`](crate::ActorRepo::query), the `create_with` conflict check) goes
    /// through it, so a `Uuid` owner never meets a `Value::Int`.
    ///
    /// `#[derive(Resource)]` generates it next to [`owner_field`](Self::owner_field) from the
    /// owner column's type. A kind mismatch (an integer actor against a `Uuid` owner column,
    /// or the reverse) is [`Error::unauthorized`] (401). The default is an `i64` owner column,
    /// which is what a hand-written resource with an `owner_field` has always meant.
    fn rush_owner_value(owner: AnyId) -> Result<Value> {
        Ok(Value::Int(i64::try_from(owner)?))
    }

    /// Bridge: list records owned by `owner` (an actor's user id), pushing the
    /// `owner_field == owner` comparison down to SQL. `#[derive(Resource)]` generates this for
    /// an `#[rush(actor)]` resource. The default is reached only when [`owner_field`] returns
    /// `Some` but this bridge wasn't provided — i.e. a hand-written resource that set an owner
    /// field without implementing the scoped query; it errors rather than leaking every row.
    ///
    /// [`owner_field`]: Self::owner_field
    fn rush_list_scoped(
        exec: &mut dyn Executor,
        owner: AnyId,
    ) -> impl Future<Output = Result<Vec<Self>>> + Send {
        async move {
            let _ = (exec, owner);
            Err(Error::internal(
                "owner_field is set but rush_list_scoped is not implemented \
                 (use #[derive(Resource)] with #[rush(actor)], or implement the scoped bridge)",
            ))
        }
    }

    /// Bridge: count records owned by `owner`, owner-filtered at the SQL level. As with
    /// [`rush_list_scoped`](Self::rush_list_scoped), `#[derive(Resource)]` generates it for an
    /// `#[rush(actor)]` resource; the default is reached only when an owner field is declared
    /// without the matching generated bridge, and errors rather than counting every row.
    fn rush_count_scoped(
        exec: &mut dyn Executor,
        owner: AnyId,
    ) -> impl Future<Output = Result<u64>> + Send {
        async move {
            let _ = (exec, owner);
            Err(Error::internal(
                "owner_field is set but rush_count_scoped is not implemented \
                 (use #[derive(Resource)] with #[rush(actor)], or implement the scoped bridge)",
            ))
        }
    }

    /// Bridge: insert a new record from validated `changes`. (Generated.)
    fn rush_create(
        exec: &mut dyn Executor,
        changes: &Changes,
    ) -> impl Future<Output = Result<Self>> + Send;

    /// Bridge: fetch by primary key. (Generated.)
    fn rush_get(
        exec: &mut dyn Executor,
        id: Self::Id,
    ) -> impl Future<Output = Result<Option<Self>>> + Send;

    /// Bridge: fetch by primary key, **a soft-deleted row included**. Generated by
    /// `#[derive(Resource)]`. The default (a hand-written resource, or one with no
    /// `#[rush(soft_delete)]` column) is [`rush_get`](Self::rush_get).
    fn rush_get_trashed(
        exec: &mut dyn Executor,
        id: Self::Id,
    ) -> impl Future<Output = Result<Option<Self>>> + Send {
        Self::rush_get(exec, id)
    }

    /// Bridge: [`rush_update`](Self::rush_update) of a row that may be soft-deleted. The row
    /// stays soft-deleted. Generated by `#[derive(Resource)]`. The default, reached by a
    /// hand-written `impl Resource` that did not provide it, errors rather than guessing.
    fn rush_update_trashed(
        exec: &mut dyn Executor,
        id: Self::Id,
        changes: &Changes,
    ) -> impl Future<Output = Result<Self>> + Send {
        async move {
            let _ = (exec, id, changes);
            Err(Error::internal(format!(
                "`{}` does not support `with_trashed().update_with` — it is generated by \
                 #[derive(Resource)]",
                Self::resource_schema().name
            )))
        }
    }

    /// Bridge: list all records. (Generated.)
    fn rush_list(exec: &mut dyn Executor) -> impl Future<Output = Result<Vec<Self>>> + Send;

    /// Bridge: update the record `id`, merging validated `changes` over current
    /// values, and return the result. (Generated.)
    fn rush_update(
        exec: &mut dyn Executor,
        id: Self::Id,
        changes: &Changes,
    ) -> impl Future<Output = Result<Self>> + Send;

    /// Bridge: delete by primary key; `true` if a row was removed. For a resource with a
    /// `#[rush(soft_delete)]` column this *hides* the row (stamps the marker) and returns
    /// whether a live row was hidden; otherwise it is a hard `DELETE`. (Generated.)
    fn rush_delete(
        exec: &mut dyn Executor,
        id: Self::Id,
    ) -> impl Future<Output = Result<bool>> + Send;

    /// Bridge: **hard**-delete by primary key (a real `DELETE`), bypassing soft-delete;
    /// `true` if a row was removed. For a non-soft-delete resource this is identical to
    /// [`rush_delete`](Self::rush_delete). Generated by `#[derive(Resource)]`; the default
    /// — reached by a hand-written `impl Resource` that didn't provide it — errors rather
    /// than guessing.
    fn rush_purge(
        exec: &mut dyn Executor,
        id: Self::Id,
    ) -> impl Future<Output = Result<bool>> + Send {
        async move {
            let _ = (exec, id);
            Err(Error::internal(format!(
                "`{}` does not support `purge` — it is generated by #[derive(Resource)]; \
                 a hand-written resource hard-deletes through `destroy`",
                Self::resource_schema().name
            )))
        }
    }

    /// Bridge: clear the `#[rush(soft_delete)]` marker on a hidden row, bringing it back;
    /// `true` if a row was restored. Generated by `#[derive(Resource)]`; the default errors
    /// for a resource without a soft-delete column.
    fn rush_restore(
        exec: &mut dyn Executor,
        id: Self::Id,
    ) -> impl Future<Output = Result<bool>> + Send {
        async move {
            let _ = (exec, id);
            Err(Error::internal(format!(
                "`{}` is not a soft-delete resource — add a nullable \
                 `#[rush(soft_delete)] deleted_at: Option<i64>` column to enable restore",
                Self::resource_schema().name
            )))
        }
    }

    /// Bridge: count all records. (Generated.)
    fn rush_count(exec: &mut dyn Executor) -> impl Future<Output = Result<u64>> + Send;

    /// Bridge: find one record by a text **unique** field (e.g. an `#[unique] email`),
    /// using Toasty's generated `filter_by_<field>`. `#[derive(Resource)]` generates
    /// this from the model's `#[unique]` text fields. (Generated.)
    fn rush_find_unique(
        exec: &mut dyn Executor,
        field: &str,
        value: &str,
    ) -> impl Future<Output = Result<Option<Self>>> + Send;

    /// Bridge: run a [`QuerySpec`](crate::query::QuerySpec) (filters, order, limit,
    /// offset) and return the matching rows. Generated by `#[derive(Resource)]`; the
    /// default — reached by a hand-written `impl Resource`, which has no typed field
    /// access to build a bridge from — returns an explicit error rather than falling
    /// back to an in-memory scan. Apps call [`Repo::query`](crate::Repo::query) instead
    /// of this.
    fn rush_query(
        exec: &mut dyn Executor,
        spec: &crate::query::QuerySpec,
    ) -> impl Future<Output = Result<Vec<Self>>> + Send {
        async move {
            let _ = (exec, spec);
            Err(crate::query::query_unsupported::<Self>())
        }
    }

    /// Bridge: count rows matching a [`QuerySpec`](crate::query::QuerySpec)'s filters.
    /// Generated by `#[derive(Resource)]`; the default returns an explicit error (see
    /// [`rush_query`](Self::rush_query)).
    fn rush_query_count(
        exec: &mut dyn Executor,
        spec: &crate::query::QuerySpec,
    ) -> impl Future<Output = Result<u64>> + Send {
        async move {
            let _ = (exec, spec);
            Err(crate::query::query_unsupported::<Self>())
        }
    }

    /// Bridge: walk one type-erased [`FilterNode`](crate::query::FilterNode) into
    /// Toasty's typed `Expr<bool>` — the shared translation behind `rush_query` /
    /// `rush_query_count`, on the trait so a *parent* model's relation predicates
    /// (`Post::COMMENTS.any(…)`) can hand the child subtree to the **child** model's
    /// own translation. `app` is Toasty's runtime app schema (used to resolve
    /// relation/FK linkage). Generated by `#[derive(Resource)]`; the default — reached
    /// by a hand-written `impl Resource` — errors explicitly (see
    /// [`rush_query`](Self::rush_query)).
    fn rush_filter_expr(
        app: &toasty::schema::app::Schema,
        node: &crate::query::FilterNode,
    ) -> Result<toasty::stmt::Expr<bool>> {
        let _ = (app, node);
        Err(crate::query::query_unsupported::<Self>())
    }

    /// Bridge: whether a filter tree compares a `Decimal` column (`eq`, `ne`, an ordered
    /// comparison or `IN`; `IS NULL` does not count). SQLite keeps a decimal as `TEXT`, so
    /// such a query runs through the exact SQL path of ADR 0012 instead of Toasty. Generated by
    /// `#[derive(Resource)]`, which hands a relation predicate's child tree to the child's own
    /// check. The default answers `false`.
    #[doc(hidden)]
    fn rush_decimal_filter(node: &crate::query::FilterNode) -> bool {
        let _ = node;
        false
    }

    /// Bridge: the names of every `Decimal` column of the model, `private` and `skip` ones
    /// included (they are absent from [`ResourceSchema`], but app code can still filter on
    /// them). The SQLite refusals key on it. Generated by `#[derive(Resource)]` from Toasty's
    /// model schema; the default is empty.
    #[doc(hidden)]
    fn rush_decimal_columns() -> &'static [&'static str] {
        &[]
    }

    /// Bridge: this model's Toasty [`ModelId`](toasty::schema::app::ModelId), which is
    /// what lets the aggregate path ([`Query::sum`](crate::query::Query::sum) and
    /// friends) resolve the backing table and columns from Toasty's runtime schema.
    /// Generated by `#[derive(Resource)]`; `None` — the default, and all a hand-written
    /// `impl Resource` can report — makes every aggregate an explicit "not supported"
    /// error rather than a guess.
    fn rush_model_id() -> Option<toasty::schema::app::ModelId> {
        None
    }

    /// Bridge: this model's table name as declared on the model (the default
    /// snake-case plural, or `#[table = "…"]`), before any builder-level prefix. It keys the
    /// change-notice topics, so two resources in different modules that share a struct name
    /// do not share topics. Generated by `#[derive(Resource)]`; `None` for a hand-written
    /// `impl Resource`, which then keys on its schema name.
    #[doc(hidden)]
    fn rush_table_name() -> Option<&'static str> {
        None
    }
}
