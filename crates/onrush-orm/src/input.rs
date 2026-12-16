//! Struct-form action arguments: `#[derive(ActionInput)]` (ADR 0004).
//!
//! An input struct holds the values that an action **reads** but does not write as columns:
//! a reason, a count, a date, a password. The derive emits one const [`InputSchema`] (plain
//! data) and a reader from a validated [`RawChangeset`]. The cast and the per-field rules run
//! here, through the same [`RawChangeset`] methods that the resource derive uses, so the error
//! messages and keys match the ones of a resource field.
//!
//! The edges (JSON, OpenAPI, MCP, the derived forms) read the schema through
//! [`ResourceSchema::action_inputs`](crate::ResourceSchema::action_inputs), never through the
//! types of this module.

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::Arc;

use onrush_core::{Error, Result, Secret};
use serde::ser::{SerializeMap, SerializeStruct};

use crate::changeset::RawChangeset;
use crate::resource::{Constraint, FieldSpec, FieldType};
use crate::value::Value;

/// A struct of action arguments. Derive it with `#[derive(onrush::ActionInput)]`.
///
/// An action names the struct as a typed parameter (`fn snooze(&self, input: &Snooze)`), so
/// the macro reads the type from the signature. Code that has only the context reads it with
/// [`ActionContext::input`](crate::ActionContext::input).
///
/// ```
/// use onrush::prelude::*;
///
/// /// Why a post is archived.
/// #[derive(onrush::ActionInput)]
/// pub struct ArchiveInput {
///     /// Shown in the audit log.
///     #[rush(max_length = 500)]
///     reason: String,
///     /// Bring the post back on this date.
///     #[rush(datetime)]
///     until: Option<i64>,
/// }
///
/// assert_eq!(<ArchiveInput as ActionInput>::SCHEMA.fields.len(), 2);
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an action input",
    label = "an action input is a struct with `#[derive(onrush::ActionInput)]`",
    note = "derive it: `#[derive(onrush::ActionInput)] struct {Self} {{ .. }}`; the fields take the `#[rush(..)]` validation words, and `Option<T>` makes a field optional"
)]
pub trait ActionInput: Sized + Send + Sync + 'static {
    /// The fields, in declaration order. A const, so an action spec stays `&'static`.
    const SCHEMA: InputSchema;

    /// Read the struct from a changeset that the engine cast and validated. The derive writes
    /// this. Not public API.
    #[doc(hidden)]
    fn from_changeset(cs: &RawChangeset) -> Self;

    /// A secret field by name. The derive writes this: `None` for every other name.
    fn secret(&self, name: &str) -> Option<&Secret>;

    /// The raw params that the cast reads back into this value: one text for each field that has
    /// a value. The typed `run_with` calls it. The map holds the plaintext of every [`Secret`]
    /// field, so the caller must zero it (the `run_with` family does). The derive writes this.
    /// Not public API.
    #[doc(hidden)]
    fn to_params(&self) -> BTreeMap<String, String>;
}

/// The raw params of a typed input. Dropping it zeroes every secret value, so a run that
/// fails, or a future that the caller cancels, leaves no plaintext behind. Not public API.
#[doc(hidden)]
pub struct InputParams<I: ActionInput> {
    map: BTreeMap<String, String>,
    _input: std::marker::PhantomData<fn() -> I>,
}

impl<I: ActionInput> InputParams<I> {
    /// The params of `input`.
    pub fn new(input: &I) -> Self {
        Self {
            map: input.to_params(),
            _input: std::marker::PhantomData,
        }
    }

    /// The map that the `*_with_args` family takes.
    pub fn as_map(&self) -> &BTreeMap<String, String> {
        &self.map
    }

    /// Zero the value of every secret field in place. `Drop` calls it; a test calls it to see
    /// the effect.
    pub fn scrub(&mut self) {
        for name in I::SCHEMA.secret_names {
            if let Some(text) = self.map.get_mut(*name) {
                zeroize::Zeroize::zeroize(text);
            }
        }
    }
}

impl<I: ActionInput> Drop for InputParams<I> {
    fn drop(&mut self) {
        self.scrub();
        self.map.clear();
    }
}

