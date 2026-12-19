//! Code generators — the heart of the `rush gen` and `rush new` commands.
//!
//! Every generator is a **pure function** from inputs to `(path, contents)` pairs,
//! which keeps them trivially testable and their output predictable. With Toasty
//! the schema comes from the models themselves (`repo.sync_schema()` in dev; managed
//! migrations are *derived* from the models with `rush db diff`), so a resource is
//! a model with derived pages or a controller. The migration files are the reviewed SQL ones
//! under `migrations/` ([`migration_files`] generates an empty pair for hand SQL).
//!
//! Naming follows one rule set everywhere (see [`crate::inflect`]): `Post` →
//! module `post`, struct `Post`, controller `PostsController`, route `/posts`,
//! headings "Posts" — the same inflection drives all of them, so they can't drift.
//!
//! The bodies being emitted — Rust, Jinja pages, a Dockerfile, `AGENTS.md` — live
//! under `crates/onrush-cli/templates/` and arrive here by `include_str!`, spliced
//! by [`crate::render::render`]. What stays in this file is the *logic*: which
//! fields become inputs, which actions a resource gets, what a payload looks like.
//! Only the short fragments assembled per field are still inline. See
//! `render`'s module docs for why, and for the check that replaces the compiler's
//! `format!`-argument errors.

use crate::idkind::{Database, IdKind, ParentKey};
use crate::inflect::{is_valid_name, pascal_case, pluralize, snake_case, title_case};
use crate::render::render;

#[path = "gen_nested.rs"]
mod nested;
pub use nested::{
    generate_nested_derived_resource, generate_nested_resource, nested_derived_blockers,
    prepare_nested, use_parent_attribute,
};

/// A parsed `name:type{constraint,…}` field spec from the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    /// The column / struct-field name (snake_case). For a `references` field this is
    /// the **foreign-key column** (`post:references` → `post_id`).
    pub name: String,
    /// The Rust field type for the Toasty model. A `references` FK is `i64` as parsed;
    /// [`resolve_reference_types`] sets it to the parent's key type (`Uuid` for a uuid parent).
    pub rust_type: &'static str,
    /// Explicit `#[rush(...)]` constraints from a `{…}` suffix, in input order.
    /// Empty (no braces, or an explicit `{}`) means "use the generator's default":
    /// `required` on every non-bool field.
    pub constraints: Vec<FieldConstraint>,
    /// Ordinary indexes starting at this column, including the column itself.
    pub indexes: Vec<Vec<String>>,
    /// Present when the token was `name:references` (alias `belongs_to`): the
    /// relation this FK column belongs to.
    pub reference: Option<Reference>,
    /// Whether the token declared the long-form `text` type (vs `string`): the
    /// storage is the same `String`, but the generated form renders a multi-line
    /// `Field::textarea` instead of a one-line `Field::text` input.
    pub textarea: bool,
    /// The typed-column marker (`"datetime"`/`"decimal"`) from a `datetime`/`date`
    /// or `decimal`/`money` type token — an `i64` column carrying `#[rush(datetime)]`
    /// or `#[rush(decimal)]`, rendered with the matching input and formatting.
    pub type_marker: Option<&'static str>,
    /// Whether the token declared the `attachment` type (`cover:attachment`): an
    /// `Option<String>` storage-key column carrying `#[rush(attachment)]`. Server-
    /// managed like `private`/`actor` (excluded from the default-`required`,
    /// pre-fill, and test-payload treatment — the upload helper sets the column,
    /// never a form submission). The field does *not* join the main form — a
    /// browser can't re-populate a file input, so an upload folded into
    /// `create`/`update` would vanish on every validation re-render. It gets its
    /// own dedicated multipart route instead (a `Field::file` widget on the show
    /// page, a standalone `Conn` handler calling `onrush::web::attachments::store`)
    /// — see `attachment_upload_fns` in `controller_source`. `destroy` is wired
    /// onto `onrush::web::attachments::purge`.
    pub attachment: bool,
    /// A trailing `?` makes the column an `Option<T>`. An unset value is `NULL`.
    pub optional: bool,
}

/// The relation side of a `name:references` field: `post:references` emits the
/// `post_id: Uuid` column (`i64` with `--id i64`) **and** the Toasty `#[belongs_to]` relation field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// The relation field name (`post`), also the parent's module name.
    pub rel_name: String,
    /// The parent model's struct name (`Post`), derived from the field name —
    /// `rush gen resource comment body:text post:references` references `Post`.
    pub target: String,
}

/// One constraint from a field token's `{…}` suffix — a key from the derive's
/// `#[rush(...)]` field vocabulary, plus the integer value for the valued ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldConstraint {
    /// The canonical constraint key (`required`, `min_length`, …).
    pub key: &'static str,
    /// The integer value for `min_length`/`max_length`/`min`/`max`; `None` for flags and
    /// for the bounds of a `numeric` field.
    pub value: Option<i64>,
    /// The exact bound of `min`/`max` on a `numeric` field, as canonical decimal text
    /// (`0.01`). It never passes through a float.
    pub decimal: Option<String>,
    /// The values of `one_of=a/b/c` (the strings the field accepts); empty for every
    /// other key.
    pub list: Vec<String>,
    /// The Rust literal of `default=…`, already checked against the field type: `true`, `5`,
    /// `"draft"`, or `"19.90"` for a `numeric` field. For `sequence` and `unique`,
    /// this holds the optional scope column.
    pub literal: Option<String>,
}

impl FieldConstraint {
    /// Render as it appears inside `#[rush(...)]` — `required` or `max_length = 100`.
    fn render(&self) -> String {
        if self.key == "hide" {
            return format!("hide({})", self.list.join(", "));
        }
        if self.key == "sequence" {
            return match &self.literal {
                Some(scope) => format!("sequence(scope = {scope})"),
                None => "sequence".to_string(),
            };
        }
        if !self.list.is_empty() {
            let items: Vec<String> = self.list.iter().map(|v| format!("{v:?}")).collect();
            return format!("{} = [{}]", self.key, items.join(", "));
        }
        match (self.value, &self.decimal, &self.literal) {
            (Some(v), _, _) => format!("{} = {v}", self.key),
            (None, Some(d), _) => format!("{} = {d}", self.key),
            (None, None, Some(l)) => format!("{} = {l}", self.key),
            (None, None, None) => self.key.to_string(),
        }
    }
}

/// Parse a `name:type{constraint,…}` token. Recognized types: `string`/`text`
/// (both a `String` column — `text` additionally renders as a `<textarea>` in the
/// generated form), `int`/`integer`, `bool`/`boolean`, `float`, and
/// `references`/`belongs_to` (a relation: `post:references` emits the `post_id:
/// i64` FK column plus the Toasty `#[belongs_to]` field targeting `Post` — the
/// parent's struct name is derived from the field name). A bare `name` (no colon)
/// is treated as a string.
///
/// The optional `{…}` suffix declares the field's `#[rush(...)]` constraints
/// explicitly, **replacing** the generator's default `required`: comma-separated
/// keys from the derive's vocabulary — flags bare (`required`, `private`, `actor`)
/// and ranges valued (`min_length=3`, `max=100`) — e.g.
/// `title:string{required,min_length=3,max_length=100}`. On a `references` field the
/// constraints apply to the **FK column** and are validated against its `i64` type
/// (so `user:references{actor}` marks the FK as the owner column). Combinations the
/// derive would reject at compile time (numeric ranges on text, length bounds on
/// numbers, `required` on a bare bool, `skip` on the non-nullable columns the
/// generator emits) are rejected here, with the same guidance.
#[cfg(test)]
pub fn parse_field(token: &str) -> Result<Field, String> {
    parse_field_for(token, IdKind::I64)
}

/// `parse_field` with the app's key type known, so the error texts that mention the
/// key or the owner column advise in the right type (identical for `i64`).
pub fn parse_field_for(token: &str, id: IdKind) -> Result<Field, String> {
    // Split off the optional `{…}` constraint suffix first (it works with or without
    // an explicit `:type` — `bio{private}` is a text field).
    let (spec, constraint_src) = match token.find('{') {
        Some(start) => {
            let inner = &token[start + 1..];
            match inner.strip_suffix('}') {
                Some(inner) if !inner.contains(['{', '}']) => (&token[..start], Some(inner)),
                _ => {
                    return Err(format!(
                        "malformed constraint block in {token:?}: expected `name:type{{constraint,…}}`, \
                         e.g. `title:string{{required,max_length=100}}`"
                    ));
                }
            }
        }
        None if token.contains('}') => {
            return Err(format!(
                "malformed constraint block in {token:?}: `}}` without a `{{` — expected \
                 `name:type{{constraint,…}}`"
            ));
        }
        None => (token, None),
    };
    let (raw_name, ty) = match spec.split_once(':') {
        Some((n, t)) => (n, t),
        None => (spec, "string"),
    };
    // `note:string?` is optional text: an `Option<String>`, never `required`.
    let (ty, optional) = match ty.strip_suffix('?') {
        Some(t) => (t, true),
        None => (ty, false),
    };
    if optional
        && !matches!(
            ty.to_ascii_lowercase().as_str(),
            "string"
                | "text"
                | "int"
                | "integer"
                | "bigint"
                | "datetime"
                | "date"
                | "references"
                | "belongs_to"
        )
    {
        return Err(format!(
            "`?` marks an optional field in {token:?}: write `{raw_name}:string?`, \
             `{raw_name}:text?`, `{raw_name}:int?`, `{raw_name}:datetime?` or `{raw_name}:references?`. A `numeric` is optional when its \
             `{{…}}` block leaves out `required` (it becomes `Option<Decimal>`)"
        ));
    }
    if optional && constraint_src.is_some_and(|c| c.split(',').any(|k| k.trim() == "actor")) {
        return Err(format!(
            "`{raw_name}` is optional (`?`) and `actor` in {token:?}: an owner column always has \
             a value, so drop the `?`"
        ));
    }
    if optional && constraint_src.is_some_and(|c| c.split(',').any(|k| k.trim() == "required")) {
        return Err(format!(
            "`{raw_name}` is optional (`?`) and `required` in {token:?}: keep one"
        ));
    }
    // The lifecycle columns have fixed meaning: a bare `created_at` is the epoch-seconds
    // marker, not a `required` text. Another spelling is a mistake, so say how to write it.
    let lifecycle = matches!(raw_name, "created_at" | "updated_at");
    if lifecycle && constraint_src.is_none() && !optional {
        let bare = !spec.contains(':');
        match ty.to_ascii_lowercase().as_str() {
            _ if bare => {
                return parse_field_for(&format!("{raw_name}:int{{{raw_name}}}"), id);
            }
            "int" | "integer" | "bigint" => {
                return parse_field_for(&format!("{raw_name}:int{{{raw_name}}}"), id);
            }
            "string" | "text" => {
                return Err(format!(
                    "`{raw_name}` is a lifecycle column (epoch seconds), not text: write \
                     `{raw_name}` alone, or `{raw_name}:int{{{raw_name}}}`"
                ));
            }
            _ => {}
        }
    }
    // Validate the *raw* token (before `snake_case`), consistent with resource/app names —
    // `snake_case` rewrites separators (so `a b`/`a;b` could otherwise slip through), and
    // the name is interpolated into generated Rust, so it must be a plain identifier.
    if !is_valid_name(raw_name) {
        return Err(format!(
            "invalid field name in {token:?}: use letters, digits, '_' or '-', starting with a letter"
        ));
    }
    if crate::inflect::is_rust_keyword(raw_name) {
        return Err(format!(
            "field name {raw_name:?} is a Rust keyword — it can't be a struct field; pick another name (e.g. \"kind\" instead of \"type\")"
        ));
    }
    let name = snake_case(raw_name);
    // `decimal` is `i64` cents, but `Decimal` reads as the Rust type `onrush::Decimal`. A
    // capitalised spelling is ambiguous, so refuse it instead of picking cents in silence.
    if ty != ty.to_ascii_lowercase() && ty.eq_ignore_ascii_case("decimal") {
        return Err(format!(
            "field type {ty:?} is ambiguous in {token:?}: write `{name}:numeric` for an exact \
             `onrush::Decimal`, or `{name}:decimal` for `i64` minor units (cents)"
        ));
    }
    let ty = ty.to_ascii_lowercase();
    // `text` is body-sized prose (rendered as a `<textarea>`); `string` is one line.
    let textarea = ty == "text";
    // The typed i64 conventions: epoch-seconds datetimes and minor-units money.
    let type_marker = match ty.as_str() {
        "datetime" | "date" => Some("datetime"),
        "decimal" | "money" => Some("decimal"),
        _ => None,
    };
    // A blob-storage-key column (see `Field::attachment`'s doc).
    let attachment = ty == "attachment";
    // The upload helper sets this column after streaming the file to storage, so
    // nothing in the `{…}` vocabulary ever applies to it — not a validation
    // (`required`/`min_length`/…), not `private` (the derive's own mutual-exclusion
    // list), and not `unique` either: the column holds an internal storage key the
    // app never chooses or looks records up by, so a uniqueness constraint on it
    // is meaningless even though it *would* compile (Toasty's `#[unique]` lookup
    // needs `FindKey`, and `Option<String>` — an attachment column's real type —
    // does implement it). Rather than reproducing each of those failure modes
    // (and missing the ones, like `unique`, the derive doesn't reject up front),
    // reject the whole `{…}` block here with one clear message.
    if attachment
        && let Some(src) = constraint_src
        && !src.trim().is_empty()
    {
        return Err(format!(
            "attachment fields take no constraints: `{name}:attachment` — the \
             upload helper sets the column after streaming the file, so it can \
             never be required, private, unique, or otherwise validated; drop \
             the `{{...}}` block"
        ));
    }
    if !FIELD_TYPES
        .iter()
        .any(|(names, _)| names.contains(&ty.as_str()))
    {
        let known: Vec<&str> = FIELD_TYPES
            .iter()
            .flat_map(|(n, _)| n.iter().copied())
            .collect();
        return Err(format!(
            "unknown field type {ty:?} (try {})",
            known.join("|")
        ));
    }
    let (rust_type, reference) = match ty.as_str() {
        "string" | "text" => ("String", None),
        "int" | "integer" | "bigint" => ("i64", None),
        "bool" | "boolean" => ("bool", None),
        "float" | "real" | "double" => ("f64", None),
        // An exact decimal of any scale (`onrush::Decimal`). Nullable when the `{…}` block
        // leaves out `required` (see `is_optional_numeric`).
        "numeric" => ("Decimal", None),
        // A column holding a record id (an owner, a hand-wired reference). The key itself
        // is `--id`'s business; this is for any other uuid column.
        "uuid" => ("Uuid", None),
        // `#[rush(datetime)]`/`#[rush(decimal)]` on an i64 column (epoch seconds /
        // cents) — the marker is added at emission, alongside the constraints.
        "datetime" | "date" | "decimal" | "money" => ("i64", None),
        // `#[rush(attachment)]` on an `Option<String>` column (a storage key) —
        // set by `onrush::web::attachments::store`, never by a form submission.
        "attachment" => ("Option<String>", None),
        // A relation: the field name is the relation (`post`), the column it emits
        // is the FK (`post_id: Uuid`, or `i64` with `--id i64`), and the target struct is derived from the
        // name (`Post`). For a differently-named parent, edit the generated
        // `#[belongs_to]` by hand.
        "references" | "belongs_to" => {
            if name.ends_with("_id") {
                return Err(format!(
                    "a references field is named after the *relation*, not the column: \
                     write `{}:references` (the generator emits the `{name}: i64` FK \
                     column for you)",
                    name.trim_end_matches("_id"),
                ));
            }
            (
                "i64",
                Some(Reference {
                    target: pascal_case(&name),
                    rel_name: name.clone(),
                }),
            )
        }
        other => unreachable!("field type {other:?} is in FIELD_TYPES but not handled"),
    };
    let constraints = match constraint_src {
        Some(src) => parse_constraints(src, raw_name, rust_type, id)?,
        None => Vec::new(),
    };
    if optional
        && let Some(marker) = constraints
            .iter()
            .find(|c| matches!(c.key, "created_at" | "updated_at" | "sequence"))
    {
        return Err(format!(
            "`{}` requires a non-null integer in {token:?}. Drop the `?`.",
            marker.key
        ));
    }
    // A `starts_at:datetime{datetime}` double declaration is harmless noise —
    // normalize so emission adds the marker exactly once.
    let constraints = match type_marker {
        Some(marker) => constraints
            .into_iter()
            .filter(|c| c.key != marker)
            .collect(),
        None => constraints,
    };
    let name = match &reference {
        Some(_) => format!("{name}_id"),
        None => name,
    };
    // Index hints must not change the default validation or nullability.
    let mut constraints = constraints;
    let mut indexes = Vec::new();
    if let Some(i) = constraints.iter().position(|c| c.key == "index") {
        constraints.remove(i);
        indexes.push(vec![name.clone()]);
    }
    Ok(Field {
        name,
        indexes,
        rust_type,
        constraints,
        reference,
        textarea,
        type_marker,
        attachment,
        optional,
    })
}

/// The `{…}` constraint vocabulary. Kept in lockstep with the macro's
/// `FIELD_ATTRS` list (crates/onrush-macros) — `gen resource` accepts exactly what
/// the derive does (pinned by `constraint_keys_match_the_derives_field_attrs`) —
/// plus Toasty's `unique` and `index` attributes.
const CONSTRAINT_KEYS: &[&str] = &[
    "required",
    "min_length",
    "max_length",
    "min",
    "max",
    "email",
    "url",
    "readonly",
    "skip",
    "private",
    "actor",
    "created_at",
    "updated_at",
    "soft_delete",
    "datetime",
    "decimal",
    "attachment",
    "default",
    "unique",
    "index",
    "scale",
    "label",
    "title",
    "one_of",
    "hide",
    "sequence",
];
/// Spellings the derive removed in 0.23 (`min_len`/`max_len`, deprecated since 0.21), as
/// `(removed, canonical)`. `gen resource` refuses them with an error naming the canonical
/// key, instead of the generic did-you-mean (which would not reach `min_length`).
const REMOVED_KEY_ALIASES: &[(&str, &str)] =
    &[("min_len", "min_length"), ("max_len", "max_length")];
/// Derive attributes `gen resource` deliberately doesn't emit. Write them on the generated
/// model by hand; the error says so. (`textarea` comes from the `text` type, and `parent`
/// from `--nested`.)
const DERIVE_ONLY_KEYS: &[&str] = &[
    "textarea",
    "parent",
    "references_unchecked",
    "choices",
    "read_if",
    // The generated update tests submit a fixed payload without a stored revision.
    "lock_version",
];
/// Keys the derive knows (and did-you-mean suggests) but `gen resource` always
/// rejects: `skip` (the generator only emits non-nullable columns, so it never
/// fits) and `attachment` (set by the `:attachment` field type, never a `{…}`
/// key). They stay in [`CONSTRAINT_KEYS`] for the error path but are left out of
/// the help text, which lists only what gen accepts.
const GEN_REJECTED_KEYS: &[&str] = &["skip", "attachment"];
/// The subset that takes an integer value (`min_length=3`).
const VALUED_KEYS: &[&str] = &["min_length", "max_length", "min", "max", "scale"];
/// The separator of `one_of=a/b/c`. A comma splits the constraints, and `|` or `;` need
/// shell quoting. A slash needs none.
const ONE_OF_SEPARATOR: char = '/';

/// Every `name:type` spelling `parse_field` accepts, grouped by meaning, with the
/// column / Rust type and a note. The one table behind `parse_field`'s unknown-type
/// check and every help text (`rush help`, `rush gen`, `rush gen resource`, the
/// scaffolded AGENTS.md), so a new type can't be accepted without being documented.
/// The `match` in `parse_field` that picks the Rust type must cover each spelling
/// (pinned by `every_documented_field_type_parses`).
pub const FIELD_TYPES: &[(&[&str], &str)] = &[
    (
        &["string", "text"],
        "TEXT / String (`text` renders as a multi-line <textarea>; with no `required` it stays a String: blank is \"\", not None; `string?` is an Option<String>)",
    ),
    (&["int", "integer", "bigint"], "INTEGER / i64"),
    (&["bool", "boolean"], "BOOLEAN / bool"),
    (&["float", "real", "double"], "REAL / f64"),
    (
        &["numeric"],
        "NUMERIC (PostgreSQL) / TEXT (SQLite), onrush::Decimal exact decimal of any scale; `{min=0.01,max=999.99}` bounds are exact; an `{…}` block without `required` makes it `Option<Decimal>` (a zero amount is a real value, so unset must be NULL); compare, sort and sum are exact on both backends",
    ),
    (
        &["uuid"],
        "UUID / uuid::Uuid (a required text input; the key itself is `--id`, uuid by default)",
    ),
    (
        &["datetime", "date"],
        "INTEGER / i64 epoch seconds (#[rush(datetime)] + a datetime-local form input)",
    ),
    (
        &["decimal", "money"],
        "INTEGER / i64 minor units, cents (#[rush(decimal)] + a step-0.01 money input; never f64 for money; for an exact onrush::Decimal, use `numeric`)",
    ),
    (
        &["attachment"],
        "TEXT / Option<String> blob storage key (#[rush(attachment)], set by the upload helper)",
    ),
    (
        &["references", "belongs_to"],
        "an indexed FK column of the parent's key type (read from src/resources/<parent>.rs; with no parent file, the app's id type: uuid by default, or `[package.metadata.onrush] id`) + a Toasty #[belongs_to] (post:references → post_id + a relation to Post)",
    ),
];

/// The `FIELD TYPES` body for help text: one `a | b → note` line per [`FIELD_TYPES`]
/// entry, each indented by `indent`.
pub fn field_types_help(indent: &str) -> String {
    let heads: Vec<String> = FIELD_TYPES.iter().map(|(n, _)| n.join(" | ")).collect();
    let width = heads.iter().map(String::len).max().unwrap_or(0);
    FIELD_TYPES
        .iter()
        .zip(&heads)
        .map(|((_, note), head)| format!("{indent}{head:<width$}  → {note}\n"))
        .collect()
}

/// The `Keys:` list for help text, rendered from [`CONSTRAINT_KEYS`] minus
/// [`GEN_REJECTED_KEYS`] (valued keys get `=N`), so it lists only keys
/// `gen resource` accepts on some field type.
pub fn constraint_keys_help() -> String {
    CONSTRAINT_KEYS
        .iter()
        .filter(|k| !GEN_REJECTED_KEYS.contains(k))
        .map(|k| {
            if *k == "one_of" {
                format!("one_of=a{ONE_OF_SEPARATOR}b{ONE_OF_SEPARATOR}c")
            } else if VALUED_KEYS.contains(k) {
                format!("{k}=N")
            } else if *k == "default" {
                "default=V".to_string()
            } else if *k == "title" {
                "title=Name".to_string()
            } else if *k == "hide" {
                format!("hide=index{ONE_OF_SEPARATOR}show{ONE_OF_SEPARATOR}form")
            } else {
                (*k).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parse the inside of a `{…}` suffix into constraints, rejecting unknown keys
/// (with a did-you-mean), duplicates, missing/superfluous values, and
/// constraint/type combinations the derive would reject.
fn parse_constraints(
    src: &str,
    field: &str,
    rust_type: &'static str,
    id: IdKind,
) -> Result<Vec<FieldConstraint>, String> {
    let mut out: Vec<FieldConstraint> = Vec::new();
    if src.trim().is_empty() {
        // `{}` — explicitly no opinion: keep the generator's defaults.
        return Ok(out);
    }
    for item in src.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return Err(format!(
                "empty constraint in `{{{src}}}` on field {field:?} (a stray comma?)"
            ));
        }
        // A scope adds a two-column unique index for either constraint.
        if item == "sequence" || item.starts_with("sequence(") || item.starts_with("unique(") {
            let key = if item.starts_with("unique(") {
                "unique"
            } else {
                "sequence"
            };
            if out.iter().any(|c| c.key == key) {
                return Err(format!("duplicate constraint `{key}` on field {field:?}"));
            }
            if key == "unique" {
                check_constraint_type(key, field, rust_type, id)?;
            } else if rust_type != "i64" {
                return Err(format!(
                    "`sequence` numbers rows, so it needs an integer field (`{field}:int{{sequence}}`), \
                     but {field:?} is not one"
                ));
            }
            out.push(FieldConstraint {
                key,
                value: None,
                decimal: None,
                list: Vec::new(),
                literal: parse_scope(key, item, field)?,
            });
            continue;
        }
        let (key_raw, value_raw) = match item.split_once('=') {
            Some((k, v)) => (k.trim(), Some(v.trim())),
            None => (item, None),
        };
        if let Some((removed, canonical)) = REMOVED_KEY_ALIASES
            .iter()
            .find(|(removed, _)| *removed == key_raw)
        {
            return Err(format!(
                "`{removed}` was removed in onrush 0.23 (on field {field:?}): use `{canonical}`"
            ));
        }
        if DERIVE_ONLY_KEYS.contains(&key_raw) {
            if key_raw == "lock_version" {
                return Err(format!(
                    "add `#[rush(lock_version)]` to a dedicated i64 column on the model by hand \
                     (field {field:?}). Send the version read from the record in update requests \
                     and in the generated update test"
                ));
            }
            return Err(format!(
                "`{key_raw}` is a valid `#[rush(...)]` attribute but `gen resource` doesn't emit it \
                 (on field {field:?}) — generate the field without it and add `#[rush({key_raw})]` \
                 to the model by hand"
            ));
        }
        let Some(key) = CONSTRAINT_KEYS.iter().copied().find(|k| *k == key_raw) else {
            return Err(unknown_constraint(key_raw, field));
        };
        if out.iter().any(|c| c.key == key) {
            return Err(format!("duplicate constraint `{key}` on field {field:?}"));
        }
        if key == "default" {
            let Some(raw) = value_raw else {
                return Err(format!(
                    "constraint `default` on field {field:?} needs a value, e.g. `default=0`, \
                     `default=true` or `default=draft`"
                ));
            };
            check_constraint_type(key, field, rust_type, id)?;
            out.push(FieldConstraint {
                key,
                value: None,
                decimal: None,
                list: Vec::new(),
                literal: Some(default_literal(raw, field, rust_type)?),
            });
            continue;
        }
        if key == "title" {
            let Some(raw) = value_raw else {
                return Err(format!(
                    "constraint `title` on field {field:?} needs a name, e.g. `title=SKU`"
                ));
            };
            if raw.is_empty()
                || raw.contains(['"', '\\', '{', '}'])
                || raw.chars().any(char::is_control)
            {
                return Err(format!(
                    "constraint `title` on field {field:?} needs text without quotes, \
                     backslashes, braces or control characters, got {raw:?} (write a richer \
                     title on the model by hand)"
                ));
            }
            out.push(FieldConstraint {
                key,
                value: None,
                decimal: None,
                list: Vec::new(),
                literal: Some(format!("\"{raw}\"")),
            });
            continue;
        }
        if key == "hide" {
            out.push(FieldConstraint {
                key,
                value: None,
                decimal: None,
                list: parse_hide(value_raw, field)?,
                literal: None,
            });
            continue;
        }
        let mut decimal = None;
        if key == "one_of" {
            check_constraint_type(key, field, rust_type, id)?;
            out.push(FieldConstraint {
                key,
                value: None,
                decimal: None,
                list: parse_one_of(value_raw, field)?,
                literal: None,
            });
            continue;
        }
        let value =
            match (VALUED_KEYS.contains(&key), value_raw) {
                (true, Some(v)) if rust_type == "Decimal" && matches!(key, "min" | "max") => {
                    decimal = Some(parse_decimal_bound(v, key, field)?);
                    None
                }
                (true, Some(v)) if key == "scale" => {
                    let n: i64 = v.parse().ok().filter(|n| (0..=28).contains(n)).ok_or_else(|| {
                    format!(
                        "constraint `scale` on field {field:?} takes 0 to 28 decimal places, \
                         got {v:?}"
                    )
                })?;
                    Some(n)
                }
                (true, Some(v)) => {
                    let n: i64 = v.parse().map_err(|_| {
                    format!(
                        "constraint `{key}` on field {field:?} needs an integer value, got {v:?}"
                    )
                })?;
                    if (key == "min_length" || key == "max_length") && n < 0 {
                        return Err(format!(
                            "constraint `{key}` on field {field:?} must be non-negative, got {n}"
                        ));
                    }
                    Some(n)
                }
                (true, None) => {
                    return Err(format!(
                        "constraint `{key}` on field {field:?} needs a value, e.g. `{key}=10`"
                    ));
                }
                (false, Some(_)) => {
                    return Err(format!(
                        "constraint `{key}` on field {field:?} takes no value — write just `{key}`"
                    ));
                }
                (false, None) => None,
            };
        check_constraint_type(key, field, rust_type, id)?;
        out.push(FieldConstraint {
            key,
            value,
            decimal,
            list: Vec::new(),
            literal: None,
        });
    }
    check_sequence(&out, field)?;
    check_dead_constraints(&out, field)?;
    check_default(&out, field)?;
    check_decimal_range(&out, field)?;
    check_decimal_scale(&out, field)?;
    check_one_of_fits(&out, field)?;
    for (key, shortest) in MIN_FORMAT_LEN {
        if out.iter().any(|c| c.key == *key)
            && let Some(max) = out
                .iter()
                .find(|c| c.key == "max_length")
                .and_then(|c| c.value)
            && max < *shortest
        {
            return Err(format!(
                "`max_length={max}` leaves no room for a valid {key} on field {field:?} (the \
                 shortest is {shortest} characters) — raise it or drop it"
            ));
        }
    }
    if out.iter().any(|c| c.key == "label") && out.iter().any(|c| c.key == "private") {
        return Err(format!(
            "`label` cannot combine with `private` on field {field:?}: a label names a row for \
             everyone who can read it"
        ));
    }
    if out
        .iter()
        .any(|c| c.key == "hide" && c.list.iter().any(|p| p == "form"))
    {
        let has = |key: &str| out.iter().any(|c| c.key == key);
        if has("required") && !has("default") {
            return Err(format!(
                "`hide=form` cannot combine with `required` on field {field:?}: no form could send \
                 the value. Add a `default=..`, or drop `required`"
            ));
        }
        if rust_type == "Uuid" && !has("readonly") {
            return Err(format!(
                "`hide=form` on the uuid field {field:?} needs `readonly`: a bare `Uuid` has no \
                 default, so the server must `put` it"
            ));
        }
    }
    if out.iter().any(|c| c.key == "hide") && out.iter().any(|c| c.key == "private") {
        return Err(format!(
            "`hide` cannot combine with `private` on field {field:?}: a private column is \
             never shown, so there is nothing to hide"
        ));
    }
    if out.iter().any(|c| c.key == "title") && out.iter().any(|c| c.key == "private") {
        return Err(format!(
            "`title` cannot combine with `private` on field {field:?}: a private column is \
             never shown, so a display name would name nothing"
        ));
    }
    if out.iter().any(|c| c.key == "readonly")
        && let Some(clash) = out.iter().find(|c| {
            matches!(
                c.key,
                "private" | "actor" | "created_at" | "updated_at" | "soft_delete"
            )
        })
    {
        return Err(format!(
            "`readonly` cannot combine with `{}` on field {field:?}: that column is already \
             server-managed — drop one of them",
            clash.key
        ));
    }
    Ok(out)
}

/// Parse the value of `hide=index/show/form`: the derived pages that leave the column out.
fn parse_hide(raw: Option<&str>, field: &str) -> Result<Vec<String>, String> {
    let sep = ONE_OF_SEPARATOR;
    let Some(raw) = raw else {
        return Err(format!(
            "constraint `hide` on field {field:?} needs pages, e.g. `hide=index{sep}form`"
        ));
    };
    let mut pages: Vec<String> = Vec::new();
    for page in raw.split(sep).map(str::trim) {
        if !matches!(page, "index" | "show" | "form") {
            return Err(format!(
                "constraint `hide` on field {field:?}: {page:?} is not a page (use `index`, \
                 `show` or `form`, joined by `{sep}`)"
            ));
        }
        if pages.iter().any(|p| p == page) {
            return Err(format!(
                "constraint `hide` on field {field:?} lists {page:?} twice"
            ));
        }
        pages.push(page.to_string());
    }
    Ok(pages)
}

/// Parse the value of `one_of=a/b/c`: one or more distinct, non-empty values. A value
/// holds only letters, digits, `_`, `-`, `.` and inner spaces. The generator writes each
/// one into a Rust string literal and into the generated tests, which find the error text
/// in an HTML page: a quote, a backslash, `<` or `&` would break one of the three.
fn parse_one_of(raw: Option<&str>, field: &str) -> Result<Vec<String>, String> {
    let sep = ONE_OF_SEPARATOR;
    let Some(raw) = raw else {
        return Err(format!(
            "constraint `one_of` on field {field:?} needs values, e.g. `one_of=draft{sep}live`"
        ));
    };
    let values: Vec<String> = raw.split(sep).map(|v| v.trim().to_string()).collect();
    if values.iter().any(|v| v.is_empty()) {
        return Err(format!(
            "constraint `one_of` on field {field:?} has an empty value in {raw:?}: write \
             `one_of=draft{sep}live`"
        ));
    }
    let plain = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ' ');
    if let Some(v) = values.iter().find(|v| !v.chars().all(plain)) {
        return Err(format!(
            "constraint `one_of` on field {field:?}: the value {v:?} has a character the \
             generator does not write (use letters, digits, `_`, `-`, `.` and spaces); \
             write `#[rush(one_of = [...])]` by hand on the model"
        ));
    }
    for (i, v) in values.iter().enumerate() {
        if values[..i].contains(v) {
            return Err(format!(
                "constraint `one_of` on field {field:?} lists {v:?} twice"
            ));
        }
    }
    Ok(values)
}

/// Reject a `one_of` list that another key of the field makes useless or that the generated
/// tests cannot satisfy: a value outside `min_length`/`max_length`, and `email`, `url` or
/// `unique` beside it (the sample and the failing case come from the list).
fn check_one_of_fits(out: &[FieldConstraint], field: &str) -> Result<(), String> {
    let Some(list) = out.iter().find(|c| c.key == "one_of").map(|c| &c.list) else {
        return Ok(());
    };
    if let Some(other) = out
        .iter()
        .find(|c| matches!(c.key, "email" | "url" | "unique"))
    {
        return Err(format!(
            "`one_of` cannot combine with `{}` on field {field:?}: the list already says \
             which values are valid",
            other.key
        ));
    }
    let bound = |key: &str| out.iter().find(|c| c.key == key).and_then(|c| c.value);
    for v in list {
        let len = v.chars().count() as i64;
        if bound("min_length").is_some_and(|min| len < min)
            || bound("max_length").is_some_and(|max| len > max)
        {
            return Err(format!(
                "the `one_of` value {v:?} on field {field:?} does not fit its \
                 `min_length`/`max_length`"
            ));
        }
    }
    Ok(())
}

/// Reject a `min`/`max` bound with more decimal places than the `scale` of a `numeric`
/// field: no value could satisfy both.
fn check_decimal_scale(out: &[FieldConstraint], field: &str) -> Result<(), String> {
    let Some(scale) = out.iter().find(|c| c.key == "scale").and_then(|c| c.value) else {
        return Ok(());
    };
    for c in out.iter().filter(|c| matches!(c.key, "min" | "max")) {
        if let Some(d) = &c.decimal
            && d.split_once('.')
                .is_some_and(|(_, f)| f.len() as i64 > scale)
        {
            return Err(format!(
                "`{}={d}` has more decimal places than `scale={scale}` on field {field:?}",
                c.key
            ));
        }
    }
    Ok(())
}

/// The Rust literal for `default=<raw>` on a field of `rust_type`: the derive refuses a literal
/// that does not fit the type, so the generator checks the same thing. Text takes no `"`, `\`,
/// `,`, `{` or `}`: the `{…}` grammar splits on commas, so write such a default on the model.
fn default_literal(raw: &str, field: &str, rust_type: &str) -> Result<String, String> {
    let bad =
        |what: &str| format!("constraint `default` on field {field:?} needs {what}, got {raw:?}");
    match rust_type {
        "bool" => match raw {
            "true" | "false" => Ok(raw.to_string()),
            _ => Err(bad("`true` or `false`")),
        },
        "i64" => raw
            .parse::<i64>()
            .map(|n| n.to_string())
            .map_err(|_| bad("a whole number")),
        "f64" => match raw.parse::<f64>() {
            Ok(n) if n.is_finite() && !raw.contains(['e', 'E']) && !raw.starts_with('+') => {
                Ok(if raw.contains('.') {
                    raw.to_string()
                } else {
                    format!("{raw}.0")
                })
            }
            _ => Err(bad("a plain number such as `1.5`")),
        },
        "Decimal" => Ok(format!(
            "\"{}\"",
            parse_decimal_bound(raw, "default", field)?
        )),
        "String" => {
            if raw.contains(['"', '\\', '{', '}']) || raw.chars().any(char::is_control) {
                Err(bad(
                    "text without quotes, backslashes, braces or control characters (add a \
                     richer default to the model by hand)",
                ))
            } else {
                Ok(format!("\"{raw}\""))
            }
        }
        _ => Err(format!(
            "`default` doesn't fit {field:?}: only bool, int, float, numeric and text fields take \
             a default (a uuid is minted by the engine)"
        )),
    }
}

/// A default needs a column that a create writes from the request or from the type default.
fn check_default(out: &[FieldConstraint], field: &str) -> Result<(), String> {
    let has = |key: &str| out.iter().any(|c| c.key == key);
    if !has("default") {
        return Ok(());
    }
    if let Some(clash) = [
        "private",
        "actor",
        "created_at",
        "updated_at",
        "soft_delete",
    ]
    .into_iter()
    .find(|k| has(k))
    {
        return Err(format!(
            "`default` cannot combine with `{clash}` on field {field:?}: the server sets that \
             column, so a default value has no meaning there"
        ));
    }
    check_default_fits(out, field)
}

/// The derive refuses a default that breaks a rule of its own field (a compile error in the
/// generated app), so the generator refuses it first: `one_of`, `scale`, `min`/`max` and
/// `min_length`/`max_length`.
fn check_default_fits(out: &[FieldConstraint], field: &str) -> Result<(), String> {
    let Some(literal) = out
        .iter()
        .find(|c| c.key == "default")
        .and_then(|c| c.literal.as_deref())
    else {
        return Ok(());
    };
    let find = |key: &str| out.iter().find(|c| c.key == key);
    let refuse = |why: String| Err(format!("`default` on field {field:?}: {why}"));
    // A text or `numeric` literal is quoted; a number or a bool is bare.
    let text = literal.strip_prefix('"').and_then(|t| t.strip_suffix('"'));
    if let Some(list) = find("one_of").map(|c| &c.list)
        && let Some(t) = text
        && !list.iter().any(|v| v == t)
    {
        return refuse(format!("{t:?} is not in its `one_of` list"));
    }
    if let Some(t) = text {
        let len = t.chars().count() as i64;
        if let Some(min) = find("min_length").and_then(|c| c.value)
            && len < min
        {
            return refuse(format!("{t:?} is shorter than `min_length={min}`"));
        }
        if let Some(max) = find("max_length").and_then(|c| c.value)
            && len > max
        {
            return refuse(format!("{t:?} is longer than `max_length={max}`"));
        }
    }
    if let Some(places) = find("scale").and_then(|c| c.value)
        && let Some(t) = text
        && t.split_once('.')
            .is_some_and(|(_, f)| f.trim_end_matches('0').len() as i64 > places)
    {
        return refuse(format!("{t} has more decimal places than `scale={places}`"));
    }
    for (key, below) in [("min", true), ("max", false)] {
        let Some(c) = find(key) else { continue };
        let out_of_range = match (&c.decimal, c.value, text) {
            // A `numeric` field: exact decimal text on both sides.
            (Some(bound), _, Some(t)) => {
                let order = decimal_cmp(t, bound);
                if below { order.is_lt() } else { order.is_gt() }
            }
            // An int or float field: the bound is a whole number.
            (None, Some(bound), None) => match literal.parse::<f64>() {
                Ok(n) if below => n < bound as f64,
                Ok(n) => n > bound as f64,
                Err(_) => false,
            },
            _ => false,
        };
        if out_of_range {
            let word = if below { "below" } else { "above" };
            return refuse(format!("{literal} is {word} `{key}`"));
        }
    }
    Ok(())
}

/// Parse the value of `min=`/`max=` on a `numeric` field: `[-]digits[.digits]`, at most 28
/// digits. Returns the canonical text (no leading zeros, no `-0`). No float is involved.
fn parse_decimal_bound(raw: &str, key: &str, field: &str) -> Result<String, String> {
    let bad = || {
        format!(
            "constraint `{key}` on field {field:?} needs a plain decimal such as `0.01` or `-5` \
             (no exponent, at most 28 digits), got {raw:?}"
        )
    };
    let (negative, body) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    let (whole, frac) = body.split_once('.').unwrap_or((body, ""));
    let digits = |t: &str| t.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty()
        || !digits(whole)
        || !digits(frac)
        || (body.contains('.') && frac.is_empty())
        || whole.trim_start_matches('0').len() + frac.len() > 28
        || frac.len() > 28
    {
        return Err(bad());
    }
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let zero = whole == "0" && frac.bytes().all(|b| b == b'0');
    let sign = if negative && !zero { "-" } else { "" };
    Ok(if frac.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{frac}")
    })
}

/// Split canonical decimal text into `(negative, mantissa, scale)`.
fn decimal_parts(text: &str) -> (bool, i128, u32) {
    let (negative, body) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (whole, frac) = body.split_once('.').unwrap_or((body, ""));
    let mantissa = format!("{whole}{frac}").parse::<i128>().unwrap_or(0);
    (negative, mantissa, frac.len() as u32)
}

/// The decimal one unit of the last place of `text` away from it (`step` is `1` or `-1`):
/// `0.01` → `0.00`, `5` → `6`. Used to build a sample just outside a bound.
fn decimal_step(text: &str, step: i128) -> String {
    let (negative, mantissa, scale) = decimal_parts(text);
    let signed = if negative { -mantissa } else { mantissa } + step;
    let digits = signed.unsigned_abs().to_string();
    let scale = scale as usize;
    let padded = format!("{digits:0>width$}", width = scale + 1);
    let (whole, frac) = padded.split_at(padded.len() - scale);
    let sign = if signed < 0 { "-" } else { "" };
    if scale == 0 {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{frac}")
    }
}

/// Compare two canonical decimal texts exactly.
fn decimal_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (an, am, ascale) = decimal_parts(a);
    let (bn, bm, bscale) = decimal_parts(b);
    let scale = ascale.max(bscale);
    let norm = |neg: bool, m: i128, s: u32| {
        let v = m * 10_i128.pow(scale - s);
        if neg { -v } else { v }
    };
    norm(an, am, ascale).cmp(&norm(bn, bm, bscale))
}

/// Reject `min > max` on a `numeric` field, as the derive would.
fn check_decimal_range(out: &[FieldConstraint], field: &str) -> Result<(), String> {
    let bound = |key: &str| {
        out.iter()
            .find(|c| c.key == key)
            .and_then(|c| c.decimal.as_deref())
    };
    if let (Some(min), Some(max)) = (bound("min"), bound("max"))
        && decimal_cmp(min, max).is_gt()
    {
        return Err(format!(
            "`min={min}` is above `max={max}` on field {field:?}: no value could pass"
        ));
    }
    Ok(())
}

/// The constraint keys that *validate* client input (vs the markers that shape the
/// input surface). Mirrors the derive's `constraint_attrs()` list.
const VALIDATION_KEYS: &[&str] = &[
    "required",
    "one_of",
    "min_length",
    "max_length",
    "min",
    "max",
    "email",
    "url",
];

/// Reject a validation constraint combined with a marker that removes the field
/// from the validated (mass-assignable) input surface — `#[derive(Resource)]`
/// rejects the combination ("validates nothing") because the validation would
/// never run, so `gen` must never emit it. Checked after the whole `{…}` block is
/// parsed, so the order of the keys doesn't matter.
fn check_dead_constraints(constraints: &[FieldConstraint], field: &str) -> Result<(), String> {
    // `readonly` is the one marker that keeps most rules alive: the server `put` is checked
    // against `one_of`, the length rules, `min`/`max`, `email` and `url`. Only `required`
    // describes client input, so only `required` is dead on a readonly field. The derive's
    // rule is in `non_validated_reason` (crates/onrush-macros).
    let marker = constraints
        .iter()
        .find(|c| {
            matches!(
                c.key,
                "private" | "actor" | "created_at" | "updated_at" | "soft_delete" | "attachment"
            )
        })
        .or_else(|| constraints.iter().find(|c| c.key == "readonly"));
    let Some(marker) = marker else {
        return Ok(());
    };
    let Some(validation) = constraints.iter().find(|c| {
        VALIDATION_KEYS.contains(&c.key) && (marker.key != "readonly" || c.key == "required")
    }) else {
        return Ok(());
    };
    let why = match marker.key {
        "private" => {
            "validations run over the mass-assignable inputs, and `private` removes the \
             field from that surface — enforce the rule where the value is set (before \
             `Changeset::put`), or drop `private` to accept it as validated client input"
        }
        "attachment" => {
            "the upload helper (`onrush::web::attachments::store`) sets the storage key \
             after streaming the file to storage, so the column is never cast or validated \
             as client input — drop the constraint"
        }
        "readonly" => {
            "`readonly` removes the field from the client-writable surface, so a client \
             never sends it and `required` has nothing to judge — drop `required` (the other \
             rules, such as `one_of`, check the server `put`)"
        }
        _ => {
            "the server stamps the owner column from the signed-in actor, so it is never \
             cast or validated as client input — drop the constraint (the stamp is always \
             present and typed)"
        }
    };
    Err(format!(
        "`{v}` combined with `{m}` on field {field:?} validates nothing: {why}",
        v = validation.key,
        m = marker.key,
    ))
}

/// A `sequence(scope = col)` counts for each value of `col`, so `col` must have a value that the
/// server sets on every create: a field of the list that is an `{actor}` owner or the parent of
/// a `--nested` resource. The derive refuses a client-writable scope. A `readonly` scope is
/// refused here too: no generated create path `put`s it, so every create would be a 500.
pub fn check_sequence_scopes(fields: &[Field], nested: bool) -> Result<(), String> {
    for f in fields {
        let Some(scope) = f
            .constraints
            .iter()
            .find(|c| c.key == "sequence")
            .and_then(|c| c.literal.as_deref())
        else {
            continue;
        };
        // The two scopes that a generated create fills: the owner (stamped from the session)
        // and the parent of a nested resource (stamped from the URL).
        let rel = scope.trim_end_matches("_id");
        let how = format!(
            "an owner column (`user:references{{actor}}` with `scope=user_id`) or the parent of a \
             nested resource (`--nested {rel}:references` with `scope={scope}`)"
        );
        let Some(col) = fields.iter().find(|c| c.name == scope) else {
            return Err(format!(
                "`sequence(scope={scope})` on {:?} names no field of this resource: the scope \
                 is {how}",
                f.name,
            ));
        };
        if has_constraint(col, "readonly") && !has_constraint(col, "actor") {
            return Err(format!(
                "`sequence(scope={scope})` on {:?}: a `readonly` scope has no value on a \
                 generated create (no generated create path `put`s it), so every create would be a \
                 500. Use {how}. Or leave `{}` out and add it by hand: \
                 `#[rush(sequence(scope = {scope}))] {}: i64` with the struct-level \
                 `#[unique({scope}, {})]`, and `put` the scope in your own create",
                f.name, f.name, f.name, f.name,
            ));
        }
        let server_set = has_constraint(col, "actor")
            || (nested && col.reference.is_some() && col.constraints.is_empty());
        if !server_set {
            return Err(format!(
                "`sequence(scope={scope})` on {:?} needs a scope column that the server sets on \
                 every create: {how}. A client-writable scope fails every create",
                f.name,
            ));
        }
    }
    Ok(())
}

fn parse_scope(key: &str, item: &str, field: &str) -> Result<Option<String>, String> {
    if item == key {
        return Ok(None);
    }
    let usage = format!("write `{key}` or `{key}(scope=shop_id)`");
    let inner = item
        .strip_prefix(key)
        .and_then(|r| r.strip_prefix('('))
        .and_then(|r| r.strip_suffix(')'))
        .ok_or_else(|| format!("malformed `{item}` on field {field:?}: {usage}"))?;
    let scope = inner
        .split_once('=')
        .filter(|(k, _)| k.trim() == "scope")
        .map(|(_, v)| v.trim())
        .ok_or_else(|| format!("`{key}` takes only `scope=column` on field {field:?}: {usage}"))?;
    if !is_valid_name(scope) || scope.contains('-') {
        return Err(format!(
            "`scope={scope}` on field {field:?} is not a column name: {usage}"
        ));
    }
    Ok(Some(snake_case(scope)))
}

/// `sequence` is server-set and unique: the other markers either repeat that or contradict it.
/// The derive refuses most of these too (crates/onrush-macros); say it at `gen` time.
fn check_sequence(constraints: &[FieldConstraint], field: &str) -> Result<(), String> {
    let Some(seq) = constraints.iter().find(|c| c.key == "sequence") else {
        return Ok(());
    };
    for c in constraints {
        let why = match c.key {
            "readonly" => "`sequence` already implies `readonly`",
            "required" => "the server numbers the row, so no client sends the value",
            "default" | "min" | "max" | "datetime" | "decimal" => {
                "the server picks the number, so a default, a bound or a unit has no meaning"
            }
            "private" | "actor" | "skip" | "created_at" | "updated_at" | "soft_delete" => {
                "the derive refuses the pair: drop one of them"
            }
            "unique" if c.literal.is_some() => "use `sequence(scope=column)` for scoped numbering",
            "unique" if seq.literal.is_some() => {
                "a single-column `unique` would repeat the number in every scope; the generator \
                 adds the pair `#[unique(scope, column)]` itself"
            }
            _ => continue,
        };
        return Err(format!(
            "`sequence` cannot combine with `{}` on field {field:?}: {why}",
            c.key
        ));
    }
    Ok(())
}

/// Reject constraint/type combinations `#[derive(Resource)]` would reject at
/// compile time — at `gen` time instead, with the same guidance the derive gives.
fn check_constraint_type(
    key: &str,
    field: &str,
    rust_type: &'static str,
    id: IdKind,
) -> Result<(), String> {
    let kind = match rust_type {
        "String" => "a text field",
        "i64" => "an integer field",
        "f64" => "a float field",
        "Uuid" => "a uuid field",
        "Option<String>" => "an attachment field",
        "Decimal" => "a numeric field",
        _ => "a bool field",
    };
    match key {
        "required" if rust_type == "bool" => Err(format!(
            "`required` doesn't fit the bool field {field:?}: an unchecked checkbox submits \
             nothing — which must mean `false`, never *blank* — so the derive rejects \
             #[rush(required)] on a bare `bool` too"
        )),
        "required" if rust_type == "Option<String>" => Err(format!(
            "`required` doesn't fit the attachment field {field:?}: the upload helper sets \
             the column after streaming the file to storage, so it's never validated as \
             client input — drop the constraint (attachment fields aren't required by \
             default)"
        )),
        "min" | "max" if !matches!(rust_type, "i64" | "f64" | "Decimal") => {
            let hint = if rust_type == "String" {
                " — to constrain text length, use `min_length`/`max_length` instead"
            } else {
                ""
            };
            Err(format!(
                "`{key}` is a numeric range constraint (int/float fields), but {field:?} is {kind}{hint}"
            ))
        }
        "email" | "url" if rust_type != "String" => Err(format!(
            "`{key}` is a text format constraint (string/text fields), but {field:?} is {kind}"
        )),
        "readonly" if matches!(rust_type, "Option<String>") => Err(format!(
            "`readonly` doesn't fit the attachment field {field:?}: it is already server-managed"
        )),
        "min_length" | "max_length" if rust_type != "String" => {
            let hint = if matches!(rust_type, "i64" | "f64") {
                " — to constrain a numeric range, use `min`/`max` instead"
            } else {
                ""
            };
            Err(format!(
                "`{key}` is a text-length constraint (string/text fields), but {field:?} is {kind}{hint}"
            ))
        }
        "one_of" | "label" if rust_type != "String" => Err(format!(
            "`{key}` is a text constraint (string/text fields), but {field:?} is {kind}"
        )),
        "scale" if rust_type != "Decimal" => Err(format!(
            "`scale` sets the decimal places of a `numeric` field, but {field:?} is {kind}"
        )),
        "skip" => Err(format!(
            "`skip` doesn't fit {field:?}: the generator only emits non-nullable columns, \
             and #[rush(skip)] on a non-nullable column is a compile error (every INSERT \
             would omit a column the database requires). Generate the field without `skip` \
             and change it to `Option<…>` by hand if you need it"
        )),
        "actor" if !matches!(rust_type, "i64" | "Uuid") => Err(if id.is_uuid() {
            format!(
                "`actor` marks the owner column, which must hold the user's key (a uuid in \
                 this app), but {field:?} is {kind}; use a references field (e.g. \
                 `user:references{{actor}}`) or a uuid field (e.g. `owner:uuid{{actor}}`)"
            )
        } else {
            format!(
                "`actor` marks the i64 owner column, but {field:?} is {kind}; declare it as an \
                 int field (e.g. `author_id:int{{actor}}`)"
            )
        }),
        "created_at" | "updated_at" if rust_type != "i64" => Err(format!(
            "`{key}` is a server-stamped epoch-seconds column, but {field:?} is {kind}; \
             declare it as an int field (e.g. `{key}:int{{{key}}}`)"
        )),
        "soft_delete" if rust_type != "i64" => Err(format!(
            "`soft_delete` is a nullable epoch-seconds marker, but {field:?} is {kind}; \
             declare it as an int field (e.g. `deleted_at:int{{soft_delete}}` — the \
             generator emits it as `Option<i64>`)"
        )),
        "unique" if rust_type == "Decimal" => Err(format!(
            "`unique` doesn't fit the numeric field {field:?}: a `Decimal` has no `find_by` key, \
             and SQLite would compare its text (`1.5` and `1.50` differ) — use an `int` field \
             of minor units, or a string field"
        )),
        "unique" if matches!(rust_type, "bool" | "f64") => Err(format!(
            "`unique` doesn't fit {field:?} ({kind}): uniqueness over a bool or float \
             column is almost never what you want — use a string or int field"
        )),
        "datetime" | "decimal" if rust_type != "i64" => Err(format!(
            "`{key}` reinterprets an i64 column ({}), but {field:?} is {kind} — declare \
             the field with the `{key}` *type* instead (e.g. `{field}:{key}`)",
            if key == "datetime" {
                "epoch seconds"
            } else {
                "a fixed-point amount in hundredths"
            }
        )),
        "attachment" if rust_type != "Option<String>" => Err(format!(
            "`attachment` marks an `Option<String>` storage-key column, but {field:?} is \
             {kind} — declare the field with the `attachment` *type* instead \
             (e.g. `{field}:attachment`)"
        )),
        _ => Ok(()),
    }
}

/// The "unknown constraint" message: list the vocabulary and, when the typo is close
/// enough, suggest the nearest valid key — the same did-you-mean the derive gives
/// for an unknown `#[rush(...)]` attribute.
fn unknown_constraint(name: &str, field: &str) -> String {
    let list = CONSTRAINT_KEYS
        .iter()
        .map(|v| format!("`{v}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut msg = format!("unknown constraint `{name}` on field {field:?}; expected one of {list}");
    // The threshold scales with length so a long typo like `min_lenght` still reaches
    // `min_length`, while short names keep a tight bound (mirrors the derive).
    let threshold = (name.len() / 3).max(2);
    if let Some(best) = CONSTRAINT_KEYS
        .iter()
        .map(|v| (edit_distance(name, v), *v))
        .min_by_key(|(d, _)| *d)
        .filter(|(d, _)| *d <= threshold)
        .map(|(_, v)| v)
    {
        msg.push_str(&format!(" — did you mean `{best}`?"));
    }
    msg
}

/// Plain Levenshtein distance — small inputs, two-row DP, no dependencies. (The
/// derive macro has the same helper; a proc-macro crate's internals can't be linked
/// from here, so the CLI carries its own copy.)
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The notes for a bare `created_at` or `updated_at` token (also `created_at:int`): the
/// generator reads it as the lifecycle column, not as a `required` field.
pub fn lifecycle_notes(tokens: &[String]) -> Vec<String> {
    tokens
        .iter()
        .filter_map(|t| {
            let (name, ty) = t.split_once(':').unwrap_or((t.as_str(), ""));
            (matches!(name, "created_at" | "updated_at")
                && matches!(
                    ty.to_ascii_lowercase().as_str(),
                    "" | "int" | "integer" | "bigint"
                ))
            .then_some(name)
        })
        .map(|t| {
            format!(
                "note: `{t}` is the lifecycle column: written as `{t}:int{{{t}}}` (epoch seconds, \
                 stamped by the server). For a text field of that name, pick another name"
            )
        })
        .collect()
}

/// The warnings for a field with `hide=index/show` (R8-4): no read page shows the column, so it
/// looks like a secret, but `hide` is layout only. The JSON API, the MCP tools and the CSV
/// download still serve the column. A column that one read page still shows (`hide=index` on a
/// long text) is a layout choice, so it gets no warning. The JSON and MCP mounts use the same
/// rule at boot (`ResourceSchema::hidden_but_served`).
pub fn hide_notes(fields: &[Field]) -> Vec<String> {
    fields
        .iter()
        .filter(|f| {
            f.constraints.iter().any(|c| {
                c.key == "hide"
                    && c.list.iter().any(|p| p == "index")
                    && c.list.iter().any(|p| p == "show")
            })
        })
        .map(|f| {
            let name = &f.name;
            format!(
                "warning: `hide=` on `{name}` is layout only: it leaves the column out of the derived \
                 HTML pages, but the JSON API, the MCP tools and the CSV download still serve it \
                 to each reader of the row. For a secret, use `{{private}}` (never serialized) or \
                 `#[rush(read_if = path::fn)]` (hidden from a viewer that the rule refuses)"
            )
        })
        .collect()
}

/// Parse a whole list of field tokens, rejecting anything that would land in the
/// generated struct twice: an `id` field (the generator emits the primary key
/// itself) and duplicate names — either would generate non-compiling code (E0124),
/// discovered only at the next `cargo check`.
#[cfg(test)]
pub fn parse_fields(tokens: &[String]) -> Result<Vec<Field>, String> {
    parse_fields_for(tokens, IdKind::I64)
}

/// `parse_fields` with the app's key type known (see [`parse_field_for`]).
pub fn parse_fields_for(tokens: &[String], id: IdKind) -> Result<Vec<Field>, String> {
    let mut fields = Vec::with_capacity(tokens.len());
    // Every struct-field name the generated model will declare: the emitted `id`
    // primary key up front, then each column — and, for a `references` field, its
    // relation field too (`post:references` emits both `post_id` and `post`).
    let mut declared: Vec<String> = vec!["id".to_string()];
    for token in tokens {
        let field = parse_field_for(token, id)?;
        let mut emitted = vec![field.name.clone()];
        if let Some(r) = &field.reference {
            emitted.push(r.rel_name.clone());
        }
        for name in emitted {
            if name == "id" {
                return Err(format!(
                    "field {token:?} clashes with the primary key: the generator emits the \
                     `id` column for you (`#[key] #[auto] pub id: {}`) — drop it from the \
                     field list",
                    id.rust_type()
                ));
            }
            if declared.contains(&name) {
                let rel_hint = match &field.reference {
                    Some(r) => format!(
                        " (a references field emits both the `{fk}: i64` FK column and the \
                         `{rel}` relation field)",
                        fk = field.name,
                        rel = r.rel_name,
                    ),
                    None => String::new(),
                };
                return Err(format!(
                    "duplicate field {name:?} (from {token:?}): the generated struct would \
                     declare it twice and fail to compile (E0124) — declare each field \
                     once{rel_hint}"
                ));
            }
            declared.push(name);
        }
        fields.push(field);
    }
    if let Some(second) = fields.iter().filter(|f| has_constraint(f, "label")).nth(1) {
        return Err(format!(
            "a resource has one `label` column: it names a row in a `<select>` (second one on {:?})",
            second.name
        ));
    }
    // Check scopes after parsing all fields so the scope can follow the value.
    for field in &fields {
        let Some(scope) = unique_scope(field, "unique") else {
            continue;
        };
        let Some(column) = fields.iter().find(|f| f.name == scope) else {
            return Err(format!(
                "`unique(scope={scope})` on {:?} needs another column of this resource",
                field.name
            ));
        };
        if scope == field.name || unique_scope(column, "unique") == Some(&field.name) {
            return Err(format!(
                "declare a unique pair of two different columns once ({scope}, {})",
                field.name
            ));
        }
        check_constraint_type("unique", scope, column.rust_type, id)?;
        for part in [column, field] {
            if part.optional
                || part.attachment
                || has_constraint(part, "soft_delete")
                || has_constraint(part, "skip")
            {
                return Err(format!(
                    "`unique(scope={scope})` needs two non-null columns, including {:?}",
                    part.name
                ));
            }
        }
    }
    Ok(fields)
}

/// Validate against the generated column names before writing any files.
pub(crate) fn add_indexes(fields: &mut [Field], specs: &[String]) -> Result<(), String> {
    for spec in specs {
        let mut columns = Vec::new();
        for name in spec.split(',').map(str::trim) {
            if !fields.iter().any(|f| f.name == name && !f.attachment) {
                return Err(format!(
                    "--index needs a stored column in this resource, got {name:?}. For a reference use its _id column."
                ));
            }
            if columns.iter().any(|c| c == name) {
                return Err(format!("repeated column {name:?} in --index {spec}"));
            }
            columns.push(name.to_owned());
        }
        let first = fields.iter_mut().find(|f| f.name == columns[0]).unwrap();
        if first.indexes.contains(&columns) {
            return Err(format!("duplicate index on {spec}"));
        }
        first.indexes.push(columns);
    }
    // A longer index can serve a lookup on its leading columns. Keep unique
    // constraints even when an ordinary index has the same prefix.
    let unique: Vec<_> = fields
        .iter()
        .filter_map(|field| {
            let c = field
                .constraints
                .iter()
                .find(|c| matches!(c.key, "unique" | "sequence"))?;
            let mut columns = Vec::new();
            if let Some(scope) = &c.literal {
                columns.push(scope.clone());
            }
            columns.push(field.name.clone());
            Some(columns)
        })
        .collect();
    for field in fields.iter() {
        for cols in &field.indexes {
            let covered = field
                .indexes
                .iter()
                .any(|other| other.len() > cols.len() && other.starts_with(cols))
                || unique.iter().any(|index| index.starts_with(cols));
            if covered {
                return Err(format!(
                    "index on ({}) is already covered by another index. Drop the shorter ordinary index.",
                    cols.join(", ")
                ));
            }
        }
    }
    Ok(())
}

fn unique_scope<'a>(field: &'a Field, key: &str) -> Option<&'a str> {
    field
        .constraints
        .iter()
        .find(|c| c.key == key)?
        .literal
        .as_deref()
}

/// An `{actor}` reference names the user model, which an app may not have yet (`rush gen
/// auth` comes later) or may call something else. The owner column does not need the model:
/// `#[rush(actor)] owner_id: Uuid` works alone. When `exists` says that the target resource
/// is missing, drop the relation (no `use`, no `belongs_to`) so the module compiles, and
/// return a note on how to add it later. A target that exists keeps its relation.
pub fn drop_missing_actor_targets(
    fields: &mut [Field],
    id: IdKind,
    exists: impl Fn(&Reference) -> bool,
) -> Vec<String> {
    let mut notes = Vec::new();
    for f in fields.iter_mut() {
        let Some(r) = &f.reference else { continue };
        if !f.constraints.iter().any(|c| c.key == "actor") || exists(r) {
            continue;
        }
        notes.push(format!(
            "note: src/resources/{rel}.rs not found, so `{fk}` is the owner column with no \
             relation to `{target}` (a `belongs_to` needs the model to exist). To add the \
             relation later, put `use crate::resources::{rel}::{target};` and \
             `#[belongs_to(key = {fk}, references = id)] pub {rel}: BelongsTo<{target}>,` \
             into the resource, and `#[has_many]` on `{target}`.",
            rel = r.rel_name,
            fk = f.name,
            target = r.target,
        ));
        f.reference = None;
        // The owner is the signed-in user: its key is the app's id type.
        f.rust_type = id.rust_type();
    }
    notes
}

/// Give every `references` field the key type of the parent it points at.
///
/// `parse_field` stays pure and types an FK as `i64`; this is the second pass, once
/// the caller can look at the app. `lookup` reports what the parent's source says its
/// `pub id` is ([`ParentKey`]): a known key is followed, a missing parent file uses
/// the app's `default` kind (with a note), and a `pub id` that is neither `i64` nor
/// `Uuid` — a hand edit — also falls back to `default` (with a warning). The returned
/// strings are the notes and warnings to print.
///
/// An FK that turns out to be a uuid is re-checked against its `{…}` constraints, so
/// `post:references{min=1}` is refused with the uuid in the message instead of
/// generating a model that does not compile.
pub fn resolve_reference_types(
    fields: &mut [Field],
    default: IdKind,
    lookup: impl Fn(&Reference) -> ParentKey,
) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    for f in fields.iter_mut() {
        let Some(r) = &f.reference else { continue };
        let file = format!("src/resources/{}.rs", r.rel_name);
        let kind = match lookup(r) {
            ParentKey::Known(kind) => kind,
            ParentKey::Missing => {
                notes.push(format!(
                    "note: {file} not found, so `{fk}` takes the app's id type ({default}); \
                     if `{target}` ends up with a different key, change the column's type",
                    fk = f.name,
                    default = default.name(),
                    target = r.target,
                ));
                default
            }
            ParentKey::Unrecognized(ty) => {
                notes.push(format!(
                    "warning: `pub id: {ty}` in {file} is neither i64 nor Uuid, so `{fk}` falls \
                     back to the app's id type ({default}); a newtype key needs the column's \
                     type changed by hand",
                    fk = f.name,
                    default = default.name(),
                ));
                default
            }
            ParentKey::NoKey => {
                notes.push(format!(
                    "warning: no `pub struct {target}` with a `pub id` in {file}, so `{fk}` \
                     takes the app's id type ({default}); if `{target}` has a different key, \
                     change the column's type",
                    fk = f.name,
                    default = default.name(),
                    target = r.target,
                ));
                default
            }
        };
        f.rust_type = kind.rust_type();
        for c in &f.constraints {
            check_constraint_type(c.key, &f.name, f.rust_type, default)?;
        }
    }
    Ok(notes)
}

/// A note for a resource with no `{actor}` column. onrush trusts a resource that is not
/// actor-aware, so its pages are open to every visitor who reaches them. An edge `Policy`
/// does not gate the CRUD of derived pages (it is asked only for typed actions), so the fix
/// is an owner column or a guard on the routes. A nested child (`parent` is its parent's
/// type) is as open as that parent. `None` when an actor column exists.
pub fn open_resource_note(fields: &[Field], derived: bool, parent: Option<&str>) -> Option<String> {
    if fields
        .iter()
        .any(|f| f.constraints.iter().any(|c| c.key == "actor"))
    {
        return None;
    }
    let pages = if derived { "derived pages" } else { "pages" };
    let who = match parent {
        Some(parent) => format!("anyone who can read its `{parent}`"),
        None => "anyone".to_string(),
    };
    Some(format!(
        "note: this resource has no `{{actor}}` column, so its {pages} are open to {who}. \
         Add `user:references{{actor}}` to scope it to its owner, or put its routes behind \
         your own guard."
    ))
}

/// Warnings for an `{actor}` column whose type is not the user model's key (e.g.
/// `author_id:int{actor}` in an app whose users are uuid-keyed): it compiles, but
/// every request then fails the actor check with a 401, so say so at gen time.
pub fn actor_kind_notes(fields: &[Field], user: IdKind) -> Vec<String> {
    fields
        .iter()
        .filter(|f| f.constraints.iter().any(|c| c.key == "actor"))
        .filter(|f| matches!(f.rust_type, "i64" | "Uuid") && f.rust_type != user.rust_type())
        .map(|f| {
            format!(
                "warning: the actor column `{}` is {}, but the user model's key is {}: the \
                 actor check will refuse every request (401); use `user:references{{actor}}` \
                 or {} field",
                f.name,
                f.rust_type,
                user.rust_type(),
                crate::inflect::with_article(user.name()),
            )
        })
        .collect()
}

/// The controller struct name for a resource: pluralized, Rails/Phoenix style —
/// `Post` → `PostsController`, `category` → `CategoriesController`.
pub fn controller_name(name: &str) -> String {
    format!("{}Controller", pascal_case(&pluralize(&snake_case(name))))
}

/// Generate the Rust source for a resource module: a Toasty model that the
/// `Resource` derive turns into a full rush resource — permitted allowlist,
/// validating changeset, and introspectable schema, all from one declaration.
///
/// A `references` field emits two declarations: the indexed FK column (`post_id:
/// i64` — `#[index]` is required for the parent's `#[has_many]` to register) and the
/// Toasty `#[belongs_to]` relation field (`post: BelongsTo<Post>`), plus the
/// `use` for the parent type.
pub fn resource_source(name: &str, fields: &[Field], id: IdKind) -> String {
    model_source(name, fields, id, true, None)
}

/// [`resource_source`], with `has_form` saying whether an HTML form is derived from the
/// model: only then does a `text` column carry `#[rush(textarea)]` (a `--json` resource has
/// no form to read it, so its model stays as it was).
pub(crate) fn model_source(
    name: &str,
    fields: &[Field],
    id: IdKind,
    has_form: bool,
    pair: Option<(&str, &str)>,
) -> String {
    let struct_name = pascal_case(name);

    let mut struct_fields = format!("    #[key]\n    #[auto]\n    pub id: {},\n", id.rust_type());
    // A composite index covers lookups on its first column, including foreign keys.
    let pairs: Vec<_> = fields
        .iter()
        .filter_map(|field| {
            let scope =
                unique_scope(field, "sequence").or_else(|| unique_scope(field, "unique"))?;
            Some((scope, field.name.as_str()))
        })
        .collect();
    for f in fields {
        let unique = f
            .constraints
            .iter()
            .any(|c| matches!(c.key, "sequence" | "unique") && c.literal.is_none());
        if f.indexes.iter().any(|cols| cols.len() == 1)
            || (f.reference.is_some()
                && f.indexes.is_empty()
                && !unique
                && !pairs.iter().any(|(scope, _)| *scope == f.name))
        {
            // A reference needs a leading index for the parent's #[has_many].
            struct_fields.push_str("    #[index]\n");
        }
        // `unique` is Toasty's own attribute, so it renders as its own line;
        // everything else goes inside one `#[rush(...)]`.
        // An unscoped `sequence` needs the unique index too (the derive refuses it without one).
        if unique {
            struct_fields.push_str("    #[unique]\n");
        }
        let mut attrs: Vec<String> = if f.constraints.is_empty() {
            // Default: `required` on every field a form always submits. Two kinds are
            // left bare: bools (an unchecked checkbox submits nothing at all, and the
            // derive's changeset treats the absent param as `false` rather than a
            // validation error) and FK columns (the blessed pattern sets them
            // server-side with `Changeset::put` after `fetch_or_404` — see the
            // Relationships chapter — and `required` would 422 the very request that
            // sets the value). One predicate shared with the generated tests
            // (`field_is_required`), so the emitted model and the payloads the tests
            // build can never disagree about requiredness.
            if field_is_required(f) {
                vec!["required".to_string()]
            } else {
                Vec::new()
            }
        } else {
            // Explicit `{…}` constraints replace the default, in declaration order.
            f.constraints
                .iter()
                .filter(|c| c.key != "unique")
                .map(FieldConstraint::render)
                .collect()
        };
        // The typed-column marker (`datetime`/`decimal` field types) rides in the
        // same #[rush(...)] list, whatever the constraint story.
        if let Some(marker) = f.type_marker {
            attrs.push(marker.to_string());
        }
        // The attachment marker, likewise — deduplicated in case the `{…}` block
        // redundantly repeated it (`cover:attachment{attachment}`), so it lands in
        // the emitted `#[rush(...)]` exactly once.
        if f.attachment {
            attrs.retain(|a| a != "attachment");
            attrs.push("attachment".to_string());
        }
        // A `text` field is long-form: `conn.form_for` reads this to render a <textarea>.
        if has_form && f.textarea && field_is_form_input(f) {
            attrs.push("textarea".to_string());
        }
        if !attrs.is_empty() {
            struct_fields.push_str(&format!("    #[rush({})]\n", attrs.join(", ")));
        }
        // A soft-delete marker must be nullable — NULL is "live". A `private` column is
        // emitted nullable too: it is never cast from a form nor defaulted, so a non-`Option`
        // one would make every generated create fail until server code `put`s it.
        let rust_type = if has_constraint(f, "soft_delete") {
            "Option<i64>".to_string()
        } else if has_constraint(f, "private") || is_optional_numeric(f) || f.optional {
            format!("Option<{}>", f.rust_type)
        } else {
            f.rust_type.to_string()
        };
        struct_fields.push_str(&format!("    pub {}: {},\n", f.name, rust_type));
        if let Some(r) = &f.reference {
            // The relation field, lazy by default (`Deferred`): load it explicitly
            // with `.preload(Model::REL)` or read the FK column — never implicitly. An
            // optional reference is a nullable key: `BelongsTo<Option<T>>`.
            let target = if f.optional {
                format!("Option<{}>", r.target)
            } else {
                r.target.clone()
            };
            struct_fields.push_str(&format!(
                "    #[belongs_to(key = {fk}, references = id)]\n    pub {rel}: BelongsTo<{target}>,\n",
                fk = f.name,
                rel = r.rel_name,
            ));
        }
    }

    let mut struct_indexes: String = pairs
        .iter()
        .map(|(scope, name)| format!("#[unique({scope}, {name})]\n"))
        .collect();
    for columns in fields
        .iter()
        .flat_map(|f| &f.indexes)
        .filter(|cols| cols.len() > 1)
    {
        struct_indexes.push_str(&format!("#[index({})]\n", columns.join(", ")));
    }
    if let Some((a, b)) = pair {
        struct_indexes.push_str(&format!("#[unique({a}, {b})]\n"));
    }
    // `use` lines for each referenced parent model (deduplicated, input order).
    let mut parent_uses = String::new();
    let mut seen: Vec<&str> = Vec::new();
    for r in fields.iter().filter_map(|f| f.reference.as_ref()) {
        if !seen.contains(&r.rel_name.as_str()) {
            parent_uses.push_str(&format!(
                "use crate::resources::{module}::{target};\n",
                module = r.rel_name,
                target = r.target
            ));
            seen.push(&r.rel_name);
        }
    }

    format!(
        r#"//! The `{struct_name}` resource — generated by `rush gen resource`.

{parent_uses}use onrush::prelude::*;

// One declaration is the single source of truth: `#[onrush::resource]` turns the
// fields and their `#[rush(...)]` constraints into the permitted allowlist, the
// validating changeset, and the introspectable schema (what `/api` extensions and
// MCP tools report is exactly what the server enforces). Tune the constraints here —
// e.g. `#[rush(required, min_length = 3, max_length = 140)]`. Doc comments on the struct
// and its fields become the descriptions in `/schema`, OpenAPI and MCP.
//
// `#[onrush::resource]` is the short form of
// `#[derive(Clone, toasty::Model, Resource)]`, which provides `Debug` and `Serialize`
// (redacting any `#[rush(private)]` field), so don't derive those yourself. The key
// is spelled out so it is visible; leave it off and a uuid key is inserted for you.
#[onrush::resource]
{struct_indexes}pub struct {struct_name} {{
{struct_fields}}}
"#
    )
}

/// Generate a full RESTful controller for a resource: all seven actions, a shared
/// form (with validation re-render and value-preservation), and `conn.id_for::<R>()` ids
/// (`conn.id()?` with `--id i64`).
pub fn controller_source(name: &str, fields: &[Field], id: IdKind) -> String {
    let struct_name = pascal_case(name);
    let controller = controller_name(name);
    let singular = snake_case(name);
    let table = pluralize(&singular);
    let human_singular = title_case(&singular);
    let human_plural = title_case(&table);
    // The path id as a typed read: `conn.id()` is the i64 shorthand, `id_for` yields
    // the resource's own key type (a Uuid parses from the URL, garbage is a 404).
    let conn_id = match id {
        IdKind::I64 => "conn.id()?".to_string(),
        IdKind::Uuid => format!("conn.id_for::<{struct_name}>()?"),
    };

    // `conn.form_for::<R>` derives every writable input from the model's own schema —
    // kind, `required`, length and range attributes, hint, label — so nothing per-field
    // is emitted. The one exception is a `references` foreign key: the form leaves a
    // `belongs_to` column out (a parent is not something to re-target from a form), so the
    // create forms add the column as a plain input to keep the generated create working
    // until the app sets it server-side (see the Relationships chapter). Its errors and
    // old value come back through `.errors(..)` / `value_from`.
    let fk_field_lines = fields
        .iter()
        .filter(|f| f.reference.is_some() && field_is_form_input(f))
        .map(|f| {
            let ctor = if f.rust_type == "i64" { "number" } else { "text" };
            format!(
                "\n            // `{n}` is an editable foreign key: fine to start, but consider setting it\n            \
                 // server-side after fetch_or_404 (see the Relationships chapter).\n            \
                 .field(Field::{ctor}({struct_name}::{constant}).label(\"{label}\").value_from(conn.input()).required(true))",
                n = f.name,
                constant = f.name.to_uppercase(),
                label = title_case(&f.name),
            )
        })
        .collect::<String>();

    // The show page's `record` context: one `field => &record.field` entry each
    // (secrets and the soft-delete marker excluded).
    let show_ctx_lines = fields
        .iter()
        .filter(|f| field_is_shown(f))
        .map(|f| format!("                {n} => &record.{n},", n = f.name))
        .collect::<Vec<_>>()
        .join("\n");

    // The show page: one definition-list row per field. A `references` FK renders as
    // a link to the parent's show page instead of a bare number.
    // For a child resource (any `references` field): parent-scoped listing
    // conventionally lives on the *parent's* show page — the generated index lists
    // everything and this comment shows the scoping snippet to paste there (or to
    // filter the index itself by a `?{fk}=` query param, which arrives in `params`).
    let actor_aware = fields
        .iter()
        .any(|f| f.constraints.iter().any(|c| c.key == "actor"));
    let index_scope_note = fields
        .iter()
        .find_map(|f| f.reference.as_ref().map(|r| (f, r)))
        .map(|(f, r)| {
            // An owner-scoped resource reads through the actor (the owner scope holds, and
            // `ActorRepo::query` returns a `Result`). A trusted one reads `conn.repo()`
            // (`as_actor` on it is a 403).
            let (scope, why) = if actor_aware {
                (
                    "conn\n    //         .as_actor()\n    //         .await\n    //         .query::<STRUCT>()?",
                    "Read through the actor, so the owner scope holds.",
                )
            } else {
                (
                    "conn\n    //         .repo()\n    //         .query::<STRUCT>()",
                    "This resource is trusted: the read is not scoped.",
                )
            };
            let scope = scope.replace("STRUCT", &struct_name);
            format!(
                "\n    // Parent-scoped listing ({rel}): the conventional place is the parent's\n    \
                 // show page. Load this child's records there with the FK filter.\n    \
                 // To filter this index, read the `?{fk}=` pair with `conn.input()`.\n    \
                 // {why}\n    \
                 //     let {table}: Vec<{struct_name}> = {scope}\n    \
                 //         .filter({struct_name}::{fk_const}.eq(id))\n    \
                 //         .order_by({struct_name}::ID, SortDir::Asc)\n    \
                 //         .all()\n    \
                 //         .await?;\n",
                rel = r.rel_name,
                fk = f.name,
                fk_const = f.name.to_uppercase(),
            )
        })
        .unwrap_or_default();

    // Attachments could now ride along on `create`/`update` — a `Conn` carries the
    // uploaded files, so the trait's signature is no longer the obstacle it was.
    // The generated scaffold still gives each attachment field its own route
    // (`POST /{table}/{{id}}/{field}`, mirroring examples/blog) for a UX reason
    // rather than a type-system one: a browser cannot re-populate a file input, so
    // an upload folded into the main form is silently lost every time the form
    // re-renders on a validation failure — and on `create` there is no record id to
    // key the blob by until after the insert. A dedicated route keeps the upload
    // idempotent and independent of the record's own validation. It's wired by
    // `attachment_upload_fns`, the show page's per-field upload form, and the extra
    // `.route(...)` line the CLI prints; `destroy` is wired onto
    // `attachments::purge`.
    let has_attachments = fields.iter().any(|f| f.attachment);

    // One `let {field}_upload_form = ...;` per attachment field, built in `show`
    // right alongside `delete_form` — a small standalone multipart form posting
    // to the field's dedicated upload route. Suffixed `_upload_form` (not just
    // `_form`) so a field literally named `delete` doesn't shadow the `show`
    // action's own `delete_form` local (and the two would-be-identical keys
    // wouldn't collide in the `context!` call below either).
    let attachment_form_lets = fields
        .iter()
        .filter(|f| f.attachment)
        .map(|f| {
            format!(
                r#"        let {n}_upload_form = conn
            .form(&path!("/{table}/{{id}}/{n}", record.id))
            .multipart(true)
            .field(Field::file("{n}").label("{label}"))
            .submit("Upload");"#,
                n = f.name,
                label = title_case(&f.name),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    // A newline prefix only when non-empty keeps the no-attachment `show` body
    // byte-identical to the baseline (no stray blank line from an empty splice).
    let attachment_form_lets = if attachment_form_lets.is_empty() {
        attachment_form_lets
    } else {
        format!("\n{attachment_form_lets}")
    };
    // …and the matching `{field}_upload_form => {field}_upload_form,` context
    // entries, a sibling of `delete_form => delete_form,`.
    let attachment_show_ctx_lines = fields
        .iter()
        .filter(|f| f.attachment)
        .map(|f| {
            format!(
                "            {n}_upload_form => {n}_upload_form,",
                n = f.name
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let attachment_show_ctx_lines = if attachment_show_ctx_lines.is_empty() {
        attachment_show_ctx_lines
    } else {
        format!("\n{attachment_show_ctx_lines}")
    };

    // One freestanding (non-`Controller`) handler per attachment field — the
    // dedicated multipart route. `state.repo()` (not an actor-scoped repo): the
    // plain generated controller has no ownership concept to scope by; add
    // `.as_actor(...)` by hand alongside an `#[rush(actor)]` column, same as any
    // other write action here.
    let attachment_upload_fns = fields
        .iter()
        .filter(|f| f.attachment)
        .map(|f| {
            render(
                include_str!("../templates/resource_attachment_upload.rs.in"),
                &[
                    ("N", &f.name),
                    ("LABEL", &title_case(&f.name)),
                    ("TABLE", &table),
                    ("HUMAN_SINGULAR", &human_singular),
                    ("STRUCT_NAME", &struct_name),
                    ("CONN_ID", &conn_id),
                ],
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let destroy_action = if has_attachments {
        format!(
            r#"    async fn destroy(conn: Conn) -> Result<Response> {{
        let id = {conn_id};
        // Purge the record's blobs *before* the row goes away — best-effort (a
        // storage hiccup is logged, never fails the destroy).
        let storage = conn.expect_service::<SharedStorage>();
        onrush::web::attachments::purge::<{struct_name}>(conn.repo(), &**storage, id).await?;
        conn.repo().destroy::<{struct_name}>(id).await?;
        Ok(conn
            .flash(Flash::Success, "{human_singular} deleted.")
            .redirect(&path!("/{table}")))
    }}"#
        )
    } else {
        format!(
            r#"    async fn destroy(conn: Conn) -> Result<Response> {{
        conn.repo().destroy::<{struct_name}>({conn_id}).await?;
        Ok(conn
            .flash(Flash::Success, "{human_singular} deleted.")
            .redirect(&path!("/{table}")))
    }}"#
        )
    };

    let source = render(
        include_str!("../templates/resource_controller.rs.in"),
        &[
            ("HUMAN_PLURAL", &human_plural),
            ("HUMAN_SINGULAR", &human_singular),
            ("TABLE", &table),
            ("SINGULAR", &singular),
            ("STRUCT_NAME", &struct_name),
            ("CONTROLLER", &controller),
            ("FK_FIELD_LINES", &fk_field_lines),
            ("INDEX_SCOPE_NOTE", &index_scope_note),
            ("ATTACHMENT_FORM_LETS", &attachment_form_lets),
            ("ATTACHMENT_SHOW_CTX_LINES", &attachment_show_ctx_lines),
            ("SHOW_CTX_LINES", &show_ctx_lines),
            ("DESTROY_ACTION", &destroy_action),
            ("ATTACHMENT_UPLOAD_FNS", &attachment_upload_fns),
            ("CONN_ID", &conn_id),
        ],
    );
    if fields
        .iter()
        .any(|f| f.constraints.iter().any(|c| c.key == "actor"))
    {
        // `ActorRepo::destroy` answers `Ok(false)` for a record someone else owns (or none),
        // which would otherwise redirect with "deleted": make it the same 404 every other
        // action gives a record that is not theirs.
        let source = ["id", conn_id.as_str()]
        .iter()
        .fold(source, |source, arg| {
            source.replace(
                &format!("        conn.repo().destroy::<{struct_name}>({arg}).await?;\n"),
                &format!(
                    "        if !conn.repo().destroy::<{struct_name}>({arg}).await? {{\n            \
                     return Err(Error::not_found(\"{human_singular} not found\"));\n        }}\n"
                ),
            )
        });
        let source = source.replace("conn.repo().", "conn.as_actor().await.");
        // The edit page checks the update rule up front: a record the actor can read but may
        // not update is a 403 here, not a form whose save is refused.
        let source = source.replace(
            &format!(
                "let record: {struct_name} = conn.record().await?;\n        // The record's values"
            ),
            &format!(
                "let record: {struct_name} = conn.record_updatable().await?;\n        // The record's values"
            ),
        );
        // The index reads through `ActorRepo::query`, which already carries the owner filter
        // (and refuses what it cannot scope) — no hand-built `filter_dyn` seed.
        let source = source.replace(
            &format!(".repo()\n            .query::<{struct_name}>()"),
            &format!(".as_actor()\n            .await\n            .query::<{struct_name}>()?"),
        );
        source
            .replace(
                &format!("attachments::store::<{struct_name}>(conn.repo(), &**storage,"),
                &format!(
                    "attachments::store_as_actor::<{struct_name}>(conn.repo(), &**storage, conn.actor().await,"
                ),
            )
            .replace(
                &format!("attachments::purge::<{struct_name}>(conn.repo(), &**storage,"),
                &format!(
                    "attachments::purge_as_actor::<{struct_name}>(conn.repo(), &**storage, conn.actor().await,"
                ),
            )
    } else {
        source
    }
}

/// The show page's `<dt>/<dd>` rows: one per shown field; a `references` FK renders as a link to
/// the parent's show page (through `path()`, verified against the declared routes), an
/// attachment falls back to an em dash while unset.
fn show_rows_html(fields: &[Field]) -> String {
    fields
        .iter()
        .filter(|f| field_is_shown(f))
        .map(|f| {
            if let Some(r) = &f.reference {
                // Through `path()`, not a bare `{{ record.n }}` interpolation — same
                // reasoning as the index/show member links above (verified against
                // the parent's own declared route, and percent-encoded).
                let parent_path = pluralize(&r.rel_name);
                format!(
                    "  <dt>{label}</dt><dd><a href='{{{{ path(\"/{parent_path}/{{id}}\", record.{n}) }}}}'>{label} #{{{{ record.{n} }}}}</a></dd>",
                    label = title_case(&r.rel_name),
                    n = f.name
                )
            } else if f.attachment {
                // `Option<String>`, unset until something is uploaded — minijinja
                // renders a bare `none` (its `Display` for `ValueRepr::None`) for
                // an unset value, which would otherwise show up as the literal
                // text "none" on every fresh record. `none` is falsy, so `or`
                // falls back to an em dash instead (mirrors how a genuinely empty
                // value would read to a user).
                format!(
                    "  <dt>{label}</dt><dd>{{{{ record.{n} or \"—\" }}}}</dd>",
                    label = title_case(&f.name),
                    n = f.name
                )
            } else {
                format!(
                    "  <dt>{label}</dt><dd>{{{{ record.{n} }}}}</dd>",
                    label = title_case(&f.name),
                    n = f.name
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The three page templates a generated controller renders: the index list, the show
/// page, and the shared new/edit form. Each `{% extends "onrush:layout" %}`. Built with
/// `.replace()` (not `format!`) so the Jinja `{{ … }}` braces stay literal.
pub fn resource_templates(name: &str, fields: &[Field]) -> Vec<(String, String)> {
    let singular = snake_case(name);
    let table = pluralize(&singular);
    let human_singular = title_case(&singular);
    let human_plural = title_case(&table);

    // Index rows link by the first string field (fall back to the id) so the listing
    // is human-readable. The index action hands the whole `Page` to the template and
    // `#[derive(Resource)]` owns each record's `Serialize`, so this is a template
    // field name read straight off the record — no Rust-side re-projection.
    let link_field = fields
        .iter()
        .find(|f| f.rust_type == "String")
        .map(|f| f.name.clone())
        .unwrap_or_else(|| "id".to_string());

    let show_rows = show_rows_html(fields);

    // One `{{ cover_upload_form }}` per attachment field — the standalone upload
    // widget `controller_source`'s `show` action builds alongside `delete_form`.
    let attachment_forms_html: String = fields
        .iter()
        .filter(|f| f.attachment)
        .map(|f| format!("{{{{ {}_upload_form }}}}\n", f.name))
        .collect();

    let index = RESOURCE_INDEX_TEMPLATE
        .replace("__PLURAL__", &human_plural)
        .replace("__SINGULAR__", &human_singular)
        .replace("__TABLE__", &table)
        .replace("__LINK__", &link_field);
    let show = RESOURCE_SHOW_TEMPLATE
        .replace("__SINGULAR__", &human_singular)
        .replace("__TABLE__", &table)
        .replace("__ROWS__", &show_rows)
        .replace("__ATTACHMENT_FORMS__", &attachment_forms_html);

    vec![
        (format!("templates/{table}_index.html"), index),
        (format!("templates/{table}_show.html"), show),
        (
            format!("templates/{table}_form.html"),
            RESOURCE_FORM_TEMPLATE.to_string(),
        ),
    ]
}

// The member/pagination links below go through the `path()` template global
// rather than a bare `{{ record.id }}` interpolation, for two reasons: it
// resolves against the same declared-route table `resources "/__TABLE__" =>
// __CONTROLLER__;` populates (an undeclared/misspelled pattern here is a
// dev-mode render error, not a silent 404), and it percent-encodes the
// interpolated value the way `path!` does in Rust code — see
// docs/src/views-templating.md's "The `path()` template global" section. The
// static links (`/new`, the bare `/__TABLE__` back-link, and the `?page=`
// query string) stay plain `href="…"` literals — no value to encode, and
// `rush routes --check-templates` lints a plain literal just as well as a
// `path()` call.
const RESOURCE_INDEX_TEMPLATE: &str = r#"{% extends "onrush:layout" %}
{% block content %}
<div style="display:flex; justify-content:space-between; align-items:center;">
  <h1>__PLURAL__</h1>
  <a class="btn" href="/__TABLE__/new">New __SINGULAR__</a>
</div>
<ul>
{% for record in records.items %}  <li><a href='{{ path("/__TABLE__/{id}", record.id) }}'>{{ record.__LINK__ }}</a></li>
{% endfor %}</ul>
{% if records.meta.total_pages > 1 %}<nav style="display:flex; gap:1rem;">
  {% if records.meta.has_prev %}<a href='{{ path("/__TABLE__", page=records.meta.page - 1) }}'>← Prev</a>{% endif %}
  <span>Page {{ records.meta.page }} of {{ records.meta.total_pages }}</span>
  {% if records.meta.has_next %}<a href='{{ path("/__TABLE__", page=records.meta.page + 1) }}'>Next →</a>{% endif %}
</nav>
{% endif %}{% endblock %}
"#;

const RESOURCE_SHOW_TEMPLATE: &str = r#"{% extends "onrush:layout" %}
{% block content %}
<h1>__SINGULAR__ #{{ record.id }}</h1>
<dl>
__ROWS__
</dl>
<a class="btn" href='{{ path("/__TABLE__/{id}/edit", record.id) }}'>Edit</a> <a href="/__TABLE__">← Back</a>
{{ delete_form }}
__ATTACHMENT_FORMS__{% endblock %}
"#;

const RESOURCE_FORM_TEMPLATE: &str = r#"{% extends "onrush:layout" %}
{% block content %}
<h1>{{ title }}</h1>
{{ form }}
{% endblock %}
"#;

/// Whether a valid submission must include this field: the generator's default
/// `required` (every non-bool, non-FK field without an explicit `{…}` block) or an
/// explicit `required` constraint. Mirrors [`resource_source`]'s attribute emission.
fn field_is_required(f: &Field) -> bool {
    if f.optional {
        return false;
    }
    if f.constraints.is_empty() {
        // Bools (an unchecked checkbox submits nothing), FK columns (set
        // server-side after `fetch_or_404`), and attachment columns (set by the
        // upload helper, never a form submission) are never required by default.
        // The exception is a uuid FK: an absent bare `Uuid` has no default to fall
        // back to, so without `required` a blank form field would be a 400 from the
        // write bridge instead of a field error.
        f.rust_type != "bool" && (f.reference.is_none() || f.rust_type == "Uuid") && !f.attachment
    } else {
        f.constraints.iter().any(|c| c.key == "required")
    }
}

/// Whether the field is a `numeric` one that a `{…}` block left optional (no `required`):
/// the model holds it as `Option<Decimal>`, so an unset value is `NULL`, not a hidden `0`.
fn is_optional_numeric(f: &Field) -> bool {
    f.rust_type == "Decimal" && !field_is_required(f)
}

/// Whether the field declared `key` in its `{…}` block.
fn has_constraint(f: &Field, key: &str) -> bool {
    f.constraints.iter().any(|c| c.key == key)
}

/// The field's typed-column marker (`datetime`/`decimal`), whether it arrived as
/// a field *type* (`starts_at:datetime`) or a `{…}` constraint (`when:int{datetime}`).
fn field_marker(f: &Field) -> Option<&'static str> {
    f.type_marker.or_else(|| {
        ["datetime", "decimal"]
            .into_iter()
            .find(|k| has_constraint(f, k))
    })
}

/// A minor-units amount as the `"12.34"` string a money input displays and submits
/// (mirrors `onrush::orm::format_decimal`, which the CLI can't call — it doesn't
/// depend on the framework crates).
fn cents_to_display(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let abs = cents.unsigned_abs();
    format!("{sign}{}.{:02}", abs / 100, abs % 100)
}

/// Whether the field appears as an input in the generated **create/update
/// form** (and the edit form's `to_values` pre-fill): server-managed and
/// server-set columns don't — `private` and `readonly` are set via `Changeset::put`, `actor` is
/// stamped from the session, the timestamp/soft-delete markers are framework-
/// managed (a submitted value is dropped by the derive anyway), and an
/// attachment column is set by the upload helper through its *own* dedicated
/// multipart route (a generated `upload_{field}` handler) — never through this url-encoded
/// `Params` form, which is what the `Controller` trait's fixed `create`/`update`
/// signature requires (a `FormData` parameter there is a compile error, not a
/// style choice).
/// Whether a client can create no row of this resource: no field it may write, and no
/// `default` that fills a column. An empty create is the form-wide "no changes to apply" 422,
/// so the generated tests assert that refusal instead of a round trip.
pub fn nothing_to_create(fields: &[Field]) -> bool {
    !fields.iter().any(field_is_form_input) && !fields.iter().any(|f| has_constraint(f, "default"))
}

fn field_is_form_input(f: &Field) -> bool {
    !f.attachment
        && ![
            "private",
            "actor",
            "created_at",
            "updated_at",
            "soft_delete",
            "readonly",
            "parent",
            "sequence",
        ]
        .iter()
        .any(|k| has_constraint(f, k))
}

/// Whether the field appears on the generated **show** page: everything except
/// secrets (`private`) and the soft-delete marker (an implementation detail —
/// hidden rows don't render at all).
fn field_is_shown(f: &Field) -> bool {
    !has_constraint(f, "private") && !has_constraint(f, "soft_delete")
}

/// The declared value of a valued constraint (`min_length`, `max`, …), if present.
fn constraint_value(f: &Field, key: &str) -> Option<i64> {
    f.constraints
        .iter()
        .find(|c| c.key == key)
        .and_then(|c| c.value)
}

/// Fixed, well-formed v7 uuids the generated tests submit for uuid columns (and for a
/// uuid FK, whose parent the controller does not check).
const UUID_SAMPLE: &str = "018f4c52-7a3b-7c1e-9a52-3f1d2b6c8e01";
const UUID_SAMPLE_EDITED: &str = "018f4c52-7a3b-7c1e-9a52-3f1d2b6c8e02";

/// A form value for `f` satisfying every constraint the generator emitted — the
/// building block of the generated tests' payloads. `edited` yields a second,
/// still-valid value where the type allows one, so the update round trip can
/// assert a visible change.
fn sample_value(f: &Field, edited: bool) -> String {
    if f.reference.is_some() {
        // The first row of a fresh test database. The generated controller writes through
        // the trusted repo, which checks no key (see its FK note), so this always inserts;
        // the JSON edge checks it and its test expects the refusal. (A uuid key has no
        // "first row": a fixed, well-formed v7 literal stands in.)
        return if f.rust_type == "Uuid" {
            UUID_SAMPLE.to_string()
        } else {
            "1".to_string()
        };
    }
    match field_marker(f) {
        Some("datetime") => {
            let min = constraint_value(f, "min");
            let max = constraint_value(f, "max");
            if let Some(base) = min.or(max) {
                // Epoch bounds declared: the epoch input shape satisfies them exactly
                // like a plain int column would.
                let epoch = if edited && max.is_none_or(|m| base < m) {
                    base + 1
                } else {
                    base
                };
                return epoch.to_string();
            }
            // The datetime-local shape a real form submits — exercising the cast.
            return if edited {
                "2027-03-04T05:06"
            } else {
                "2026-01-02T03:04"
            }
            .to_string();
        }
        Some("decimal") => {
            // Bounds are minor units; the submitted shape is major units ("12.34"),
            // exercising the cast the way a money input would.
            let min = constraint_value(f, "min");
            let max = constraint_value(f, "max");
            let base = min.or(max).unwrap_or(1999);
            let cents = if edited && max.is_none_or(|m| base < m) {
                base + 1
            } else {
                base
            };
            return cents_to_display(cents);
        }
        _ => {}
    }
    match f.rust_type {
        "Decimal" => {
            let bound = |key: &str| {
                f.constraints
                    .iter()
                    .find(|c| c.key == key)
                    .and_then(|c| c.decimal.clone())
            };
            let (min, max) = (bound("min"), bound("max"));
            // 19.50 (20.75 on the edit), moved onto a bound that it breaks.
            let mut value = if edited { "20.75" } else { "19.50" }.to_string();
            if let Some(min) = &min
                && decimal_cmp(&value, min).is_lt()
            {
                value = min.clone();
            }
            if let Some(max) = &max
                && decimal_cmp(&value, max).is_gt()
            {
                value = max.clone();
            }
            // A `scale` below the sample's two places cuts it (`19.5`, `19`).
            if let Some(scale) = constraint_value(f, "scale")
                && let Some((whole, frac)) = value.split_once('.')
                && frac.len() as i64 > scale
            {
                value = if scale == 0 {
                    whole.to_string()
                } else {
                    format!("{whole}.{}", &frac[..scale as usize])
                };
            }
            value
        }
        "bool" => if edited { "false" } else { "true" }.to_string(),
        "Uuid" => if edited {
            UUID_SAMPLE_EDITED
        } else {
            UUID_SAMPLE
        }
        .to_string(),
        "i64" | "f64" => {
            let min = constraint_value(f, "min");
            let max = constraint_value(f, "max");
            let base = min.or(max).unwrap_or(1);
            if edited && max.is_none_or(|m| base < m) {
                return (base + 1).to_string();
            }
            base.to_string()
        }
        _ if f.constraints.iter().any(|c| c.key == "one_of") => {
            let list = &f
                .constraints
                .iter()
                .find(|c| c.key == "one_of")
                .unwrap()
                .list;
            list.get(usize::from(edited)).unwrap_or(&list[0]).clone()
        }
        _ if has_constraint(f, "email") => {
            let local = format!("{}.{}", if edited { "edited" } else { "test" }, f.name);
            fit_format_sample(f, &local, |local, long| {
                format!("{local}@{}", if long { "example.com" } else { "x.co" })
            })
        }
        _ if has_constraint(f, "url") => {
            let path = format!("{}/{}", if edited { "edited" } else { "test" }, f.name);
            fit_format_sample(f, &path, |path, long| {
                if long {
                    format!("https://example.com/{path}")
                } else {
                    format!("https://{path}.co")
                }
            })
        }
        _ => {
            // A readable, per-field value ("Test title"), padded/truncated into any
            // declared length bounds. ASCII only, so chars == bytes.
            let mut value = format!(
                "{} {}",
                if edited { "Edited" } else { "Test" },
                f.name.replace('_', " ")
            );
            let min = constraint_value(f, "min_length").unwrap_or(0) as usize;
            while value.len() < min {
                value.push('a');
            }
            if let Some(max) = constraint_value(f, "max_length")
                && value.len() > max as usize
            {
                value.truncate(max as usize);
            }
            value
        }
    }
}

/// An `email`/`url` sample that also satisfies the field's declared `min_length`/
/// `max_length`: the variable part (`stem`, starting with `t`/`e` so the create and edit
/// samples differ) is padded to reach the minimum and cut to fit the maximum, and a
/// short frame (`x.co`) is used when the long one leaves it no room. `parse_constraints`
/// rejects a `max_length` too small for any valid value ([`MIN_FORMAT_LEN`]).
fn fit_format_sample(f: &Field, stem: &str, frame: impl Fn(&str, bool) -> String) -> String {
    let min = constraint_value(f, "min_length").unwrap_or(0).max(0) as usize;
    let max = constraint_value(f, "max_length").map(|m| m.max(0) as usize);
    for long in [true, false] {
        let overhead = frame("", long).len();
        let mut part = stem.to_string();
        while part.len() + overhead < min {
            part.push('a');
        }
        if let Some(max) = max {
            if overhead + 1 > max {
                continue;
            }
            part.truncate(max - overhead);
        }
        // A url host cannot carry the path's `/`.
        if !long {
            part = part.replace('/', "-");
        }
        return frame(&part, long);
    }
    frame(&stem[..1], false)
}

/// The shortest value an `email`/`url` field can hold (`t@x.co`, `https://t.co`): a
/// smaller `max_length` would reject every valid value.
const MIN_FORMAT_LEN: &[(&str, i64)] = &[("email", 6), ("url", 12)];

/// The first field whose value the show page provably renders as readable text —
/// what the generated round trip asserts on. `None` for (say) an all-bool resource.
fn probe_field(fields: &[Field]) -> Option<&Field> {
    fields
        .iter()
        .find(|f| f.rust_type == "String" && field_is_form_input(f) && field_is_shown(f))
}

/// The failing-validation submission [`failing_case`] synthesizes for the
/// generated tests.
struct FailingCase {
    /// The `(field, value)` payload, violating exactly one emitted constraint.
    payload: Vec<(String, String)>,
    /// The validation message the re-rendered form must show.
    message: String,
    /// The generated comment explaining the violation.
    comment: String,
}

/// The failing-validation submission for the generated tests, or `None` when
/// nothing the generator emitted can fail validation (e.g. an all-bool resource).
fn failing_case(fields: &[Field]) -> Option<FailingCase> {
    if fields.iter().any(field_is_required) {
        // A required field with a `default` takes the default when it is left out, so the
        // case sends it blank: a blank value is still "can't be blank".
        let payload = fields
            .iter()
            .filter(|f| field_is_required(f) && has_constraint(f, "default"))
            .map(|f| (f.name.clone(), String::new()))
            .collect::<Vec<_>>();
        let comment = if payload.is_empty() {
            "Submitting nothing leaves every required field blank."
        } else {
            "A blank value is not a missing one: the default does not fill it."
        };
        return Some(FailingCase {
            payload,
            message: "can't be blank".to_string(),
            comment: comment.to_string(),
        });
    }
    for f in fields {
        // A readonly (or otherwise server-set) field takes no client input, so a bad value
        // sent for it is dropped, not refused: its rules judge only the server `put`.
        if !field_is_form_input(f) {
            continue;
        }
        if f.rust_type == "String" {
            if has_constraint(f, "email") {
                return Some(FailingCase {
                    payload: vec![(f.name.clone(), "not an email".to_string())],
                    message: "must be a valid email".to_string(),
                    comment: format!("`{}` is not an email address.", f.name),
                });
            }
            if let Some(c) = f.constraints.iter().find(|c| c.key == "one_of") {
                // A run of `x` that is not in the list and fits the length rules, so the
                // `one_of` error is the one that the test finds.
                let shortest = constraint_value(f, "min_length").unwrap_or(1).max(1) as usize;
                let outside = (shortest..)
                    .map(|n| "x".repeat(n))
                    .find(|v| !c.list.contains(v))
                    .expect("the list is finite");
                return Some(FailingCase {
                    payload: vec![(f.name.clone(), outside)],
                    message: format!("must be one of: {}", c.list.join(", ")),
                    comment: format!("`{}` is not one of its `one_of` values.", f.name),
                });
            }
            if has_constraint(f, "url") {
                return Some(FailingCase {
                    payload: vec![(f.name.clone(), "not a url".to_string())],
                    message: "must be a valid URL".to_string(),
                    comment: format!("`{}` is not an http(s) URL.", f.name),
                });
            }
            if let Some(min) = constraint_value(f, "min_length").filter(|m| *m >= 1) {
                return Some(FailingCase {
                    payload: vec![(f.name.clone(), "a".repeat(min as usize - 1))],
                    message: format!("should be at least {min} character(s)"),
                    comment: format!("`{}` is one character short of its `min_length`.", f.name),
                });
            }
            if let Some(max) = constraint_value(f, "max_length") {
                return Some(FailingCase {
                    payload: vec![(f.name.clone(), "a".repeat(max as usize + 1))],
                    message: format!("should be at most {max} character(s)"),
                    comment: format!("`{}` is one character over its `max_length`.", f.name),
                });
            }
        } else if f.rust_type == "Decimal" {
            let bound = |key: &str| {
                f.constraints
                    .iter()
                    .find(|c| c.key == key)
                    .and_then(|c| c.decimal.clone())
            };
            if let Some(min) = bound("min") {
                return Some(FailingCase {
                    payload: vec![(f.name.clone(), decimal_step(&min, -1))],
                    message: format!("must be greater than or equal to {min}"),
                    comment: format!("`{}` is just below its `min`.", f.name),
                });
            }
            if let Some(max) = bound("max") {
                return Some(FailingCase {
                    payload: vec![(f.name.clone(), decimal_step(&max, 1))],
                    message: format!("must be less than or equal to {max}"),
                    comment: format!("`{}` is just above its `max`.", f.name),
                });
            }
        } else if matches!(f.rust_type, "i64" | "f64") {
            if let Some(min) = constraint_value(f, "min") {
                return Some(FailingCase {
                    payload: vec![(f.name.clone(), (min - 1).to_string())],
                    message: format!("must be greater than or equal to {min}"),
                    comment: format!("`{}` is just below its `min`.", f.name),
                });
            }
            if let Some(max) = constraint_value(f, "max") {
                return Some(FailingCase {
                    payload: vec![(f.name.clone(), (max + 1).to_string())],
                    message: format!("must be less than or equal to {max}"),
                    comment: format!("`{}` is just above its `max`.", f.name),
                });
            }
        }
    }
    None
}

/// [`resource_tests_source_with_sign_in`] for the default [`OwnerSignIn::PrimedSession`]
/// (what the unit tests of the non-auth path use).
#[cfg(test)]
pub fn resource_tests_source(name: &str, fields: &[Field], app_crate: &str, id: IdKind) -> String {
    resource_tests_source_with_sign_in(name, fields, app_crate, id, OwnerSignIn::PrimedSession)
}

/// How the generated tests of an actor-owned resource sign in as an owner (the
/// resource refuses an anonymous request with a 401). Ignored without an `{actor}` column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerSignIn {
    /// `client.log_in(..)` with a key of the owner column's type. The session names an
    /// id but no account stands behind it, so it only works while the app does not
    /// check sessions against one.
    PrimedSession,
    /// Make a real account in code (`client.log_in_new(..)`), which works in every
    /// registration mode (`/register` is a 404 when it is closed or by invitation). Needed once
    /// `SessionRevocationVerifier` is wired: it rejects a session whose user row does
    /// not exist, so a primed `log_in` is a 401.
    Registered,
}

/// The generated end-to-end CRUD tests (`tests/<table>_crud.rs`): the index page, a
/// failing-validation submission, and the create → show → update → delete round
/// trip, with payloads synthesized from the parsed fields so every emitted
/// constraint is satisfied (or violated) by construction. Like `gen auth`'s tests,
/// they boot the app's real `build_app` against `sqlite::memory:` — so they pass
/// once the printed wiring is in place.
///
/// For an `{actor}` resource, `owner` picks how the tests sign in (see
/// [`OwnerSignIn`]) and one more test is emitted: a second, signed-in owner gets 404
/// for every read and write of the first one's record.
pub fn resource_tests_source_with_sign_in(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    id: IdKind,
    owner: OwnerSignIn,
) -> String {
    pg_tests_for(
        id,
        resource_tests_body(name, fields, app_crate, id, owner, false),
    )
}

/// [`resource_tests_source_with_sign_in`] for a resource mounted `derived`: the same
/// round trip through the framework's own pages (no controller to name, the empty index
/// says so in words instead of listing links).
pub fn derived_tests_source(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    id: IdKind,
    owner: OwnerSignIn,
) -> String {
    // An optional reference is left blank by the tests: it names no row, so no payload sends it
    // and no test needs a parent.
    let required: Vec<Field> = fields
        .iter()
        .filter(|f| !(f.reference.is_some() && f.optional))
        .cloned()
        .collect();
    pg_tests_for(
        id,
        resource_tests_body(name, &required, app_crate, id, owner, true),
    )
}

fn resource_tests_body(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    id: IdKind,
    owner: OwnerSignIn,
    derived: bool,
) -> String {
    let struct_name = pascal_case(name);
    let controller = controller_name(name);
    let singular = snake_case(name);
    let table = pluralize(&singular);
    // The words the page heading and an empty index use: the derived pages humanize the
    // mount's last segment (`blog_posts` -> "Blog posts", lowercased in "No blog posts yet.").
    let human_plural = if derived {
        let spaced = table.replace(['_', '-'], " ");
        let mut chars = spaced.chars();
        chars
            .next()
            .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
            .unwrap_or_default()
    } else {
        title_case(&table)
    };
    let empty_index = format!("No {} yet.", table.replace(['_', '-'], " ").to_lowercase());
    // What the test header names as the wiring line.
    let mount = if derived {
        format!("derived crate::resources::{singular}::{struct_name}")
    } else {
        controller.clone()
    };

    let pair_lines = |edited: bool| {
        fields
            .iter()
            .filter(|f| field_is_form_input(f))
            .map(|f| format!("        (\"{}\", \"{}\"),", f.name, sample_value(f, edited)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let valid_pairs = pair_lines(false);
    let updated_pairs = pair_lines(true);
    // A controller writes a flat FK through the trusted repo, and the database holds a
    // `FOREIGN KEY` for it: each test that creates a record makes the parent rows first.
    let with_parents = !derived
        && has_flat_reference(fields)
        && !fields
            .iter()
            .any(|f| f.constraints.iter().any(|c| c.key == "actor"));
    let client_line = if with_parents {
        "    let (client, parents) = client_with_parents().await;"
    } else {
        "    let client = client().await;"
    };
    // A resource with no field a client may write (every column is server-set) has nothing to
    // edit: its update carries no change and is the form-wide "no changes to apply" 422. The
    // test says so, and there is no `updated_params`.
    let no_writable = valid_pairs.is_empty();
    let (valid_arg, updated_arg) = if no_writable {
        (
            if with_parents {
                "&as_pairs(&with_parents(valid_params(), &parents))"
            } else {
                "&valid_params()"
            },
            "&[]",
        )
    } else if with_parents {
        (
            "&as_pairs(&with_parents(valid_params(), &parents))",
            "&as_pairs(&with_parents(updated_params(), &parents))",
        )
    } else {
        ("&valid_params()", "&updated_params()")
    };
    let fk_doc = if with_parents {
        "\n/// FK columns hold a placeholder: `with_parents` swaps in the key of a parent row that\n\
         /// `client_with_parents` creates first (the database refuses a key that names no row)."
    } else if derived && has_flat_reference(fields) {
        "\n/// FK columns submit a fixed uuid. The data layer checks a key from a client (it must name\n\
         /// a row the caller can read), and a fresh database has no parent row: see\n\
         /// `create_refuses_an_unknown_parent_and_lists`."
    } else if has_flat_reference(fields) {
        "\n/// Create the referenced rows and supply their keys before submitting the form."
    } else if fields.iter().any(|f| f.reference.is_some()) {
        "\n/// The session supplies the owner key. Leave it out of the form."
    } else {
        ""
    };

    // How the tests name the record they create. An i64 key is the first row of a
    // fresh database (`/{table}/1`); a uuid has no such thing, so the test reads the
    // show path off the create redirect instead.
    let uuid = id.is_uuid();
    let show_path: String = if uuid {
        "&show".to_string()
    } else {
        format!("\"/{table}/1\"")
    };

    let (show_probe, update_probe) = match probe_field(fields) {
        Some(f) => (
            format!(
                "// Show renders the created record.\n    \
                 let resp = client.get({show_path}).await;\n    \
                 resp.assert_ok();\n    \
                 resp.assert_text_contains(\"{v}\");",
                v = sample_value(f, false)
            ),
            format!(
                "client\n        \
                 .get({show_path})\n        \
                 .await\n        \
                 .assert_ok()\n        \
                 .assert_text_contains(\"{v}\");",
                v = sample_value(f, true)
            ),
        ),
        None => (
            format!(
                "// Show renders the created record.\n    client.get({show_path}).await.assert_ok();"
            ),
            format!("client.get({show_path}).await.assert_ok();"),
        ),
    };

    // The update step of the round trip, and the `updated_params` it posts.
    let update_step = if no_writable {
        format!(
            "    // Nothing in this resource is writable by a client (every column is set by the\n    \
             // server), so an update carries no change: a form-wide validation error (422), and\n    \
             // the record is as it was.\n    \
             let resp = client.submit(\"put\", {show_path}, &[]).await;\n    \
             resp.assert_status(422);\n    \
             resp.assert_text_contains(\"no changes to apply\");\n    \
             client.get({show_path}).await.assert_ok();"
        )
    } else {
        format!(
            "    // Update through the edit form's action (a POST carrying the `_method=PUT`\n    \
             // override).\n    \
             client\n        \
             .submit(\"put\", {show_path}, {updated_arg})\n        \
             .await\n        \
             .assert_redirect({show_path});\n    \
             {update_probe}"
        )
    };
    let updated_params_fn = if no_writable {
        String::new()
    } else {
        format!(
            "/// The same record, edited — still valid. The update round trip submits every\n\
             /// field like a browser form does, but updates are partial: a `required` field\n\
             /// left out of the payload keeps its current value (only a field *explicitly\n\
             /// submitted blank* still fails validation).\n\
             fn updated_params() -> Vec<(&'static str, &'static str)> {{\n    vec![\n{updated_pairs}\n    ]\n}}\n\n"
        )
    };

    let invalid_test = match failing_case(fields) {
        Some(FailingCase {
            payload,
            message,
            comment,
        }) => {
            let pairs = payload
                .iter()
                .map(|(k, v)| format!("(\"{k}\", \"{v}\")"))
                .collect::<Vec<_>>()
                .join(", ");
            // "Nothing was created": an i64 key would have been row 1; a uuid has no
            // predictable id, so the index must list no record link instead (record
            // links are the only single-quoted `href='/{table}/…'` on the page).
            let nothing_created = if derived {
                format!(
                    "client\n        \
                     .get(\"/{table}\")\n        \
                     .await\n        \
                     .assert_ok()\n        \
                     .assert_text_contains(\"{empty_index}\");"
                )
            } else if uuid {
                format!(
                    "let index = client.get(\"/{table}\").await;\n    \
                     index.assert_ok();\n    \
                     assert!(!index.text().contains(\"href='/{table}/\"), \"a record was created\");"
                )
            } else {
                format!("client.get(\"/{table}/1\").await.assert_status(404);")
            };
            format!(
                r#"#[tokio::test]
async fn create_with_invalid_params_re_renders_the_form() {{
    let client = client().await;
    // {comment}
    let resp = client.post_form("/{table}", &[{pairs}]).await;
    resp.assert_status(422);
    resp.assert_text_contains("{message}");
    // …and nothing was created.
    {nothing_created}
}}

"#
            )
        }
        None => "// No failing-validation test: none of the declared fields carries a violable\n\
                 // constraint (a bare bool can never be blank).\n\n"
            .to_string(),
    };

    // An attachment field means the storage-manage step and the extra `.route(...)`
    // line(s) are also required — without them `destroy` and
    // the dedicated upload route(s) below panic on the missing `SharedStorage`
    // (or the route 404s if it was never mounted).
    let attachments_doc_note = if fields.iter().any(|f| f.attachment) {
        "\n//! This resource uploads files — also needs a \
         `.manage::<SharedStorage>(...)` and a `.route(\"/…/{id}/…\", post(upload_…))` \
         line, which `rush gen resource` adds itself (it prints them only when the app \
         lacks the anchors); without them `destroy`/the upload route panic or 404."
    } else {
        ""
    };

    // The create request, shared by the round-trip test and the attachment tests.
    let create_step = if uuid {
        format!(
            "    let created = client.post_form(\"/{table}\", {valid_arg}).await;\n    \
             let show = created\n        \
             .redirect_target()\n        \
             .expect(\"create redirects to the show page\")\n        \
             .to_string();\n    \
             assert!(show.starts_with(\"/{table}/\"), \"unexpected redirect {{show}}\");\n"
        )
    } else {
        format!(
            "    client\n        \
             .post_form(\"/{table}\", {valid_arg})\n        \
             .await\n        \
             .assert_redirect(\"/{table}/1\");\n"
        )
    };

    // One round-trip test per attachment field, driven through its dedicated
    // multipart route (`onrush_test::TestClient::post_multipart`) — the same
    // shape as the create/update/destroy round trip, proving the upload route is
    // actually reachable once the printed `.route(...)` wiring is in place.
    let attachment_upload_tests: String = fields
        .iter()
        .filter(|f| f.attachment)
        .map(|f| {
            let upload_path = if uuid {
                format!("&format!(\"{{show}}/{}\")", f.name)
            } else {
                format!("\"/{table}/1/{}\"", f.name)
            };
            render(
                include_str!("../templates/resource_attachment_test.rs.in"),
                &[
                    ("N", &f.name),
                    ("CLIENT", client_line),
                    ("CREATE_STEP", &create_step),
                    ("UPLOAD_PATH", &upload_path),
                    ("SHOW_PATH", &show_path),
                ],
            )
        })
        .collect();

    let create_comment_and_step = if uuid {
        format!(
            "    // Create → redirect to the new record's show page (a uuid the database minted,\n    \
             // so the test reads the path off the redirect).\n{create_step}"
        )
    } else {
        format!(
            "    // Create → redirect to the show page (first row in a fresh database → id 1).\n{create_step}"
        )
    };

    // An actor-owned resource refuses an anonymous request with a 401, so its tests sign
    // in as users whose key matches the owner column's type.
    let actor_is_uuid = fields
        .iter()
        .find(|f| f.constraints.iter().any(|c| c.key == "actor"))
        .map(|f| f.rust_type == "Uuid");
    let boot_lines = format!(
        "    let (app, router) = {app_crate}::build_app(Config::for_test())\n        \
         .await\n        \
         .expect(\"the app should build against sqlite::memory:\");\n    \
         let state = app.state().clone();\n    \
         let router = app.final_router(router).await.expect(\"final router boots\");\n"
    );
    let boot = match (actor_is_uuid, owner) {
        (None, _) if with_parents => {
            let parents: String = fields
                .iter()
                .filter_map(|f| f.reference.as_ref().map(|r| (f, r)))
                .map(|(f, r)| {
                    format!(
                        "        (\n            \"{fk}\",\n            \
                         onrush_test::create_sample::<{app_crate}::resources::{module}::{target}>(\n                \
                         state.repo(),\n                \
                         Actor::System,\n            \
                         )\n            \
                         .await\n            \
                         .id\n            \
                         .to_string(),\n        \
                         ),\n",
                        fk = f.name,
                        module = r.rel_name,
                        target = r.target,
                    )
                })
                .collect();
            format!(
                "/// Boot the real application (the same `build_app` that `main` serves) in-memory.\n\
                 async fn app() -> (Router, AppState) {{\n{boot_lines}    (router, state)\n}}\n\n\
                 /// Boot the real application (the same `build_app` that `main` serves) in-memory.\n\
                 async fn client() -> TestClient {{\n{boot_lines}    TestClient::from_final(router, state)\n}}\n\n\
                 /// A browser on a fresh app, and the key of each parent row that it creates first. The\n\
                 /// database holds a `FOREIGN KEY` for each `belongs_to`, so an FK must name a real row.\n\
                 async fn client_with_parents() -> (TestClient, Vec<(&'static str, String)>) {{\n    \
                 let (router, state) = app().await;\n    \
                 let parents = vec![\n{parents}    ];\n    \
                 (TestClient::from_final(router, state), parents)\n}}\n\n\
                 /// `params` with each FK value replaced by the key of its parent row.\n\
                 fn with_parents(\n    \
                 params: Vec<(&'static str, &'static str)>,\n    \
                 parents: &[(&'static str, String)],\n\
                 ) -> Vec<(&'static str, String)> {{\n    \
                 params\n        \
                 .into_iter()\n        \
                 .map(|(k, v)| match parents.iter().find(|(fk, _)| *fk == k) {{\n            \
                 Some((_, id)) => (k, id.clone()),\n            \
                 None => (k, v.to_string()),\n        \
                 }})\n        \
                 .collect()\n}}\n\n\
                 /// The form pairs that `post_form` and `submit` take.\n\
                 fn as_pairs<'a>(params: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {{\n    \
                 params.iter().map(|(k, v)| (*k, v.as_str())).collect()\n}}"
            )
        }
        (None, _) => format!(
            "/// Boot the real application (the same `build_app` that `main` serves) in-memory.\n\
             async fn client() -> TestClient {{\n{boot_lines}    TestClient::from_final(router, state)\n}}"
        ),
        (Some(is_uuid), owner) => actor_boot(&boot_lines, is_uuid, owner, app_crate),
    };

    // Actor resources only: a second owner on the same app must find the first one's
    // record invisible and untouchable. 404s, never 403 (which would confirm it exists).
    let isolation_test = match actor_is_uuid {
        None => String::new(),
        Some(_) => {
            let await_ = if owner == OwnerSignIn::Registered {
                ".await"
            } else {
                ""
            };
            let edit_path = if uuid {
                "&format!(\"{show}/edit\")".to_string()
            } else {
                format!("\"/{table}/1/edit\"")
            };
            let (listed, still_there) = match probe_field(fields) {
                Some(f) => (
                    format!("\"{}\"", sample_value(f, false)),
                    format!(".assert_text_contains(\"{}\")", sample_value(f, false)),
                ),
                None => (format!("\"href='/{table}/\""), String::new()),
            };
            // Without a probe value to look for, a derived index proves it by saying it is
            // empty (its `new` link shares the prefix of a record's, so a link scan cannot).
            let index_check = if derived && probe_field(fields).is_none() {
                format!("index.assert_text_contains(\"{empty_index}\");")
            } else {
                format!(
                    "assert!(\n        \
                     !index.text().contains({listed}),\n        \
                     \"the index lists another owner's record\"\n    \
                     );"
                )
            };
            format!(
                "\n#[tokio::test]\n\
                 async fn another_owner_cannot_see_or_change_it() {{\n    \
                 // Two browsers on ONE app: the owner, and a different signed-in user.\n    \
                 let (router, state) = app().await;\n    \
                 let client = TestClient::from_final(router.clone(), state.clone());\n    \
                 sign_in(&client, 1){await_};\n    \
                 let intruder = TestClient::from_final(router, state);\n    \
                 sign_in(&intruder, 2){await_};\n\n\
                 {create_comment_and_step}\n    \
                 // The other owner is told nothing exists: every read and write is a 404…\n    \
                 intruder.get({show_path}).await.assert_status(404);\n    \
                 intruder.get({edit_path}).await.assert_status(404);\n    \
                 intruder\n        \
                 .submit(\"put\", {show_path}, {updated_arg})\n        \
                 .await\n        \
                 .assert_status(404);\n    \
                 intruder\n        \
                 .submit(\"delete\", {show_path}, &[])\n        \
                 .await\n        \
                 .assert_status(404);\n    \
                 // …and the index does not list it.\n    \
                 let index = intruder.get(\"/{table}\").await;\n    \
                 index.assert_ok();\n    \
                 {index_check}\n\n    \
                 // The owner's record is untouched.\n    \
                 client.get({show_path}).await.assert_ok(){still_there};\n}}\n"
            )
        }
    };
    let attachment_upload_tests = format!("{attachment_upload_tests}{isolation_test}");

    // The derived pages also have a `new` and an `edit` page of their own to prove.
    let invalid_test = if derived {
        let edit_path = if uuid {
            "&format!(\"{show}/edit\")".to_string()
        } else {
            format!("\"/{table}/1/edit\"")
        };
        // The index lists the new record (when a field has a value to look for).
        let index_lists = match probe_field(fields) {
            Some(f) => format!(
                "    client\n        \
                 .get(\"/{table}\")\n        \
                 .await\n        \
                 .assert_ok()\n        \
                 .assert_text_contains(\"{}\");\n",
                sample_value(f, false)
            ),
            None => String::new(),
        };
        // An invalid update re-renders the edit form with a 422, like an invalid create. A
        // required field is blanked explicitly: an update keeps a field that is not sent.
        let invalid_update = match failing_case(fields) {
            Some(case) => {
                let payload: Vec<(String, String)> = if case.payload.is_empty() {
                    fields
                        .iter()
                        .filter(|f| field_is_required(f))
                        .map(|f| (f.name.clone(), String::new()))
                        .collect()
                } else {
                    case.payload.clone()
                };
                let pairs = payload
                    .iter()
                    .map(|(k, v)| format!("(\"{k}\", \"{v}\")"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "    let resp = client.submit(\"put\", {show_path}, &[{pairs}]).await;\n    \
                     resp.assert_status(422);\n    \
                     resp.assert_text_contains(\"{}\");\n",
                    case.message
                )
            }
            None => String::new(),
        };
        format!(
            "#[tokio::test]\nasync fn new_and_edit_forms_render() {{\n    \
             let client = client().await;\n    \
             client.get(\"/{table}/new\").await.assert_ok();\n\
             {create_step}{index_lists}    \
             client.get({edit_path}).await.assert_ok();\n{invalid_update}}}\n\n{invalid_test}"
        )
    } else {
        invalid_test
    };

    let rendered = render(
        include_str!("../templates/resource_crud_tests.rs.in"),
        &[
            ("BOOT", &boot),
            ("CREATE_COMMENT_AND_STEP", &create_comment_and_step),
            ("CLIENT", client_line),
            ("UPDATE_STEP", &update_step),
            ("UPDATED_PARAMS_FN", &updated_params_fn),
            ("SHOW_PATH", &show_path),
            ("TABLE", &table),
            ("CONTROLLER", &mount),
            ("STRUCT_NAME", &struct_name),
            ("HUMAN_PLURAL", &human_plural),
            ("ATTACHMENTS_DOC_NOTE", attachments_doc_note),
            ("FK_DOC", fk_doc),
            ("VALID_PAIRS", &valid_pairs),
            ("INVALID_TEST", &invalid_test),
            ("SHOW_PROBE", &show_probe),
            ("ATTACHMENT_UPLOAD_TESTS", &attachment_upload_tests),
        ],
    );
    // Nothing for the create to write: no writable field, and no `default` that fills a column.
    // (An owner column does not count: the stamp is not a change of the form.)
    if no_writable && !fields.iter().any(|f| has_constraint(f, "default")) {
        nothing_to_create_tests(&rendered, &table)
    } else if derived && has_flat_reference(fields) {
        let fk = fields
            .iter()
            .find(|f| f.reference.is_some())
            .map_or("", |f| f.name.as_str());
        let parent = fields
            .iter()
            .find_map(|f| f.reference.as_ref())
            .map_or("parent", |r| r.target.as_str());
        reference_derived_tests(&rendered, &table, &empty_index, fk, parent)
    } else {
        rendered
    }
}

/// The tests of a resource that no client can write and that has no `default` to fill a column: a
/// form submits nothing, so the create is the form-wide "no changes to apply" 422 (a `default`
/// is a change, so such a resource keeps the round trip). The round trip tests (and the other-owner test, which needs a record) give way to that
/// refusal. They say how to test show, update and delete.
fn nothing_to_create_tests(src: &str, table: &str) -> String {
    let mut blocks: Vec<&str> = src.split("#[tokio::test]\n").collect();
    let header = blocks.remove(0);
    let keep: Vec<String> = blocks
        .iter()
        .filter(|b| {
            !(b.starts_with("async fn new_and_edit_forms_render")
                || b.starts_with("async fn crud_round_trip")
                || b.starts_with("async fn another_owner_cannot_see_or_change_it"))
        })
        .map(|b| format!("#[tokio::test]\n{b}"))
        .collect();
    let mut out = header.to_string();
    out.push_str(&format!(
        "#[tokio::test]\n\
         async fn new_form_renders() {{\n    \
         let client = client().await;\n    \
         client.get(\"/{table}/new\").await.assert_ok();\n\
         }}\n\n\
         /// Every column is set by the server, so a form submits nothing and there is nothing to\n\
         /// create: a form-wide validation error (422). For the show, update and delete round trip,\n\
         /// create the record in code with a `put` of a server-set column\n\
         /// (`state.repo().create_with(..)`, from `common::app()`) and drive its pages.\n\
         #[tokio::test]\n\
         async fn a_form_cannot_create_it_because_nothing_is_writable() {{\n    \
         let client = client().await;\n    \
         let resp = client.post_form(\"/{table}\", &valid_params()).await;\n    \
         resp.assert_status(422);\n    \
         resp.assert_text_contains(\"no changes to apply\");\n\
         }}\n\n"
    ));
    for block in keep {
        out.push_str(&block);
    }
    out
}

/// The derived tests of a resource with a plain `references` field. A key from a client must
/// name a row the caller can read (ADR 0015) and a fresh test database has no parent row, so the
/// sample key is refused. The round trip tests give way to the refusal (the JSON tests do the
/// same) and say how to seed a parent for the full round trip.
fn reference_derived_tests(
    src: &str,
    table: &str,
    empty_index: &str,
    fk: &str,
    parent: &str,
) -> String {
    // The file is a header, then one block per `#[tokio::test]`.
    let mut blocks: Vec<&str> = src.split("#[tokio::test]\n").collect();
    let header = blocks.remove(0);
    let keep: Vec<String> = blocks
        .iter()
        .filter(|b| {
            !(b.starts_with("async fn new_and_edit_forms_render")
                || b.starts_with("async fn crud_round_trip"))
        })
        .map(|b| format!("#[tokio::test]\n{b}"))
        .collect();
    // `updated_params` served the round trip only.
    let header = match (
        header.find("/// The same record, edited"),
        header.find("#[tokio::test]"),
    ) {
        (Some(from), None) => {
            let tail = &header[from..];
            let end = tail.find("}\n\n").map_or(tail.len(), |i| i + 3);
            format!("{}{}", &header[..from], &tail[end..])
        }
        _ => header.to_string(),
    };
    let new_tests = format!(
        "#[tokio::test]\n\
         async fn new_form_renders() {{\n    \
         let client = client().await;\n    \
         // The `{fk}` field is a `<select>` of the `{parent}` rows when `{parent}` has a\n    \
         // `#[rush(label)]` text column and the viewer can read them (a trusted `{parent}`\n    \
         // with no edge `Policy` shows none to an anonymous viewer); else it is a plain input.\n    \
         client.get(\"/{table}/new\").await.assert_ok();\n\
         }}\n\n\
         /// The sample `{fk}` names no row, and a key from a client must name a row the caller can\n\
         /// read: the create is a 422 on that field. For the full create, show, update and delete\n\
         /// round trip, create a `{parent}` first (through the repo of the app) and send its id.\n\
         #[tokio::test]\n\
         async fn create_refuses_an_unknown_parent_and_lists() {{\n    \
         let client = client().await;\n    \
         let resp = client.post_form(\"/{table}\", &valid_params()).await;\n    \
         resp.assert_status(422);\n    \
         resp.assert_text_contains(\"is not a valid choice\");\n    \
         // …and nothing was created.\n    \
         client\n        \
         .get(\"/{table}\")\n        \
         .await\n        \
         .assert_ok()\n        \
         .assert_text_contains(\"{empty_index}\");\n\
         }}\n\n"
    );
    let mut out = header;
    out.push_str(&new_tests);
    out.push_str(keep.join("\n").trim_end());
    out.push('\n');
    out
}

/// The generated `sign_in(&client, n)` helper of a test file and the `.await` its call sites
/// carry: a primed session for [`OwnerSignIn::PrimedSession`], an account made in code
/// (`log_in_new`) for [`OwnerSignIn::Registered`].
fn sign_in_source(
    is_uuid: bool,
    owner: OwnerSignIn,
    app_crate: &str,
    why: &str,
) -> (String, &'static str) {
    match owner {
        OwnerSignIn::PrimedSession => {
            let key = if is_uuid {
                "Uuid::from_u128(u128::from(n))"
            } else {
                "i64::from(n)"
            };
            (
                format!(
                    "/// Sign `client` in as owner number `n`.\n\
                     fn sign_in(client: &TestClient, n: u8) {{\n    \
                     // {why}\n    \
                     // This only primes a session that names an id: no account stands behind it.\n    \
                     // After `rush gen auth` (which checks sessions against real accounts), turn\n    \
                     // this into a `log_in_new` sign-in, as `rush gen resource` now emits.\n    \
                     client.log_in({key});\n}}"
                ),
                "",
            )
        }
        OwnerSignIn::Registered => (
            format!(
                "/// Sign `client` in as owner number `n`: a real account, since the app checks every\n\
                 /// session against one (`SessionRevocationVerifier`). The account is made in code, so\n\
                 /// the test works in every registration mode, also when sign-up is closed or by\n\
                 /// invitation only.\n\
                 async fn sign_in(client: &TestClient, n: u8) {{\n    \
                 type User = {app_crate}::resources::user::User;\n    \
                 let email = format!(\"owner{{n}}@example.test\");\n    \
                 client\n        \
                 .log_in_new(\n            \
                 onrush::prelude::Changeset::<User>::new()\n                \
                 .put(User::EMAIL, email)\n                \
                 .put(User::PASSWORD_HASH, \"not-a-real-hash\".to_string()),\n        \
                 )\n        \
                 .await;\n}}"
            ),
            ".await",
        ),
    }
}

/// The boot helpers of a generated test file for an actor-owned resource: `app()` (the
/// shared router and state, so two clients can talk to one database), `sign_in(&client, n)`
/// for owner number `n` per [`OwnerSignIn`], and `client()` (a browser signed in as owner 1
/// on a fresh app). `boot_lines` are the `build_app` / `final_router` statements.
fn actor_boot(boot_lines: &str, is_uuid: bool, owner: OwnerSignIn, app_crate: &str) -> String {
    let (sign_in_fn, await_) = sign_in_source(
        is_uuid,
        owner,
        app_crate,
        "The resource is actor-owned: sign in so requests are not refused with a 401.",
    );
    format!(
        "/// Boot the real application (the same `build_app` that `main` serves) in-memory.\n\
         /// Clients built from one `app()` share its database, so a test can be two people at once.\n\
         async fn app() -> (Router, AppState) {{\n{boot_lines}    (router, state)\n}}\n\n\
         {sign_in_fn}\n\n\
         /// A browser signed in as the first owner, on a fresh app.\n\
         async fn client() -> TestClient {{\n    \
         let (router, state) = app().await;\n    \
         let client = TestClient::from_final(router, state);\n    \
         sign_in(&client, 1){await_};\n    \
         client\n}}"
    )
}

/// [`generate_resource_with_sign_in`] with the default [`OwnerSignIn::PrimedSession`].
#[cfg(test)]
pub fn generate_resource(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    id: IdKind,
) -> Vec<(String, String)> {
    generate_resource_with_sign_in(name, fields, app_crate, id, OwnerSignIn::PrimedSession)
}

/// Generate the files for a `rush gen resource` invocation: the resource module, a
/// controller, its page templates, and end-to-end CRUD tests. (No migration —
/// Toasty derives the schema from the model.) Paths are relative to the application
/// root; the CLI also appends `pub mod` lines to `src/resources/mod.rs` and
/// `src/controllers/mod.rs` when those scaffold roots exist, so the new files
/// compile in without manual wiring. `app_crate` is the app's crate name — the
/// generated tests import `{app_crate}::build_app`. `owner` chooses how the tests of an
/// `{actor}` resource sign in ([`OwnerSignIn`]).
pub fn generate_resource_with_sign_in(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    id: IdKind,
    owner: OwnerSignIn,
) -> Vec<(String, String)> {
    let singular = snake_case(name);
    let table = pluralize(&singular);
    let mut files = vec![
        (
            format!("src/resources/{singular}.rs"),
            resource_source(name, fields, id),
        ),
        (
            format!("src/controllers/{singular}_controller.rs"),
            controller_source(name, fields, id),
        ),
        (
            format!("tests/{table}_crud.rs"),
            resource_tests_source_with_sign_in(name, fields, app_crate, id, owner),
        ),
    ];
    // The controller renders these (index / show / new+edit form) page templates.
    files.extend(resource_templates(name, fields));
    files
}

/// Why a resource cannot take the derived surface (`rush gen resource` falls back to the
/// controller for it); empty when it can. Each reason is a sentence for the generator's output.
pub fn derived_blockers(fields: &[Field], id: IdKind) -> Vec<&'static str> {
    let mut why = Vec::new();
    if id != IdKind::Uuid {
        why.push(
            "--id i64 keeps the controller output: the derived pages are tested \
             against uuid keys only",
        );
    }
    if fields.iter().any(|f| f.attachment) {
        why.push(
            "an `attachment` field needs the upload route and storage cleanup only a controller \
             wires (the derived form leaves attachment columns out)",
        );
    }
    // A plain `references` field is a writable key: the derived form shows a `<select>` of the
    // target's rows (`#[rush(label)]`), and the data layer checks the key on write (ADR 0015).
    // An `{actor}` reference is the owner column, which the form leaves out. A resource with
    // both an owner and a plain key keeps the controller: its isolation test needs a parent.
    if has_flat_reference(fields)
        && fields
            .iter()
            .any(|f| f.constraints.iter().any(|c| c.key == "actor"))
    {
        why.push(
            "an `{actor}` column beside a `references` field keeps the controller output: the \
             isolation test needs a parent row that a fresh database does not have",
        );
    }
    why
}

/// The notes for the plain `references` fields whose target has no `#[rush(label)]` column:
/// the derived form then shows a plain input, not a `<select>`. `has_label` reads the target
/// (`None` when its file is missing: the note still says how to get the select).
pub fn missing_label_notes(
    fields: &[Field],
    has_label: impl Fn(&Reference) -> Option<bool>,
) -> Vec<String> {
    fields
        .iter()
        .filter(|f| !f.constraints.iter().any(|c| c.key == "actor"))
        .filter_map(|f| f.reference.as_ref().map(|r| (f, r)))
        .filter(|(_, r)| has_label(r) != Some(true))
        .map(|(f, r)| {
            format!(
                "note: `{target}` has no `#[rush(label)]` text column, so the `{fk}` field of the \
                 derived form is a plain input. Add `#[rush(label)]` to a text column of \
                 `{target}` (its name, say), or `#[rush(label_with = path::fn)]` to the struct, \
                 for a `<select>` of its rows.",
                target = r.target,
                fk = f.name,
            )
        })
        .collect()
}

/// Whether the resource has a plain (not `{actor}`) `references` field: a writable foreign key.
pub fn has_flat_reference(fields: &[Field]) -> bool {
    fields
        .iter()
        .any(|f| f.reference.is_some() && !f.constraints.iter().any(|c| c.key == "actor"))
}

/// The files of `rush gen resource` for a **derived** resource: the model and the end-to-end
/// tests through the framework's pages, and with `eject` also the three page templates (copies
/// of the built-ins, see [`eject_templates`]). No controller: the mount is the one
/// `resources "/{table}" => derived …;` line [`crate::wiring::derived_resource_edits`] inserts.
pub fn generate_derived_resource_with_sign_in(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    id: IdKind,
    owner: OwnerSignIn,
    eject: bool,
) -> Vec<(String, String)> {
    let singular = snake_case(name);
    let table = pluralize(&singular);
    let mut files = vec![
        (
            format!("src/resources/{singular}.rs"),
            resource_source(name, fields, id),
        ),
        (
            format!("tests/{table}_crud.rs"),
            derived_tests_source(name, fields, app_crate, id, owner),
        ),
    ];
    if eject {
        files.extend(eject_templates(name));
    }
    files
}

/// The three page templates of a derived resource, copied from the built-ins
/// (`onrush_view::templating::RESOURCE_TEMPLATES`) under the names the engine looks up first:
/// `templates/{table}_index.html`, `_show.html`, `_form.html`. Each renders exactly what the
/// built-in does (it is the same source) and opens with a comment naming the context it reads
/// and the doc that defines it. The comment closes with `-#}`, which trims the newline after it:
/// a plain `#}` would put a blank line before the page's `<!DOCTYPE html>`.
pub fn eject_templates(name: &str) -> Vec<(String, String)> {
    eject_templates_for(&pluralize(&snake_case(name)))
}

/// [`eject_templates`] under the names a mount whose `{table}` is `table` looks up
/// (`rush eject` reads it off the resource's `derived` statement, which may not be at the
/// generator's `/{plural}`).
pub fn eject_templates_for(table: &str) -> Vec<(String, String)> {
    let keys = [
        (
            "index",
            "title, resource, records, columns, table, new_url, csv_url, can, page, collection_actions, errors",
        ),
        (
            "show",
            "title, resource, record, fields, details, actions, edit_url, index_url, delete_form, can, errors, children, history",
        ),
        ("form", "title, resource, form, record, is_new, index_url"),
    ];
    onrush_view::templating::RESOURCE_TEMPLATES
        .iter()
        .zip(keys)
        .map(|((builtin, source), (page, context))| {
            let header = format!(
                "{{#\n  Ejected from the built-in `{builtin}` by `rush eject`: this copy is yours to edit.\n  \
                 Same output as the built-in until you change it.\n  \
                 Context: {context}. Every page also gets `resource` and `title`.\n  \
                 `rush_ui` holds the built-in words of the page, in the language of the visitor: keep `{{{{ rush_ui.* }}}}` to keep the translations.\n  \
                 `ResourcePages::extend_context` adds more keys (see the pages file `rush eject --pages` writes).\n  \
                 The context is a public contract: \"Templates and the context they receive\" in the\n  \
                 `onrush::crud` module docs, and \"Derived pages\" in docs/src/controllers-routing.md.\n-#}}\n"
            );
            (
                format!("templates/{table}_{page}.html"),
                format!("{header}{source}"),
            )
        })
        .collect()
}

/// The built-in pages of the auth router (`onrush_view::templating::AUTH_TEMPLATES`) under the
/// names the router looks up first: `templates/auth/<page>.html`. Each copy opens with a comment
/// that names its source and its context. `rush eject auth` writes them.
pub fn eject_auth_templates() -> Vec<(String, String)> {
    onrush_view::templating::AUTH_TEMPLATES
        .iter()
        .map(|(builtin, source)| {
            let page = builtin
                .trim_start_matches("onrush:auth/")
                .trim_end_matches(".html");
            // The invitation mail is text, not a page: it has its own context.
            let context = if page == "invite_email" {
                "Context: link (the invitation URL), email (the invited address), expires_in \
                 (`7 days`).\n  This is the plain text of the mail. Print the link with \
                 `{{ link | safe }}`."
            } else {
                "Context: title, form (the finished form: fields, CSRF token, errors).\n  \
                 Keep `{{ form }}`: the router builds the fields and checks them."
            };
            let header = format!(
                "{{#\n  Ejected from the built-in `{builtin}` by `rush eject auth`: this copy is yours to edit.\n  \
                 Same output as the built-in until you change it.\n  \
                 {context}\n  \
                 See \"Page templates\" in docs/src/authentication.md.\n-#}}\n"
            );
            (
                format!("templates/auth/{page}.html"),
                format!("{header}{source}"),
            )
        })
        .collect()
}

/// The `ResourcePages` skeleton `rush eject --pages` writes: `(path, source)`, the struct name
/// and the module path of the type it declares. Every override is commented out, so the file
/// compiles to "nothing overridden" until a method is uncommented.
pub fn pages_skeleton(name: &str) -> (String, String, String) {
    let singular = snake_case(name);
    let struct_name = pascal_case(name);
    let pages = format!("{struct_name}Pages");
    let mut methods = String::new();
    for (method, doc) in [
        ("index", "GET /base: the list"),
        ("new", "GET /base/new: the empty form"),
        (
            "create",
            "POST /base: create, or re-render the form with errors",
        ),
        ("show", "GET /base/{id}: one record"),
        ("edit", "GET /base/{id}/edit: the filled form"),
        (
            "update",
            "PUT or PATCH /base/{id}: update, or re-render with errors",
        ),
        ("destroy", "DELETE /base/{id}"),
    ] {
        methods.push_str(&format!(
            "    // {doc}.\n    // async fn {method}(conn: Conn) -> Result<Response> {{\n    //     onrush::crud::{method}::<{struct_name}>(conn).await\n    // }}\n\n"
        ));
    }
    methods.push_str(
        "    // Add data to the context of every page (the first render and the re-render after a\n    \
         // refused write). The keys of the page are fixed: a key that exists is a 500.\n    \
         // async fn extend_context(conn: &Conn, page: PageCtx<'_>, extras: &mut Extras) -> Result<()> {\n    \
         //     if page.kind() == PageKind::Show {\n    \
         //         extras.insert(\"choices\", vec![\"a\", \"b\"])?;\n    \
         //     }\n    \
         //     Ok(())\n    // }\n\n    \
         // There is no method for an action (`POST /base/{id}/{action}`): the engine gates and runs it.\n    \
         // Change how it looks with `extend_context` and the show template.\n",
    );
    let src = format!(
        "//! Page overrides for `{struct_name}` — written by `rush eject --pages`.\n\
         //!\n\
         //! `resources \"/…\" => derived crate::resources::{singular}::{struct_name} with …{pages};` mounts these.\n\
         //! Every method defaults to the framework page of the same name (`crud::<page>`), so a page\n\
         //! you do not write is the derived one. Uncomment a method to take that page over, and call\n\
         //! `crud::<page>` inside it to extend the default instead of replacing it. The pages and the\n\
         //! context their templates get are documented in `onrush::crud`.\n\
         \n\
         use onrush::prelude::*;\n\
         // For `extend_context`: use onrush::web::crud::{{Extras, PageCtx, PageKind}};\n\
         \n\
         use crate::resources::{singular}::{struct_name};\n\
         \n\
         /// The page overrides of `{struct_name}`; nothing is overridden yet.\n\
         pub struct {pages};\n\
         \n\
         impl ResourcePages<{struct_name}> for {pages} {{\n{methods}}}\n"
    );
    (
        format!("src/controllers/{singular}_pages.rs"),
        src,
        format!("crate::controllers::{singular}_pages::{pages}"),
    )
}

/// [`generate_json_resource_with_sign_in`] with the default [`OwnerSignIn::PrimedSession`].
#[cfg(test)]
pub fn generate_json_resource(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    id: IdKind,
) -> Vec<(String, String)> {
    generate_json_resource_with_sign_in(name, fields, app_crate, id, OwnerSignIn::PrimedSession)
}

/// The files for `rush gen resource --json <Name>`: the same model as the HTML
/// variant (one declaration is the single source of truth either way), but instead
/// of a controller + page templates, an end-to-end **JSON API** test file — the
/// router side is one `JsonApi` mount, so there is nothing else to generate.
/// For an `{actor}` resource the tests sign in as `owner` says ([`OwnerSignIn`]) and one
/// more checks that a second owner cannot see or change the first one's record.
pub fn generate_json_resource_with_sign_in(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    id: IdKind,
    owner: OwnerSignIn,
) -> Vec<(String, String)> {
    let singular = snake_case(name);
    let table = pluralize(&singular);
    vec![
        (
            format!("src/resources/{singular}.rs"),
            model_source(name, fields, id, false, None),
        ),
        (
            format!("tests/{table}_api.rs"),
            pg_tests_for(
                id,
                json_resource_tests_source(name, fields, app_crate, owner),
            ),
        ),
    ]
}

/// The end-to-end JSON CRUD tests `gen resource --json` emits: create (`201`),
/// list, and a validation failure (`422`) — driven through the app's real router
/// via `post_json`, mirroring what `resource_tests_source` does for the HTML
/// variant.
fn json_resource_tests_source(
    name: &str,
    fields: &[Field],
    app_crate: &str,
    owner: OwnerSignIn,
) -> String {
    let struct_name = pascal_case(name);
    let singular = snake_case(name);
    let table = pluralize(&singular);

    let json_pairs = fields
        .iter()
        .filter(|f| field_is_form_input(f))
        .map(|f| {
            let value = sample_value(f, false);
            // Typed i64 columns take their canonical *string* input shape over JSON
            // too ("2026-01-02T03:04" / "19.99") — same cast as the form path.
            if matches!(f.rust_type, "String" | "Uuid" | "Decimal") || field_marker(f).is_some() {
                format!("        \"{}\": \"{}\",", f.name, value)
            } else {
                format!("        \"{}\": {},", f.name, value)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    // The invalid payload: blank out the first required string field (every
    // generated model has at least the derive's `required` defaults; when nothing
    // is required the invalid test is omitted rather than asserting a lie).
    let invalid_test = fields
        .iter()
        .find(|f| field_is_required(f) && f.rust_type == "String")
        .map(|f| {
            format!(
                r#"
/// A validation failure is a `422` with per-field errors — the same changeset
/// that guards the HTML forms guards the API.
#[tokio::test]
async fn create_rejects_invalid_input() {{
    let client = client().await;
    let resp = client
        .post_json("/api/{table}", &serde_json::json!({{ "{field}": "" }}))
        .await;
    resp.assert_status(422);
    resp.assert_text_contains("{field}");
}}
"#,
                field = f.name,
            )
        })
        .unwrap_or_default();

    let actor_is_uuid = fields
        .iter()
        .find(|f| f.constraints.iter().any(|c| c.key == "actor"))
        .map(|f| f.rust_type == "Uuid");
    let boot_lines = "    let (app, router) = build_app(Config::for_test()).await.expect(\"app boots\");\n    \
         let state = app.state().clone();\n    \
         let router = app.final_router(router).await.expect(\"final router boots\");\n";
    let (extra_uses, boot, isolation_test) = match actor_is_uuid {
        None => (
            String::new(),
            format!(
                "async fn client() -> TestClient {{\n{boot_lines}    TestClient::from_final(router, state)\n}}"
            ),
            String::new(),
        ),
        Some(is_uuid) => {
            let await_ = if owner == OwnerSignIn::Registered {
                ".await"
            } else {
                ""
            };
            let test = format!(
                "\n/// A second signed-in owner on the same app: another owner's record is a 404 to\n\
                 /// read, change and delete (never a 403, which would confirm it exists), and is not\n\
                 /// in their listing.\n\
                 #[tokio::test]\n\
                 async fn another_owner_cannot_see_or_change_it() {{\n    \
                 let (router, state) = app().await;\n    \
                 let client = TestClient::from_final(router.clone(), state.clone());\n    \
                 sign_in(&client, 1){await_};\n    \
                 let intruder = TestClient::from_final(router, state);\n    \
                 sign_in(&intruder, 2){await_};\n\n    \
                 let created = client\n        \
                 .post_json(\"/api/{table}\", &serde_json::json!({{\n{json_pairs}\n        }}))\n        \
                 .await;\n    \
                 created.assert_status(201);\n    \
                 let id = created.json()[\"id\"].to_string();\n    \
                 let record = format!(\"/api/{table}/{{}}\", id.trim_matches('\"'));\n\n    \
                 // The other owner makes a record of their own (which also gives their session a\n    \
                 // CSRF token for the hand-built PUT and DELETE below), then reaches for the first.\n    \
                 let body = serde_json::json!({{\n{json_pairs}\n    }});\n    \
                 intruder.post_json(\"/api/{table}\", &body).await.assert_status(201);\n    \
                 let token = intruder.csrf_token().expect(\"a session with a CSRF token\");\n    \
                 let headers = [\n        \
                 (\"content-type\", \"application/json\"),\n        \
                 (\"x-csrf-token\", token.as_str()),\n    \
                 ];\n    \
                 intruder.get(&record).await.assert_status(404);\n    \
                 intruder\n        \
                 .request(\"PUT\", &record, &headers, body.to_string())\n        \
                 .await\n        \
                 .assert_status(404);\n    \
                 intruder\n        \
                 .request(\"DELETE\", &record, &headers, Vec::new())\n        \
                 .await\n        \
                 .assert_status(404);\n    \
                 let list = intruder.get(\"/api/{table}\").await;\n    \
                 list.assert_ok();\n    \
                 assert!(\n        \
                 !list.text().contains(&format!(\"\\\"id\\\":{{id}}\")),\n        \
                 \"the listing shows another owner's record\"\n    \
                 );\n\n    \
                 // The owner's record is untouched.\n    \
                 client.get(&record).await.assert_ok();\n}}\n"
            );
            (
                "\nuse onrush::prelude::*;".to_string(),
                actor_boot(boot_lines, is_uuid, owner, app_crate),
                test,
            )
        }
    };
    // No field a client may write and no `default` to fill a column: an empty create is the
    // form-wide "no changes to apply" 422, so neither the round trip nor the other-owner test
    // (which creates a record) can pass. The round trip asserts the refusal instead.
    let nothing_to_create = nothing_to_create(fields);
    let invalid_test = if nothing_to_create {
        invalid_test
    } else {
        format!("{invalid_test}{isolation_test}")
    };

    let rendered = render(
        include_str!("../templates/resource_api_tests.rs.in"),
        &[
            ("STRUCT_NAME", &struct_name),
            ("TABLE", &table),
            ("APP_CRATE", app_crate),
            ("EXTRA_USES", &extra_uses),
            ("BOOT", &boot),
            ("JSON_PAIRS", &json_pairs),
            ("INVALID_TEST", &invalid_test),
        ],
    );
    if nothing_to_create {
        return nothing_to_create_json(&rendered);
    }
    match fields.iter().find(|f| f.reference.is_some()) {
        None => rendered,
        Some(fk) => reference_round_trip(&rendered, &fk.name),
    }
}

/// The JSON round trip of a resource that no client can write and that has no `default`: an
/// empty create is the form-wide "no changes to apply" 422 (see [`nothing_to_create_tests`]).
fn nothing_to_create_json(src: &str) -> String {
    src.replace(
        "async fn create_and_list_round_trip() {",
        "async fn create_is_refused_because_nothing_is_writable() {",
    )
    .replace(
        "    // Create → 201 with the serialized record.\n",
        "    // Every column is set by the server, so a client has nothing to send and there is\n    \
         // nothing to create: a form-wide validation error (422). To test a record, create it\n    \
         // in code with a `put` of a server-set column (`state.repo().create_with(..)`).\n",
    )
    .replace(
        "    resp.assert_status(201);\n\n    // The collection now contains it.\n",
        "    resp.assert_status(422);\n    resp.assert_text_contains(\"no changes to apply\");\n\n    \
         // The collection still answers.\n",
    )
}

/// A `references` key from a client must name a row the caller can read (ADR 0015), and a
/// fresh test database has no parent row. So the generated round trip asserts the refusal
/// of the sample key, and says how to seed a parent for the full round trip.
fn reference_round_trip(src: &str, fk: &str) -> String {
    src.replace(
        "async fn create_and_list_round_trip() {",
        "async fn create_refuses_an_unknown_parent_and_lists() {",
    )
    .replace(
        "    // Create → 201 with the serialized record.\n",
        &format!(
            "    // The sample `{fk}` names no row: a key from a client must name a row the caller\n    \
             // can read, so the create is a 422 on that field. Seed a parent row first (through\n    \
             // `state.repo()`) and send its id for a 201 round trip.\n"
        ),
    )
    .replace(
        "    resp.assert_status(201);\n\n    // The collection now contains it.\n",
        &format!(
            "    resp.assert_status(422);\n    resp.assert_text_contains(\"{fk}\");\n    \
             resp.assert_text_contains(\"is not a valid choice\");\n\n    \
             // The collection still answers.\n"
        ),
    )
}

/// The files for `rush gen live <Name>`: a template-first `LiveView` skeleton
/// (state in the struct, events via `rush-click`, HTML in `templates/`), plus a
/// `LiveSession`-driven test — the harness drives mount/events with no WebSocket,
/// so `cargo test` covers the view from day one.
pub fn generate_live(name: &str, app_crate: &str) -> Vec<(String, String)> {
    let view_snake = snake_case(name);
    let view_pascal = pascal_case(name);
    vec![
        (
            format!("src/live/{view_snake}.rs"),
            live_view_source(&view_snake, &view_pascal),
        ),
        (
            format!("templates/{view_snake}.html"),
            "<div class=\"card\"><button rush-click=\"dec\">−</button><strong> {{ count }} \
             </strong><button rush-click=\"inc\">+</button></div>\n"
                .to_string(),
        ),
        (
            format!("tests/{view_snake}_live.rs"),
            live_tests_source(&view_snake, &view_pascal, app_crate),
        ),
    ]
}

fn live_view_source(view_snake: &str, view_pascal: &str) -> String {
    render(
        include_str!("../templates/live_view.rs.in"),
        &[("VIEW_SNAKE", view_snake), ("VIEW_PASCAL", view_pascal)],
    )
}

fn live_tests_source(view_snake: &str, view_pascal: &str, app_crate: &str) -> String {
    render(
        include_str!("../templates/live_tests.rs.in"),
        &[
            ("VIEW_SNAKE", view_snake),
            ("VIEW_PASCAL", view_pascal),
            ("APP_CRATE", app_crate),
        ],
    )
}

/// The files for `rush gen job <Name>`: an `onrush::jobs::Job` skeleton (a
/// serializable args struct with an async `perform`) plus a test that runs it
/// **inline** through `onrush::jobs::testing::drain` — no worker task, no sleeps.
#[cfg(test)]
pub fn generate_job(name: &str, app_crate: &str, id: IdKind) -> Vec<(String, String)> {
    generate_job_with(name, app_crate, id, false)
}

/// The files for `rush gen job`, with `legacy_runner` for an app that builds its `JobRunner` in
/// `src/main.rs` (generated before the runner moved into `job_runner` in `src/lib.rs`). The
/// test of such an app has no `job_runner` to call, so it builds its own runner.
pub fn generate_job_with(
    name: &str,
    app_crate: &str,
    id: IdKind,
    legacy_runner: bool,
) -> Vec<(String, String)> {
    let job_snake = snake_case(name);
    let job_pascal = pascal_case(name);
    vec![
        (
            format!("src/jobs/{job_snake}.rs"),
            job_source(&job_snake, &job_pascal, id),
        ),
        (
            format!("tests/{job_snake}_job.rs"),
            job_tests_source(&job_snake, &job_pascal, app_crate, id, legacy_runner),
        ),
    ]
}

/// The type of a job's `subject_id` and the tracing field that logs it. tracing's
/// `Value` trait is sealed and has no `Uuid` impl, so a uuid is logged through
/// `Display` (`%`); the i64 output keeps the bare field.
fn job_subject(id: IdKind) -> (&'static str, &'static str) {
    match id {
        IdKind::I64 => ("i64", "subject_id = self.subject_id"),
        IdKind::Uuid => ("onrush::uuid::Uuid", "subject_id = %self.subject_id"),
    }
}

/// A job argument value for the generated test and the printed enqueue example.
pub fn job_subject_sample(id: IdKind) -> &'static str {
    match id {
        IdKind::I64 => "7",
        IdKind::Uuid => "onrush::uuid::Uuid::from_u128(0x018f_4c52_7a3b_7c1e_9a52_3f1d_2b6c_8e01)",
    }
}

fn job_source(job_snake: &str, job_pascal: &str, id: IdKind) -> String {
    let (subject_type, subject_log) = job_subject(id);
    render(
        include_str!("../templates/job.rs.in"),
        &[
            ("JOB_SNAKE", job_snake),
            ("JOB_PASCAL", job_pascal),
            ("SUBJECT_TYPE", subject_type),
            ("SUBJECT_LOG", subject_log),
        ],
    )
}

fn job_tests_source(
    job_snake: &str,
    job_pascal: &str,
    app_crate: &str,
    id: IdKind,
    legacy_runner: bool,
) -> String {
    // One list of jobs: the test drains the runner that `main` serves (`job_runner` in
    // src/lib.rs). `.state(..)` gives the jobs the values that the app manages, as
    // `Onrush::service(runner)` does at serve time.
    let runner = if legacy_runner {
        format!(
            "onrush::jobs::JobRunner::new(repo.clone())\n        .state(app.state().handle())\n        .register::<{job_pascal}>()"
        )
    } else {
        format!("{app_crate}::job_runner(&app)")
    };
    let runner_note = if legacy_runner {
        "`main` builds its own runner\n    // (src/main.rs), so this test registers the job again: move the list into one\n    // `job_runner` function in src/lib.rs to keep it once."
    } else {
        "It is the runner that `main`\n    // serves, so the list of jobs lives in one place (`job_runner` in src/lib.rs)."
    };
    pg_tests_for(
        id,
        render(
            include_str!("../templates/job_tests.rs.in"),
            &[
                ("JOB_SNAKE", job_snake),
                ("JOB_PASCAL", job_pascal),
                ("APP_CRATE", app_crate),
                ("RUNNER", runner.as_str()),
                ("RUNNER_NOTE", runner_note),
            ],
        ),
    )
}

/// The files for `rush gen mailer <Name>`: a mailer module of plain
/// `fn … -> Email` builders (messages are values; the app-wide `Mailer` handle
/// delivers them), plus a transport-free test over the rendered MIME.
pub fn generate_mailer(name: &str) -> Vec<(String, String)> {
    let mailer_snake = snake_case(name);
    let mailer_pascal = pascal_case(name);
    vec![(
        format!("src/mailers/{mailer_snake}.rs"),
        mailer_source(&mailer_snake, &mailer_pascal),
    )]
}

/// The message function of a mailer, named after it: `Receipt` is `receipt`, `UserMailer` is
/// `user`. A name that is only `mailer` keeps it, and so does a name whose base is a Rust
/// keyword (`ReturnMailer` is `return_mailer`, as `fn return` would not compile).
fn mailer_fn(mailer_snake: &str) -> &str {
    mailer_snake
        .strip_suffix("_mailer")
        .filter(|base| !base.is_empty() && !crate::inflect::is_rust_keyword(base))
        .unwrap_or(mailer_snake)
}

fn mailer_source(mailer_snake: &str, mailer_pascal: &str) -> String {
    let function = mailer_fn(mailer_snake);
    // `order_receipt` is the subject `Order receipt`.
    let subject = {
        let spaced = function.replace('_', " ");
        let mut chars = spaced.chars();
        chars
            .next()
            .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
            .unwrap_or_default()
    };
    render(
        include_str!("../templates/mailer.rs.in"),
        &[
            ("MAILER_SNAKE", mailer_snake),
            ("MAILER_PASCAL", mailer_pascal),
            ("MAILER_FN", function),
            ("MAILER_SUBJECT", &subject),
        ],
    )
}

/// The name of the message function that `rush gen mailer <Name>` writes.
pub fn mailer_message_fn(name: &str) -> String {
    mailer_fn(&snake_case(name)).to_string()
}

/// The files for `rush gen migration <name>`: an empty, timestamped SQL migration
/// for hand-written changes the differ can't derive (renames, type changes, data
/// fixes), **plus** its paired `.down.sql` rollback stub. The down stub carries an
/// `-- irreversible:` marker, so `rush db rollback` refuses the version until a
/// human writes the reverse SQL and removes the marker — an empty down that
/// silently "succeeds" would be worse than a loud stop. `timestamp` is the UTC
/// `yyyymmddHHMMSS` version prefix — passed in so this stays a pure function.
///
/// `dialect` is the dialect of `DATABASE_URL` (`sqlite` or `postgres`). The up file records it
/// as `-- dialect: <name>`, like the files of `rush db diff`, so a later `rush db baseline` for
/// a second dialect can tell which dialect the directory holds. `None` (an unknown database)
/// writes no header. `dir` is the migrations directory relative to the app root.
pub fn migration_files(
    name: &str,
    timestamp: &str,
    dialect: Option<&str>,
    dir: &str,
) -> Result<Vec<(String, String)>, String> {
    // The name lands in a filename whose lexicographic order is the apply order —
    // keep it a plain snake_case identifier (and no path separators).
    let ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !ok {
        return Err(format!(
            "invalid migration name {name:?}: use lowercase letters, digits and '_' \
             (e.g. `rename_subtitle_to_tagline`)"
        ));
    }
    let version = format!("{timestamp}_{name}");
    let header = dialect
        .map(|d| format!("-- dialect: {d} (`migrate` refuses this file on another database)\n"))
        .unwrap_or_default();
    let contents = format!(
        "-- Migration `{version}` — hand-written SQL.\n\
         {header}\
         -- Statements end with `;`; `--` comments are stripped before execution.\n\
         -- The whole file is applied in one transaction and recorded in\n\
         -- schema_migrations. Apply with `rush db migrate`.\n\n"
    );
    let down = format!(
        "-- Down migration `{version}` — the rollback payload for `{version}.sql`,\n\
         -- applied by `rush db rollback` (which also removes the version from\n\
         -- schema_migrations); never applied by `db migrate`.\n\
         -- Write the SQL that reverses the up migration here, then DELETE the\n\
         -- `-- irreversible:` line below — while it is present, `rush db rollback`\n\
         -- refuses this version. Leave it in place if the change truly cannot be\n\
         -- undone (e.g. it dropped data).\n\n\
         -- irreversible: down migration not written yet\n"
    );
    Ok(vec![
        (format!("{dir}/{version}.sql"), contents),
        (format!("{dir}/{version}.down.sql"), down),
    ])
}

/// Files for `rush gen mcp`: an MCP server module (`src/mcp.rs`) with an example
/// `#[mcp_tool]` and a `routes()` that mounts it at `/mcp`. `server` is the advertised
/// server name (`serverInfo.name`).
pub fn generate_mcp(server: &str) -> Vec<(String, String)> {
    let content = render(
        include_str!("../templates/mcp_server.rs.in"),
        &[("SERVER", server)],
    );
    vec![("src/mcp.rs".to_string(), content)]
}

/// Files for `rush gen tailwind`: a no-Node Tailwind **v4** setup driven by the
/// standalone Tailwind CLI. v4 is CSS-first — no `tailwind.config.js`; the input
/// stylesheet imports Tailwind and tells it to scan your `.rs` files (where the class
/// strings live inside `html!`).
pub fn tailwind_files() -> Vec<(String, String)> {
    vec![(
        "assets/tailwind.css".to_string(),
        TAILWIND_INPUT.to_string(),
    )]
}

const TAILWIND_INPUT: &str = r#"/* Tailwind v4 input for the standalone CLI (no Node/npm needed).
   v4 is CSS-first: this file replaces tailwind.config.js entirely.
   `@source` paths are relative to this file; class names live in your HTML
   templates under `templates/` (and any inline HTML in your Rust source). */
@import "tailwindcss";
@source "../templates/**/*.html";
@source "../src/**/*.rs";
"#;

/// The immutable source commit used to build this CLI.
pub fn release_revision() -> String {
    env!("ONRUSH_RELEASE_REV").to_string()
}

/// Registry installs use matching versions. Git installs can run unreleased code.
pub fn dependency_source() -> String {
    if option_env!("ONRUSH_PACKAGED").is_some() {
        format!(r#"version = "={}""#, env!("CARGO_PKG_VERSION"))
    } else {
        format!(
            r#"git = "https://github.com/onrush-rs/onrush", rev = "{}""#,
            release_revision()
        )
    }
}

/// htmx, vendored at CLI compile time so `rush new` needs no network access to
/// scaffold a working, checksum-pinned app — the exact bytes served from
/// `static/vendor/htmx.min.js`, pinned to [`onrush_view::htmx::HTMX_VERSION`].
/// **Keep this file and `HTMX_VERSION` in lockstep**: bumping one without the
/// other means the scaffolded `rush-assets.json` declares a URL that doesn't
/// match what's actually on disk. Refetch with `rush assets checksum
/// <unpkg URL for the new version>` (or `curl`) and overwrite this file, then
/// bump `HTMX_VERSION` in `onrush-view/src/htmx.rs` in the same change.
const VENDORED_HTMX_JS: &str = include_str!("../vendor/htmx.min.js");

/// The scaffolded `rush-assets.json`: one declaration for the vendored htmx file,
/// with its checksum computed from [`VENDORED_HTMX_JS`] itself (never hand-copied,
/// so it can't drift from the bytes actually on disk).
fn vendored_htmx_json() -> String {
    format!(
        "{{\n  \"asset\": [\n    {{\n      \"url\": \"https://unpkg.com/htmx.org@{version}/dist/htmx.min.js\",\n      \"checksum\": \"{checksum}\",\n      \"dest\": \"static/vendor/htmx.min.js\"\n    }}\n  ]\n}}\n",
        version = onrush_view::htmx::HTMX_VERSION,
        checksum = crate::vendor::checksum_of(VENDORED_HTMX_JS.as_bytes()),
    )
}

/// The scaffold's `templates/errors/404.html` and `default.html`: `ErrorPages` renders
/// them for HTML error responses. `heading` and `message` are already localised and
/// safe to print; `errors` lists a validation failure's fields and `detail` is the real
/// error, set only in development. Outer-layer pages carry no CSP nonce, so keep these free of inline scripts.
const ERROR_PAGE_TEMPLATE: &str = r#"{% extends "onrush:layout" %}
{% block content %}
<h1>{{ heading }}</h1>
<p class="__CLASS__">{{ message }}</p>
{% if errors %}
<ul>
{% for e in errors %}<li>{{ e.field }}: {{ e.message }}</li>
{% endfor %}</ul>
{% endif %}
{% if detail %}<pre>{{ detail }}</pre>{% endif %}
<p><a href="/">Back to the home page</a></p>
{% endblock %}
"#;

/// The test helper every app's tests share: `tests/common/mod.rs`, written by `rush new` and by
/// a generator run in an app that lacks it. It is the one place that decides how tests boot the
/// app (which database, which login), so a change there reaches every generated test.
pub const TEST_HELPER_PATH: &str = "tests/common/mod.rs";

/// The text of the SQLite scaffold's `tests/common/mod.rs`, up to its own `test_config`.
pub fn sqlite_test_helper() -> String {
    format!("{SQLITE_DOC}{SHARED}{SQLITE_FN}")
}

/// The PostgreSQL helper up to and including its `test_config`.
pub fn pg_test_helper() -> String {
    format!("{PG_DOC}{SHARED}{PG_FN}")
}

const SQLITE_DOC: &str = r#"//! How the tests of this app boot, shared by every test file (`mod common;`).
//!
//! Every generated test calls these helpers instead of building its own app, so a change
//! made here (a sign-in in `signed_in_client()`, another database) reaches all of them. `rush gen`
//! adds a helper that is missing and never rewrites one that exists.
//!
//! The database follows `TEST_DATABASE_URL`. Unset, each test gets an in-memory SQLite
//! database. A `postgres://` URL (a server whose role may `CREATE DATABASE`, for example
//! `postgres://postgres:password@localhost:5432/postgres`) gives each test its own fresh
//! database on it (`onrush_test_<uuid>`), and onrush drops it when the app of the test drops.
//! Run the suite on PostgreSQL with
//! `TEST_DATABASE_URL=postgres://… cargo test --features postgres`.
#![allow(dead_code)]

"#;
const PG_DOC: &str = r#"//! The test database of a PostgreSQL app, shared by every test file (`mod common;`).
//!
//! `TEST_DATABASE_URL` names a PostgreSQL server whose role may `CREATE DATABASE`, e.g.
//! `postgres://postgres:password@localhost:5432/postgres`. Each test gets its own fresh
//! database on it (`onrush_test_<uuid>`), so tests are isolated and parallel-safe. onrush
//! drops the database when the app of the test drops. A killed run leaves its databases, so
//! the first test of the next run drops the `onrush_test_*` databases that are more than ten
//! minutes old.
//!
//! Every generated test calls the helpers of this file instead of building its own app, so a
//! change made here (a sign-in in `signed_in_client()`, another database) reaches all of them. `rush
//! gen` adds a helper that is missing and never rewrites one that exists.
#![allow(dead_code)]

"#;
const SHARED: &str = "use onrush::prelude::*;\n";
const SQLITE_FN: &str = r#"
/// The configuration of one test. With `TEST_DATABASE_URL` unset, it is `Config::for_test()`:
/// an in-memory SQLite database that belongs to this test alone. With `TEST_DATABASE_URL` set
/// to a `postgres://` URL, it is a fresh database on that server, so the same tests run on
/// PostgreSQL (build with `--features postgres`).
#[allow(dead_code)]
pub async fn test_config() -> Config {
    onrush_test::test_config().await
}
"#;
const PG_FN: &str = r#"
/// `Config::for_test()`, pointed at a fresh PostgreSQL database. It panics with directions
/// unless `TEST_DATABASE_URL` is a `postgres://` URL.
#[allow(dead_code)]
pub async fn test_config() -> Config {
    onrush_test::postgres_test_config().await
}
"#;
/// The tail of the helper that is the same for every database: `pooled_test_config`, `app`
/// and `client`, each written with full paths so a chunk can be appended to a helper that has
/// other imports. `{APP}` is the crate of the app.
fn test_helper_fn(name: &str, db: Database, app_crate: &str) -> String {
    let src = match name {
        "pooled_test_config" if db.is_postgres() => {
            r#"
/// The configuration for a test of concurrent requests. A PostgreSQL database is pooled
/// already, so it is the test database itself.
#[allow(dead_code)]
pub async fn pooled_test_config() -> onrush::prelude::Config {
    test_config().await
}
"#
        }
        "pooled_test_config" => {
            r#"
/// The configuration for a test of concurrent requests. An in-memory SQLite database is one
/// connection, so concurrent requests need a database file (in a fresh temporary directory,
/// removed when the test process exits). A PostgreSQL test database (`TEST_DATABASE_URL`) is
/// pooled already, so it stays.
#[allow(dead_code)]
pub async fn pooled_test_config() -> onrush::prelude::Config {
    let dir = onrush_test::ScratchDir::create("pooled-test")
        .expect("create the directory of the test database")
        .remove_at_exit();
    let mut config = test_config().await;
    // With `TEST_DATABASE_URL` on PostgreSQL the database is pooled already: keep it.
    if config.database_url.starts_with("sqlite:") {
        config.database_url = format!("sqlite:{}", dir.join("test.db").display());
    }
    config
}
"#
        }
        "app" => {
            r#"
/// Boot the real application (the same `build_app` that `main` serves) on the test database.
/// Clients built from one `app()` share its database, so a test can be two people at once.
#[allow(dead_code)]
pub async fn app() -> (onrush::prelude::Router, onrush::prelude::AppState) {
    let (app, router) = {APP}::build_app(test_config().await)
        .await
        .expect("the app should build against the test database");
    let state = app.state().clone();
    let router = app.final_router(router).await.expect("final router boots");
    (router, state)
}
"#
        }
        "client" => {
            r#"
/// A browser on a fresh app, with nobody signed in. The generated tests of a resource call
/// `signed_in_client()` below instead: put a sign-in there, not here.
#[allow(dead_code)]
pub async fn client() -> onrush_test::TestClient {
    let (router, state) = app().await;
    onrush_test::TestClient::from_final(router, state)
}
"#
        }
        "signed_in_client" => {
            r#"
/// A browser for the tests of a resource that sits behind a sign-in (an owner column,
/// `sign_in_required`, a role policy). The generated CRUD and API tests of a resource call it,
/// so you write the sign-in once, here. By default nobody is signed in: it is `client()`.
/// `rush gen auth` replaces this body with a sign-in as a user made in code. Edit it for your
/// own login (a role, a second user: `client.log_in_new(..)`); `rush gen` never rewrites it.
#[allow(dead_code)]
pub async fn signed_in_client() -> onrush_test::TestClient {
    // rush:signed-in-default
    client().await
}
"#
        }
        other => unreachable!("no test helper named {other}"),
    };
    src.replace("{APP}", app_crate)
}

/// Every function of the shared test helper, in file order.
const TEST_HELPER_FNS: [&str; 5] = [
    "test_config",
    "pooled_test_config",
    "app",
    "client",
    "signed_in_client",
];

/// The marker line inside the default `signed_in_client`: `rush gen auth` replaces a body that
/// still holds it with a real sign-in, and leaves a body that the app changed alone.
pub const SIGNED_IN_DEFAULT_MARKER: &str = "// rush:signed-in-default";

/// The whole `tests/common/mod.rs` of a new app on `db`.
pub fn test_helper(db: Database, app_crate: &str) -> String {
    let mut out = if db.is_postgres() {
        pg_test_helper()
    } else {
        sqlite_test_helper()
    };
    for name in &TEST_HELPER_FNS[1..] {
        out.push_str(&test_helper_fn(name, db, app_crate));
    }
    out
}

/// What to append to an existing `tests/common/mod.rs` so that it has every helper the
/// generated tests call, or `None` when it has them all. A helper that exists (by name) is
/// the app's own and stays as it is. Idempotent: the appended text defines the names it adds.
pub fn missing_test_helpers(existing: &str, db: Database, app_crate: &str) -> Option<String> {
    let defines = |name: &str| {
        existing.contains(&format!("fn {name}(")) || existing.contains(&format!("fn {name}<"))
    };
    let mut out = String::new();
    for name in TEST_HELPER_FNS {
        if defines(name) {
            continue;
        }
        if name == "test_config" {
            // A PostgreSQL helper has `test_config` from `rush new`, with the setup that it
            // needs: it is never rebuilt here. A SQLite file gets the one-line function.
            if !db.is_postgres() {
                out.push_str(
                    "\n/// The configuration of one test: `Config::for_test()`, an in-memory SQLite\n/// database that belongs to this test alone.\n#[allow(dead_code)]\npub async fn test_config() -> onrush::prelude::Config {\n    onrush::prelude::Config::for_test()\n}\n",
                );
            }
        } else {
            out.push_str(&test_helper_fn(name, db, app_crate));
        }
    }
    (!out.is_empty()).then_some(out)
}

/// A generated test file on the shared helper (`tests/common/mod.rs`): boot on
/// `common::test_config()` instead of `Config::for_test()`, call `common::app()` and
/// `common::client()` instead of a private copy, and import the module. The tests that
/// opened a file-backed SQLite database for a pooled race ask `common::pooled_test_config()`,
/// so they follow the database of the app.
pub fn common_tests(src: &str) -> String {
    let mut out = src.to_string();
    for (block, config) in [
        (
            "    // Removed when the test ends, also when it fails.\n    let dir = onrush_test::ScratchDir::create(\"generated-reset-race\").unwrap();\n    let mut config = Config::for_test();\n    config.database_url = format!(\"sqlite:{}\", dir.join(\"reset.db\").display());\n",
            "    let config = common::pooled_test_config().await;\n",
        ),
        (
            "    let mut config = Config::for_test();\n    // Removed with its `-wal` and `-shm` files when the test ends, also when it fails.\n    let file = onrush_test::ScratchDir::file(\"generated-reset-load\", \"db\");\n    config.database_url = format!(\"sqlite:{}\", file.display());\n",
            "    let config = common::pooled_test_config().await;\n",
        ),
    ] {
        out = out.replace(block, config);
    }
    let out = out
        .replace(
            "against an\n//! in-memory database (`Config::for_test()`)",
            "against the\n//! test database (`common::test_config()`)",
        )
        .replace(
            "against an in-memory database (`Config::for_test()`)",
            "against the test database (`common::test_config()`)",
        )
        .replace(
            "in-memory database (`Config::for_test()`)",
            "test database (`common::test_config()`)",
        )
        .replace(
            "database (`Config::for_test()`)",
            "database (`common::test_config()`)",
        )
        .replace(
            "that `main` serves) in-memory.",
            "that `main` serves) on the test database.",
        )
        .replace("drives the real router in memory", "drives the real router")
        .replace("Drives the real router in memory", "Drives the real router")
        .replace("Config::for_test()", "common::test_config().await")
        .replace(
            "the app should build against sqlite::memory:",
            "the app should build against the test database",
        );
    let mut out = out;
    // A private boot helper becomes the shared one.
    let mut shared: Vec<&str> = Vec::new();
    for (name, ret, tail) in [
        ("app", "(Router, AppState)", "    (router, state)\n}\n"),
        (
            "client",
            "TestClient",
            "    TestClient::from_final(router, state)\n}\n",
        ),
    ] {
        let replaced = use_shared_boot(&out, name, ret, tail);
        if replaced != out {
            shared.push(name);
            out = replaced;
        }
    }
    // `Config` is gone from the body: drop the imports that existed only for it.
    let uses_config = out
        .replace("test_config", "")
        .replace("use onrush::core::Config;", "")
        .contains("Config");
    if !uses_config {
        out = out.replace("use onrush::core::Config;\n\n", "");
        out = out.replace("use onrush::core::Config;\n", "");
    }
    // Drop an import that nothing uses any more.
    for (line, ident) in [
        ("use onrush_test::TestClient;\n", "TestClient"),
        ("use onrush::prelude::*;\n", "\u{0}"),
    ] {
        let rest = out.replacen(line, "", 1);
        if line.ends_with("*;\n") {
            // The prelude: a web or CRUD test used it for `Config` alone. Auth tests keep it
            // (`Mailer`, `Arc`, ...), and so do the CRUD tests of an `{actor}` resource (their
            // `app()` returns `(Router, AppState)`, and a uuid owner signs in with
            // `Uuid::from_u128`).
            let needs_prelude = rest.contains("AppState")
                || rest.contains("Uuid::")
                || rest.contains("Router")
                || rest.contains("Mailer")
                || rest.contains("Result<")
                || rest.contains("Error")
                || rest.contains("Actor")
                || rest.contains("Config");
            let simple = out.starts_with("//! End-to-end request tests")
                || out.starts_with("//! End-to-end CRUD tests");
            if simple && !needs_prelude {
                out = rest;
            }
        } else if !code_lines(&rest).contains(ident) {
            out = rest;
        }
    }
    // The app's `build_app` import: the shared `client()` boots the app now, so drop the
    // import when nothing else in the file names it (`use my_app::build_app;`).
    if let Some(line) = out
        .lines()
        .find(|l| l.starts_with("use ") && l.ends_with("::build_app;"))
        .map(|l| format!("{l}\n"))
    {
        let rest = out.replacen(&line, "", 1);
        if !code_lines(&rest).contains("build_app") {
            out = rest.replace("\n\n\n", "\n\n");
        }
    }
    // `mod common;` goes before the first top-level `use`, with the shared helpers it supplies.
    // The tests of a resource call the signed-in browser of the helper (`rush gen auth` fills it
    // in), under the name `client` so their bodies read the same with or without a gate.
    let resource_tests = out.starts_with("//! End-to-end CRUD tests")
        || out.starts_with("//! End-to-end JSON API tests");
    let imports: String = shared
        .iter()
        .map(|name| match *name {
            "client" if resource_tests => "use common::signed_in_client as client;\n".to_string(),
            _ => format!("use common::{name};\n"),
        })
        .collect();
    let common = if imports.is_empty() {
        "mod common;\n\n".to_string()
    } else {
        format!("mod common;\n{imports}\n")
    };
    let at = if out.starts_with("use ") {
        Some(0)
    } else {
        out.find("\nuse ").map(|i| i + 1)
    };
    match at {
        Some(at) => format!("{}{common}{}", &out[..at], &out[at..]),
        None => {
            // No import is left: the helper goes after the leading `//!` docs.
            let docs: usize = out
                .split_inclusive('\n')
                .take_while(|line| line.starts_with("//!"))
                .map(str::len)
                .sum();
            let (docs, rest) = out.split_at(docs);
            let rest = rest.trim_start_matches('\n');
            if docs.is_empty() {
                format!("{common}{rest}")
            } else {
                format!("{docs}\n{common}{rest}")
            }
        }
    }
}

/// The lines of a source that are not comments: what decides whether an import is used.
fn code_lines(src: &str) -> String {
    src.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replace a private `async fn <name>() -> <ret>` that boots the app (with its doc comment)
/// by `use common::<name>;`. A function of another shape stays as it is.
fn use_shared_boot(src: &str, name: &str, ret: &str, tail: &str) -> String {
    let head = format!("async fn {name}() -> {ret} {{\n");
    let Some(start) = src.find(&head) else {
        return src.to_string();
    };
    let Some(end) = src[start..].find(tail).map(|i| start + i + tail.len()) else {
        return src.to_string();
    };
    let body = &src[start..end];
    // Only the function that boots the app: it holds the one `build_app` call.
    if body.matches("build_app(").count() != 1 || body.contains("sign_in") {
        return src.to_string();
    }
    let mut from = start;
    while let Some(prev) = src[..from].strip_suffix('\n') {
        let line_start = prev.rfind('\n').map_or(0, |i| i + 1);
        if src[line_start..from].trim_start().starts_with("///") {
            from = line_start;
        } else {
            break;
        }
    }
    // Leave the line after the removed function blank, not doubled.
    format!("{}{}", &src[..from], src[end..].trim_start_matches('\n'))
}

/// Kept as the one place that the raw generators route their test sources through. The raw
/// output is the SQLite in-memory form for every key type: a PostgreSQL app converts it in
/// [`for_database`]. (Before toasty 0.12 an `i64` key implied PostgreSQL, and this converted
/// i64 tests here.)
pub(crate) fn pg_tests_for(_id: IdKind, src: String) -> String {
    src
}

/// Adapt generated files to the app's database: in a PostgreSQL app every generated
/// test file boots on `common::test_config()`, whatever the key type. (Mixed kinds share
/// one app, so the test database follows the app, not the key.)
pub fn for_database(
    files: Vec<(String, String)>,
    _id: IdKind,
    _database: Database,
) -> Vec<(String, String)> {
    files
        .into_iter()
        .map(|(path, body)| {
            if path.starts_with("tests/") && path.ends_with(".rs") && path != TEST_HELPER_PATH {
                (path, common_tests(&body))
            } else {
                (path, body)
            }
        })
        .collect()
}

/// The `Cargo.toml` table `rush new` appends: later generators read it so the app's key
/// type (and database) needs no flag after `rush new`.
fn app_metadata(id: IdKind, db: Database) -> String {
    // The uuid sentence is true for uuids only: an i64 app's ids are integers.
    let ids = match id {
        IdKind::Uuid => " Ids are opaque strings in URLs, JSON and MCP.",
        IdKind::I64 => "",
    };
    let mut out = format!(
        "\n# What `rush gen` follows for new resources, auth and jobs (`--id uuid|i64` on a\n# command overrides `id`).{ids}\n# `database = \"postgres\"` marks a PostgreSQL app.\n[package.metadata.onrush]\n",
    );
    out.push_str(&format!("id = \"{}\"\n", id.name()));
    if db.is_postgres() {
        out.push_str("database = \"postgres\"\n");
    }
    out
}

/// The `AGENTS.md` lines about the key type (and, for a PostgreSQL app, the database).
fn agents_id_note(id: IdKind, db: Database) -> String {
    let mut note = match id {
        IdKind::Uuid => "\n- Ids are uuids (`[package.metadata.onrush] id = \"uuid\"` in `Cargo.toml`; `rush gen` follows it; `--id i64` overrides per command): treat them as opaque strings in URLs, JSON and MCP, read a path id with `conn.id_for::<Post>()?` (not `conn.id()`), and a column that points at another record is a `Uuid`, not an `i64`.".to_string(),
        IdKind::I64 => "\n- Ids are `i64` (`id = \"i64\"` in `[package.metadata.onrush]`; `rush gen` follows it, `--id uuid` makes a uuid resource): `i64` keys run on SQLite and PostgreSQL. A path id is `conn.id()?` or `Path<i64>`.".to_string(),
    };
    if db.is_postgres() {
        note.push_str("\n- This is a PostgreSQL app (`database = \"postgres\"` in `[package.metadata.onrush]`, `.env.example`): `cargo test` connects to `TEST_DATABASE_URL` through `tests/common/mod.rs` (one fresh database per test), never to SQLite; `rush gen` writes its tests the same way.");
    }
    note
}

/// The scaffold's `.env.example` for a PostgreSQL app.
const PG_ENV_EXAMPLE: &str = "# A PostgreSQL app. onrush loads no .env file: export these variables in your shell.\n# DATABASE_URL is for `cargo run`, TEST_DATABASE_URL for `cargo test` (a server whose\n# role may CREATE DATABASE; every test gets its own).\nDATABASE_URL=postgres://postgres:password@localhost:5432/app\nTEST_DATABASE_URL=postgres://postgres:password@localhost:5432/postgres\n";

const SQLITE_DB_BULLET: &str = "- `DATABASE_URL` defaults to `sqlite:rush.db` in dev; set it per app (e.g.\n  `DATABASE_URL=sqlite:myapp.db`). Use the `sqlite:name.db` form — `sqlite://name.db`\n  is auto-normalized with a warning (the double-slash form parses as a host).";
const PG_DB_BULLET: &str = "- `DATABASE_URL` is a PostgreSQL URL (see `.env.example`; the `postgres` cargo feature is\n  on by default). `TEST_DATABASE_URL` names the server `cargo test` creates its\n  per-test databases on.";
const SQLITE_RESET: &str = "delete the `*.db` file so the schema is recreated";
const PG_RESET: &str = "drop and recreate the development database so the schema is recreated";
const SQLITE_VERIFY: &str = "`cargo test` runs `tests/web.rs` against\n`sqlite::memory:`";
const PG_VERIFY: &str =
    "`cargo test` runs `tests/web.rs` against a\nfresh PostgreSQL database (`TEST_DATABASE_URL`)";

/// Generate a fresh, runnable application skeleton under directory `name`.
///
/// The layout separates *wiring* from *serving* so tests are possible from day one:
/// `src/lib.rs` exposes `build_app(config)` (repo + state + router), `src/main.rs`
/// serves it, and `tests/web.rs` drives the same router in-memory through
/// `onrush_test::TestClient`. Agent tooling is included: an app-level `AGENTS.md`
/// and a `.mcp.json` pointing at the dev-mounted introspection MCP endpoint.
pub fn scaffold_app(name: &str, id: IdKind, db: Database) -> Vec<(String, String)> {
    let app_snake = snake_case(name);
    let source = dependency_source();
    let cargo_toml = render(
        include_str!("../templates/app_cargo.toml.in"),
        &[("APP_SNAKE", &app_snake), ("SOURCE", &source)],
    );
    let cargo_toml = if db.is_postgres() {
        // A PostgreSQL app builds with the driver by default.
        cargo_toml.replacen(
            "postgres = [\"onrush/postgres\"]",
            "default = [\"postgres\"]\npostgres = [\"onrush/postgres\"]",
            1,
        )
    } else {
        cargo_toml
    };
    let cargo_toml = format!("{cargo_toml}{}", app_metadata(id, db));
    let agents_note = agents_id_note(id, db);
    let web_tests = render(
        include_str!("../templates/app_web_tests.rs.in"),
        &[("APP_SNAKE", &app_snake)],
    );
    let web_tests = common_tests(&web_tests);
    let agents = render(
        include_str!("../templates/AGENTS.md.in"),
        &[
            ("NAME", name),
            ("CONSTRAINT_KEYS", &constraint_keys_help()),
            ("ID_NOTE", &agents_note),
        ],
    );
    let agents = if db.is_postgres() {
        agents
            .replace(SQLITE_DB_BULLET, PG_DB_BULLET)
            .replace(SQLITE_VERIFY, PG_VERIFY)
            .replace(SQLITE_RESET, PG_RESET)
    } else {
        agents
    };
    let mut extra: Vec<(String, String)> = Vec::new();
    extra.push((
        format!("{name}/{TEST_HELPER_PATH}"),
        test_helper(db, &app_snake),
    ));
    if db.is_postgres() {
        extra.push((format!("{name}/.env.example"), PG_ENV_EXAMPLE.to_string()));
    }
    let mut files = scaffold_files(name, &app_snake, cargo_toml, web_tests, agents, db);
    files.extend(extra);
    if db.is_postgres() {
        for (path, body) in &mut files {
            *body = pg_scaffold_prose(path, std::mem::take(body));
        }
    }
    if id == IdKind::I64 {
        for (path, body) in &mut files {
            *body = i64_scaffold_prose(path, std::mem::take(body));
        }
    }
    files
}

/// The scaffold's "New resource" prose for an `--id i64` app: `rush gen resource` follows the
/// app's key type, and an i64 resource gets its controller and templates (the derived pages are
/// generated for uuid keys only), so the uuid app's "no controller" sentences would be false.
fn i64_scaffold_prose(path: &str, body: String) -> String {
    const NESTED_UUID: &str = r#"- Nested: `rush gen resource Comment body:text post:references --nested` serves
  `/posts/{post_id}/comments` as derived pages: the foreign key is `#[rush(parent)]` and a
  `resources "/comments" => derived …;` line goes inside the parent's block in `routes!` (derived
  parent or controller). The pages load the parent through the requester's read scope (one the
  requester cannot see is a 404), match the key (another parent's record is a 404) and stamp it
  from the URL. `--controller --nested` (and `--id i64`) writes a controller instead: every action opens
  with `conn.parent()`, members read `conn.child_record(Comment::POST_ID, &post)`, and the foreign
  key is `readonly`.
"#;
    const NESTED_I64: &str = r#"- Nested: `rush gen resource Comment body:text post:references --nested` serves
  `/posts/{post_id}/comments` (a `resources "/comments" => …` line inside the parent's block in
  `routes!`, derived parent or not; the child itself is a controller here, since derived pages
  are tested on uuid keys only and `--id i64` falls back to the controller). Every action opens with `conn.parent()` (a parent the requester cannot see is a
  404), members read `conn.child_record(Comment::POST_ID, &post)`, and the foreign key is
  `readonly`, stamped from the URL.
"#;
    let rewrites: &[(&str, &str)] = if path.ends_with("/AGENTS.md") {
        &[
            (
                "`cargo test`. It writes the model and `tests/posts_crud.rs` and mounts the framework's own\n  \
             pages (index, show, new/edit form, delete: \"Derived pages\" in the framework's\n  \
             `docs/src/controllers-routing.md`): there is no controller and no template to keep. The\n  \
             generator inserts the wiring itself — the\n  \
             `resources \"/posts\" => derived crate::resources::post::Post;` line goes",
                "`cargo test`. In this `i64` app it writes the model, a `PostsController`\n  \
             (`src/controllers/post_controller.rs`), its `templates/posts_*.html` and\n  \
             `tests/posts_crud.rs` (the framework's derived pages are generated for uuid keys only;\n  \
             `--id uuid` gets them). The generator inserts the wiring itself — the\n  \
             `resources \"/posts\" => crate::controllers::post_controller::PostsController;` line goes",
            ),
            // The nested pages are derived for a uuid app only: an i64 app keeps the controller
            // form (and its scaffold prose, so the pinned `AGENTS.md` bytes do not move).
            (
                "  one: `--controller`, and the resources a controller must serve (see \"New resource\").\n",
                "  one: `--controller`, `--nested`, and the resources a controller must serve (see \"New resource\").\n",
            ),
            (NESTED_UUID, NESTED_I64),
        ]
    } else if path.ends_with("/README.md") {
        &[
            (
                "The generator inserts `resources \"/posts\" => derived ...Post;` itself, inside\n",
                "In this `i64` app the generator writes a `PostsController` and its templates (the\n\
             framework's derived pages are generated for uuid keys only), and inserts\n\
             `resources \"/posts\" => ...PostsController;` itself, inside\n",
            ),
            (
                "The pages are the framework's; `rush eject Post` copies their templates into\n\
                 `templates/` to edit (`--controller` writes a controller instead, and a resource with an\n\
                 attachment, an owner plus a second reference, or `--id i64` gets one on its own).\n",
                "",
            ),
        ]
    } else {
        &[]
    };
    rewrites
        .iter()
        .fold(body, |body, (from, to)| body.replacen(from, to, 1))
}

/// The scaffold's SQLite-flavoured prose, rewritten for a PostgreSQL app: its tests are
/// not in-memory, and PostgreSQL is the default driver, not an opt-in swap.
fn pg_scaffold_prose(path: &str, body: String) -> String {
    let rewrites: &[(&str, &str)] = if path.ends_with("/Cargo.toml") {
        &[
            (
                "# Swap SQLite (the default) for Postgres with no code changes: build with\n# `--features postgres` and set DATABASE_URL=postgres://…  — Toasty picks the driver\n# from the URL scheme; the only thing you change is the connection string.\n",
                "# A PostgreSQL app: the `postgres` driver is on by default. Toasty picks the driver\n# from the DATABASE_URL scheme (postgres://…).\n",
            ),
            (
                "# In-memory request tests with cookies",
                "# Request tests with cookies",
            ),
        ]
    } else if path.ends_with("/README.md") {
        &[
            (
                "drive the real router in-memory.",
                "drive the real router on a fresh PostgreSQL database\n(`TEST_DATABASE_URL`, see `.env.example`).",
            ),
            (
                "deleting the `*.db` file is fine.",
                "dropping and recreating the development database is fine.",
            ),
        ]
    } else if path.ends_with("/src/lib.rs") {
        &[
            (
                "drives the same router in-memory,",
                "drives the same router,",
            ),
            (
                "delete the database file so the schema is recreated.",
                "drop and recreate the database so the schema is recreated.",
            ),
            (
                "against an in-memory database — see `tests/web.rs`.",
                "against a fresh test database — see `tests/web.rs`.",
            ),
        ]
    } else if path.ends_with("/src/main.rs") {
        &[(
            "against an in-memory database.",
            "against a fresh test database.",
        )]
    } else if path.ends_with("/Dockerfile") {
        &[
            (
                "# runtime. Add `--features postgres` here (and see docker-compose.yml) to build\n# against Postgres instead of the default SQLite.\n",
                "# runtime. The `postgres` feature is on by default in this PostgreSQL app (see\n# docker-compose.yml for the `db` service).\n",
            ),
            (
                "file mounts there (for the SQLite file) inherits",
                "file mounts there (unused by a PostgreSQL app) inherits",
            ),
        ]
    } else {
        &[]
    };
    rewrites
        .iter()
        .fold(body, |body, (from, to)| body.replace(from, to))
}

pub(super) const HOME_PAGE: &str = r#"{% extends "onrush:layout" %}
{% block content %}
<h1>It works! 🦀</h1>
<p>Your onrush app is running. Here's a live counter:</p>
{{ counter }}
{% endblock %}
"#;

fn scaffold_files(
    name: &str,
    app_snake: &str,
    cargo_toml: String,
    web_tests: String,
    agents: String,
    db: Database,
) -> Vec<(String, String)> {
    let app_snake = app_snake.to_string();
    vec![
        (format!("{name}/Cargo.toml"), cargo_toml),
        (
            format!("{name}/src/main.rs"),
            render(
                include_str!("../templates/app_main.rs.in"),
                &[("APP_SNAKE", &app_snake)],
            ),
        ),
        (format!("{name}/src/lib.rs"), APP_LIB_RS.to_string()),
        // The welcome page, authored as an HTML template that extends onrush's layout.
        // Add more pages as `templates/<name>.html` and render them with
        // `page_template(&session, "<name>.html", context! { … })`.
        (
            format!("{name}/templates/home.html"),
            HOME_PAGE
            .to_string(),
        ),
        // Error pages: `errors/{status}.html` is tried first, then `errors/default.html`.
        // They render with `status`, `title`, `heading`, `message` and `errors`.
        (
            format!("{name}/templates/errors/404.html"),
            ERROR_PAGE_TEMPLATE.replace("__CLASS__", "not-found"),
        ),
        (
            format!("{name}/templates/errors/default.html"),
            ERROR_PAGE_TEMPLATE.replace("__CLASS__", "error"),
        ),
        (
            format!("{name}/templates/counter.html"),
            "<div class=\"card\"><button rush-click=\"dec\">−</button><strong> {{ count }} \
             </strong><button rush-click=\"inc\">+</button></div>\n"
                .to_string(),
        ),
        // htmx, vendored: `Assets::default()`'s htmx choice (see `onrush_view::assets`
        // module docs) is self-hosted from exactly this path, checksum-pinned by the
        // declaration below — so a fresh `cargo run` is interactive immediately with
        // no CDN trust to configure away, and `rush assets vendor` re-verifies these
        // exact bytes (never re-downloads unless they've drifted) on every build/CI
        // run after that.
        (
            format!("{name}/static/vendor/htmx.min.js"),
            VENDORED_HTMX_JS.to_string(),
        ),
        (format!("{name}/rush-assets.json"), vendored_htmx_json()),
        // Module roots so `rush gen resource` has a place to register generated
        // files (it appends `pub mod …;` lines here).
        (
            format!("{name}/src/resources/mod.rs"),
            "// `rush gen resource` registers generated resources here.\n".to_string(),
        ),
        (
            format!("{name}/src/controllers/mod.rs"),
            "// `rush gen resource` registers generated controllers here.\n".to_string(),
        ),
        // Dev-data seed binary — `rush seed` runs it (`cargo run --bin seed`). It wires
        // the same repo as `build_app` and inserts example rows; uncomment the block
        // once you've generated a resource.
        (format!("{name}/src/bin/seed.rs"), seed_source(&app_snake)),
        // `rails console` / `iex -S mix`, adapted — `rush console` runs it
        // (`cargo run --bin console`). Every registered model, real SQL access,
        // no per-resource wiring needed.
        (
            format!("{name}/src/bin/console.rs"),
            console_source(&app_snake),
        ),
        (format!("{name}/tests/web.rs"), web_tests),
        (format!("{name}/tests/browser.mjs"), include_str!("../templates/browser.mjs.in").to_string()),
        (
            format!("{name}/.gitignore"),
            "/target\n/static/.rush-digest\n/node_modules\n*.db\n*.db-*\n/storage\n.env\n".to_string(),
        ),
        (
            format!("{name}/README.md"),
            format!(
                "# {name}\n\nA web app built with [onrush](https://github.com/onrush-rs/onrush).\n\n\
                 ## Run\n\n```sh\ncargo run\n```\n\n\
                 Then open <http://localhost:4321>.\n\n\
                 ## Assets and translations\n\n\
                 Use `asset(\"/static/logo.svg\")` in templates. The Docker build runs the equivalent of `rush assets digest`.\n\
                 For Fluent, run `rush gen i18n en pl`, mark template text with `t()`, then run `rush i18n extract` and `rush i18n check`.\n\n\
                 ## Test\n\n```sh\ncargo test\n```\n\n\
                 Request tests live in `tests/web.rs` and drive the real router in-memory.\n\n\
                 To run the optional Chromium check in `tests/browser.mjs`, install Node and run\n\n```sh\nnpm install --save-dev playwright\nnpx playwright install chromium\ncargo test --test web browser_home -- --ignored\n```\n\n\
                 ## Generate a form\n\n```sh\nrush gen form ReviewForm headline:string due:date fee:decimal\ncargo test --test review_form\n```\n\n\
                 Include `templates/forms/review_form.html` on a page with a POST handler. Check the\n\
                 caller's permissions and parse the controls with `conn.input().parse_form::<ReviewForm>()?`.\n\n\
                 For a signed-in editor with dynamic lines and validation, run\n\n```sh\nrush gen form Invoice --editor\ncargo test --test invoice_editor\n```\n\n\
                 Sign in to open `/invoices/new`. Replace the sample choices and the example tax rate in `src/forms/invoice.rs`. The live totals are a preview.\n\
                 To use your existing owner and parent-scoped resources, run `rush gen form Invoice --editor --lines Line` instead. Open `/editors/invoices/new`.\n\n\
                 ## Generate a resource\n\n```sh\nrush gen resource Post title:string body:text published:bool\n```\n\n\
                 The generator inserts `resources \"/posts\" => derived ...Post;` itself, inside\n\
                 `onrush::routes! {{ ... }}` at the `// rush:routes` anchor in `src/lib.rs` (keep the\n\
                 `// rush:` comments; do not paste the line again — a second copy is a duplicate route).\n\
                 The pages are the framework's; `rush eject Post` copies their templates into\n\
                 `templates/` to edit (`--controller` writes a controller instead, and a resource with an\n\
                 attachment, an owner plus a second reference, or `--id i64` gets one on its own).\n\
                 The model registers itself — `register_all()` is already on the repo builder — so\n\
                 `cargo test` runs the generated `tests/posts_crud.rs` end to end.\n\n\
                 For internal storage, run `rush gen resource AuditEntry --model-only 'staff_id:int?{{readonly}}'`.\n\
                 This registers a model without HTTP routes. Use `rush gen form Period month:month`\n\
                 for a separate month input. Build test inputs with `Params::from_pairs`.\n\n\
                 Use `'status:string{{index}}'` for a lookup or `--index venue_id,status` for a pair.\n\
                 In development, use `index_advice` and `explain_query` to check slow reads.\n\n\
                 To make two columns unique together, use `unique(scope=column)` on one field.\n\
                 For example, `room:string 'slot:int{{required,unique(scope=room)}}'` allows the\n\
                 same slot in different rooms. A duplicate pair returns 409.\n\n\
                 To tag a post, generate a Tag with a label, then link both resources.\n\n\
                 ```sh\nrush gen resource Tag 'name:string{{required,label}}'\n\
                 rush gen resource PostTag post:references tag:references --join --editable\n```\n\n\
                 This adds both relation fields and a unique join table. The derived Post edit page\n\
                 gets a separate tag picker. See the relationships guide for actor rules.\n\n\
                 ## Migrations\n\n\
                 In dev, `repo.sync_schema()` derives the schema from the models — after a model\n\
                 change, deleting the `*.db` file is fine. For databases with data you care about,\n\
                 switch to managed migrations (still derived from the models, Ash-style):\n\n\
                 ```sh\nrush db diff add_subtitle   # writes migrations/<ts>_add_subtitle.sql — review it\nrush db migrate             # applies + records in schema_migrations\nrush db status              # what's applied (and what lacks a down file)\nrush db rollback            # reverses the newest applied migration\n```\n\n\
                 Then replace `repo.sync_schema().await?` in `build_app` with\n\
                 `onrush::orm::migrations::migrate(&repo, \"migrations\".as_ref()).await?`.\n"
            ),
        ),
        (format!("{name}/AGENTS.md"), agents),
        (
            format!("{name}/.mcp.json"),
            r#"{
  "mcpServers": {
    "onrush-introspect": {
      "type": "http",
      "url": "http://localhost:4321/_introspect/mcp"
    }
  }
}
"#
            .to_string(),
        ),
        (format!("{name}/Dockerfile"), dockerfile_source(&app_snake)),
        (
            format!("{name}/.dockerignore"),
            "/target\n/node_modules\n*.db\n*.db-*\n/storage\n.env\n.git\n.gitignore\nDockerfile\n.dockerignore\n\
             docker-compose.yml\n"
                .to_string(),
        ),
        (
            format!("{name}/docker-compose.yml"),
            docker_compose_source(&app_snake, db),
        ),
    ]
}

/// A multi-stage Dockerfile that actually builds and runs the fresh scaffold: a
/// builder stage on the same Rust version pinned in `rust-toolchain.toml` (so
/// `cargo build` here matches local/CI), and a slim runtime stage that copies out
/// the binary, the `templates/` directory the view layer reads from disk at
/// startup (templates are hot-reloaded from disk, not embedded, so they must ship
/// alongside the binary — see the `.templates("templates")` builder call in
/// `build_app`), and the `static/` directory `fingerprinted_static` serves (the
/// vendored, checksum-pinned htmx lives there from day one — see
/// `onrush_view::assets` module docs). Runs as a non-root user; a named volume at
/// `/data` is pre-owned by that user so the default SQLite deployment
/// (`docker-compose.yml`) can write its database file without a permissions
/// fix-up.
fn dockerfile_source(app_snake: &str) -> String {
    render(
        include_str!("../templates/Dockerfile.in"),
        &[("APP_SNAKE", app_snake)],
    )
}

/// A `docker compose up` that works against the scaffold as generated — zero-config
/// SQLite in a named volume, matching the default `Cargo.toml` (no `postgres`
/// feature enabled). Swap to Postgres by adding a `db` service and pointing
/// `DATABASE_URL` at it (and building with `--features postgres`); see
/// `docs/src/deployment-configuration.md`.
fn docker_compose_source(app_snake: &str, db: Database) -> String {
    let compose = render(
        include_str!("../templates/docker-compose.yml.in"),
        &[("APP_SNAKE", app_snake)],
    );
    if !db.is_postgres() {
        return compose;
    }
    // A PostgreSQL app: a `db` service instead of the SQLite file volume.
    compose
        .replace(
            &format!("DATABASE_URL: sqlite:/data/{app_snake}.db"),
            &format!("DATABASE_URL: postgres://postgres:${{POSTGRES_PASSWORD:?set POSTGRES_PASSWORD}}@db:5432/{app_snake}"),
        )
        .replace(
            "    volumes:\n      - db-data:/data\n    restart: unless-stopped\n",
            &format!(
                "    depends_on:\n      - db\n    restart: unless-stopped\n  db:\n    image: postgres:17\n    environment:\n      POSTGRES_PASSWORD: ${{POSTGRES_PASSWORD:?set POSTGRES_PASSWORD}}\n      POSTGRES_DB: {app_snake}\n    volumes:\n      - db-data:/var/lib/postgresql/data\n    restart: unless-stopped\n"
            ),
        )
}

/// The `lib.rs` every new app starts from: `build_app` (the whole application as a
/// value), a working home route, and a live counter so `cargo run` shows something
/// real immediately.
const APP_LIB_RS: &str = include_str!("../templates/app_lib.rs.in");

/// The dev-data seed binary every new app ships with: `rush seed` runs it via
/// `cargo run --quiet --bin seed`. It connects through the `connect_repo` of `src/lib.rs`, the
/// one repo builder that [`build_app`](APP_LIB_RS) uses too, then prepares the schema — so the seed populates the same database the server reads, then
/// inserts example rows with `repo.create`.
///
/// The `use {app_snake} as _;` it emits is load-bearing: `register_all()` collects the
/// registrations the *linked* code contributes, and a binary that never names the app's
/// lib crate doesn't link it, so the seed would otherwise connect to a tableless
/// database.
///
/// A fresh scaffold has no resources yet (you add them with `rush gen resource`), so
/// the live `repo.create` example targets `Post` from inside a comment — uncomment it
/// and it compiles, with no builder edit needed. The skeleton itself builds and runs
/// warning-free against an empty app: it connects, syncs, and reports.
fn seed_source(app_snake: &str) -> String {
    render(
        include_str!("../templates/app_seed.rs.in"),
        &[("APP_SNAKE", app_snake)],
    )
}

/// `rails console` / `iex -S mix`, adapted to a language that can't `eval` at
/// runtime: a real binary offering a small REPL over the app's own database.
/// `register_all()` picks up every `#[derive(Resource)]` model
/// automatically, the same way `rush db diff`/`rush schema` do (see
/// `onrush_orm::migrations::maybe_run_cli`) — but only for models the binary
/// actually links. Unlike `main.rs` (which links the app's lib crate by calling
/// `build_app`), a freestanding `src/bin/*.rs` has no reason to pull it in on its
/// own, so the `use {app_snake} as _;` below exists purely to force that link —
/// remove it and `resources`/`schema` silently see nothing.
fn console_source(app_snake: &str) -> String {
    render(
        include_str!("../templates/app_console.rs.in"),
        &[("APP_SNAKE", app_snake)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_without_a_label_gets_a_note_and_an_owner_reference_none() {
        let fields = parse_fields(&["body:text".into(), "post:references".into()]).unwrap();
        let notes = missing_label_notes(&fields, |_| Some(false));
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].contains("`Post` has no `#[rush(label)]`") && notes[0].contains("`post_id`"),
            "{notes:?}"
        );
        // A missing model file says it too; a label silences it; an owner column never asks.
        assert_eq!(missing_label_notes(&fields, |_| None).len(), 1);
        assert!(missing_label_notes(&fields, |_| Some(true)).is_empty());
        let owner = parse_fields(&["user:references{actor}".into()]).unwrap();
        assert!(missing_label_notes(&owner, |_| Some(false)).is_empty());
    }

    #[test]
    fn open_resource_note_only_without_an_actor_column() {
        let plain = parse_fields(&["title:string".to_string()]).unwrap();
        let note = open_resource_note(&plain, true, None).expect("no actor column");
        assert!(
            note.contains("open to anyone.") && note.contains("{actor}"),
            "{note}"
        );
        // A nested child is as open as its parent, not open to anyone.
        let child = open_resource_note(&plain, true, Some("Note")).expect("no actor column");
        assert!(child.contains("anyone who can read its `Note`"), "{child}");
        let owned = parse_fields(&["owner:uuid{actor}".to_string()]).unwrap();
        assert!(open_resource_note(&owned, true, None).is_none());
    }

    /// An `--id i64` app's notes describe what `gen resource` writes there (a controller), not
    /// the uuid app's derived default; every rewrite found its text.
    #[test]
    fn an_i64_scaffold_says_gen_resource_writes_a_controller() {
        let files = scaffold_app("pin_app", IdKind::I64, Database::Postgres);
        let get = |p: &str| &files.iter().find(|(path, _)| path == p).unwrap().1;
        let (agents, readme) = (get("pin_app/AGENTS.md"), get("pin_app/README.md"));
        for text in [agents, readme] {
            assert!(
                !text.contains("=> derived crate::resources::post::Post;` line"),
                "{text}"
            );
            assert!(!text.contains("=> derived ...Post;"), "{text}");
            assert!(
                !text.contains("there is no controller and no template"),
                "{text}"
            );
            assert!(text.contains("In this `i64` app"), "{text}");
        }
        assert!(
            !readme.contains("The pages are the framework's"),
            "{readme}"
        );
        // The uuid scaffold keeps the derived prose.
        let files = scaffold_app("pin_app", IdKind::Uuid, Database::Sqlite);
        let agents = &files
            .iter()
            .find(|(p, _)| p == "pin_app/AGENTS.md")
            .unwrap()
            .1;
        assert!(
            agents.contains("there is no controller and no template"),
            "{agents}"
        );
    }

    /// An ejected template renders byte for byte what the built-in it copies renders: its
    /// header comment leaves nothing behind (not even the newline after it).
    #[test]
    fn ejected_templates_render_exactly_what_the_built_ins_render() {
        use onrush_view::minijinja::{Environment, UndefinedBehavior, context};
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::Chainable);
        env.add_template(
            "onrush:layout",
            "<!DOCTYPE html>{% block content %}{% endblock %}",
        )
        .unwrap();
        for (builtin, source) in onrush_view::templating::RESOURCE_TEMPLATES {
            env.add_template(builtin, source).unwrap();
        }
        let ejected = eject_templates("Post");
        for ((path, source), (builtin, _)) in ejected
            .iter()
            .zip(onrush_view::templating::RESOURCE_TEMPLATES)
        {
            env.add_template_owned(path.clone(), source.clone())
                .unwrap();
            let ctx = context! {
                title => "Posts",
                resource => context! { singular => "Post", plural => "Posts" },
                records => vec![1],
                errors => vec!["boom"],
                is_new => true,
            };
            let mine = env.get_template(path).unwrap().render(&ctx).unwrap();
            let theirs = env.get_template(builtin).unwrap().render(&ctx).unwrap();
            assert!(mine.starts_with("<!DOCTYPE html>"), "{path}: {mine:?}");
            assert_eq!(mine, theirs, "{path}");
        }
    }

    #[test]
    fn every_documented_field_type_parses() {
        for (names, _) in FIELD_TYPES {
            for n in *names {
                let token = if names.contains(&"references") {
                    format!("post:{n}")
                } else {
                    format!("f:{n}")
                };
                parse_field(&token).unwrap_or_else(|e| panic!("{token}: {e}"));
            }
        }
        let err = parse_field("f:nope").unwrap_err();
        assert!(err.contains("unknown field type") && err.contains("attachment"));
    }

    /// The Testing chapter's `client()` is the scaffold's, verbatim (modulo the crate
    /// name), so the docs cannot drift from the generated `tests/web.rs` again.
    #[test]
    fn testing_chapter_pins_scaffold_client() {
        let tpl =
            include_str!("../templates/app_web_tests.rs.in").replace("__APP_SNAKE__", "my_app");
        let start = tpl
            .find("/// Boot the real application")
            .expect("client() in the template");
        let end = start + tpl[start..].find("\n}\n").expect("client() end") + 3;
        let client = &tpl[start..end];
        let doc = include_str!("../../../docs/src/testing.md");
        assert!(
            doc.contains(client),
            "docs/src/testing.md must show the scaffold's client() verbatim:\n{client}"
        );
        assert!(
            !doc.contains("TestClient::new(build_router"),
            "testing.md must teach final_router + from_final, not build_router"
        );
        let lib = include_str!("../templates/app_lib.rs.in");
        assert!(lib.contains("onrush::Result<(Onrush, PolicyRouter)>"));
        for chapter in [
            include_str!("../../../docs/src/getting-started.md"),
            include_str!("../../../docs/src/tutorial/project-structure.md"),
            include_str!("../../../docs/src/i18n.md"),
            include_str!("../../../crates/onrush-core/docs/core-concepts.md"),
        ] {
            assert!(chapter.contains("onrush::Result<(Onrush, PolicyRouter)>"));
            assert!(!chapter.contains("(Onrush, Router<AppState>)"));
        }
    }

    /// The lockstep guard the constraint-vocabulary comment promises: everything
    /// the derive's `#[rush(...)]` accepts, `gen resource` accepts — read straight
    /// out of the macro's source so the two lists cannot drift silently — and the
    /// CLI extras are `unique` and `index` (Toasty's own attribute).
    #[test]
    fn actor_controller_scopes_every_data_path() {
        let fields = [
            parse_field("title:string").unwrap(),
            parse_field("author_id:int{actor}").unwrap(),
            parse_field("cover:attachment").unwrap(),
        ];
        let source = controller_source("note", &fields, IdKind::I64);
        assert!(source.contains(".query::<Note>()?"), "{source}");
        assert!(!source.contains("owner_filter_node"), "{source}");
        assert!(!source.contains("filter_dyn"), "{source}");
        assert!(source.contains("attachments::store_as_actor::<Note>"));
        assert!(source.contains("attachments::purge_as_actor::<Note>"));
        for operation in ["create", "fetch_or_404", "update", "destroy"] {
            assert!(!source.contains(&format!("conn.repo().{operation}::<")));
        }
        assert!(source.contains("conn.as_actor().await"), "{source}");
        assert!(!source.contains("actor_from_session_checked"), "{source}");
        assert!(!source.contains(".as_actor(actor).query"));
        // `ActorRepo::destroy` says `false` for a record that is not theirs: a 404, not a
        // "deleted" redirect. A resource without an actor column keeps the plain call.
        assert!(
            source.contains("destroy::<Note>(id).await? {\n            return Err(Error::not_found(\"Note not found\"));"),
            "{source}"
        );
        let plain = [parse_field("title:string").unwrap()];
        let plain = controller_source("note", &plain, IdKind::I64);
        assert!(
            plain.contains("conn.repo().destroy::<Note>(conn.id()?).await?;"),
            "{plain}"
        );
    }

    #[test]
    fn constraint_keys_match_the_derives_field_attrs() {
        let macro_src = include_str!("../../onrush-macros/src/lib.rs");
        let start = macro_src
            .find("const FIELD_ATTRS: &[&str] = &[")
            .expect("FIELD_ATTRS list in onrush-macros");
        let end = macro_src[start..].find("];").unwrap() + start;
        let derive_attrs: Vec<&str> = macro_src[start..end]
            .split('"')
            .skip(1)
            .step_by(2)
            .collect();
        assert!(!derive_attrs.is_empty());
        for attr in &derive_attrs {
            let accepted = CONSTRAINT_KEYS.contains(attr) || DERIVE_ONLY_KEYS.contains(attr);
            assert!(
                accepted,
                "the derive accepts #[rush({attr})] but `gen resource` doesn't know it — add \
                 {attr:?} to CONSTRAINT_KEYS or DERIVE_ONLY_KEYS"
            );
        }
        // The other direction: nothing the CLI lists may be unknown to the derive.
        let extras: Vec<&&str> = CONSTRAINT_KEYS
            .iter()
            .chain(DERIVE_ONLY_KEYS)
            .filter(|k| !derive_attrs.contains(*k))
            .collect();
        assert_eq!(
            extras,
            vec![&"unique", &"index"],
            "unexpected CLI-only constraint keys"
        );
        // Every removed spelling points at a canonical key both sides list, and the
        // derive no longer lists the removed one.
        for (removed, canonical) in REMOVED_KEY_ALIASES {
            assert!(
                !derive_attrs.contains(removed),
                "derive still lists {removed}"
            );
            assert!(derive_attrs.contains(canonical));
            assert!(CONSTRAINT_KEYS.contains(canonical));
            assert!(!CONSTRAINT_KEYS.contains(removed));
        }
    }

    #[test]
    fn default_constraint_renders_a_literal_of_the_field_type() {
        let lit = |spec: &str| {
            let f = parse_field(spec).unwrap();
            let c = f.constraints.iter().find(|c| c.key == "default").unwrap();
            (f.rust_type, c.render())
        };
        assert_eq!(
            lit("on:bool{default=true}"),
            ("bool", "default = true".to_string())
        );
        assert_eq!(
            lit("stock:int{default=-3,min=-5}"),
            ("i64", "default = -3".to_string())
        );
        assert_eq!(
            lit("ratio:float{default=2}"),
            ("f64", "default = 2.0".to_string())
        );
        assert_eq!(
            lit("status:string{required,default=draft}"),
            ("String", "default = \"draft\"".to_string())
        );
        assert_eq!(
            lit("price:numeric{default=19.90}"),
            ("Decimal", "default = \"19.90\"".to_string())
        );
        assert_eq!(lit("due:datetime{default=86400}").1, "default = 86400");
        assert_eq!(lit("total:money{default=500}").1, "default = 500");
        // The model line carries it inside `#[rush(..)]`, with the other constraints.
        let f = parse_field("status:string{required,default=draft}").unwrap();
        let rendered: Vec<String> = f.constraints.iter().map(FieldConstraint::render).collect();
        assert_eq!(rendered, ["required", "default = \"draft\""]);
        // Refusals: no value, a value of the wrong type, text the grammar cannot carry, a
        // type with no default, a server-set column, and a duplicate.
        let err = |spec: &str| parse_field(spec).unwrap_err();
        assert!(err("on:bool{default}").contains("needs a value"));
        assert!(err("on:bool{default=yes}").contains("`true` or `false`"));
        assert!(err("n:int{default=1.5}").contains("whole number"));
        assert!(err("r:float{default=1e3}").contains("plain number"));
        assert!(err("p:numeric{default=abc}").contains("default"));
        assert!(err("s:string{default=it\"s}").contains("quotes"));
        assert!(err("s:string{default=a\\b}").contains("backslashes"));
        assert!(err("u:uuid{default=1}").contains("doesn't fit"));
        assert!(err("s:string{private,default=x}").contains("cannot combine with `private`"));
        assert!(err("t:int{created_at,default=1}").contains("default"));
        assert!(err("s:string{default=a,default=b}").contains("duplicate"));
    }

    #[test]
    fn help_keys_are_usable_or_marked_rejected() {
        let help = constraint_keys_help();
        let listed: Vec<&str> = help
            .split(", ")
            .map(|k| k.split_once('=').map_or(k, |(name, _)| name))
            .collect();
        for key in CONSTRAINT_KEYS {
            assert_eq!(
                listed.contains(key),
                !GEN_REJECTED_KEYS.contains(key),
                "{key}: help list and GEN_REJECTED_KEYS disagree"
            );
        }
        // Everything listed really is accepted on some field type.
        for key in &listed {
            let ok = ["string", "int", "bool", "float", "datetime", "decimal"]
                .iter()
                .any(|t| {
                    let v = match *key {
                        "one_of" => "=a/b",
                        "scale" => "=2",
                        "default" => "=1",
                        "title" => "=Name",
                        "hide" => "=index",
                        k if VALUED_KEYS.contains(&k) => "=1",
                        _ => "",
                    };
                    let t = if *key == "scale" { "numeric" } else { t };
                    parse_field(&format!("a:{t}{{{key}{v}}}")).is_ok()
                });
            assert!(
                ok,
                "`{key}` is listed in help but gen rejects it everywhere"
            );
        }
        // And the rejected ones really are rejected.
        for key in GEN_REJECTED_KEYS {
            for t in ["string", "int", "attachment"] {
                assert!(
                    parse_field(&format!("a:{t}{{{key}}}")).is_err(),
                    "{key} on {t}"
                );
            }
        }
    }

    #[test]
    fn attachment_type_maps_to_optional_string_with_marker() {
        let f = parse_field("cover:attachment").unwrap();
        assert_eq!(f.rust_type, "Option<String>");
        assert!(f.attachment);
        // The generated resource field carries the marker — and *only* the marker:
        // never defaulted to `required` (the upload helper sets the column, not a
        // form submission, and `required` + `attachment` is a dead-constraint combo
        // the derive rejects outright).
        let src = resource_source("Doc", &[f], IdKind::I64);
        assert!(
            src.contains("#[rush(attachment)]\n    pub cover: Option<String>,"),
            "{src}"
        );
    }

    #[test]
    fn attachment_show_row_falls_back_instead_of_rendering_none() {
        // `record.cover` is `Option<String>`, unset on a fresh record — minijinja
        // renders an unset value as the bare word `none` (its `Display` for
        // `ValueRepr::None`), which would otherwise show up verbatim on every
        // show page until something is uploaded. `none` is falsy in minijinja,
        // so `or "—"` falls back to an em dash instead.
        let fields = parse_fields(&["cover:attachment".into()]).unwrap();
        let templates = resource_templates("Doc", &fields);
        let show = &templates
            .iter()
            .find(|(p, _)| p == "templates/docs_show.html")
            .unwrap()
            .1;
        assert!(show.contains("{{ record.cover or \"—\" }}"), "{show}");
        assert!(!show.contains("{{ record.cover }}"), "{show}");
    }

    #[test]
    fn controller_wires_purge_into_destroy_when_attachments_present() {
        let fields = parse_fields(&["title:string".into(), "cover:attachment".into()]).unwrap();
        let src = controller_source("Doc", &fields, IdKind::I64);
        // destroy purges blobs before deleting the row
        assert!(src.contains("attachments::purge::<Doc>"), "{src}");
        // A `Conn` *could* carry the upload on `create`/`update` now; the scaffold
        // still emits a PUBLIC dedicated route per attachment field, because a
        // browser can't re-populate a file input across a validation re-render.
        assert!(src.contains("async fn create(conn: Conn)"), "{src}");
        assert!(
            src.contains("pub async fn upload_cover(_: onrush::web::timeout::Exempt, conn: Conn)"),
            "{src}"
        );
        assert!(src.contains("conn.file(\"cover\")"), "{src}");
        // …and streams the upload through the attachments helper.
        assert!(src.contains("attachments::store::<Doc>"), "{src}");
        // its dedicated form is rendered multipart (or the browser drops the
        // file's bytes and submits only its name).
        assert!(src.contains(".multipart(true)"), "{src}");
        // the show page renders the field as a Field::file upload widget
        assert!(src.contains("Field::file(\"cover\")"), "{src}");
        // form offers a file input somewhere (controller or templates)
        let form = resource_templates("Doc", &fields);
        assert!(
            format!("{form:?}").contains("Field::file") || src.contains("Field::file"),
            "{src}"
        );
        // the show template renders the dedicated upload form
        let show = &form
            .iter()
            .find(|(p, _)| p == "templates/docs_show.html")
            .unwrap()
            .1;
        assert!(show.contains("{{ cover_upload_form }}"), "{show}");
    }

    #[test]
    fn attachment_field_is_excluded_from_prefill_and_test_payloads() {
        let fields = parse_fields(&["title:string".into(), "cover:attachment".into()]).unwrap();
        let controller = controller_source("Doc", &fields, IdKind::I64);
        // `to_values` never tries to stringify an `Option<String>` (`.to_string()`
        // doesn't exist on it) — the edit form can't pre-fill a file input anyway.
        // (The show page *does* render `record.cover` — that's fine, just not here.)
        assert!(!controller.contains("p.insert(\"cover\""), "{controller}");
        let tests = resource_tests_source("Doc", &fields, "app", IdKind::I64);
        // Neither the create nor the update sample payload carries a "cover" pair
        // (a plain form field can't stringify the upload anyway) — but the
        // generated upload round-trip test *does* legitimately mention "cover" (the
        // dedicated route and field name), so check the sample-value shape
        // specifically rather than the whole file.
        assert!(!tests.contains("(\"cover\", \"Test cover\")"), "{tests}");
        assert!(!tests.contains("(\"cover\", \"Edited cover\")"), "{tests}");
        // …but the doc points at the storage-manage wiring the tests need, and a
        // dedicated round-trip test exercises the upload route.
        assert!(tests.contains("SharedStorage"), "{tests}");
        assert!(
            tests.contains("fn cover_upload_round_trips_through_its_dedicated_route"),
            "{tests}"
        );
        assert!(tests.contains("post_multipart"), "{tests}");
        let json_files = generate_json_resource("Doc", &fields, "app", IdKind::I64);
        let json_tests = &json_files[1].1;
        assert!(!json_tests.contains("\"cover\""), "{json_tests}");
    }

    #[test]
    fn attachment_only_resource_has_no_per_field_form_code() {
        // `conn.form_for` derives the inputs from the model, so a resource whose only
        // column is an attachment needs no form helper, no value map and no unused
        // parameter for clippy to flag.
        let fields = parse_fields(&["cover:attachment".into()]).unwrap();
        let src = controller_source("Doc", &fields, IdKind::I64);
        assert!(src.contains("conn.form_for::<Doc>("), "{src}");
        assert!(!src.contains("record_form"), "{src}");
        assert!(!src.contains("BTreeMap"), "{src}");
        assert!(!src.contains("Field::text"), "{src}");
    }

    #[test]
    fn attachment_field_named_delete_does_not_collide_with_delete_form() {
        // A field literally named `delete` would, under the old `{n}_form` naming,
        // generate a *second* `let delete_form = ...;` (shadowing the `show`
        // action's own delete-button local) and a duplicate `delete_form =>
        // delete_form,` context entry. The `_upload_form` suffix keeps the two
        // apart no matter what the field is called.
        let fields = parse_fields(&["delete:attachment".into()]).unwrap();
        let src = controller_source("Doc", &fields, IdKind::I64);
        assert!(src.contains("let delete_upload_form ="), "{src}");
        assert!(src.contains("let delete_form ="), "{src}"); // the real delete button, untouched
        assert!(
            src.contains("delete_upload_form => delete_upload_form,"),
            "{src}"
        );
        assert!(src.contains("delete_form => delete_form,"), "{src}");
        // Only ever exactly one binding per name — no shadowing `let delete_form`
        // a second time.
        assert_eq!(src.matches("let delete_form =").count(), 1, "{src}");
        assert_eq!(src.matches("let delete_upload_form =").count(), 1, "{src}");
        let templates = resource_templates("Doc", &fields);
        let show = &templates
            .iter()
            .find(|(p, _)| p == "templates/docs_show.html")
            .unwrap()
            .1;
        assert!(show.contains("{{ delete_upload_form }}"), "{show}");
    }

    #[test]
    fn non_attachment_resource_keeps_the_plain_controller() {
        // No regression: a resource with no attachment fields still gets the plain
        // create/update/destroy, with no multipart/attachments code.
        let fields = parse_fields(&["title:string".into()]).unwrap();
        let src = controller_source("Post", &fields, IdKind::I64);
        assert!(src.contains("async fn create(conn: Conn)"), "{src}");
        assert!(!src.contains("FormData"), "{src}");
        assert!(!src.contains("attachments::"), "{src}");
        assert!(!src.contains(".multipart(true)"), "{src}");
    }

    #[test]
    fn attachment_constraint_type_mismatches_are_rejected() {
        // The `attachment` key only fits the `attachment` *type* — not any other
        // field's `{…}` block (mirrors the derive's own rejection of the type shape).
        let err = parse_field("title:string{attachment}").unwrap_err();
        assert!(err.contains("attachment"), "{err}");
        // And a validation constraint doesn't fit an attachment field either — the
        // upload helper, not a form submission, sets the column (mirrors the
        // derive's `non_validated_reason` for `#[rush(attachment)]`).
        let err = parse_field("cover:attachment{required}").unwrap_err();
        assert!(err.contains("cover"), "{err}");
    }

    #[test]
    fn attachment_fields_reject_any_constraint_suffix() {
        // Each of these is meaningless (or a hard error) on an attachment column:
        // `{private}` is a hard mutual-exclusion error (`#[rush(attachment)]
        // cannot combine with #[rush(private)]`); `{unique}` compiles fine (an
        // attachment column is `Option<String>`, and `FindKey` is implemented for
        // `Option<T>`) but is semantically meaningless — the column holds an
        // internal storage key, never a value the app looks records up by;
        // `{required}` is a dead-constraint error (the upload helper, not client
        // input, sets the column). `parse_field` rejects the whole `{…}` block up
        // front instead of special-casing each one.
        for src in [
            "cover:attachment{private}",
            "cover:attachment{unique}",
            "cover:attachment{required}",
        ] {
            let err = parse_field(src).unwrap_err();
            assert!(err.contains("cover"), "{src}: {err}");
            assert!(err.contains("no constraints"), "{src}: {err}");
        }
        // Plain `attachment` (no `{…}` block at all) still parses fine.
        assert!(parse_field("cover:attachment").is_ok());
        // An explicit-but-empty block is the generator's existing "no opinion"
        // convention elsewhere — still fine, not a constraint suffix at all.
        assert!(parse_field("cover:attachment{}").is_ok());
    }

    #[test]
    fn unique_and_managed_constraints_emit_correctly() {
        let fields = parse_fields(&[
            "email:string{required,unique}".into(),
            "created_at:int{created_at}".into(),
            "updated_at:int{updated_at}".into(),
            "deleted_at:int{soft_delete}".into(),
        ])
        .unwrap();
        let src = resource_source("User", &fields, IdKind::I64);
        // `unique` is Toasty's attribute, on its own line above the rush constraints.
        assert!(
            src.contains("#[unique]\n    #[rush(required)]\n    pub email: String,"),
            "{src}"
        );
        assert!(
            src.contains("#[rush(created_at)]\n    pub created_at: i64,"),
            "{src}"
        );
        // The soft-delete marker is nullable by construction.
        assert!(
            src.contains("#[rush(soft_delete)]\n    pub deleted_at: Option<i64>,"),
            "{src}"
        );

        // Server-managed columns never become form inputs or test payload pairs.
        let controller = controller_source("User", &fields, IdKind::I64);
        assert!(
            !controller.contains("Field::number(User::CREATED_AT"),
            "{controller}"
        );
        assert!(!controller.contains("\"deleted_at\""), "{controller}");
        let tests = resource_tests_source("User", &fields, "app", IdKind::I64);
        assert!(!tests.contains("(\"created_at\""), "{tests}");
    }

    #[test]
    fn managed_constraints_reject_validations_and_wrong_types() {
        // A validation on a framework-managed column would validate nothing.
        let err = parse_fields(&["created_at:int{created_at,required}".into()]).unwrap_err();
        assert!(err.contains("created_at"), "{err}");
        // Type guards, mirroring the derive's.
        assert!(parse_fields(&["when:string{updated_at}".into()]).is_err());
        assert!(parse_fields(&["gone:string{soft_delete}".into()]).is_err());
        assert!(parse_fields(&["rating:float{unique}".into()]).is_err());
    }

    #[test]
    fn generate_live_is_template_first_with_tests() {
        let files = generate_live("Ticker", "app");
        let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            [
                "src/live/ticker.rs",
                "templates/ticker.html",
                "tests/ticker_live.rs"
            ]
        );
        let view = &files[0].1;
        // Template-first render, connected() gate modeled, unhandled stays loud.
        assert!(view.contains("render_template(\"ticker.html\""), "{view}");
        assert!(view.contains("socket.connected()"), "{view}");
        assert!(view.contains("EventResult::Unhandled"), "{view}");
        let tests = &files[2].1;
        assert!(tests.contains("use app::live::ticker::Ticker;"), "{tests}");
        // The app boots through the shared helper, so the view reaches the repo.
        assert!(tests.contains("mod common;"), "{tests}");
        assert!(tests.contains("common::app().await"), "{tests}");
        assert!(
            tests.contains(".with_repo(state.repo().clone())"),
            "{tests}"
        );
    }

    #[test]
    fn every_database_gets_tests_on_the_shared_helper() {
        let fields = parse_fields(&["title:string".to_string()]).unwrap();
        let files = generate_resource("Tag", &fields, "app", IdKind::Uuid);
        let sqlite = for_database(files.clone(), IdKind::Uuid, Database::Sqlite);
        let sqlite_tests = sqlite
            .iter()
            .find(|(p, _)| p == "tests/tags_crud.rs")
            .unwrap();
        assert!(sqlite_tests.1.contains("mod common;"), "{}", sqlite_tests.1);
        assert!(!sqlite_tests.1.contains("Config::for_test()"));
        let pg = for_database(files, IdKind::Uuid, Database::Postgres);
        let tests = pg.iter().find(|(p, _)| p == "tests/tags_crud.rs").unwrap();
        assert!(
            tests.1.contains("use common::signed_in_client as client;"),
            "{}",
            tests.1
        );
        assert!(!tests.1.contains("Config::for_test()"));
        assert!(!tests.1.contains("in-memory"));
        let model = pg
            .iter()
            .find(|(p, _)| p == "src/resources/tag.rs")
            .unwrap();
        assert!(model.1.contains("Uuid"));
        let json = for_database(
            generate_json_resource("Tag", &fields, "app", IdKind::Uuid),
            IdKind::Uuid,
            Database::Postgres,
        );
        assert!(
            json.iter()
                .all(|(p, b)| !p.starts_with("tests/") || !b.contains("Config::for_test()"))
        );
    }

    #[test]
    fn generate_job_wires_the_drain_test() {
        let files = generate_job("SendWelcomeEmail", "app", IdKind::I64);
        assert_eq!(files[0].0, "src/jobs/send_welcome_email.rs");
        let job = &files[0].1;
        assert!(
            job.contains("const NAME: &'static str = \"send_welcome_email\";"),
            "{job}"
        );
        assert!(job.contains("Idempotency is on you"), "{job}");
        let tests = &files[1].1;
        assert!(
            tests.contains("onrush::jobs::testing::drain(&repo, &runner)"),
            "{tests}"
        );
        assert!(tests.contains("report.completed, 1"), "{tests}");
    }

    #[test]
    fn generate_json_resource_has_no_html_surface() {
        let fields = parse_fields(&["title:string".into(), "body:text".into()]).unwrap();
        let files = generate_json_resource("Article", &fields, "app", IdKind::I64);
        let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
        // Model + API tests only — the router side is one JsonApi mount.
        assert_eq!(paths, ["src/resources/article.rs", "tests/articles_api.rs"]);
        let tests = &files[1].1;
        assert!(tests.contains("post_json(\"/api/articles\""), "{tests}");
        assert!(tests.contains("resp.assert_status(201);"), "{tests}");
        assert!(tests.contains("resp.assert_status(422);"), "{tests}");
    }

    #[test]
    fn optional_integers_keep_bounds_and_reject_non_null_markers() {
        for ty in ["int", "integer", "bigint"] {
            let field = parse_field(&format!("count:{ty}?{{min=1}}")).unwrap();
            let model = resource_source("Note", &[field], IdKind::Uuid);
            assert!(model.contains("pub count: Option<i64>,"), "{model}");
            assert!(model.contains("#[rush(min = 1)]"), "{model}");
        }
        for marker in ["required", "actor", "sequence", "created_at", "updated_at"] {
            assert!(
                parse_field_for(&format!("number:int?{{{marker}}}"), IdKind::I64).is_err(),
                "{marker}"
            );
        }
    }

    #[test]
    fn optional_text_and_the_lifecycle_names_have_their_own_spellings() {
        // `?` is optional text: an Option<String>, never required.
        let fields = parse_fields(&["note:string?".into(), "body:text?".into()]).unwrap();
        let model = resource_source("Post", &fields, IdKind::I64);
        assert!(model.contains("pub note: Option<String>,"), "{model}");
        assert!(model.contains("pub body: Option<String>,"), "{model}");
        let body: String = model.lines().filter(|l| !l.starts_with("//")).collect();
        assert!(!body.contains("required"), "{model}");
        assert!(
            parse_field("n:float?")
                .unwrap_err()
                .contains("optional field")
        );
        // `datetime?` is an `Option<i64>` epoch-seconds column, never `required`.
        let fields = parse_fields(&["paid_at:datetime?".into()]).unwrap();
        let model = resource_source("Invoice", &fields, IdKind::I64);
        assert!(
            model.contains("#[rush(datetime)]\n    pub paid_at: Option<i64>,"),
            "{model}"
        );
        let body: String = model.lines().filter(|l| !l.starts_with("//")).collect();
        assert!(!body.contains("required"), "{model}");
        assert!(
            parse_field("paid_at:datetime?{required}")
                .unwrap_err()
                .contains("keep one")
        );
        assert!(
            parse_field("n:string?{required}")
                .unwrap_err()
                .contains("keep one")
        );
        // A bare lifecycle name is the epoch-seconds column, not a required String.
        let fields = parse_fields(&["created_at".into(), "updated_at".into()]).unwrap();
        let model = resource_source("Post", &fields, IdKind::I64);
        assert!(
            model.contains("#[rush(created_at)]\n    pub created_at: i64,"),
            "{model}"
        );
        assert!(
            model.contains("#[rush(updated_at)]\n    pub updated_at: i64,"),
            "{model}"
        );
        assert!(!model.contains("String"), "{model}");
        assert!(
            parse_field("created_at:string")
                .unwrap_err()
                .contains("lifecycle column")
        );
        assert_eq!(
            lifecycle_notes(&["created_at".into(), "title".into()]).len(),
            1
        );
        // `updated_at:int` is the lifecycle column too, and says so.
        assert_eq!(lifecycle_notes(&["updated_at:int".into()]).len(), 1);
        assert!(lifecycle_notes(&["updated_at:int{min=0}".into()]).is_empty());
        // `hide=..` writes the derive attribute.
        let fields = parse_fields(&["sku:string{hide=index/form}".into()]).unwrap();
        // `hide=index/show` (no read page shows it) warns that the API still serves the column.
        // A column that one read page shows, or `hide=form` alone, is layout: no warning.
        assert!(hide_notes(&fields).is_empty());
        let both = parse_fields(&["cost:int{hide=index/show/form}".into()]).unwrap();
        let notes = hide_notes(&both);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("layout only") && notes[0].contains("read_if"),
            "{notes:?}"
        );
        let form_only = parse_fields(&["sku:string{hide=form}".into()]).unwrap();
        assert!(hide_notes(&form_only).is_empty());
        let model = resource_source("Part", &fields, IdKind::I64);
        assert!(model.contains("#[rush(hide(index, form))]"), "{model}");
    }

    #[test]
    fn the_job_derives_default_and_its_test_does_not_name_the_fields() {
        let files = generate_job("SendReceipt", "app", IdKind::Uuid);
        assert!(
            files[0]
                .1
                .contains("#[derive(Debug, Default, Serialize, Deserialize)]"),
            "{}",
            files[0].1
        );
        let test = &files[1].1;
        assert!(test.contains("SendReceipt::default()"), "{test}");
        assert!(!test.contains("subject_id"), "{test}");
    }

    #[test]
    fn generate_mailer_tests_the_rendered_mime() {
        let files = generate_mailer("UserMailer");
        assert_eq!(files[0].0, "src/mailers/user_mailer.rs");
        let src = &files[0].1;
        // The function is named after the mailer, not `welcome`.
        assert!(src.contains("pub fn user("), "{src}");
        assert!(src.contains("Subject: User"), "{src}");
        assert!(
            !src.contains("welcome") && !src.contains("Welcome"),
            "{src}"
        );
        // A base that is a keyword keeps the whole name: `fn return` would not compile.
        let returns = &generate_mailer("ReturnMailer")[0].1;
        assert!(returns.contains("pub fn return_mailer("), "{returns}");
        assert!(returns.contains(".subject(\"Return mailer\")"), "{returns}");
        let receipt = &generate_mailer("Receipt")[0].1;
        assert!(receipt.contains("pub fn receipt("), "{receipt}");
        assert!(receipt.contains(".subject(\"Receipt\")"), "{receipt}");
        assert!(
            receipt.contains("receipt::receipt(&user.email"),
            "{receipt}"
        );
        assert!(src.contains("to_rfc822()"), "{src}");
        assert!(src.contains("state.get::<Mailer>()"), "{src}");
    }

    #[test]
    fn the_form_is_derived_from_the_models_constraints_not_emitted_per_field() {
        let fields = parse_fields(&[
            "title:string{required,min_length=3,max_length=100}".into(),
            "views:int{min=0,max=10}".into(),
        ])
        .unwrap();
        // The constraints live on the model, where `form_for` reads them…
        let model = resource_source("Post", &fields, IdKind::I64);
        assert!(
            model.contains("#[rush(required, min_length = 3, max_length = 100)]"),
            "{model}"
        );
        assert!(model.contains("#[rush(min = 0, max = 10)]"), "{model}");
        // …so the controller carries no per-field input, label or mirror.
        let src = controller_source("Post", &fields, IdKind::I64);
        assert!(
            src.contains("conn.form_for::<Post>(&path!(\"/posts\"))"),
            "{src}"
        );
        assert!(
            src.contains("conn.form_for_record(&path!(\"/posts/{id}\", record.id), &record)"),
            "{src}"
        );
        assert!(src.contains(".errors(&errors)"), "{src}");
        for gone in [
            "Field::",
            "record_form",
            "to_values",
            ".min_length(",
            ".required(",
        ] {
            assert!(!src.contains(gone), "{gone} in {src}");
        }
    }

    #[test]
    fn parse_field_types() {
        assert_eq!(parse_field("title:string").unwrap().rust_type, "String");
        assert_eq!(parse_field("views:int").unwrap().rust_type, "i64");
        assert_eq!(parse_field("done:bool").unwrap().rust_type, "bool");
        assert_eq!(parse_field("price:float").unwrap().rust_type, "f64");
        assert_eq!(parse_field("body").unwrap().rust_type, "String");
    }

    #[test]
    fn parse_field_rejects_unknown_type() {
        let err = parse_field("x:blah").unwrap_err();
        // The suggestion list names the typed conventions.
        assert!(err.contains("datetime"), "{err}");
        assert!(err.contains("decimal"), "{err}");
    }

    #[test]
    fn datetime_and_decimal_types_are_marked_i64_columns() {
        // Both spellings of each convention parse to an i64 with the marker.
        for token in ["starts_at:datetime", "starts_at:date"] {
            let f = parse_field(token).unwrap();
            assert_eq!((f.rust_type, f.type_marker), ("i64", Some("datetime")));
        }
        for token in ["price:decimal", "price:money"] {
            let f = parse_field(token).unwrap();
            assert_eq!((f.rust_type, f.type_marker), ("i64", Some("decimal")));
        }
        // The constraint spelling reinterprets an int column the same way…
        let f = parse_field("when:int{datetime}").unwrap();
        assert!(has_constraint(&f, "datetime"));
        assert_eq!(field_marker(&f), Some("datetime"));
        // …and a `starts_at:datetime{datetime}` double declaration normalizes to
        // one marker.
        let f = parse_field("starts_at:datetime{datetime,required}").unwrap();
        assert!(!has_constraint(&f, "datetime"));
        assert_eq!(f.type_marker, Some("datetime"));
        // The markers reinterpret i64 storage only.
        assert!(parse_field("when:string{datetime}").is_err());
        assert!(parse_field("price:float{decimal}").is_err());
    }

    #[test]
    fn datetime_and_decimal_emission_covers_model_form_and_prefill() {
        let fields = parse_fields(&[
            "starts_at:datetime".into(),
            "price:decimal{min=0,max=99900}".into(),
        ])
        .unwrap();

        // Model: the marker rides in the same #[rush(...)] as the constraints
        // (default `required` included).
        let src = resource_source("Event", &fields, IdKind::I64);
        assert!(
            src.contains("#[rush(required, datetime)]\n    pub starts_at: i64,"),
            "{src}"
        );
        assert!(
            src.contains("#[rush(min = 0, max = 99900, decimal)]\n    pub price: i64,"),
            "{src}"
        );

        // The inputs, the cents step, the major-unit bounds and the edit pre-fill are the
        // model's job now (`form_for` reads the `datetime`/`decimal` markers and bounds):
        // the controller holds none of it.
        let controller = controller_source("Event", &fields, IdKind::I64);
        for gone in [
            "datetime_local",
            "format_decimal",
            "format_datetime_local",
            "step(",
        ] {
            assert!(!controller.contains(gone), "{gone} in {controller}");
        }
    }

    #[test]
    fn datetime_min_max_stay_on_the_model() {
        let fields = parse_fields(&["starts_at:datetime{min=0}".into()]).unwrap();
        let model = resource_source("Event", &fields, IdKind::I64);
        assert!(model.contains("#[rush(min = 0, datetime)]"), "{model}");
    }

    #[test]
    fn numeric_is_an_exact_decimal_column() {
        let f = parse_field("price:numeric").unwrap();
        assert_eq!((f.rust_type, f.type_marker), ("Decimal", None));
        // A bare `numeric` is required, like any other field.
        let src = resource_source("Item", &[f], IdKind::I64);
        assert!(
            src.contains("#[rush(required)]\n    pub price: Decimal,"),
            "{src}"
        );
        // Bounds are exact text: a literal that a float would round stays as written.
        let f = parse_field("price:numeric{required,min=0.01,max=999.99}").unwrap();
        let src = resource_source("Item", &[f], IdKind::I64);
        assert!(
            src.contains("#[rush(required, min = 0.01, max = 999.99)]\n    pub price: Decimal,"),
            "{src}"
        );
        let f = parse_field("rate:numeric{min=0.0000000000000000000000000001}").unwrap();
        assert_eq!(
            f.constraints[0].decimal.as_deref(),
            Some("0.0000000000000000000000000001")
        );
        // An optional one (a block with no `required`) is `Option<Decimal>`.
        let f = parse_field("rate:numeric{min=0}").unwrap();
        let src = resource_source("Item", &[f], IdKind::I64);
        assert!(
            src.contains("#[rush(min = 0)]\n    pub rate: Option<Decimal>,"),
            "{src}"
        );
        // A private one is a single `Option`.
        let f = parse_field("cost:numeric{private}").unwrap();
        let src = resource_source("Item", &[f], IdKind::I64);
        assert!(src.contains("pub cost: Option<Decimal>,"), "{src}");
    }

    #[test]
    fn numeric_refuses_what_the_derive_refuses() {
        for (token, needle) in [
            ("p:numeric{min=1e3}", "plain decimal"),
            ("p:numeric{min=0.}", "plain decimal"),
            ("p:numeric{max=.5}", "plain decimal"),
            (
                "p:numeric{min=0.00000000000000000000000000001}",
                "28 digits",
            ),
            ("p:numeric{min=5,max=4.99}", "above"),
            ("p:numeric{unique}", "find_by"),
            ("p:numeric{min_length=2}", "text-length"),
            ("p:numeric{decimal}", "reinterprets"),
            ("p:int{min=0.5}", "integer value"),
            // `Decimal` reads as the Rust type, but `decimal` is cents: refuse the guess.
            ("p:Decimal", "ambiguous"),
            ("p:DECIMAL{required}", "ambiguous"),
        ] {
            let err = parse_field(token).unwrap_err();
            assert!(err.contains(needle), "{token}: {err}");
        }
    }

    #[test]
    fn numeric_test_payloads_stay_inside_and_just_outside_the_bounds() {
        let fields = parse_fields(&["price:numeric{required,min=0.01,max=999.99}".into()]).unwrap();
        let tests = resource_tests_source("Item", &fields, "app", IdKind::I64);
        assert!(tests.contains("(\"price\", \"19.50\")"), "{tests}");
        // The failing case is the first required field, so check the bound case alone.
        let fields = parse_fields(&["price:numeric{min=0.01,max=999.99}".into()]).unwrap();
        let case = failing_case(&fields).unwrap();
        assert_eq!(case.payload, vec![("price".into(), "0.00".into())]);
        assert_eq!(case.message, "must be greater than or equal to 0.01");
        let fields = parse_fields(&["price:numeric{max=999.99}".into()]).unwrap();
        let case = failing_case(&fields).unwrap();
        assert_eq!(case.payload, vec![("price".into(), "1000.00".into())]);
        // The sample moves onto a bound that 19.50 breaks.
        let f = parse_field("price:numeric{min=100.5}").unwrap();
        assert_eq!(sample_value(&f, false), "100.5");
        let f = parse_field("price:numeric{max=5}").unwrap();
        assert_eq!(sample_value(&f, true), "5");
        // The JSON tests send a string, never a number.
        let fields = parse_fields(&["price:numeric".into()]).unwrap();
        let api = json_resource_tests_source("Item", &fields, "app", OwnerSignIn::PrimedSession);
        assert!(api.contains("\"price\": \"19.50\","), "{api}");
        // Nothing the generator writes sorts or filters on a decimal column.
        let tests = resource_tests_source("Item", &fields, "app", IdKind::I64);
        for refused in ["order_by", "sort=", "filter["] {
            assert!(!tests.contains(refused), "{refused} in {tests}");
        }
    }

    #[test]
    fn json_tests_with_a_reference_expect_the_unknown_parent_refusal() {
        let fields = parse_fields(&["title:string".into(), "post:references".into()]).unwrap();
        let api = json_resource_tests_source("Article", &fields, "app", OwnerSignIn::PrimedSession);
        assert!(
            api.contains("fn create_refuses_an_unknown_parent_and_lists()"),
            "{api}"
        );
        assert!(api.contains("resp.assert_status(422);"), "{api}");
        assert!(api.contains("\"is not a valid choice\""), "{api}");
        assert!(!api.contains("assert_status(201)"), "{api}");
        // Without a reference the round trip still creates.
        let plain = parse_fields(&["title:string".into()]).unwrap();
        let api = json_resource_tests_source("Quote", &plain, "app", OwnerSignIn::PrimedSession);
        assert!(api.contains("resp.assert_status(201);"), "{api}");
    }

    #[test]
    fn json_tests_on_the_shared_client_do_not_import_build_app() {
        // The shared `common::client()` boots the app, so an unused `build_app` import
        // would fail an app's `-D warnings` build.
        let fields = parse_fields(&["name:string".into()]).unwrap();
        let api = common_tests(&json_resource_tests_source(
            "Quote",
            &fields,
            "app",
            OwnerSignIn::PrimedSession,
        ));
        assert!(
            api.contains("use common::signed_in_client as client;"),
            "{api}"
        );
        assert!(!api.contains("use app::build_app;"), "{api}");
    }

    #[test]
    fn decimal_text_helpers_are_exact() {
        assert_eq!(decimal_step("0.01", -1), "0.00");
        assert_eq!(decimal_step("0.00", -1), "-0.01");
        assert_eq!(decimal_step("5", 1), "6");
        assert_eq!(decimal_step("-0.01", -1), "-0.02");
        assert_eq!(decimal_step("999.99", 1), "1000.00");
        assert!(decimal_cmp("0.10", "0.099").is_gt());
        assert!(decimal_cmp("-0.5", "-0.05").is_lt());
        assert!(decimal_cmp("1.0", "1").is_eq());
    }

    #[test]
    fn datetime_and_decimal_test_payloads_use_the_form_shapes() {
        let fields = parse_fields(&[
            "name:string".into(),
            "starts_at:datetime".into(),
            "price:decimal".into(),
        ])
        .unwrap();
        let tests = resource_tests_source("Event", &fields, "app", IdKind::I64);
        // Generated CRUD tests submit what a browser form would — exercising the
        // datetime/decimal casts, not just the epoch/int fallback.
        assert!(
            tests.contains("(\"starts_at\", \"2026-01-02T03:04\")"),
            "{tests}"
        );
        assert!(tests.contains("(\"price\", \"19.99\")"), "{tests}");

        // The JSON API tests take the same canonical string shapes — quoted, so the
        // payload is valid JSON (an unquoted 2026-01-02T03:04 wouldn't be).
        let api = json_resource_tests_source("Event", &fields, "app", OwnerSignIn::PrimedSession);
        assert!(
            api.contains("\"starts_at\": \"2026-01-02T03:04\","),
            "{api}"
        );
        assert!(api.contains("\"price\": \"19.99\","), "{api}");

        // Declared bounds are respected (in minor units for money): the sample
        // amount lands on the bound, not below it.
        let fields = parse_fields(&["price:decimal{min=5000}".into()]).unwrap();
        let tests = resource_tests_source("Event", &fields, "app", IdKind::I64);
        assert!(tests.contains("(\"price\", \"50.00\")"), "{tests}");
    }

    #[test]
    fn parse_field_constraints_valid_combos() {
        // Valued and value-less constraints, in input order.
        let f = parse_field("title:string{required,min_length=3,max_length=100}").unwrap();
        assert_eq!(f.rust_type, "String");
        assert_eq!(
            f.constraints,
            vec![
                FieldConstraint {
                    key: "required",
                    value: None,
                    decimal: None,
                    list: Vec::new(),
                    literal: None,
                },
                FieldConstraint {
                    key: "min_length",
                    value: Some(3),
                    decimal: None,
                    list: Vec::new(),
                    literal: None,
                },
                FieldConstraint {
                    key: "max_length",
                    value: Some(100),
                    decimal: None,
                    list: Vec::new(),
                    literal: None,
                },
            ]
        );
        let f = parse_field("price:float{min=0}").unwrap();
        assert_eq!(
            f.constraints,
            vec![FieldConstraint {
                key: "min",
                value: Some(0),
                decimal: None,
                list: Vec::new(),
                literal: None,
            }]
        );
        let f = parse_field("views:int{min=0,max=1000}").unwrap();
        assert_eq!(f.constraints.len(), 2);
        let f = parse_field("bio:text{private}").unwrap();
        assert_eq!(
            f.constraints,
            vec![FieldConstraint {
                key: "private",
                value: None,
                decimal: None,
                list: Vec::new(),
                literal: None,
            }]
        );
        // Works without an explicit type too (defaults to string), and whitespace
        // around items/values is tolerated.
        assert_eq!(parse_field("notes{private}").unwrap().rust_type, "String");
        assert!(parse_field("title:string{ required , max_length = 9 }").is_ok());
        // `actor` is accepted on the i64 owner column (the derive's rule).
        assert!(parse_field("author_id:int{actor}").is_ok());
        // Negative bounds are fine for min/max (just not for lengths).
        assert_eq!(
            parse_field("delta:int{min=-10}").unwrap().constraints[0].value,
            Some(-10)
        );
        // `{}` and no braces both mean "keep the default behavior".
        assert!(
            parse_field("title:string{}")
                .unwrap()
                .constraints
                .is_empty()
        );
        assert!(parse_field("title:string").unwrap().constraints.is_empty());
    }

    #[test]
    fn removed_length_spellings_name_the_replacement() {
        for (src, removed, canonical) in [
            ("title:string{required,min_len=3}", "min_len", "min_length"),
            ("title:string{max_len=9}", "max_len", "max_length"),
        ] {
            let err = parse_field(src).unwrap_err();
            assert!(
                err.contains(&format!("`{removed}` was removed in onrush 0.23"))
                    && err.contains(&format!("use `{canonical}`")),
                "got: {err}"
            );
        }
        let f = parse_field("title:string{required,min_length=3,max_length=9}").unwrap();
        assert!(
            resource_source("Post", &[f], IdKind::I64)
                .contains("#[rush(required, min_length = 3, max_length = 9)]")
        );
    }

    #[test]
    fn one_of_scale_and_label_render_on_the_model() {
        let f = parse_field("status:string{required,one_of=draft/live/done}").unwrap();
        let src = resource_source("post", &[f], IdKind::Uuid);
        assert!(
            src.contains(r#"#[rush(required, one_of = ["draft", "live", "done"])]"#),
            "{src}"
        );
        let f = parse_field("price:numeric{required,min=0.01,scale=2}").unwrap();
        let src = resource_source("post", &[f], IdKind::Uuid);
        assert!(
            src.contains("#[rush(required, min = 0.01, scale = 2)]"),
            "{src}"
        );
        let f = parse_field("name:string{required,label}").unwrap();
        let src = resource_source("post", &[f], IdKind::Uuid);
        assert!(src.contains("#[rush(required, label)]"), "{src}");
        let f = parse_field("sku:string{required,title=SKU}").unwrap();
        let src = resource_source("post", &[f], IdKind::Uuid);
        assert!(src.contains(r#"#[rush(required, title = "SKU")]"#), "{src}");
    }

    #[test]
    fn title_takes_a_plain_name_and_hide_and_choices_are_by_hand() {
        for (token, needle) in [
            ("a:string{title}", "needs a name"),
            ("a:string{title=}", "needs text"),
            ("a:string{title=x\"y}", "needs text"),
            ("a:string{title=x\\y}", "needs text"),
            ("a:string{title=X,private}", "cannot combine"),
            ("a:string{hide}", "needs pages"),
            ("a:string{hide=top}", "not a page"),
            ("a:string{hide=index/index}", "twice"),
            ("a:string{hide=index,private}", "cannot combine"),
            ("a:string{hide=form,required}", "no form could send"),
            ("a:uuid{hide=form}", "needs `readonly`"),
            ("a:string{choices}", "doesn't emit it"),
        ] {
            let err = parse_field(token).unwrap_err();
            assert!(err.contains(needle), "{token}: {err}");
        }
    }

    #[test]
    fn one_of_scale_and_label_reject_bad_input() {
        for (token, needle) in [
            ("a:int{one_of=x/y}", "text constraint"),
            ("a:string{one_of}", "needs values"),
            ("a:string{one_of=x//y}", "empty value"),
            ("a:string{one_of=x/x}", "twice"),
            ("a:string{scale=2}", "`numeric` field"),
            ("a:numeric{scale=29}", "0 to 28"),
            ("a:numeric{min=0.001,scale=2}", "more decimal places"),
            ("a:int{label}", "text constraint"),
            ("a:string{label,private}", "cannot combine"),
            ("a:string{one_of=x\"y/z}", "has a character"),
            ("a:string{one_of=a\\b/z}", "has a character"),
            ("a:string{one_of=a<b/z}", "has a character"),
            ("a:string{one_of=a&b/z}", "has a character"),
            ("a:string{one_of=x/y,email}", "cannot combine with `email`"),
            (
                "a:string{one_of=x/y,unique}",
                "cannot combine with `unique`",
            ),
            ("a:string{one_of=ab/abcd,max_length=3}", "does not fit"),
            ("a:string{one_of=ab/abcd,min_length=3}", "does not fit"),
            ("a:string{one_of=x/y,default=z}", "not in its `one_of` list"),
            ("a:numeric{scale=2,default=1.005}", "more decimal places"),
            ("a:numeric{min=1,default=0.5}", "below `min`"),
            ("a:numeric{max=1,default=1.5}", "above `max`"),
            ("a:int{min=1,default=0}", "below `min`"),
            ("a:float{max=1,default=1.5}", "above `max`"),
            ("a:string{max_length=2,default=abc}", "longer than"),
            ("a:string{min_length=4,default=abc}", "shorter than"),
        ] {
            let err = parse_field(token).unwrap_err();
            assert!(err.contains(needle), "{token}: {err}");
        }
        // A default that passes the rules of its field is kept.
        for token in [
            "a:string{one_of=x/y,default=y}",
            "a:numeric{scale=2,default=1.50,min=1,max=2}",
            "a:int{min=0,max=5,default=5}",
            "a:string{min_length=1,max_length=3,default=abc}",
        ] {
            assert!(parse_field(token).is_ok(), "{token}");
        }
        let err = parse_fields(&["a:string{label}".into(), "b:string{label}".into()]).unwrap_err();
        assert!(err.contains("one `label` column"), "{err}");
    }

    #[test]
    fn a_required_field_with_a_default_fails_blank_not_absent() {
        let f = parse_field("name:string{required,default=x}").unwrap();
        let case = failing_case(&[f]).unwrap();
        assert_eq!(case.payload, vec![("name".to_string(), String::new())]);
        assert_eq!(case.message, "can't be blank");
        let f = parse_field("name:string{required}").unwrap();
        assert!(failing_case(&[f]).unwrap().payload.is_empty());
    }

    #[test]
    fn scale_cuts_the_sample_value() {
        let f = parse_field("price:numeric{required,scale=0}").unwrap();
        assert_eq!(sample_value(&f, false), "19");
        let f = parse_field("price:numeric{required,scale=1}").unwrap();
        assert_eq!(sample_value(&f, true), "20.7");
        let f = parse_field("s:string{required,one_of=a/b}").unwrap();
        assert_eq!(sample_value(&f, false), "a");
        assert_eq!(sample_value(&f, true), "b");
    }

    #[test]
    fn one_of_values_keep_unicode_and_inner_spaces_and_the_failing_value_is_outside() {
        let f = parse_field("s:string{one_of= in progress /café/x}").unwrap();
        let src = resource_source("post", std::slice::from_ref(&f), IdKind::Uuid);
        assert!(
            src.contains(r#"one_of = ["in progress", "café", "x"]"#),
            "{src}"
        );
        let case = failing_case(&[f]).unwrap();
        assert_eq!(case.payload[0].1, "xx");
        assert_eq!(case.message, "must be one of: in progress, café, x");
        let f = parse_field("s:string{one_of=xxx/y,min_length=1,max_length=3}").unwrap();
        assert_eq!(failing_case(&[f]).unwrap().payload[0].1, "x");
    }

    #[test]
    fn textarea_is_derive_only_and_points_at_the_model() {
        let err = parse_field("status:string{textarea}").unwrap_err();
        assert!(err.contains("add `#[rush(textarea)]`"), "{err}");
    }

    #[test]
    fn lock_version_points_at_the_model_and_the_update_test() {
        let err = parse_field("revision:int{lock_version}").unwrap_err();
        assert!(err.contains("add `#[rush(lock_version)]`"), "{err}");
        assert!(err.contains("update test"), "{err}");
    }

    #[test]
    fn email_url_and_readonly_are_plain_flags() {
        let f = parse_field("contact:string{required,email}").unwrap();
        assert!(resource_source("Lead", &[f], IdKind::I64).contains("#[rush(required, email)]"),);
        let f = parse_field("site:string{url}").unwrap();
        assert!(resource_source("Lead", &[f], IdKind::I64).contains("#[rush(url)]"));
        let f = parse_field("approved:bool{readonly}").unwrap();
        let src = resource_source("Lead", std::slice::from_ref(&f), IdKind::I64);
        assert!(
            src.contains("#[rush(readonly)]\n    pub approved: bool,"),
            "{src}"
        );
        // Server-set: no input in the generated form or payloads.
        assert!(!field_is_form_input(&f));
        // `readonly` with a `datetime` or `decimal` type is fine (0.30): the marker only picks
        // how the column reads and shows.
        for spec in ["paid_at:datetime{readonly}", "fee:decimal{readonly}"] {
            let f = parse_field(spec).unwrap();
            assert!(!field_is_form_input(&f));
            let src = resource_source("Lead", std::slice::from_ref(&f), IdKind::I64);
            assert!(src.contains("#[rush(readonly, "), "{spec}: {src}");
        }
        // The derive's rejected combinations are rejected here too.
        for bad in [
            "n:int{email}",
            "n:bool{url}",
            "n:string{readonly,required}",
            "n:string{readonly,private}",
            "n:attachment{readonly}",
        ] {
            assert!(parse_field(bad).is_err(), "{bad} should be rejected");
        }
    }

    /// Every `readonly` + rule pair, with whether the derive accepts it. The derive's rule
    /// is `non_validated_reason` in crates/onrush-macros: a readonly column takes every rule
    /// that checks a value (the server `put` is checked) and refuses `required`.
    const READONLY_RULES: &[(&str, bool)] = &[
        ("s:string{readonly,one_of=open/closed}", true),
        ("s:string{readonly,min_length=2}", true),
        ("s:string{readonly,max_length=8}", true),
        ("s:string{readonly,email}", true),
        ("s:string{readonly,url}", true),
        ("n:int{readonly,min=0}", true),
        ("n:int{readonly,max=9}", true),
        ("n:float{readonly,min=0,max=9}", true),
        ("n:numeric{readonly,min=0.01,max=99.99}", true),
        ("n:numeric{readonly,scale=2}", true),
        ("t:datetime{readonly,min=0}", true),
        ("c:decimal{readonly,max=500}", true),
        ("s:string{readonly,required}", false),
        ("n:int{readonly,required}", false),
        ("s:string{readonly,private}", false),
        ("s:string{readonly,private,one_of=a/b}", false),
        ("s:string{readonly,actor}", false),
    ];

    #[test]
    fn readonly_takes_exactly_the_rules_the_derive_takes() {
        for (spec, accepted) in READONLY_RULES {
            let parsed = parse_field(spec);
            assert_eq!(parsed.is_ok(), *accepted, "{spec}: {parsed:?}");
        }
        let err = parse_field("s:string{readonly,required}").unwrap_err();
        assert!(err.contains("validates nothing"), "{err}");
        assert!(err.contains("`required`"), "{err}");
        // The order of the keys does not matter.
        assert!(parse_field("s:string{one_of=open/closed,readonly}").is_ok());
        assert!(parse_field("s:string{required,readonly}").is_err());
    }

    /// The generator and the derive cannot drift: (1) the derive still has the exemption
    /// that this table assumes, (2) the compiled `readonly_*` pass files of the derive
    /// uses each accepted rule next to `readonly`, and (3) the model that the generator
    /// writes for each accepted pair carries only attributes that file proves compile.
    #[test]
    fn readonly_rule_table_matches_the_derive_source_and_its_compiled_pass_file() {
        let derive = include_str!("../../onrush-macros/src/lib.rs");
        assert!(
            derive.contains("!matches!(name, \"required\" | \"textarea\")"),
            "the derive changed which rules a readonly field takes: update READONLY_RULES, \
             check_dead_constraints and tests/ui/pass/readonly_rules.rs together"
        );
        let pass = [
            include_str!("../../onrush-macros/tests/ui/pass/readonly_rules.rs"),
            include_str!("../../onrush-macros/tests/ui/pass/readonly_datetime_decimal.rs"),
        ]
        .join("\n");
        let readonly_lines: Vec<&str> = pass
            .lines()
            .filter(|l| l.contains("#[rush(readonly"))
            .collect();
        for (spec, accepted) in READONLY_RULES.iter().filter(|(_, ok)| *ok) {
            assert!(accepted);
            let f = parse_field(spec).unwrap();
            let src = resource_source("Lead", &[f], IdKind::I64);
            let attr = src
                .lines()
                .find(|l| l.contains("#[rush(readonly"))
                .unwrap_or_else(|| panic!("{spec}: no readonly attribute in {src}"));
            let inner = attr
                .trim()
                .trim_start_matches("#[rush(")
                .trim_end_matches(")]");
            for part in split_top_level(inner) {
                let key = part.split(['=', ' ']).next().unwrap().trim();
                assert!(
                    readonly_lines.iter().any(|l| l.contains(key)),
                    "{spec}: `{key}` next to readonly is not compiled by \
                     onrush-macros/tests/ui/pass/readonly_rules.rs"
                );
            }
        }
    }

    /// Split an attribute list on the commas outside brackets.
    fn split_top_level(s: &str) -> Vec<&str> {
        let (mut out, mut depth, mut start) = (Vec::new(), 0, 0);
        for (i, c) in s.char_indices() {
            match c {
                '[' => depth += 1,
                ']' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(s[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            }
        }
        out.push(s[start..].trim());
        out
    }

    #[test]
    fn a_readonly_field_with_rules_adds_no_dead_input_to_the_generated_tests() {
        // The rule judges the server `put`, so a bad client value for it is dropped, not
        // refused: the failing-validation case must not target it.
        let fields = parse_fields(&["status:string{readonly,one_of=open/closed}".into()]).unwrap();
        assert!(failing_case(&fields).is_none());
        let fields = parse_fields(&[
            "status:string{readonly,max_length=4}".into(),
            "title:string{required}".into(),
        ])
        .unwrap();
        let case = failing_case(&fields).unwrap();
        assert_eq!(case.message, "can't be blank");
    }

    #[test]
    fn email_and_url_samples_fit_the_declared_length_bounds() {
        for spec in [
            "contact:string{email,max_length=10}",
            "contact:string{email,max_length=6}",
            "contact:string{email,max_length=14}",
            "contact:string{email,min_length=40}",
            "contact:string{email,min_length=8,max_length=8}",
            "site:string{url,max_length=12}",
            "site:string{url,max_length=21}",
            "site:string{url,max_length=25}",
            "site:string{url,min_length=40}",
        ] {
            let f = parse_field(spec).unwrap();
            let min = constraint_value(&f, "min_length").unwrap_or(0) as usize;
            let max = constraint_value(&f, "max_length").map_or(usize::MAX, |m| m as usize);
            let (a, b) = (sample_value(&f, false), sample_value(&f, true));
            for v in [&a, &b] {
                assert!((min..=max).contains(&v.len()), "{spec}: {v:?}");
                if spec.contains("email") {
                    let (local, domain) = v.split_once('@').unwrap();
                    assert!(!local.is_empty() && domain.contains('.'), "{spec}: {v:?}");
                } else {
                    let host = v.strip_prefix("https://").unwrap();
                    assert!(!host.is_empty() && !host.starts_with('/'), "{spec}: {v:?}");
                }
            }
            assert_ne!(a, b, "{spec}: the edit must change the value");
        }
        for bad in [
            "contact:string{email,max_length=5}",
            "site:string{url,max_length=11}",
        ] {
            let err = parse_field(bad).unwrap_err();
            assert!(err.contains("leaves no room"), "{bad}: {err}");
        }
    }

    #[test]
    fn email_and_url_fields_get_valid_samples_and_a_failing_case() {
        let fields = [
            parse_field("contact:string{email}").unwrap(),
            parse_field("site:string{url}").unwrap(),
        ];
        assert_eq!(sample_value(&fields[0], false), "test.contact@example.com");
        assert_eq!(
            sample_value(&fields[1], false),
            "https://example.com/test/site"
        );
        let case = failing_case(&fields).unwrap();
        assert_eq!(case.message, "must be a valid email");
        let case = failing_case(&fields[1..]).unwrap();
        assert_eq!(case.message, "must be a valid URL");
    }

    #[test]
    fn parse_field_constraints_unknown_key_gets_did_you_mean() {
        let err = parse_field("title:string{requierd}").unwrap_err();
        assert!(err.contains("unknown constraint `requierd`"), "got: {err}");
        assert!(err.contains("did you mean `required`?"), "got: {err}");
        // The longer-typo threshold mirrors the derive's: `min_lenght` reaches `min_length`.
        let err = parse_field("title:string{min_lenght=3}").unwrap_err();
        assert!(err.contains("did you mean `min_length`?"), "got: {err}");
        // A way-off name lists the vocabulary without a bogus suggestion.
        let err = parse_field("title:string{zzzzzz}").unwrap_err();
        assert!(err.contains("expected one of"), "got: {err}");
        assert!(err.contains("`required`"), "got: {err}");
        assert!(!err.contains("did you mean"), "got: {err}");
    }

    #[test]
    fn parse_field_constraints_reject_type_mismatches() {
        // The combinations the derive rejects at compile time, caught at gen time.
        let err = parse_field("published:bool{required}").unwrap_err();
        assert!(err.contains("unchecked checkbox"), "got: {err}");
        let err = parse_field("title:string{min=3}").unwrap_err();
        assert!(err.contains("`min_length`/`max_length`"), "got: {err}");
        let err = parse_field("views:int{max_length=10}").unwrap_err();
        assert!(err.contains("`min`/`max`"), "got: {err}");
        assert!(parse_field("price:float{min_length=2}").is_err());
        assert!(parse_field("done:bool{min=1}").is_err());
        assert!(parse_field("done:bool{max_length=4}").is_err());
        // `skip` can never work on generated fields (no Option columns) — explained.
        let err = parse_field("draft:string{skip}").unwrap_err();
        assert!(err.contains("Option"), "got: {err}");
        assert!(parse_field("n:int{skip}").is_err());
        // `actor` marks the i64 owner column only.
        let err = parse_field("owner:string{actor}").unwrap_err();
        assert!(err.contains("owner column"), "got: {err}");
    }

    #[test]
    fn parse_field_constraints_malformed() {
        // Unbalanced / nested / trailing braces.
        assert!(parse_field("title:string{required").is_err());
        assert!(parse_field("title:string required}").is_err());
        assert!(parse_field("title:string{required}}").is_err());
        assert!(parse_field("title:string{a{b}").is_err());
        assert!(parse_field("title:string{required}x").is_err());
        // Values where they don't belong, and missing/broken where they do.
        assert!(parse_field("title:string{required=1}").is_err());
        assert!(parse_field("title:string{max_length}").is_err());
        assert!(parse_field("title:string{max_length=ten}").is_err());
        assert!(parse_field("title:string{min_length=-1}").is_err());
        // Duplicates and stray commas.
        assert!(parse_field("title:string{required,required}").is_err());
        assert!(parse_field("title:string{required,,max_length=3}").is_err());
        // The field name itself is still validated with a constraint block present.
        assert!(parse_field("a b:string{required}").is_err());
    }

    #[test]
    fn parse_field_rejects_keywords() {
        let err = parse_field("type:string").unwrap_err();
        assert!(err.contains("Rust keyword"), "got: {err}");
        assert!(parse_field("match:int").is_err());
        assert!(parse_field("typewriter:string").is_ok());
    }

    #[test]
    fn parse_field_rejects_injection_names() {
        // Names with punctuation would otherwise be interpolated into generated Rust.
        assert!(parse_field("a;b:string").is_err());
        assert!(parse_field("x){}:int").is_err());
        assert!(parse_field("2bad:int").is_err());
        // Spaces are rejected on the raw token, not silently snake_cased to `a_b`.
        assert!(parse_field("a b:string").is_err());
    }

    #[test]
    fn parse_field_references() {
        // `references` (and the `belongs_to` alias) name the *relation*; the parsed
        // field is the FK column, with the relation captured alongside.
        for ty in ["references", "belongs_to"] {
            let f = parse_field(&format!("post:{ty}")).unwrap();
            assert_eq!(f.name, "post_id");
            assert_eq!(f.rust_type, "i64");
            assert_eq!(
                f.reference,
                Some(Reference {
                    rel_name: "post".into(),
                    target: "Post".into()
                })
            );
        }
        // Multi-word names inflect like resource names.
        let f = parse_field("blog_post:references").unwrap();
        assert_eq!(f.name, "blog_post_id");
        assert_eq!(f.reference.as_ref().unwrap().target, "BlogPost");
        // Naming the column instead of the relation is a guided error.
        let err = parse_field("post_id:references").unwrap_err();
        assert!(err.contains("`post:references`"), "got: {err}");
        // Constraints compose, validated against the FK column's i64 type:
        // `{actor}` marks the FK as the owner column…
        let f = parse_field("user:references{actor}").unwrap();
        assert_eq!(f.constraints[0].key, "actor");
        assert_eq!(f.reference.as_ref().unwrap().target, "User");
        // …while text constraints are rejected with the usual guidance.
        let err = parse_field("post:references{min_length=3}").unwrap_err();
        assert!(err.contains("`min`/`max`"), "got: {err}");
    }

    /// R7-3: `customer:references?` is a nullable key: `Option<Uuid>`, `BelongsTo<Option<T>>`,
    /// never `required`. The old advice ("leave out `required`") did not work for a reference.
    #[test]
    fn an_optional_reference_is_a_nullable_key() {
        let mut fields = parse_fields_for(
            &["total:int".into(), "customer:references?".into()],
            IdKind::Uuid,
        )
        .unwrap();
        resolve_reference_types(&mut fields, IdKind::Uuid, |_| {
            ParentKey::Known(IdKind::Uuid)
        })
        .unwrap();
        let src = resource_source("Order", &fields, IdKind::Uuid);
        assert!(
            src.contains("#[index]\n    pub customer_id: Option<Uuid>,"),
            "{src}"
        );
        assert!(
            src.contains("pub customer: BelongsTo<Option<Customer>>,"),
            "{src}"
        );
        assert!(!src.contains("customer_id: Uuid"), "{src}");
        let before = src.split("pub customer_id").next().unwrap();
        assert!(!before.trim_end().ends_with("#[rush(required)]"), "{src}");
        // The derived tests leave the optional key out: no payload names a parent.
        let tests = derived_tests_source(
            "Order",
            &fields,
            "pos",
            IdKind::Uuid,
            OwnerSignIn::PrimedSession,
        );
        assert!(!tests.contains("customer_id"), "{tests}");
        // The advice for `?` on another type names the references spelling.
        let err = parse_field("n:float?").unwrap_err();
        assert!(err.contains("references?"), "{err}");
        // An owner always has a value.
        let err = parse_field("user:references?{actor}").unwrap_err();
        assert!(err.contains("owner column always has a value"), "{err}");
    }

    #[test]
    fn scoped_unique_keeps_the_value_writable_and_indexes_the_pair_only() {
        let fields = parse_fields(&[
            "slot:int{required,unique(scope=room)}".into(),
            "room:string".into(),
        ])
        .unwrap();
        let model = resource_source("Reservation", &fields, IdKind::Uuid);
        assert!(model.contains("#[unique(room, slot)]\npub struct Reservation"));
        assert!(!model.contains("#[unique]") && !model.contains("unique(scope"));
        assert!(field_is_form_input(&fields[0]) && field_is_required(&fields[0]));

        let owner = parse_fields(&[
            "user:references{actor}".into(),
            "sample:string{unique(scope = user_id)}".into(),
        ])
        .unwrap();
        let model = resource_source("Reading", &owner, IdKind::I64);
        assert!(model.contains("#[unique(user_id, sample)]"));
        assert!(!model.contains("#[index]"));
    }

    #[test]
    fn scoped_unique_refuses_invalid_pairs_before_writing_files() {
        for (first, second) in [
            ("room:string", "slot:int{unique(scope=unknown)}"),
            ("room:string", "slot:int{unique(scope=slot)}"),
            ("room:string", "slot:int{unique(scope=room),unique}"),
            ("room:string", "slot:int{unique,unique(scope=room)}"),
            ("room:string", "slot:int{sequence,unique(scope=room)}"),
            ("room:string", "slot:int{unique(other=room)}"),
            ("room:string", "slot:int{unique(scope=room!)}"),
            ("room:string?", "slot:int{unique(scope=room)}"),
            ("room:string", "slot:int?{unique(scope=room)}"),
            ("room:numeric", "slot:int{unique(scope=room)}"),
            ("room:string", "slot:float{unique(scope=room)}"),
            (
                "room:string{unique(scope=slot)}",
                "slot:int{unique(scope=room)}",
            ),
        ] {
            assert!(
                parse_fields(&[first.into(), second.into()]).is_err(),
                "{first} {second}"
            );
        }
    }

    /// R5-12: `sequence` and `sequence(scope=col)` are inline constraints.
    #[test]
    fn a_sequence_constraint_emits_the_attribute_and_its_unique_index() {
        let plain = parse_fields_for(&["number:int{sequence}".into()], IdKind::Uuid).unwrap();
        let src = resource_source("Ticket", &plain, IdKind::Uuid);
        assert!(
            src.contains("#[unique]\n    #[rush(sequence)]\n    pub number: i64,"),
            "{src}"
        );
        assert!(!field_is_form_input(&plain[0]));
        assert!(!field_is_required(&plain[0]));

        let scoped = parse_fields_for(
            &[
                "user:references{actor}".into(),
                "number:int{sequence(scope=user_id)}".into(),
            ],
            IdKind::Uuid,
        )
        .unwrap();
        check_sequence_scopes(&scoped, false).unwrap();
        let src = resource_source("Order", &scoped, IdKind::Uuid);
        assert!(
            src.contains("#[unique(user_id, number)]\npub struct Order"),
            "{src}"
        );
        assert!(
            src.contains("#[rush(sequence(scope = user_id))]\n    pub number: i64,"),
            "{src}"
        );
        // The pair index covers the scope: no second index on `user_id`.
        assert!(
            src.contains("    #[rush(actor)]\n    pub user_id: ")
                && !src.contains("#[index]\n    #[rush(actor)]"),
            "{src}"
        );
        // A `readonly` scope has no value on a generated create: refused, with the way out.
        let readonly = parse_fields_for(
            &[
                "shop:references{readonly}".into(),
                "number:int{sequence(scope=shop_id)}".into(),
            ],
            IdKind::Uuid,
        )
        .unwrap();
        let err = check_sequence_scopes(&readonly, false).unwrap_err();
        assert!(err.contains("`readonly` scope has no value"), "{err}");
        assert!(err.contains("#[unique(shop_id, number)]"), "{err}");
        // The scope must be server-set: a plain reference is writable.
        let writable = parse_fields_for(
            &[
                "shop:references".into(),
                "number:int{sequence(scope=shop_id)}".into(),
            ],
            IdKind::Uuid,
        )
        .unwrap();
        let err = check_sequence_scopes(&writable, false).unwrap_err();
        // The advice works: the owner is a user, a shop is a parent (never `shop:references{actor}`,
        // which would stamp a user id into a key to the shops).
        assert!(
            err.contains("`user:references{actor}` with `scope=user_id`"),
            "{err}"
        );
        assert!(err.contains("`--nested shop:references`"), "{err}");
        assert!(!err.contains("shop:references{actor}"), "{err}");
        check_sequence_scopes(&writable, true).unwrap();
        let missing = parse_fields_for(
            &["number:int{sequence(scope=shop_id)}".into()],
            IdKind::Uuid,
        )
        .unwrap();
        assert!(
            check_sequence_scopes(&missing, false)
                .unwrap_err()
                .contains("names no field")
        );

        for (token, needle) in [
            ("n:string{sequence}", "integer field"),
            ("n:int{sequence,readonly}", "implies `readonly`"),
            ("n:int{sequence,required}", "no client sends"),
            ("n:int{sequence(scope=shop_id),unique}", "repeat the number"),
            ("n:int{sequence(scope)}", "takes only `scope=column`"),
            ("n:int{sequence(scope=)}", "not a column name"),
            ("n:int{sequence,sequence}", "duplicate"),
        ] {
            let err = parse_field(token).unwrap_err();
            assert!(err.contains(needle), "{token}: {err}");
        }
    }

    #[test]
    fn parse_fields_rejects_id_and_duplicates() {
        // The generator emits the `id` primary key itself — declaring it again would
        // generate a struct with two `id` fields (E0124), found only at cargo check.
        let err = parse_fields(&["id:int".into()]).unwrap_err();
        assert!(err.contains("primary key"), "got: {err}");
        assert!(err.contains("#[key] #[auto]"), "got: {err}");
        assert!(parse_fields(&["title:string".into(), "id".into()]).is_err());
        // Duplicate names, whatever their types.
        let err = parse_fields(&["title:string".into(), "title:int".into()]).unwrap_err();
        assert!(err.contains("duplicate field \"title\""), "got: {err}");
        assert!(err.contains("E0124"), "got: {err}");
        // A references field emits TWO struct fields (the `post_id` FK column and
        // the `post` relation field) — either colliding is refused.
        let err = parse_fields(&["post_id:int".into(), "post:references".into()]).unwrap_err();
        assert!(err.contains("duplicate field \"post_id\""), "got: {err}");
        let err = parse_fields(&["post:string".into(), "post:references".into()]).unwrap_err();
        assert!(err.contains("duplicate field \"post\""), "got: {err}");
        assert!(err.contains("relation field"), "got: {err}");
        // Distinct names still parse.
        assert!(parse_fields(&["title:string".into(), "body:text".into()]).is_ok());
    }

    #[test]
    fn parse_field_rejects_dead_constraint_combos() {
        // A validation constraint on a field excluded from the validated input
        // surface would compile clean and validate nothing — the derive rejects the
        // combination, so `gen` must never emit it.
        let err = parse_field("password_hash:string{private,required}").unwrap_err();
        assert!(err.contains("validates nothing"), "got: {err}");
        assert!(err.contains("Changeset::put"), "got: {err}");
        // Order-independent: the whole `{…}` block is checked after parsing.
        let err = parse_field("secret:string{required,private}").unwrap_err();
        assert!(err.contains("validates nothing"), "got: {err}");
        assert!(parse_field("bio:text{private,min_length=3}").is_err());
        assert!(parse_field("bio:text{private,max_length=80}").is_err());
        // The actor owner column is stamped server-side, never validated input.
        let err = parse_field("author_id:int{actor,min=1}").unwrap_err();
        assert!(err.contains("validates nothing"), "got: {err}");
        assert!(err.contains("stamps the owner"), "got: {err}");
        assert!(parse_field("owner_id:int{actor,required}").is_err());
        assert!(parse_field("user:references{actor,required}").is_err());
        // The markers alone stay fine.
        assert!(parse_field("bio:text{private}").is_ok());
        assert!(parse_field("author_id:int{actor}").is_ok());
    }

    #[test]
    fn text_fields_render_textareas_and_strings_stay_inputs() {
        // `text` is body-sized prose: the parsed spec tracks the alias…
        assert!(parse_field("body:text").unwrap().textarea);
        assert!(!parse_field("title:string").unwrap().textarea);
        assert!(!parse_field("notes").unwrap().textarea); // bare name = string
        // …and the model says so (`#[rush(textarea)]`), which is what `form_for` reads.
        let fields = parse_fields(&["title:string".into(), "body:text".into()]).unwrap();
        let src = resource_source("Post", &fields, IdKind::I64);
        assert!(
            src.contains("#[rush(required, textarea)]\n    pub body: String"),
            "{src}"
        );
        assert!(
            src.contains("#[rush(required)]\n    pub title: String"),
            "{src}"
        );
        // A private `text` column is not a form input: no dead `textarea` on it.
        let fields = parse_fields(&["bio:text{private}".into()]).unwrap();
        let src = resource_source("User", &fields, IdKind::I64);
        assert!(
            src.contains("#[rush(private)]\n    pub bio: Option<String>"),
            "{src}"
        );
    }

    #[test]
    fn show_page_emits_the_delete_form() {
        let fields = parse_fields(&["title:string".into()]).unwrap();
        let src = controller_source("Post", &fields, IdKind::I64);
        // The canonical `_method` override example: a CSRF-carrying POST form with
        // method("delete"), targeting the record's path.
        assert!(
            src.contains(".form(&path!(\"/posts/{id}\", record.id))"),
            "{src}"
        );
        assert!(src.contains(".method(\"delete\")"), "{src}");
        assert!(src.contains("delete_form => delete_form"), "{src}");
        // The show template renders it (a `SafeHtml` template value → plain {{ … }}).
        let templates = resource_templates("Post", &fields);
        let show = &templates
            .iter()
            .find(|(p, _)| p == "templates/posts_show.html")
            .unwrap()
            .1;
        assert!(show.contains("{{ delete_form }}"), "{show}");
    }

    #[test]
    fn generated_contexts_carry_titles() {
        // Every page_template context names a title — an omitted key renders an
        // empty <title></title> under the lenient engine.
        let fields = parse_fields(&["title:string".into()]).unwrap();
        let src = controller_source("Post", &fields, IdKind::I64);
        assert!(src.contains("title => \"Posts\""), "{src}");
        assert!(src.contains("records => records"), "{src}");
        assert!(
            src.contains("title => format!(\"Post #{}\", record.id)"),
            "{src}"
        );
        assert!(src.contains("title => \"New Post\""), "{src}");
        assert!(src.contains("title => \"Edit Post\""), "{src}");
    }

    #[test]
    fn actor_resource_tests_use_the_shared_app_and_keep_the_prelude_only_for_uuids() {
        // A PostgreSQL app drops `Config` and, for plain CRUD tests, the prelude with it;
        // an actor resource's `app()` / `sign_in` still name `Router`, `AppState`, `Uuid`.
        for (field, id) in [
            ("author_id:int{actor}", IdKind::I64),
            ("owner:uuid{actor}", IdKind::Uuid),
        ] {
            let fields = parse_fields(&["title:string".into(), field.into()]).unwrap();
            let src = common_tests(&resource_tests_source("Note", &fields, "my_app", id));
            // A uuid owner signs in with `Uuid::from_u128`: the prelude stays for that alone.
            assert_eq!(
                src.contains("use onrush::prelude::*;"),
                src.contains("Uuid::"),
                "{src}"
            );
            assert!(src.contains("use common::app;"), "{src}");
            assert!(!src.contains("build_app("), "{src}");
        }
        let plain = parse_fields(&["title:string".into()]).unwrap();
        let src = common_tests(&resource_tests_source(
            "Note",
            &plain,
            "my_app",
            IdKind::I64,
        ));
        assert!(!src.contains("use onrush::prelude::*;"), "{src}");
    }

    #[test]
    fn actor_resource_tests_log_in_as_the_owner() {
        // An actor-owned resource 401s anonymous requests; the generated client
        // must sign in, with a key of the owner column's type.
        let i64_fields =
            parse_fields(&["title:string".into(), "author_id:int{actor}".into()]).unwrap();
        let src = resource_tests_source("Note", &i64_fields, "my_app", IdKind::I64);
        assert!(src.contains("client.log_in(i64::from(n));"), "{src}");
        assert!(src.contains("sign_in(&client, 1);"), "{src}");
        assert!(!src.contains("Uuid::from_u128"), "{src}");
        // The comment says what the primed session is not, and what to do after `gen auth`.
        assert!(src.contains("no account stands behind it"), "{src}");
        assert!(src.contains("`log_in_new` sign-in"), "{src}");
        // The cross-owner isolation test: two clients on one app, 404 for the second.
        assert!(
            src.contains("async fn another_owner_cannot_see_or_change_it()"),
            "{src}"
        );
        assert!(
            src.contains("intruder.get(\"/notes/1/edit\").await.assert_status(404);"),
            "{src}"
        );
        assert!(
            src.contains(".submit(\"put\", \"/notes/1\", &updated_params())"),
            "{src}"
        );
        assert!(
            src.contains(".submit(\"delete\", \"/notes/1\", &[])"),
            "{src}"
        );

        let uuid_fields =
            parse_fields(&["title:string".into(), "owner:uuid{actor}".into()]).unwrap();
        let src = resource_tests_source("Note", &uuid_fields, "my_app", IdKind::Uuid);
        assert!(
            src.contains("client.log_in(Uuid::from_u128(u128::from(n)));"),
            "{src}"
        );
        assert!(
            src.contains("intruder.get(&format!(\"{show}/edit\")).await.assert_status(404);"),
            "{src}"
        );

        // Once the app checks sessions against real accounts, a primed session is a 401:
        // the tests register an owner through the auth flow instead.
        let src = resource_tests_source_with_sign_in(
            "Note",
            &uuid_fields,
            "my_app",
            IdKind::Uuid,
            OwnerSignIn::Registered,
        );
        // The account is made in code, so the test works when `/register` is closed (R4-21).
        assert!(!src.contains("/register"), "{src}");
        assert!(src.contains(".log_in_new("), "{src}");
        // A controller test file imports no prelude: the helper names the changeset in full.
        assert!(
            src.contains("onrush::prelude::Changeset::<User>::new()"),
            "{src}"
        );
        assert!(
            src.contains("type User = my_app::resources::user::User;"),
            "{src}"
        );
        assert!(!src.contains("client.log_in("), "{src}");
        // The second owner registers under a second email, on the same app.
        assert!(src.contains("owner{n}@example.test"), "{src}");
        assert!(src.contains("sign_in(&intruder, 2).await;"), "{src}");

        // Not actor-owned: no login (the tests exercise the anonymous surface) and no
        // second owner; the boot helper stays the single `client()`.
        let plain = parse_fields(&["title:string".into()]).unwrap();
        let src = resource_tests_source("Note", &plain, "my_app", IdKind::Uuid);
        assert!(
            !src.contains("log_in") && !src.contains("another_owner"),
            "{src}"
        );
        assert!(
            !src.contains("fn app()") && !src.contains("sign_in"),
            "{src}"
        );
    }

    #[test]
    fn a_resource_with_no_writable_field_tests_the_refused_update_not_a_dead_helper() {
        // Every column is set by the server: a client has nothing to edit.
        let fields = vec![
            parse_field("number:int{sequence}").unwrap(),
            parse_field("note:string{readonly}").unwrap(),
        ];
        for derived in [true, false] {
            let src = if derived {
                derived_tests_source(
                    "Ticket",
                    &fields,
                    "app",
                    IdKind::Uuid,
                    OwnerSignIn::PrimedSession,
                )
            } else {
                resource_tests_source("Ticket", &fields, "app", IdKind::Uuid)
            };
            // No owner column: a form cannot create it either, so the round trip gives way.
            assert!(!src.contains("updated_params"), "{src}");
            assert!(
                src.contains("a_form_cannot_create_it_because_nothing_is_writable"),
                "{src}"
            );
            assert!(!src.contains("async fn crud_round_trip"), "{src}");
            assert!(
                src.contains("assert_text_contains(\"no changes to apply\")"),
                "{src}"
            );
        }
        // A column with a `default` is a change of the create, so the round trip stays and its
        // update is refused.
        let defaulted = vec![
            parse_field("number:int{sequence}").unwrap(),
            parse_field("status:string{readonly,default=open}").unwrap(),
        ];
        let src = derived_tests_source(
            "Ticket",
            &defaulted,
            "app",
            IdKind::Uuid,
            OwnerSignIn::PrimedSession,
        );
        assert!(!src.contains("updated_params()"), "{src}");
        assert!(src.contains("async fn crud_round_trip"), "{src}");
        // The update step asserts the refusal, not a redirect.
        assert!(
            src.contains(
                "let resp = client.submit(\"put\", &show, &[]).await;\n    resp.assert_status(422);"
            ),
            "{src}"
        );
        assert!(src.contains("no changes to apply"), "{src}");
        // The `--json` tests: an empty create is the same 422, so the round trip asserts it
        // and there is no other-owner test (it would need a record). A `default` keeps the 201.
        let mut owned = fields.clone();
        owned.push(parse_field("owner:uuid{actor}").unwrap());
        for f in [&fields, &owned] {
            let api = json_resource_tests_source("Ticket", f, "app", OwnerSignIn::PrimedSession);
            assert!(nothing_to_create(f));
            assert!(api.contains("resp.assert_status(422);"), "{api}");
            assert!(api.contains("no changes to apply"), "{api}");
            assert!(!api.contains("assert_status(201)"), "{api}");
            assert!(
                !api.contains("another_owner_cannot_see_or_change_it"),
                "{api}"
            );
        }
        assert!(!nothing_to_create(&defaulted));
        let api =
            json_resource_tests_source("Ticket", &defaulted, "app", OwnerSignIn::PrimedSession);
        assert!(api.contains("resp.assert_status(201);"), "{api}");
        assert!(!api.contains("no changes to apply"), "{api}");
        // A resource with a writable field keeps the round trip and its helper.
        let writable = vec![parse_field("title:string").unwrap()];
        let src = resource_tests_source("Post", &writable, "app", IdKind::Uuid);
        assert!(src.contains("fn updated_params()"), "{src}");
        assert!(!src.contains("no changes to apply"), "{src}");
    }

    #[test]
    fn resource_tests_drive_the_crud_flow() {
        let fields = parse_fields(&[
            "title:string{required,max_length=100}".into(),
            "body:text".into(),
            "published:bool".into(),
        ])
        .unwrap();
        let src = common_tests(&resource_tests_source(
            "Post",
            &fields,
            "my_app",
            IdKind::I64,
        ));
        // The tests boot the app through the shared helper (`tests/common/mod.rs`); the raw
        // generator output still carries its own copy that `for_database` replaces.
        assert!(
            src.contains("use common::signed_in_client as client;"),
            "{src}"
        );
        assert!(!src.contains("build_app("), "{src}");
        assert!(
            resource_tests_source("Post", &fields, "my_app", IdKind::Uuid)
                .contains("my_app::build_app(Config::for_test())")
        );
        // A valid payload synthesized from the fields (bools submit true).
        assert!(src.contains("(\"title\", \"Test title\")"), "{src}");
        assert!(src.contains("(\"body\", \"Test body\")"), "{src}");
        assert!(src.contains("(\"published\", \"true\")"), "{src}");
        // The failing payload: required fields left blank re-render the form.
        assert!(
            src.contains("async fn create_with_invalid_params_re_renders_the_form()"),
            "{src}"
        );
        assert!(src.contains("can't be blank"), "{src}");
        // The round trip: create → show → update → delete → 404.
        assert!(src.contains(".assert_redirect(\"/posts/1\")"), "{src}");
        assert!(
            src.contains(".assert_text_contains(\"Test title\")"),
            "{src}"
        );
        assert!(
            src.contains(".submit(\"put\", \"/posts/1\", &updated_params())"),
            "{src}"
        );
        assert!(
            src.contains(".assert_text_contains(\"Edited title\")"),
            "{src}"
        );
        assert!(
            src.contains(".submit(\"delete\", \"/posts/1\", &[])"),
            "{src}"
        );
        assert!(src.contains(".assert_redirect(\"/posts\")"), "{src}");
        assert!(src.contains("assert_status(404)"), "{src}");
        // Update submits every field, like a browser form (updates themselves are
        // partial — an omitted required field keeps its value).
        assert!(src.contains("(\"body\", \"Edited body\")"), "{src}");
        // An FK holds a placeholder that the key of a parent row, created first, replaces:
        // the database holds a `FOREIGN KEY` (ADR 0021).
        let fields = parse_fields(&["body:text".into(), "post:references".into()]).unwrap();
        let src = resource_tests_source("Comment", &fields, "my_app", IdKind::I64);
        assert!(src.contains("(\"post_id\", \"1\")"), "{src}");
        assert!(
            src.contains("`with_parents` swaps in the key of a parent row"),
            "{src}"
        );
        assert!(
            src.contains("onrush_test::create_sample::<my_app::resources::post::Post>("),
            "{src}"
        );
        assert!(
            src.contains("&as_pairs(&with_parents(updated_params(), &parents))"),
            "{src}"
        );
    }

    #[test]
    fn resource_tests_payloads_respect_constraints() {
        // Values are synthesized within the declared bounds…
        let f = parse_field("title:string{required,min_length=15,max_length=18}").unwrap();
        let create = sample_value(&f, false);
        let edited = sample_value(&f, true);
        for v in [&create, &edited] {
            assert!(v.len() >= 15 && v.len() <= 18, "out of bounds: {v}");
        }
        assert_ne!(create, edited);
        let f = parse_field("rating:int{min=3,max=5}").unwrap();
        assert_eq!(sample_value(&f, false), "3");
        assert_eq!(sample_value(&f, true), "4");
        // …and an FK submits the first row of the fresh test database.
        let f = parse_field("post:references").unwrap();
        assert_eq!(sample_value(&f, false), "1");

        // The failing case violates exactly one constraint and predicts its message.
        let fields = parse_fields(&["title:string".into()]).unwrap();
        let case = failing_case(&fields).unwrap();
        assert!(case.payload.is_empty());
        assert_eq!(case.message, "can't be blank");
        // No required field → the first violable bound is used instead.
        let fields = parse_fields(&["subtitle:string{max_length=8}".into()]).unwrap();
        let case = failing_case(&fields).unwrap();
        assert_eq!(case.payload, vec![("subtitle".to_string(), "a".repeat(9))]);
        assert_eq!(case.message, "should be at most 8 character(s)");
        // Nothing violable (a bare bool) → no failing-validation test at all.
        let fields = parse_fields(&["done:bool".into()]).unwrap();
        assert!(failing_case(&fields).is_none());
        let src = resource_tests_source("task", &fields, "my_app", IdKind::I64);
        assert!(!src.contains("create_with_invalid_params"), "{src}");
        assert!(src.contains("No failing-validation test"), "{src}");
    }

    #[test]
    fn resource_source_emits_fk_and_belongs_to_for_references() {
        let fields = parse_fields(&["body:text".into(), "post:references".into()]).unwrap();
        let src = resource_source("Comment", &fields, IdKind::I64);
        // The parent type is imported from its resource module.
        assert!(src.contains("use crate::resources::post::Post;"), "{src}");
        // The FK column: indexed (required by the parent's #[has_many]), but NOT
        // `required` — the blessed pattern sets the FK server-side with
        // `Changeset::put` after fetch_or_404, and an eager `required` would 422
        // the very request that sets it (the blog's Comment omits it too).
        assert!(src.contains("    #[index]\n    pub post_id: i64,"), "{src}");
        assert!(!src.contains("#[rush(required)]\n    pub post_id"), "{src}");
        // Ordinary fields keep the default `required`.
        assert!(
            src.contains("#[rush(required, textarea)]\n    pub body: String"),
            "{src}"
        );
        // The Toasty relation field, lazy by default.
        assert!(
            src.contains(
                "    #[belongs_to(key = post_id, references = id)]\n    pub post: BelongsTo<Post>,"
            ),
            "{src}"
        );
        // Explicit constraints still apply to the FK column.
        let fields = parse_fields(&["user:references{actor}".into()]).unwrap();
        let src = resource_source("Comment", &fields, IdKind::I64);
        assert!(
            src.contains("#[rush(actor)]\n    pub user_id: i64,"),
            "{src}"
        );
        assert!(!src.contains("#[rush(required)]"));
    }

    #[test]
    fn controller_source_for_references_links_the_parent_and_notes_scoping() {
        let fields = parse_fields(&["body:text".into(), "post:references".into()]).unwrap();
        let src = controller_source("Comment", &fields, IdKind::I64);
        // The form renders the FK as a number input (errors included).
        assert!(src.contains("Field::number(Comment::POST_ID)"), "{src}");
        // The show *template* links the FK to the parent, not a bare number.
        let templates = resource_templates("Comment", &fields);
        let show = &templates
            .iter()
            .find(|(p, _)| p == "templates/comments_show.html")
            .unwrap()
            .1;
        assert!(
            show.contains(r#"href='{{ path("/posts/{id}", record.post_id) }}'"#),
            "{show}"
        );
        // The index carries the parent-scoping snippet (the Controller trait's index
        // signature has no query-string extractor, so scoping lives on the parent's
        // show page — documented in the generated code itself).
        assert!(src.contains("Comment::POST_ID.eq(id)"), "{src}");
        assert!(src.contains("Parent-scoped listing (post)"), "{src}");
        // No reference → no scoping note.
        let plain = controller_source(
            "Post",
            &parse_fields(&["title:string".into()]).unwrap(),
            IdKind::I64,
        );
        assert!(!plain.contains("Parent-scoped listing"));
    }

    #[test]
    fn controller_names_are_pluralized() {
        assert_eq!(controller_name("Post"), "PostsController");
        assert_eq!(controller_name("category"), "CategoriesController");
        assert_eq!(controller_name("BlogPost"), "BlogPostsController");
        assert_eq!(controller_name("person"), "PeopleController");
    }

    #[test]
    fn resource_source_uses_the_derive() {
        let fields = parse_fields(&["title:string".into(), "published:bool".into()]).unwrap();
        let src = resource_source("Post", &fields, IdKind::I64);
        // The derive path: Resource alongside the Toasty model, Clone only — the
        // derive itself owns Debug/Serialize (adding them is an E0119).
        // Exactly this derive list — Debug/Serialize must never be added (E0119).
        assert!(src.contains("#[onrush::resource]\npub struct Post"));
        assert!(!src.contains("derive(Debug"));
        assert!(!src.contains("derive(Serialize"));
        assert!(src.contains("pub struct Post"));
        assert!(src.contains("#[key]"));
        assert!(src.contains("#[rush(required)]\n    pub title: String"));
        // Bools carry no `required` — an unchecked checkbox submits nothing, which
        // must mean `false`, not a validation error.
        assert!(src.contains("    pub published: bool"));
        assert!(!src.contains("#[rush(required)]\n    pub published"));
    }

    #[test]
    fn resource_source_emits_explicit_constraints() {
        let fields = parse_fields(&[
            "title:string{required,max_length=100}".into(),
            "body:text".into(),
            "published:bool".into(),
        ])
        .unwrap();
        let src = resource_source("Post", &fields, IdKind::I64);
        // Explicit constraints replace the default `required`, in declaration order
        // and in the documented `#[rush(...)]` spelling.
        assert!(src.contains("#[rush(required, max_length = 100)]\n    pub title: String"));
        // Fields without a `{…}` block keep the defaults (plus `textarea` for `text`).
        assert!(src.contains("#[rush(required, textarea)]\n    pub body: String"));
        assert!(!src.contains("#[rush(required)]\n    pub published"));
    }

    #[test]
    fn resource_source_explicit_constraints_can_drop_required() {
        // `{max_length=80}` *replaces* the default — no `required` sneaks back in.
        let fields = parse_fields(&["subtitle:string{max_length=80}".into()]).unwrap();
        let src = resource_source("Post", &fields, IdKind::I64);
        assert!(src.contains("#[rush(max_length = 80)]\n    pub subtitle: String"));
        assert!(!src.contains("#[rush(required)]"));
        // A private text field gets exactly the private marker.
        let fields = parse_fields(&["bio:text{private}".into()]).unwrap();
        let src = resource_source("User", &fields, IdKind::I64);
        assert!(src.contains("#[rush(private)]\n    pub bio: Option<String>"));
        // `{}` keeps the default behavior.
        let fields = parse_fields(&["title:string{}".into()]).unwrap();
        let src = resource_source("Post", &fields, IdKind::I64);
        assert!(src.contains("#[rush(required)]\n    pub title: String"));
    }

    #[test]
    fn controller_source_references_resource() {
        let fields = parse_fields(&["title:string".into(), "published:bool".into()]).unwrap();
        let src = controller_source("Post", &fields, IdKind::I64);
        // Pluralized, Rails/Phoenix-style controller name.
        assert!(src.contains("pub struct PostsController"));
        assert!(src.contains("impl Controller for PostsController"));
        assert!(src.contains("\"/posts\""));
        assert!(src.contains("use crate::resources::post::Post"));
        assert!(src.contains("let record: Post = conn.record().await?;"));
        assert!(src.contains("conn.input_or(\"page\", 1)"));
        assert!(src.contains("conn.render_invalid(\"posts_form.html\""));
        assert!(!src.contains("render_status"));
        // Full CRUD off the one `Conn` parameter, with validation re-render.
        assert!(src.contains("async fn show(conn: Conn)"));
        assert!(src.contains("conn.id()?"));
        assert!(!src.contains("State<AppState>"));
        assert!(src.contains("Flash::Success"));
        assert!(!src.contains("other.into()"));
        assert!(!src.contains("params.0"));
        assert!(src.contains("Err(Error::Validation(errors))"));
        // The form is derived from the model; the errors reach every field through `.errors`.
        assert!(src.contains("conn.form_for::<Post>("));
        assert!(src.contains(".errors(&errors)"));
        // Pages render through the conn's template helper, not maud `page(html!{…})`.
        assert!(src.contains("conn.render(\"posts_index.html\""));
        assert!(src.contains("conn.render(\"posts_show.html\""));
        assert!(src.contains("conn.render(\"posts_form.html\""));
        assert!(!src.contains("html!"));
        // The whole `Page` goes to the template — no row-by-row re-projection.
        assert!(src.contains("records => records"));
        assert!(!src.contains("Vec<minijinja::Value>"));
        // The index links by the first string field, not the bare id — a template
        // field name now, since the record serializes itself.
        assert!(
            resource_templates("Post", &fields)
                .iter()
                .any(|(p, s)| p.ends_with("posts_index.html") && s.contains("{{ record.title }}"))
        );
        // The scaffold/controller idiom: no redundant `.into_response()`.
        assert!(!src.contains(".into_response()"));
    }

    #[test]
    fn controller_source_falls_back_to_id_link_and_pluralizes_headings() {
        let fields = parse_fields(&["done:bool".into()]).unwrap();
        let src = controller_source("category", &fields, IdKind::I64);
        // No string field → the index template links by id.
        assert!(
            resource_templates("category", &fields)
                .iter()
                .any(|(p, s)| p.ends_with("categories_index.html")
                    && s.contains("{{ record.id }}</a>"))
        );
        assert!(!src.contains("Categorys"));
        assert!(src.contains("\"/categories\""));
        assert!(src.contains("CategoriesController"));
        // Headings come from the real pluralizer ("Categories", never "Categorys"),
        // and live in the generated index template.
        let templates = resource_templates("category", &fields);
        let index = &templates
            .iter()
            .find(|(p, _)| p == "templates/categories_index.html")
            .unwrap()
            .1;
        assert!(index.contains("<h1>Categories</h1>"), "{index}");
        assert!(!index.contains("Categorys"));
    }

    #[test]
    fn migration_files_are_timestamped_paired_and_validated() {
        let files = migration_files(
            "add_subtitle",
            "20260610120000",
            Some("postgres"),
            "migrations",
        )
        .unwrap();
        let [(path, contents), (down_path, down)] = files.as_slice() else {
            panic!("expected an up + down pair, got {files:?}");
        };
        assert_eq!(path, "migrations/20260610120000_add_subtitle.sql");
        assert_eq!(down_path, "migrations/20260610120000_add_subtitle.down.sql");
        // Headers only — every line is a comment, so applying either file untouched
        // executes nothing.
        for text in [contents, down] {
            assert!(text.lines().all(|l| l.is_empty() || l.starts_with("--")));
        }
        assert!(contents.contains("rush db migrate"));
        // R10-s1: `rush db` only, no second spelling.
        assert!(!contents.contains("cargo run"), "{contents}");
        // The up file names its dialect, so a baseline for a second dialect can tell.
        assert!(contents.contains("-- dialect: postgres"), "{contents}");
        assert!(!down.contains("-- dialect:"), "{down}");
        let plain = migration_files("x", "20260610120000", None, "migrations/postgres").unwrap();
        assert_eq!(plain[0].0, "migrations/postgres/20260610120000_x.sql");
        assert!(!plain[0].1.contains("-- dialect:"));
        // The down stub is marked irreversible until a human writes the reverse —
        // `rush db rollback` refuses the version while the marker is present.
        assert!(down.contains("-- irreversible:"), "{down}");
        assert!(down.contains("rush db rollback"), "{down}");
        // Names that would break filename ordering (or escape the directory) refuse.
        for bad in ["", "Add Subtitle", "../evil"] {
            assert!(migration_files(bad, "20260610120000", None, "migrations").is_err());
        }
    }

    #[test]
    fn tailwind_files_are_v4_css_first() {
        let files = tailwind_files();
        let map: std::collections::HashMap<_, _> = files.into_iter().collect();
        // v4 is CSS-first: no tailwind.config.js, no v3 @tailwind directives.
        assert!(!map.contains_key("tailwind.config.js"));
        assert!(map.contains_key("assets/tailwind.css"));
        assert!(map["assets/tailwind.css"].contains("@import \"tailwindcss\""));
        // Scan both the HTML templates (where classes now live) and inline-HTML Rust.
        assert!(map["assets/tailwind.css"].contains("@source \"../templates/**/*.html\""));
        assert!(map["assets/tailwind.css"].contains("@source \"../src/**/*.rs\""));
        assert!(!map["assets/tailwind.css"].contains("@tailwind"));
    }

    #[test]
    fn generate_resource_produces_resource_controller_tests_and_templates() {
        let fields = parse_fields(&["title:string".into()]).unwrap();
        let files = generate_resource("BlogPost", &fields, "my_app", IdKind::I64);
        let paths: Vec<_> = files.iter().map(|(p, _)| p.as_str()).collect();
        // The resource module, its controller, the end-to-end CRUD tests, and the
        // three page templates the controller renders.
        assert_eq!(paths.len(), 6);
        assert!(paths.contains(&"src/resources/blog_post.rs"));
        assert!(paths.contains(&"src/controllers/blog_post_controller.rs"));
        assert!(paths.contains(&"tests/blog_posts_crud.rs"));
        assert!(paths.contains(&"templates/blog_posts_index.html"));
        assert!(paths.contains(&"templates/blog_posts_show.html"));
        assert!(paths.contains(&"templates/blog_posts_form.html"));
        // Each page template extends the onrush layout.
        for (p, content) in &files {
            if p.ends_with(".html") {
                assert!(content.contains(r#"{% extends "onrush:layout" %}"#), "{p}");
            }
        }
    }

    #[test]
    fn generate_mcp_module_has_tool_and_routes() {
        let files = generate_mcp("acme");
        assert_eq!(files.len(), 1);
        let (path, content) = &files[0];
        assert_eq!(path, "src/mcp.rs");
        assert!(content.contains("Mcp::new(\"acme\")"));
        assert!(content.contains("#[mcp_tool(read_only, read)]"));
        assert!(content.contains("async fn echo"));
        assert!(content.contains("pub fn routes() -> Router<AppState>"));
        // The CRUD + OAuth hints are present for the developer to uncomment.
        assert!(content.contains(".resource::<MyResource>()"));
        assert!(content.contains("OAuth::builtin()"));
        // The mount hint must be the PolicyRouter shape the scaffold needs, not a bare merge.
        assert!(content.contains(
            "router.merge(PolicyRouter::independently_authenticated(crate::mcp::routes()))"
        ));
        assert!(!content.contains("merge(crate::mcp::routes())"));
        // PolicyRouter is not re-exported at the umbrella root; the hint must name a real path.
        assert!(!content.contains("use onrush::PolicyRouter"));
        assert!(content.contains("use onrush::web::PolicyRouter;"));
        assert!(!content.contains("browser_pipeline"));
        // No doubled braces leaked through: the body is now a template file, where
        // a `{` is just a `{` — this used to be the guard against a mis-escaped
        // `format!`, and it stays as the guard against re-introducing one.
        assert!(!content.contains("{{"));
        assert!(!content.contains("}}"));
    }

    #[test]
    fn scaffold_app_has_runnable_skeleton() {
        let files = scaffold_app("my_app", IdKind::Uuid, Database::Sqlite);
        let map: std::collections::HashMap<_, _> = files.into_iter().collect();
        assert!(map.contains_key("my_app/Cargo.toml"));
        let manifest = &map["my_app/Cargo.toml"];
        assert!(manifest.contains("name = \"my_app\""));
        assert!(manifest.contains("edition = \"2024\""));
        // Three binaries ship (the app + src/bin/seed.rs + src/bin/console.rs) —
        // without `default-run`, a bare `cargo run` fails with "could not determine
        // which binary to run".
        assert!(manifest.contains("default-run = \"my_app\""));
        let source = dependency_source();
        assert!(manifest.contains(&format!(
            "onrush = {{ {source}, features = [\"introspect\", \"dev-agent\"] }}"
        )));
        assert!(!manifest.contains("rush = \"0.1\""));
        // No parade of separate extension dependencies — commented out or otherwise.
        // The generators (`rush gen mcp`, `gen auth`, …) extend the features list on
        // the line above instead, so the only other onrush* entry is the dev-only
        // test harness.
        for extension in [
            "onrush-mcp",
            "onrush-json",
            "onrush-auth",
            "onrush-mailer",
            "onrush-jobs",
            "onrush-admin",
            "onrush-i18n",
            "onrush-introspect",
            "onrush-storage-cloud",
        ] {
            assert!(
                !manifest.contains(&format!("{extension} = ")),
                "{extension} should be a feature, not a dependency: {manifest}"
            );
        }
        // The feature names the comment advertises are the ones the umbrella declares.
        for feature in [
            "auth",
            "mailer",
            "jobs",
            "json",
            "mcp",
            "admin",
            "i18n",
            "introspect",
            "storage-cloud",
        ] {
            assert!(manifest.contains(feature), "{feature} unlisted: {manifest}");
        }
        // The derive resolves through the prelude (no direct toasty dep); views are
        // HTML templates, so the scaffold pulls in no maud either.
        assert!(!manifest.contains("\ntoasty"));
        assert!(!manifest.contains("maud"));
        // The welcome page ships as an HTML template that extends the onrush layout.
        assert!(map.contains_key("my_app/templates/home.html"));
        assert!(map["my_app/templates/home.html"].contains(r#"{% extends "onrush:layout" %}"#));
        // Error pages ship too, extending the same layout and using heading/message.
        for p in [
            "my_app/templates/errors/404.html",
            "my_app/templates/errors/default.html",
        ] {
            let body = map.get(p).unwrap_or_else(|| panic!("{p} missing"));
            assert!(body.contains(r#"{% extends "onrush:layout" %}"#), "{p}");
            assert!(
                body.contains("{{ heading }}") && body.contains("{{ message }}"),
                "{p}"
            );
        }
        // Tests are wired from day one.
        assert!(manifest.contains("[dev-dependencies]"));
        assert!(manifest.contains(&format!("onrush-test = {{ {source} }}")));
        assert!(map.contains_key("my_app/tests/web.rs"));
        assert!(map["my_app/tests/web.rs"].contains("BrowserServer::start"));
        assert!(map["my_app/tests/browser.mjs"].contains("ONRUSH_TEST_URL"));
        assert!(map["my_app/tests/web.rs"].contains("use common::client;"));
        let helper = &map["my_app/tests/common/mod.rs"];
        assert!(helper.contains("TestClient::from_final(router, state)"));
        assert!(helper.contains("my_app::build_app(test_config().await)"));
        // The CRUD-test story: `gen resource` emits tests/<table>_crud.rs, and the
        // scaffolded test file points there instead of carrying a bitrotting sketch.
        assert!(map["my_app/tests/web.rs"].contains("tests/posts_crud.rs"));
        // lib/main split: build_app is the single wiring point.
        assert!(map["my_app/src/lib.rs"].contains("pub async fn build_app"));
        // The repo builder registers every model by itself, so `rush gen resource`'s
        // printed wiring is one step (mount the controller) rather than two.
        assert!(map["my_app/src/lib.rs"].contains(".register_all()"));
        assert!(map["my_app/src/lib.rs"].contains("Onrush::new"));
        // Boot-time wiring is declared on the builder and applied by `startup()`, so
        // `build_app` hands back an already-booted app: the test harness (which never
        // calls `serve`) gets the same templates dir and the same preflights the
        // served app does, from the one code path.
        assert!(map["my_app/src/lib.rs"].contains(".templates(\"templates\")"));
        assert!(map["my_app/src/lib.rs"].contains(".startup()"));
        // …and therefore no bare process-global installer call.
        assert!(!map["my_app/src/lib.rs"].contains("templating::configure_dir"));
        assert!(map["my_app/src/lib.rs"].contains("LiveView for Counter"));
        // The home context names its title — an omitted key would render an empty
        // <title></title> under the lenient template engine.
        assert!(map["my_app/src/lib.rs"].contains("title => \"Home\""));
        assert!(map["my_app/src/lib.rs"].contains("pub mod resources;"));
        assert!(map["my_app/src/lib.rs"].contains("IntrospectServer"));
        // The scaffold and the generators model the same idiom: no `.into_response()`.
        assert!(!map["my_app/src/lib.rs"].contains(".into_response()"));
        assert!(map["my_app/src/main.rs"].contains("my_app::build_app(config)"));
        // The migrations hook: `cargo run -- db diff|migrate|status` works out of the
        // box (and `rush db diff` delegates to it). Exact emitted call + exit.
        assert!(
            map["my_app/src/main.rs"]
                .contains("onrush::orm::migrations::maybe_run_cli_with(|url| async move {")
        );
        assert!(map["my_app/src/main.rs"].contains("my_app::connect_repo(&url).await"));
        assert!(map["my_app/src/lib.rs"].contains(".pool(PoolOptions::from_env()?)"));
        assert!(map["my_app/src/main.rs"].contains("std::process::exit(code)"));
        // The hook runs before build_app (it must not sync or serve).
        let main = &map["my_app/src/main.rs"];
        assert!(
            main.find("maybe_run_cli").unwrap() < main.find("build_app(config)").unwrap(),
            "the db hook must run before the app is built"
        );
        // …and before the config: a `db` command needs no cookie secret.
        assert!(
            main.find("maybe_run_cli").unwrap() < main.find("app_config()").unwrap(),
            "the db hook must run before the config is read"
        );
        // The routes hook: `cargo run -- routes [--json]` works out of the box (and
        // `rush routes` delegates to it). It must run *after* build_app — building
        // the router is what populates the route registry — and before serve.
        assert!(main.contains("onrush::web::routes::maybe_run_cli()"));
        assert!(
            main.find("build_app(config)").unwrap()
                < main.find("onrush::web::routes::maybe_run_cli").unwrap(),
            "the routes hook must run after the app is built"
        );
        assert!(
            main.find("onrush::web::routes::maybe_run_cli").unwrap()
                < main.find("app.serve(router)").unwrap(),
            "the routes hook must run before serve"
        );
        // The AGENTS.md teaches the constraint syntax and the offline dumps.
        assert!(map["my_app/AGENTS.md"].contains("title:string{required,max_length=100}"));
        assert!(map["my_app/AGENTS.md"].contains(&constraint_keys_help()));
        assert!(map["my_app/AGENTS.md"].contains("cargo run -- routes"));
        assert!(map["my_app/AGENTS.md"].contains("cargo run -- schema"));
        // lib.rs has the one `prepare_schema` the generators and `rush db baseline` switch.
        assert!(map["my_app/src/lib.rs"].contains("pub async fn prepare_schema(repo: &Repo)"));
        assert!(map["my_app/src/lib.rs"].contains("repo.sync_schema().await // rush:schema-mode"));
        assert!(map["my_app/src/lib.rs"].contains("prepare_schema(&repo).await?;"));
        assert!(map["my_app/AGENTS.md"].contains("rush db baseline"));
        // AGENTS.md and README carry the migrations story.
        assert!(map["my_app/AGENTS.md"].contains("rush db diff"));
        assert!(map["my_app/AGENTS.md"].contains("rush db migrate"));
        assert!(map["my_app/AGENTS.md"].contains("schema_migrations"));
        assert!(map["my_app/README.md"].contains("## Migrations"));
        assert!(map["my_app/README.md"].contains("rush db migrate"));
        // AGENTS.md also carries the console story.
        assert!(map["my_app/AGENTS.md"].contains("## Console (human REPL)"));
        assert!(map["my_app/AGENTS.md"].contains("rush console"));
        assert!(map.contains_key("my_app/src/resources/mod.rs"));
        assert!(map.contains_key("my_app/src/controllers/mod.rs"));
        assert!(map.contains_key("my_app/.gitignore"));
        // The dev-data seed binary ships with every app: `rush seed` runs it.
        assert!(map.contains_key("my_app/src/bin/seed.rs"));
        let seed = &map["my_app/src/bin/seed.rs"];
        // It wires the repo the same way build_app does, prepares the schema, and shows
        // the create path — the three things `rush seed`'s contract promises.
        // One repo builder for the app, the seed and the console: a repo choice such as
        // `claims_from` is made once, in `connect_repo`.
        assert!(
            seed.contains("my_app::connect_configured_repo(&config)"),
            "{seed}"
        );
        assert!(!seed.contains("Repo::builder()"), "{seed}");
        let lib = &map["my_app/src/lib.rs"];
        assert!(
            lib.contains("pub async fn connect_repo(database_url: &str)"),
            "{lib}"
        );
        assert!(lib.contains("// rush:repo"), "{lib}");
        assert!(lib.contains("connect_repo(&config.database_url)"), "{lib}");
        // One config path and one zone for build_app, main, seed and console.
        assert!(lib.contains("pub fn app_config()"), "{lib}");
        assert!(lib.contains("pub fn configure(config: Config)"), "{lib}");
        assert!(lib.contains("// rush:config"), "{lib}");
        assert!(
            lib.contains("repo.use_time_zone(config.time_zone.clone())"),
            "{lib}"
        );
        assert!(map["my_app/src/main.rs"].contains("my_app::app_config()"));
        assert!(seed.contains("my_app::app_config()"), "{seed}");
        assert!(!seed.contains("Config::from_env()"), "{seed}");
        assert_eq!(lib.matches("Repo::builder()").count(), 1, "{lib}");
        assert!(
            seed.contains("my_app::prepare_schema(&repo).await?"),
            "{seed}"
        );
        assert!(seed.contains("repo.create::<Post>"), "{seed}");
        // Load-bearing, and the easiest line in the file to "tidy away": a bin target
        // that never names the app's lib crate doesn't link it, and `register_all()`
        // only sees registrations the linked code contributes — so without this the
        // seed would sync an empty schema and every `repo.create` would hit a missing
        // table. Same reason console.rs carries it.
        assert!(seed.contains("use my_app as _;"), "{seed}");
        // It's a real binary with its own runtime, and uses the umbrella prelude.
        assert!(seed.contains("#[tokio::main]"), "{seed}");
        assert!(
            seed.contains("async fn main() -> onrush::Result<()>"),
            "{seed}"
        );
        assert!(seed.contains("use onrush::prelude::*;"), "{seed}");
        // The scaffold idiom: no `.into_response()`.
        assert!(!seed.contains(".into_response()"), "{seed}");
        // The REPL binary ships with every app: `rush console` runs it.
        assert!(map.contains_key("my_app/src/bin/console.rs"));
        let console = &map["my_app/src/bin/console.rs"];
        // Same `register_all()` wiring as build_app and seed.rs, but console.rs needs
        // zero per-app editing at all (seed.rs still wants `repo.create` calls) — the
        // whole point of shipping this file unedited and useful.
        assert!(!console.contains("Repo::builder()"), "{console}");
        assert!(
            console.contains("my_app::connect_configured_repo(&config)"),
            "{console}"
        );
        assert!(!console.contains("sync_schema"), "{console}");
        assert!(console.contains("#[tokio::main]"), "{console}");
        assert!(
            console.contains("async fn main() -> onrush::Result<()>"),
            "{console}"
        );
        assert!(console.contains("use onrush::prelude::*;"), "{console}");
        assert!(!console.contains(".into_response()"), "{console}");
        // Agent tooling ships with every app.
        assert!(map.contains_key("my_app/AGENTS.md"));
        assert!(map.contains_key("my_app/.mcp.json"));
        assert!(map["my_app/.mcp.json"].contains("/_introspect/mcp"));
        // Containers ship with every app: a working Dockerfile (not just docs).
        assert!(map.contains_key("my_app/Dockerfile"));
        let dockerfile = &map["my_app/Dockerfile"];
        // The builder stage's Rust version must track rust-toolchain.toml (1.95.0),
        // or the image silently drifts from what CI/local dev actually builds.
        assert!(
            dockerfile.contains("FROM rust:1.95-bookworm AS builder"),
            "{dockerfile}"
        );
        assert!(
            dockerfile.contains("cargo build --release --bin my_app"),
            "{dockerfile}"
        );
        // Templates are loaded from disk at runtime (not embedded) — the runtime
        // stage must ship them or every page 500s in the container.
        assert!(
            dockerfile.contains("COPY --from=builder /app/templates ./templates"),
            "{dockerfile}"
        );
        assert!(
            dockerfile.contains("ENTRYPOINT [\"/usr/local/bin/my_app\"]"),
            "{dockerfile}"
        );
        // Reachable from outside the container by default.
        assert!(dockerfile.contains("ENV BIND_IP=0.0.0.0"), "{dockerfile}");
        assert!(
            dockerfile.contains("ENV RUSH_ENV=production"),
            "{dockerfile}"
        );
        // Non-root: the runtime stage must not serve as root.
        assert!(dockerfile.contains("USER rush"), "{dockerfile}");
        // The healthcheck needs a live route to hit — this is why build_app wires
        // `.observability()` into the scaffold's router (see below).
        assert!(
            dockerfile.contains("http://localhost:4321/health"),
            "{dockerfile}"
        );

        assert!(map.contains_key("my_app/.dockerignore"));
        assert!(map["my_app/.dockerignore"].contains("/target"));
        assert!(map["my_app/.dockerignore"].contains(".env"));
        assert!(map["my_app/.dockerignore"].contains("/storage"));
        assert!(map["my_app/.gitignore"].contains("/storage"));

        assert!(map.contains_key("my_app/docker-compose.yml"));
        let compose = &map["my_app/docker-compose.yml"];
        // Zero-config against the scaffold as generated: SQLite, no extra build args.
        assert!(compose.contains("build: ."), "{compose}");
        assert!(compose.contains("sqlite:/data/my_app.db"), "{compose}");
        assert!(compose.contains("SECRET_KEY_BASE:?"), "{compose}");
        assert!(compose.contains("RUSH_HOST: ${RUSH_HOST:?"), "{compose}");
        assert!(compose.contains("db-data:/data"), "{compose}");

        // `/health` (what the Dockerfile's HEALTHCHECK and any orchestrator probe)
        // must actually be mounted by the scaffold's own build_app, unconditionally
        // (a production container has no dev introspection routes to fall back on).
        assert!(map["my_app/src/lib.rs"].contains(".observability()"));

        // build_app serves `static/` (the vendored htmx lives there) so the
        // self-hosted default in `onrush_view::assets::Assets::default()` actually
        // resolves to a real file instead of a 404 — and the Dockerfile ships that
        // directory to the runtime stage, or the same script tag 404s in production.
        assert!(
            map["my_app/src/lib.rs"]
                .contains(r#".static_assets("/static", "static", app.config().environment)?"#)
        );
        assert!(dockerfile.contains("COPY static ./static"), "{dockerfile}");
        assert!(
            dockerfile.contains("COPY --from=builder /app/static ./static"),
            "{dockerfile}"
        );
    }

    /// The scaffolded `rush-assets.json` declaration for htmx must describe the
    /// exact bytes scaffolded at `static/vendor/htmx.min.js` — not a stale or
    /// hand-copied checksum — so `rush assets vendor` on a freshly generated app
    /// reports "up to date" (no network call) instead of failing with a checksum
    /// mismatch on the very first run. Exercises the real `vendor_asset` function,
    /// the same one `rush assets vendor` calls.
    #[test]
    fn scaffolded_htmx_vendor_declaration_matches_the_scaffolded_file() {
        let files = scaffold_app("my_app", IdKind::Uuid, Database::Sqlite);
        let map: std::collections::HashMap<_, _> = files.into_iter().collect();

        let manifest: crate::vendor::VendorFile =
            serde_json::from_str(&map["my_app/rush-assets.json"])
                .expect("rush-assets.json must be valid JSON matching VendorFile's shape");
        assert_eq!(manifest.asset.len(), 1);
        let asset = &manifest.asset[0];
        assert_eq!(asset.dest, "static/vendor/htmx.min.js");
        assert!(
            asset
                .url
                .contains(&format!("htmx.org@{}", onrush_view::htmx::HTMX_VERSION)),
            "declared URL must track HTMX_VERSION: {}",
            asset.url
        );

        let scaffolded_bytes = map["my_app/static/vendor/htmx.min.js"].as_bytes();

        // Write just the scaffolded file to a temp "app root" and vendor it — a
        // fetch closure that panics if called proves the checksum already matches
        // (no network needed), exactly the "up to date" path a real `rush assets
        // vendor` run takes on an untouched fresh scaffold.
        let root = std::env::temp_dir().join(format!(
            "onrush-scaffold-vendor-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("static/vendor")).unwrap();
        std::fs::write(root.join(&asset.dest), scaffolded_bytes).unwrap();

        let outcome =
            crate::vendor::vendor_asset(&root, asset, || panic!("fetch must not be called"))
                .expect("the scaffolded checksum must match the scaffolded file");
        assert_eq!(outcome, crate::vendor::VendorOutcome::AlreadyVerified);

        std::fs::remove_dir_all(&root).unwrap();
    }

    // --- id types: the `uuid` field type and FK inference -------------------------

    #[test]
    fn an_actor_column_of_the_wrong_kind_is_warned_about() {
        let parse = |tokens: &[&str], id| {
            let tokens: Vec<String> = tokens.iter().map(|t| t.to_string()).collect();
            parse_fields_for(&tokens, id).unwrap()
        };
        // An int owner column in an app whose users are uuid-keyed, and the reverse.
        let notes = actor_kind_notes(
            &parse(&["author_id:int{actor}"], IdKind::Uuid),
            IdKind::Uuid,
        );
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("`author_id` is i64") && notes[0].contains("key is Uuid"));
        let notes = actor_kind_notes(&parse(&["owner:uuid{actor}"], IdKind::I64), IdKind::I64);
        assert_eq!(notes.len(), 1, "{notes:?}");
        // The matching kind, or no actor column, is silent.
        assert!(
            actor_kind_notes(&parse(&["author_id:int{actor}"], IdKind::I64), IdKind::I64)
                .is_empty()
        );
        assert!(
            actor_kind_notes(&parse(&["owner:uuid{actor}"], IdKind::Uuid), IdKind::Uuid).is_empty()
        );
        assert!(actor_kind_notes(&parse(&["count:int"], IdKind::Uuid), IdKind::Uuid).is_empty());
    }

    fn resolved(tokens: &[&str], default: IdKind, parent: ParentKey) -> (Vec<Field>, Vec<String>) {
        let tokens: Vec<String> = tokens.iter().map(|t| t.to_string()).collect();
        let mut fields = parse_fields(&tokens).unwrap();
        let notes = resolve_reference_types(&mut fields, default, |_| parent.clone()).unwrap();
        (fields, notes)
    }

    #[test]
    fn a_reference_follows_its_parents_key_type() {
        for (default, parent, expected) in [
            (IdKind::I64, IdKind::I64, "i64"),
            (IdKind::I64, IdKind::Uuid, "Uuid"),
            (IdKind::Uuid, IdKind::I64, "i64"),
            (IdKind::Uuid, IdKind::Uuid, "Uuid"),
        ] {
            let (fields, notes) = resolved(&["post:references"], default, ParentKey::Known(parent));
            assert_eq!(
                fields[0].rust_type, expected,
                "{default:?} app, {parent:?} parent"
            );
            // A known parent key needs no note.
            assert!(notes.is_empty(), "no note expected: {notes:?}");
        }
    }

    #[test]
    fn a_missing_parent_uses_the_app_default_and_says_so() {
        for default in [IdKind::I64, IdKind::Uuid] {
            let (fields, notes) = resolved(&["post:references"], default, ParentKey::Missing);
            assert_eq!(fields[0].rust_type, default.rust_type());
            assert_eq!(notes.len(), 1);
            assert!(
                notes[0].starts_with("note: src/resources/post.rs not found"),
                "{notes:?}"
            );
            assert!(
                notes[0].contains(&format!("({})", default.name())),
                "{notes:?}"
            );
        }
    }

    #[test]
    fn a_hand_edited_parent_key_falls_back_to_the_default_with_a_warning() {
        let (fields, notes) = resolved(
            &["post:references"],
            IdKind::Uuid,
            ParentKey::Unrecognized("PostId".to_string()),
        );
        assert_eq!(fields[0].rust_type, "Uuid");
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].starts_with("warning: `pub id: PostId` in src/resources/post.rs"),
            "{notes:?}"
        );
        assert!(notes[0].contains("neither i64 nor Uuid"), "{notes:?}");
    }

    #[test]
    fn only_references_are_resolved() {
        let (fields, notes) = resolved(
            &["title:string", "count:int", "owner:uuid", "post:references"],
            IdKind::I64,
            ParentKey::Known(IdKind::Uuid),
        );
        let types: Vec<&str> = fields.iter().map(|f| f.rust_type).collect();
        assert_eq!(types, ["String", "i64", "Uuid", "Uuid"]);
        assert!(notes.is_empty());
    }

    #[test]
    fn numeric_constraints_on_a_uuid_fk_are_refused_with_the_uuid_in_the_message() {
        let tokens = vec!["post:references{min=1}".to_string()];
        // Fine while the FK is an i64 (the parent says so)…
        let mut ok = parse_fields(&tokens).unwrap();
        assert!(
            resolve_reference_types(&mut ok, IdKind::I64, |_| ParentKey::Known(IdKind::I64))
                .is_ok()
        );
        // …a compile error once it is a uuid.
        let mut bad = parse_fields(&tokens).unwrap();
        let err =
            resolve_reference_types(&mut bad, IdKind::I64, |_| ParentKey::Known(IdKind::Uuid))
                .unwrap_err();
        assert!(
            err.contains("`min`") && err.contains("a uuid field"),
            "{err}"
        );
        // `actor` and `required` are fine on a uuid FK.
        let tokens = vec!["user:references{actor}".to_string()];
        let mut actor = parse_fields(&tokens).unwrap();
        assert!(
            resolve_reference_types(&mut actor, IdKind::Uuid, |_| ParentKey::Known(IdKind::Uuid))
                .is_ok()
        );
    }

    #[test]
    fn the_uuid_field_type_is_a_required_uuid_column() {
        let f = parse_field("owner:uuid").unwrap();
        assert_eq!(f.rust_type, "Uuid");
        assert!(f.reference.is_none());
        assert!(field_is_required(&f));
        assert!(parse_field("owner:uuid{actor}").is_ok());
        assert!(parse_field("owner:uuid{unique}").is_ok());
        for bad in [
            "owner:uuid{min=1}",
            "owner:uuid{max_length=3}",
            "owner:uuid{created_at}",
        ] {
            let err = parse_field(bad).unwrap_err();
            assert!(
                err.contains("uuid field") || err.contains("epoch"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn the_default_key_is_i64_and_uuid_changes_only_the_key_and_its_readers() {
        let fields = parse_fields(&["title:string".to_string()]).unwrap();
        let i64_model = resource_source("Post", &fields, IdKind::I64);
        let uuid_model = resource_source("Post", &fields, IdKind::Uuid);
        assert!(i64_model.contains("#[key]\n    #[auto]\n    pub id: i64,"));
        assert!(uuid_model.contains("#[key]\n    #[auto]\n    pub id: Uuid,"));
        assert_eq!(
            i64_model.replace("pub id: i64,", "pub id: Uuid,"),
            uuid_model
        );
        let i64_ctl = controller_source("Post", &fields, IdKind::I64);
        let uuid_ctl = controller_source("Post", &fields, IdKind::Uuid);
        assert!(i64_ctl.contains("conn.id()?") && !i64_ctl.contains("id_for"));
        assert!(uuid_ctl.contains("conn.id_for::<Post>()?") && !uuid_ctl.contains("conn.id()?"));
    }

    #[test]
    fn uuid_tests_read_the_show_path_off_the_create_redirect() {
        let fields =
            parse_fields(&["title:string".to_string(), "cover:attachment".to_string()]).unwrap();
        let tests = resource_tests_source("Post", &fields, "app", IdKind::Uuid);
        assert!(tests.contains(".redirect_target()"), "{tests}");
        assert!(!tests.contains("/posts/1"), "{tests}");
        // …and an i64 app keeps the first-row convention.
        let tests = resource_tests_source("Post", &fields, "app", IdKind::I64);
        assert!(
            tests.contains(".assert_redirect(\"/posts/1\")") && !tests.contains("redirect_target")
        );
    }

    #[test]
    fn a_job_logs_a_uuid_subject_through_display() {
        let uuid = generate_job("Sync", "app", IdKind::Uuid);
        let i64_ = generate_job("Sync", "app", IdKind::I64);
        assert!(
            uuid[0]
                .1
                .contains("tracing::info!(subject_id = %self.subject_id,")
        );
        assert!(
            i64_[0]
                .1
                .contains("tracing::info!(subject_id = self.subject_id,")
        );
        // The test enqueues the default args, so it names no field and no literal id. The sample
        // id stays in the printed `enqueue` example.
        assert!(uuid[1].1.contains("::default()") && !uuid[1].1.contains("from_u128"));
        assert!(i64_[1].1.contains("::default()") && !i64_[1].1.contains("subject_id"));
        assert!(job_subject_sample(IdKind::Uuid).contains("Uuid::from_u128("));
        assert_eq!(job_subject_sample(IdKind::I64), "7");
    }
}

#[cfg(test)]
mod uuid_error_text_tests {
    use super::*;

    #[test]
    fn actor_and_id_clash_errors_follow_the_key_type() {
        let i = parse_field_for("owner:string{actor}", IdKind::I64).unwrap_err();
        assert!(i.contains("i64 owner column") && i.contains("author_id:int{actor}"));
        assert_eq!(i, parse_field("owner:string{actor}").unwrap_err());
        let u = parse_field_for("owner:string{actor}", IdKind::Uuid).unwrap_err();
        assert!(u.contains("user:references{actor}") && u.contains("owner:uuid{actor}"));
        assert!(!u.contains("i64"));

        let toks = ["id:string".to_string()];
        let i = parse_fields_for(&toks, IdKind::I64).unwrap_err();
        assert!(i.contains("pub id: i64"));
        let u = parse_fields_for(&toks, IdKind::Uuid).unwrap_err();
        assert!(u.contains("pub id: Uuid") && !u.contains("i64"));
    }
}