/// A fieldless enum that is one choice of an action input field. Derive it with
/// `#[derive(onrush::InputEnum)]`; the field then takes the wire name of a variant.
///
/// The wire name is the variant name in `snake_case`. `#[rush(rename = "..")]` on a variant
/// sets another. The input schema lists the names as `one_of`, so JSON Schema gets an `enum`
/// and a form gets a `<select>`. An unknown name is a 422 with the same message as `one_of`.
///
/// ```
/// use onrush::prelude::*;
///
/// #[derive(onrush::InputEnum)]
/// pub enum Priority {
///     Low,
///     #[rush(rename = "urgent")]
///     High,
/// }
///
/// assert_eq!(Priority::VARIANTS, &["low", "urgent"]);
/// assert_eq!(Priority::High.wire_name(), "urgent");
/// assert!(matches!(Priority::from_wire("low"), Some(Priority::Low)));
/// ```
pub trait InputEnum: Sized + Send + Sync + 'static {
    /// The wire names, in declaration order.
    const VARIANTS: &'static [&'static str];
    /// The wire name of this variant.
    fn wire_name(&self) -> &'static str;
    /// The variant with this exact wire name (case-sensitive).
    fn from_wire(name: &str) -> Option<Self>;
}

/// An amount in minor units as the text that `cast_decimal` reads: `1234` is `"12.34"`. Not
/// public API.
#[doc(hidden)]
pub fn minor_units_param(text: &str) -> String {
    let Ok(n) = text.parse::<i64>() else {
        return text.to_string();
    };
    let abs = i128::from(n).unsigned_abs();
    let sign = if n < 0 { "-" } else { "" };
    format!("{sign}{}.{:02}", abs / 100, abs % 100)
}

/// The type-erased form of an [`ActionInput`] value, as the engine keeps it. Not public API.
#[doc(hidden)]
pub trait ErasedInput: Any + Send + Sync {
    /// For `ctx.input::<T>()`.
    fn as_any(&self) -> &dyn Any;
    /// For `ctx.secret(name)`.
    fn secret(&self, name: &str) -> Option<&Secret>;
    /// The Rust type name, for the error of a wrong `input::<T>()`.
    fn type_name(&self) -> &'static str;
}

impl<T: ActionInput> ErasedInput for T {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn secret(&self, name: &str) -> Option<&Secret> {
        ActionInput::secret(self, name)
    }
    fn type_name(&self) -> &'static str {
        std::any::type_name::<T>()
    }
}

/// One field of an [`InputSchema`].
///
/// `#[non_exhaustive]`: build one with [`InputFieldSpec::new`].
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct InputFieldSpec {
    /// The name, type, constraints and description.
    pub field: FieldSpec,
    /// `true` for an `Option<T>` field: a client may leave it out or send `null`.
    pub nullable: bool,
    /// `true` for a [`Secret`] field.
    pub secret: bool,
    /// The target of `#[rush(references = T)]`: its name and its read check (ADR 0015).
    #[doc(hidden)]
    pub reference: Option<(&'static str, crate::ReadableFn)>,
}

impl InputFieldSpec {
    /// A field.
    pub const fn new(field: FieldSpec, nullable: bool, secret: bool) -> Self {
        Self {
            field,
            nullable,
            secret,
            reference: None,
        }
    }

    /// Generated code calls this for `#[rush(references = T)]`.
    #[doc(hidden)]
    pub const fn with_reference(
        mut self,
        target: &'static str,
        readable: crate::ReadableFn,
    ) -> Self {
        self.reference = Some((target, readable));
        self
    }
}

impl serde::Serialize for InputFieldSpec {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(None)?;
        m.serialize_entry("name", self.field.name)?;
        m.serialize_entry("type", &self.field.field_type)?;
        m.serialize_entry("nullable", &self.nullable)?;
        m.serialize_entry("secret", &self.secret)?;
        m.serialize_entry("constraints", self.field.constraints)?;
        if let Some(d) = self.field.description {
            m.serialize_entry("description", d)?;
        }
        if let Some(t) = self.field.title {
            m.serialize_entry("title", t)?;
        }
        m.end()
    }
}

/// What the derive reads a struct from. Not public API.
#[doc(hidden)]
pub type BuildInput = fn(&RawChangeset) -> Arc<dyn ErasedInput>;

/// The const description of an [`ActionInput`] struct: plain data, with no `serde_json` and
/// no `schemars` in it.
///
/// `#[non_exhaustive]`: the derive builds it through [`InputSchema::new`].
#[non_exhaustive]
pub struct InputSchema {
    /// The struct name, e.g. `"ArchiveInput"`.
    pub name: &'static str,
    /// The first paragraph of the struct's doc comment.
    pub description: Option<&'static str>,
    /// The fields, in declaration order.
    pub fields: &'static [InputFieldSpec],
    /// Whether any field is a [`Secret`]. The `#[onrush::actions]` macro asserts that an action
    /// with such an input is not on the `mcp` edge.
    pub has_secret: bool,
    /// The names of the secret fields, for the redaction of a changeset `Debug`.
    #[doc(hidden)]
    pub secret_names: &'static [&'static str],
    /// The struct-level `#[rush(validate = path)]` hook.
    #[doc(hidden)]
    pub validate: Option<fn(RawChangeset) -> RawChangeset>,
    #[doc(hidden)]
    pub build: BuildInput,
    /// Set by [`library_owned`](Self::library_owned). Not public API.
    #[doc(hidden)]
    pub library_owned: bool,
}

impl InputSchema {
    /// Generated code calls this; build one with `#[derive(ActionInput)]`.
    #[doc(hidden)]
    pub const fn new(
        name: &'static str,
        fields: &'static [InputFieldSpec],
        build: BuildInput,
    ) -> Self {
        let mut has_secret = false;
        let mut i = 0;
        while i < fields.len() {
            if fields[i].secret {
                has_secret = true;
            }
            i += 1;
        }
        Self {
            name,
            description: None,
            fields,
            has_secret,
            secret_names: &[],
            validate: None,
            build,
            library_owned: false,
        }
    }

    /// Mark the input struct of a **library** action (`onrush-auth`'s `revoke_sessions`). For
    /// an action that takes this input, the engine honours the `skipping_validate_hook` mark of
    /// the body for an authorized non-`System` actor too: the admin runs such an action as the
    /// acting user, and the app's hook must not judge the library's own write. Every other
    /// action honours the mark for `System` only.
    ///
    /// Not public API: only `onrush-auth` calls it, on a struct that app code cannot build. An
    /// app input must never use it.
    #[doc(hidden)]
    pub const fn library_owned(mut self) -> Self {
        self.library_owned = true;
        self
    }

    /// Generated code calls this with the struct's doc comment.
    #[doc(hidden)]
    pub const fn with_description(mut self, description: &'static str) -> Self {
        self.description = Some(description);
        self
    }

    /// Generated code calls this with the names of the secret fields.
    #[doc(hidden)]
    pub const fn with_secret_names(mut self, names: &'static [&'static str]) -> Self {
        self.secret_names = names;
        self
    }

    /// Generated code calls this with `#[rush(validate = path)]`.
    #[doc(hidden)]
    pub const fn with_validate(mut self, hook: fn(RawChangeset) -> RawChangeset) -> Self {
        self.validate = Some(hook);
        self
    }

    /// The field `name`, if the struct has it.
    pub fn field(&self, name: &str) -> Option<&InputFieldSpec> {
        self.fields.iter().find(|f| f.field.name == name)
    }

    /// Cast and validate the raw params, then read the struct.
    ///
    /// The order is the one of a resource write: the blank check, the type casts, the per-field
    /// rules, then the struct hook. A field that is absent or blank is missing
    /// (`missing_argument`, "is required") unless it is an `Option`, where it is `None`. Only the
    /// fields of the struct are read; every other key is dropped.
    pub(crate) fn cast(
        &self,
        params: &BTreeMap<String, String>,
    ) -> Result<(Arc<dyn ErasedInput>, Vec<crate::RefCheck>)> {
        let mut present: BTreeMap<String, String> = BTreeMap::new();
        let mut missing: Vec<&'static str> = Vec::new();
        for f in self.fields {
            match params.get(f.field.name) {
                Some(v) if !v.trim().is_empty() => {
                    present.insert(f.field.name.to_string(), v.clone());
                }
                _ if f.nullable => {}
                _ => missing.push(f.field.name),
            }
        }
        let allowed: Vec<&str> = present.keys().map(String::as_str).collect();
        let mut cs = RawChangeset::new().cast(&present, &allowed);
        // A secret text can sit in the changes, and a hook may print its changeset.
        cs = cs.redacting(self.secret_names);
        for f in self.fields {
            if present.contains_key(f.field.name) {
                cs = apply_rules(cs, &f.field);
            }
        }
        if let Some(hook) = self.validate {
            // A hook may `put` a value. `InputType::read` trusts the `one_of` rule (an enum
            // field reads its wire name), so judge the closed choices again after the hook.
            let before: Vec<Option<String>> = self
                .fields
                .iter()
                .map(|f| cs.text(f.field.name).map(str::to_string))
                .collect();
            cs = hook(cs);
            for (f, was) in self.fields.iter().zip(before) {
                cs = recheck_choices(cs, &f.field, was.as_deref());
            }
        }
        for name in missing {
            cs = cs.add_keyed_error(name, "missing_argument", "is required");
        }
        let result = if cs.is_valid() {
            // The keys that name a row of another resource: the engine checks them for the
            // actor, on the transaction of the write (ADR 0015).
            let refs = self
                .fields
                .iter()
                .filter_map(|f| {
                    let (target, readable) = f.reference?;
                    let value = cs.value(f.field.name).filter(|v| !v.is_null())?;
                    Some(crate::RefCheck {
                        field: f.field.name.to_string(),
                        value: value.clone(),
                        target,
                        readable: Some(readable),
                    })
                })
                .collect();
            Ok(((self.build)(&cs), refs))
        } else {
            Err(Error::Validation(cs.errors().clone()))
        };
        // The struct holds the only copy that the engine keeps. Zero the cast's own copies of a
        // secret text (the caller's params map is not this function's to change).
        cs.scrub(self.secret_names);
        for name in self.secret_names {
            if let Some(mut text) = present.remove(*name) {
                zeroize::Zeroize::zeroize(&mut text);
            }
        }
        result
    }
}

impl std::fmt::Debug for InputSchema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputSchema")
            .field("name", &self.name)
            .field("fields", &self.fields)
            .field("has_secret", &self.has_secret)
            .finish()
    }
}

impl serde::Serialize for InputSchema {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("InputSchema", 3)?;
        st.serialize_field("name", self.name)?;
        if let Some(d) = self.description {
            st.serialize_field("description", d)?;
        }
        st.serialize_field("fields", self.fields)?;
        st.end()
    }
}

/// Judge the `one_of` rule of a field again after the struct hook. A text that the hook did
/// not change was judged already. A value that is not text cannot be one of the names.
fn recheck_choices(mut cs: RawChangeset, field: &FieldSpec, was: Option<&str>) -> RawChangeset {
    let name = field.name;
    for c in field.constraints {
        let Constraint::OneOf(values) = c else {
            continue;
        };
        match cs.value(name) {
            None | Some(Value::Null) => {}
            Some(Value::Text(t)) => {
                if was != Some(t.as_str()) {
                    cs = cs.validate_one_of(name, values);
                }
            }
            Some(_) => {
                cs = cs.add_keyed_error(
                    name,
                    "inclusion",
                    &format!("must be one of: {}", values.join(", ")),
                );
            }
        }
    }
    cs
}

/// The type cast and the declared rules of one present field, with the `Changeset` methods
/// that `#[derive(Resource)]` emits for a column of the same type.
fn apply_rules(mut cs: RawChangeset, field: &FieldSpec) -> RawChangeset {
    let name = field.name;
    cs = cs.cast_field_type(name, field.field_type);
    let (mut min_len, mut max_len, mut min, mut max) = (None, None, None, None);
    let (mut min_dec, mut max_dec) = (None, None);
    for c in field.constraints {
        match c {
            Constraint::MinLen(n) => min_len = Some(*n),
            Constraint::MaxLen(n) => max_len = Some(*n),
            Constraint::Min(n) => min = Some(*n),
            Constraint::Max(n) => max = Some(*n),
            Constraint::MinNumeric(t) => min_dec = Some(crate::decimal_bound(t)),
            Constraint::MaxNumeric(t) => max_dec = Some(crate::decimal_bound(t)),
            _ => {}
        }
    }
    for c in field.constraints {
        if let Constraint::Scale(places) = c {
            cs = cs.validate_decimal_scale(name, u32::from(*places));
        }
    }
    if min_len.is_some() || max_len.is_some() {
        cs = cs.validate_length(name, min_len, max_len);
    }
    if min.is_some() || max.is_some() {
        cs = if field.field_type == FieldType::Float {
            cs.validate_number_f64(name, min.map(|n| n as f64), max.map(|n| n as f64))
        } else {
            cs.validate_number(name, min, max)
        };
    }
    if min_dec.is_some() || max_dec.is_some() {
        cs = cs.validate_decimal_range(name, min_dec, max_dec);
    }
    for c in field.constraints {
        cs = match c {
            Constraint::Email => cs.unless_blank(name, |c| c.validate_email(name)),
            Constraint::Url => cs.unless_blank(name, |c| c.validate_url(name)),
            Constraint::OneOf(values) => cs.unless_blank(name, |c| c.validate_one_of(name, values)),
            _ => cs,
        };
    }
    cs
}

/// A Rust type that can be a field of an [`ActionInput`] struct: `String`, `i64`, `f64`, `bool`,
/// `Decimal`, `Uuid` and [`Secret`], and `Option` of each. The derive reads each field through it. Not
/// public API.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be a field of an action input",
    label = "unsupported input type",
    note = "an input field is a `String` (use `one_of = [..]` for a closed choice), a fieldless enum with `#[derive(onrush::InputEnum)]`, an `i64` (an integer; \
            add `datetime` or `decimal` for a date or an amount), an `f64`, a `bool`, a `Decimal` (an exact amount), a `Uuid` or a `Secret`, \
            or an `Option` of one of them; lists, nested structs, other integer widths and free JSON are not supported"
)]
pub trait InputType: Sized {
    /// The scalar kind.
    const FIELD_TYPE: FieldType;
    /// `true` for `Secret`.
    const SECRET: bool = false;
    /// `true` for `Option<T>`.
    const NULLABLE: bool = false;
    /// The closed set of wire names for an enum field (`#[derive(InputEnum)]`), else empty. A
    /// non-empty set becomes a `one_of` rule in the schema.
    const CHOICES: &'static [&'static str] = &[];
    /// Read the value of a field that the engine cast and validated.
    fn read(cs: &RawChangeset, name: &str) -> Self;
    /// The raw text for this value, or `None` for an absent `Option`. The reverse of `read`.
    fn to_param(&self) -> Option<String>;
}

impl InputType for String {
    const FIELD_TYPE: FieldType = FieldType::Text;
    fn read(cs: &RawChangeset, name: &str) -> Self {
        cs.text(name).unwrap_or_default().to_string()
    }
    fn to_param(&self) -> Option<String> {
        Some(self.clone())
    }
}
impl InputType for Secret {
    const FIELD_TYPE: FieldType = FieldType::Text;
    const SECRET: bool = true;
    fn read(cs: &RawChangeset, name: &str) -> Self {
        Secret::new(cs.text(name).unwrap_or_default().to_string())
    }
    fn to_param(&self) -> Option<String> {
        Some(self.expose().to_string())
    }
}
impl InputType for i64 {
    const FIELD_TYPE: FieldType = FieldType::Integer;
    fn read(cs: &RawChangeset, name: &str) -> Self {
        cs.int(name).unwrap_or_default()
    }
    fn to_param(&self) -> Option<String> {
        Some(self.to_string())
    }
}
impl InputType for f64 {
    const FIELD_TYPE: FieldType = FieldType::Float;
    fn read(cs: &RawChangeset, name: &str) -> Self {
        cs.float(name).unwrap_or_default()
    }
    fn to_param(&self) -> Option<String> {
        Some(self.to_string())
    }
}
impl InputType for bool {
    const FIELD_TYPE: FieldType = FieldType::Bool;
    fn read(cs: &RawChangeset, name: &str) -> Self {
        cs.bool(name).unwrap_or_default()
    }
    fn to_param(&self) -> Option<String> {
        Some(self.to_string())
    }
}
impl InputType for onrush_core::uuid::Uuid {
    const FIELD_TYPE: FieldType = FieldType::Uuid;
    fn read(cs: &RawChangeset, name: &str) -> Self {
        match cs.value(name) {
            Some(Value::Uuid(u)) => *u,
            _ => Self::nil(),
        }
    }
    fn to_param(&self) -> Option<String> {
        Some(self.to_string())
    }
}
impl InputType for onrush_core::Decimal {
    const FIELD_TYPE: FieldType = FieldType::Numeric;
    fn read(cs: &RawChangeset, name: &str) -> Self {
        match cs.value(name) {
            Some(Value::Decimal(d)) => *d,
            _ => Self::ZERO,
        }
    }
    fn to_param(&self) -> Option<String> {
        // `Display` keeps the scale ("1.50" stays "1.50"), and `cast_numeric` reads it back exactly.
        Some(self.to_string())
    }
}
impl<T: InputType> InputType for Option<T> {
    const FIELD_TYPE: FieldType = T::FIELD_TYPE;
    const SECRET: bool = T::SECRET;
    const NULLABLE: bool = true;
    const CHOICES: &'static [&'static str] = T::CHOICES;
    fn read(cs: &RawChangeset, name: &str) -> Self {
        match cs.value(name) {
            None | Some(Value::Null) => None,
            Some(_) => Some(T::read(cs, name)),
        }
    }
    fn to_param(&self) -> Option<String> {
        self.as_ref().and_then(T::to_param)
    }
}

/// A compile-time error text, built in a fixed buffer: a `const` assert can print a `&str`, but
/// cannot format a name into a message. `#[onrush::actions]` uses it to name the input field.
#[doc(hidden)]
pub struct ClashMessage {
    buf: [u8; 512],
    len: usize,
}

impl ClashMessage {
    const fn empty() -> Self {
        ClashMessage {
            buf: [0; 512],
            len: 0,
        }
    }

    const fn push(mut self, text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() && self.len < self.buf.len() {
            self.buf[self.len] = bytes[i];
            self.len += 1;
            i += 1;
        }
        self
    }

    /// Whether an input field clashes with a column or a relation.
    pub const fn is_clash(&self) -> bool {
        self.len > 0
    }

    /// The message. Empty when there is no clash.
    pub const fn as_str(&self) -> &str {
        let (head, _) = self.buf.split_at(self.len);
        match core::str::from_utf8(head) {
            Ok(text) => text,
            Err(_) => "an input field has the name of a column or a relation of this resource",
        }
    }
}

/// Look for an input field of `action` that is named like a column or a relation of the
/// resource. `columns` are the constant names of the fields, upper case (`Post::TITLE` is
/// `"TITLE"`), and `relations` are the accessor names. `#[onrush::actions]` asserts that there
/// is none, so a name never means both a field and an input (ADR 0004, G11). The message names
/// the field and says which kind it clashes with.
#[doc(hidden)]
pub const fn input_name_clash(
    schema: &InputSchema,
    columns: &[&str],
    relations: &[&str],
    action: &str,
) -> ClashMessage {
    let mut i = 0;
    while i < schema.fields.len() {
        let field = schema.fields[i].field.name;
        let name = field.as_bytes();
        let mut j = 0;
        while j < columns.len() {
            let konst = columns[j].as_bytes();
            if konst.len() == name.len() {
                let mut k = 0;
                while k < name.len() && name[k].to_ascii_uppercase() == konst[k] {
                    k += 1;
                }
                if k == name.len() {
                    let is_relation = crate::action::has_action(relations, field);
                    let kind = if is_relation { "relation" } else { "column" };
                    let message = ClashMessage::empty()
                        .push("the input field `")
                        .push(field)
                        .push("` of action `")
                        .push(action)
                        .push("` has the name of a ")
                        .push(kind)
                        .push(" of this resource: an input is not a ")
                        .push(kind)
                        .push(". Rename the input field, or name a column with `args(Resource::COLUMN)` (it is written to the row)");
                    // A relation is named after the thing it points at; an input names its role.
                    return if is_relation {
                        message
                            .push(". For a reference, name the role: `at_")
                            .push(field)
                            .push("`, `for_")
                            .push(field)
                            .push("` or `new_")
                            .push(field)
                            .push("`")
                    } else {
                        message
                    };
                }
            }
            j += 1;
        }
        i += 1;
    }
    ClashMessage::empty()
}
