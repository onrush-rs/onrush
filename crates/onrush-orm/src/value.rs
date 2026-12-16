//! [`Value`] — the scalar a [`Changeset`](crate::Changeset) carries between casting
//! and persistence, plus [`FromValue`] for turning one back into a concrete Rust
//! type when handing it to a Toasty create/update builder.
//!
//! Form params arrive as strings, so a `Value` is usually [`Value::Text`]; the
//! `cast_*` helpers and [`FromValue`] coerce to integers/booleans/floats, accepting
//! either an already-typed value or its textual form. This is what lets the generic
//! `repo.create::<R>(&params)` path feed Toasty's *typed* builders.

use onrush_core::Decimal;
use onrush_core::uuid::Uuid;
use onrush_core::{Error, Result};

/// A single scalar value flowing through a changeset.
///
/// `#[non_exhaustive]`: a `match` outside this crate needs a `_` arm, so a new scalar
/// kind is not a breaking change again.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Value {
    /// Absence of a value.
    Null,
    /// A boolean.
    Bool(bool),
    /// A 64-bit signed integer.
    Int(i64),
    /// A 64-bit float.
    Float(f64),
    /// UTF-8 text (the form/query default).
    Text(String),
    /// A UUID (stored as a `BLOB` on SQLite and a native `uuid` on PostgreSQL).
    Uuid(Uuid),
    /// An exact decimal (`rust_decimal::Decimal`): a native `numeric` on PostgreSQL, `TEXT` on
    /// SQLite. JSON and MCP carry it as a string; it never passes through `f64`.
    Decimal(Decimal),
}

/// A [`Value`] as JSON. A decimal and a uuid are strings, as on every other edge.
impl From<&Value> for serde_json::Value {
    fn from(value: &Value) -> Self {
        use serde_json::Value as Json;
        match value {
            Value::Null => Json::Null,
            Value::Bool(b) => Json::Bool(*b),
            Value::Int(n) => Json::from(*n),
            Value::Float(x) => serde_json::Number::from_f64(*x).map_or(Json::Null, Json::Number),
            Value::Text(s) => Json::String(s.clone()),
            Value::Uuid(u) => Json::String(u.hyphenated().to_string()),
            Value::Decimal(d) => Json::String(d.to_string()),
        }
    }
}

impl Value {
    /// `true` if this is [`Value::Null`].
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// A human-readable rendering (for logs/errors).
    pub fn to_display_string(&self) -> String {
        match self {
            Value::Null => "NULL".into(),
            Value::Bool(b) => b.to_string(),
            Value::Int(i) => i.to_string(),
            Value::Float(x) => x.to_string(),
            Value::Text(s) => s.clone(),
            Value::Uuid(u) => u.hyphenated().to_string(),
            Value::Decimal(d) => d.to_string(),
        }
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}
impl From<i32> for Value {
    fn from(v: i32) -> Self {
        Value::Int(v as i64)
    }
}
impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Int(v)
    }
}
impl From<Uuid> for Value {
    fn from(v: Uuid) -> Self {
        Value::Uuid(v)
    }
}
impl From<Decimal> for Value {
    fn from(v: Decimal) -> Self {
        Value::Decimal(v)
    }
}
impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Value::Float(v)
    }
}
impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::Text(v.to_string())
    }
}
impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::Text(v)
    }
}
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map(Into::into).unwrap_or(Value::Null)
    }
}

/// Convert a [`Value`] into a concrete Rust type for a Toasty builder setter.
///
/// Each impl is forgiving about representation — a `bool` may arrive as
/// `Value::Bool(true)` or `Value::Text("true")` (the latter is what an HTML
/// checkbox sends) — so the same code path works whether or not the changeset
/// applied a typed `cast_*`.
pub trait FromValue: Sized {
    /// Try to read `self`'s type out of `value`.
    fn from_value(value: &Value) -> Result<Self>;
}

impl FromValue for String {
    fn from_value(value: &Value) -> Result<Self> {
        Ok(match value {
            Value::Text(s) => s.clone(),
            other => other.to_display_string(),
        })
    }
}

/// One past `i64::MAX`, as the nearest-representable `f64` — `i64::MAX as f64` rounds
/// *up* to this same value (64-bit integers have more precision than a `f64` mantissa),
/// so comparing against `i64::MAX as f64` would wrongly accept it. `i64::MIN`, being a
/// power of two, has no such rounding problem and needs no analogous constant.
const I64_MAX_EXCLUSIVE_F64: f64 = 9_223_372_036_854_775_808.0; // 2^63

impl FromValue for i64 {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Int(i) => Ok(*i),
            // `as i64` on a float never panics, but it lies: out of range, it *saturates*
            // to `i64::MIN`/`i64::MAX` (`1e30 as i64 == i64::MAX`), and a fractional value
            // truncates (`3.99 as i64 == 3`) — both silently return a wrong, plausible-looking
            // number. Reject either case instead; a caller that means to round or clamp can
            // do so explicitly before this cast.
            Value::Float(f) => {
                if !f.is_finite() {
                    Err(Error::bad_request(format!("expected an integer, got {f}")))
                } else if f.fract() != 0.0 {
                    Err(Error::bad_request(format!(
                        "expected an integer, got {f} (has a fractional part)"
                    )))
                } else if *f < i64::MIN as f64 || *f >= I64_MAX_EXCLUSIVE_F64 {
                    Err(Error::bad_request(format!(
                        "expected an integer, got {f} (out of range)"
                    )))
                } else {
                    Ok(*f as i64)
                }
            }
            Value::Text(s) => s
                .trim()
                .parse()
                .map_err(|_| Error::bad_request(format!("expected an integer, got {s:?}"))),
            // Unlike `bool::from_value`'s Int/Float acceptance (a deliberate, documented
            // forgiveness for a `bool` column reading truthy/falsy numbers), nothing here
            // documents *this* direction — an integer column silently reading `true` as `1`
            // is a type mix-up, not a form-input convenience, and `f64::from_value` next
            // door already refuses `Bool` for the same reason. Match it.
            Value::Bool(b) => Err(Error::bad_request(format!(
                "expected an integer, got the boolean {b}"
            ))),
            Value::Null => Err(Error::bad_request("expected an integer, got null")),
            Value::Uuid(u) => Err(Error::bad_request(format!(
                "expected an integer, got the uuid {u}"
            ))),
            Value::Decimal(d) => Err(Error::bad_request(format!(
                "expected an integer, got the decimal {d}"
            ))),
        }
    }
}

impl FromValue for Uuid {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Uuid(u) => Ok(*u),
            Value::Text(s) => s
                .trim()
                .parse()
                .map_err(|_| Error::bad_request(format!("expected a uuid, got {s:?}"))),
            other => Err(Error::bad_request(format!(
                "expected a uuid, got {other:?}"
            ))),
        }
    }
}

/// Parse a decimal string **exactly**: no `f64`, no silent rounding. A value with more
/// than 28 digits of scale or more than 96 bits of mantissa is `None`, never truncated.
/// Accepts an optional sign, digits and one `.`; rejects exponents, `NaN` and blanks.
pub(crate) fn parse_decimal_exact(s: &str) -> Option<Decimal> {
    let s = s.trim();
    let body = s.strip_prefix(['-', '+']).unwrap_or(s);
    let mut dots = 0;
    if body.is_empty()
        || !body.bytes().all(|b| {
            if b == b'.' {
                dots += 1;
            }
            b.is_ascii_digit() || b == b'.'
        })
        || dots > 1
        || body == "."
    {
        return None;
    }
    Decimal::from_str_exact(s).ok()
}

impl FromValue for Decimal {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Decimal(d) => Ok(*d),
            Value::Int(i) => Ok(Decimal::from(*i)),
            Value::Text(s) => parse_decimal_exact(s)
                .ok_or_else(|| Error::bad_request(format!("expected a decimal, got {s:?}"))),
            // A float is already inexact: `0.1_f64` is not one tenth. Refuse it instead of
            // storing the rounding error. Pass a `Decimal` or its text.
            other => Err(Error::bad_request(format!(
                "expected a decimal, got {other:?} (pass a Decimal or its text, never an f64)"
            ))),
        }
    }
}

impl FromValue for f64 {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Float(f) => Ok(*f),
            Value::Int(i) => Ok(*i as f64),
            Value::Text(s) => s
                .trim()
                .parse()
                .map_err(|_| Error::bad_request(format!("expected a number, got {s:?}"))),
            other => Err(Error::bad_request(format!(
                "expected a number, got {other:?}"
            ))),
        }
    }
}

impl FromValue for bool {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Bool(b) => Ok(*b),
            Value::Int(i) => Ok(*i != 0),
            Value::Float(f) => Ok(*f != 0.0),
            // Parse a defined truthy/falsy vocabulary; anything else is a *client error*,
            // not a silent `false` (which would mask a typo like `"ture"`). `NULL` is an
            // error too — a non-nullable `bool` has no value to take. Use `Option<bool>`
            // (nullable column) to allow the third state.
            Value::Text(s) => parse_bool(s)
                .ok_or_else(|| Error::bad_request(format!("expected a boolean, got {s:?}"))),
            Value::Null => Err(Error::bad_request("expected a boolean, got null")),
            Value::Uuid(u) => Err(Error::bad_request(format!(
                "expected a boolean, got the uuid {u}"
            ))),
            Value::Decimal(d) => Err(Error::bad_request(format!(
                "expected a boolean, got the decimal {d}"
            ))),
        }
    }
}

/// Read an `Option<T>` from a [`Value`], mapping the SQL third state to `None`:
/// `Value::Null` (and blank text — an empty form field) become `None`; anything else is
/// parsed as `T`. This is what lets a **nullable** column carry `true` / `false` / `NULL`
/// rather than collapsing the absent/empty case into a default.
impl<T: FromValue> FromValue for Option<T> {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Null => Ok(None),
            Value::Text(s) if s.trim().is_empty() => Ok(None),
            other => T::from_value(other).map(Some),
        }
    }
}

/// The boolean vocabulary rush accepts from text (form/query/JSON-as-string) input,
/// case-insensitively and trimmed. Shared by [`bool::from_value`](FromValue) and
/// [`Changeset::cast_bool`](crate::Changeset::cast_bool) so the two never disagree. Returns
/// `None` for anything outside the set (an empty string included) — callers decide whether
/// that's an error or a `NULL`.
pub(crate) fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "t" | "1" | "on" | "yes" | "y" => Some(true),
        "false" | "f" | "0" | "off" | "no" | "n" => Some(false),
        _ => None,
    }
}

/// Cast a raw string to the [`Value`] a `field_type` column expects — the
/// non-blank-tolerant counterpart to [`Changeset`](crate::Changeset)'s `cast_*`
/// methods, for a caller building a filter from **one runtime string** (e.g. an
/// HTTP query param already checked against [`FieldType`](crate::FieldType))
/// rather than a whole params map. Unlike the changeset casts, blank input is
/// always rejected — a filter value is never "absent" the way a missing form
/// field is, so there's no sensible `NULL`/skip case to fall back to.
///
/// A `DateTime` column takes the text a form takes (`2026-07-04T12:00`, a date, or epoch
/// seconds) and a `Decimal` (minor units) column takes major units (`12.34`). Both give the
/// stored `i64`. A `Numeric` column takes exact decimal text and never goes through `f64`.
pub fn cast_scalar(
    field_type: crate::resource::FieldType,
    raw: &str,
) -> std::result::Result<Value, &'static str> {
    use crate::resource::FieldType;
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("must not be blank");
    }
    match field_type {
        FieldType::Text => Ok(Value::Text(raw.to_string())),
        FieldType::Integer => raw
            .parse::<i64>()
            .map(Value::Int)
            .map_err(|_| "is not a valid integer"),
        FieldType::Float => raw
            .parse::<f64>()
            .map(Value::Float)
            .map_err(|_| "is not a valid number"),
        FieldType::Bool => parse_bool(raw)
            .map(Value::Bool)
            .ok_or("is not a valid boolean"),
        FieldType::Uuid => raw
            .parse::<Uuid>()
            .map(Value::Uuid)
            .map_err(|_| "is not a valid uuid"),
        FieldType::Numeric => parse_decimal_exact(raw)
            .map(Value::Decimal)
            .ok_or("is not a valid decimal number"),
        // The same text a form or a JSON body takes: a date-time or epoch seconds for a
        // `datetime` column, major units (`"12.34"`) for a `#[rush(decimal)]` one. The value
        // is the stored `i64`.
        FieldType::DateTime => crate::changeset::parse_datetime_utc(raw)
            .map(Value::Int)
            .ok_or("is not a valid date/time"),
        FieldType::Decimal => crate::changeset::parse_decimal_hundredths(raw)
            .map(Value::Int)
            .ok_or("is not a valid amount with at most two decimal places"),
    }
}

/// Parse a `find_by` lookup string into a unique column's key type.
///
/// `#[derive(Resource)]` generates `rush_find_unique` arms as
/// `<FieldType as FindKey>::parse_find_key(value)`, so support is keyed on the field's
/// *actual* type — which means it works through type aliases (e.g. `type Code = i64`),
/// unlike a syntactic check on the written type name. `None` means the string can't be
/// that type, so the lookup simply matches nothing.
///
/// `Decimal` has no impl, on purpose: `find_by` would compare a SQLite `TEXT` decimal as
/// text. The backend is a run-time choice (the database URL), so a rule that holds on
/// PostgreSQL only cannot be a compile-time one. So a field-level `#[unique]` on a
/// `Decimal` is a compile error on both backends.
#[diagnostic::on_unimplemented(
    message = "`#[unique]` (and `find_by`) is not supported on a `{Self}` field",
    note = "a `#[unique]` field is a `String`, an `i64`, an `f64`, a `bool` or a `Uuid` (or an \
            `Option` of one); a `Decimal` cannot be `#[unique]`, because SQLite stores it as TEXT \
            and would compare `1.5` and `1.50` as different values. Find the row by another key, or \
            store minor units in an `i64` with `#[rush(decimal)]`"
)]
pub trait FindKey: Sized {
    /// The value that the typed [`Repo::find_by`](crate::Repo::find_by) takes for a column of
    /// this type: the type itself, and the inner type of an `Option` (a lookup never searches
    /// for `NULL`).
    type Key;

    /// Parse `s` into this key type, or `None` if it can't represent one.
    fn parse_find_key(s: &str) -> Option<Self>;

    /// The text of `key` that [`parse_find_key`](Self::parse_find_key) reads back.
    fn find_key_text(key: Self::Key) -> String;
}

impl FindKey for String {
    type Key = String;
    fn parse_find_key(s: &str) -> Option<Self> {
        Some(s.to_string()) // text is used verbatim — no trimming
    }
    fn find_key_text(key: String) -> String {
        key
    }
}
impl FindKey for i64 {
    type Key = i64;
    fn parse_find_key(s: &str) -> Option<Self> {
        s.trim().parse().ok()
    }
    fn find_key_text(key: i64) -> String {
        key.to_string()
    }
}
impl FindKey for Uuid {
    type Key = Uuid;
    fn parse_find_key(s: &str) -> Option<Self> {
        s.trim().parse().ok()
    }
    fn find_key_text(key: Uuid) -> String {
        key.to_string()
    }
}
impl FindKey for f64 {
    type Key = f64;
    fn parse_find_key(s: &str) -> Option<Self> {
        s.trim().parse().ok()
    }
    fn find_key_text(key: f64) -> String {
        // `Display` of an `f64` reads back to the same value.
        key.to_string()
    }
}
impl FindKey for bool {
    type Key = bool;
    fn parse_find_key(s: &str) -> Option<Self> {
        s.trim().parse().ok()
    }
    fn find_key_text(key: bool) -> String {
        key.to_string()
    }
}

/// A **nullable** `#[unique]` column (e.g. `Option<String>` — a linked
/// external id most rows don't have yet) still parses a lookup string as a
/// search for a *present, non-null* value: `s` is text a caller supplied to
/// find a specific row by, never a request to match `NULL` rows (`find_by`
/// takes the inner type, which has no way to spell "null" in the first place, and
/// a column full of `NULL`s wouldn't be a meaningful "unique" key to search
/// by even if it could). So this only ever parses to `Some(Some(inner))`
/// (or `None` when `inner` itself doesn't parse) — never `Some(None)`.
impl<T: FindKey> FindKey for Option<T> {
    type Key = T::Key;
    fn parse_find_key(s: &str) -> Option<Self> {
        T::parse_find_key(s).map(Some)
    }
    fn find_key_text(key: T::Key) -> String {
        T::find_key_text(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions() {
        assert_eq!(Value::from(true), Value::Bool(true));
        assert_eq!(Value::from(7i64), Value::Int(7));
        assert_eq!(Value::from("hi"), Value::Text("hi".into()));
    }

    #[test]
    fn from_value_is_forgiving() {
        assert_eq!(String::from_value(&Value::Text("x".into())).unwrap(), "x");
        assert_eq!(i64::from_value(&Value::Text("42".into())).unwrap(), 42);
        assert_eq!(i64::from_value(&Value::Int(42)).unwrap(), 42);
        assert!(bool::from_value(&Value::Text("on".into())).unwrap());
        assert!(bool::from_value(&Value::Text("true".into())).unwrap());
        assert!(!bool::from_value(&Value::Text("off".into())).unwrap());
        assert!(bool::from_value(&Value::Bool(true)).unwrap());
    }

    #[test]
    fn uuid_from_value_find_key_and_cast_scalar() {
        let u = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0001);
        let canonical = u.hyphenated().to_string();
        assert_eq!(Uuid::from_value(&Value::Uuid(u)).unwrap(), u);
        assert_eq!(
            Uuid::from_value(&Value::Text(canonical.clone())).unwrap(),
            u
        );
        assert_eq!(
            Uuid::from_value(&Value::Text(u.simple().to_string())).unwrap(),
            u
        );
        for bad in [
            Value::Int(1),
            Value::Float(1.0),
            Value::Bool(true),
            Value::Null,
            Value::Text("nope".into()),
        ] {
            assert!(Uuid::from_value(&bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            Option::<Uuid>::from_value(&Value::Text(" ".into())).unwrap(),
            None
        );
        assert_eq!(Uuid::parse_find_key(&canonical), Some(u));
        assert_eq!(Uuid::parse_find_key("nope"), None);
        assert_eq!(Value::from(u).to_display_string(), canonical);
        let f = crate::resource::FieldType::Uuid;
        assert_eq!(cast_scalar(f, &canonical), Ok(Value::Uuid(u)));
        assert_eq!(cast_scalar(f, "x"), Err("is not a valid uuid"));
        assert_eq!(cast_scalar(f, " "), Err("must not be blank"));
        // other kinds refuse a uuid rather than coercing it
        assert!(i64::from_value(&Value::Uuid(u)).is_err());
        assert!(bool::from_value(&Value::Uuid(u)).is_err());
    }

    #[test]
    fn from_value_reports_bad_input() {
        assert!(i64::from_value(&Value::Text("notnum".into())).is_err());
    }

    #[test]
    fn i64_from_value_still_widens_a_whole_float() {
        // Pinned: an integral float in range is still a legitimate `i64` — only
        // the fractional/out-of-range cases below are new errors.
        assert_eq!(i64::from_value(&Value::Float(3.0)).unwrap(), 3);
        assert_eq!(i64::from_value(&Value::Float(-3.0)).unwrap(), -3);
        assert_eq!(i64::from_value(&Value::Float(0.0)).unwrap(), 0);
    }

    #[test]
    fn i64_from_value_rejects_a_fractional_float_instead_of_truncating() {
        // 3.99 used to silently become 3 — data loss with no error.
        assert!(i64::from_value(&Value::Float(3.99)).is_err());
        assert!(i64::from_value(&Value::Float(-0.5)).is_err());
    }

    #[test]
    fn i64_from_value_rejects_an_out_of_range_float_instead_of_saturating() {
        // 1e30 used to silently become i64::MAX — a wrong number presented as a
        // correct one.
        assert!(i64::from_value(&Value::Float(1e30)).is_err());
        assert!(i64::from_value(&Value::Float(-1e30)).is_err());
        assert!(i64::from_value(&Value::Float(f64::INFINITY)).is_err());
        assert!(i64::from_value(&Value::Float(f64::NAN)).is_err());
        // The boundary itself: i64::MIN is exactly representable and in range;
        // one past i64::MAX is not.
        assert_eq!(
            i64::from_value(&Value::Float(i64::MIN as f64)).unwrap(),
            i64::MIN
        );
        assert!(i64::from_value(&Value::Float(9_223_372_036_854_775_808.0)).is_err());
    }

    #[test]
    fn i64_from_value_rejects_bool() {
        // A boolean column reading truthy/falsy numbers (bool::from_value) is a
        // documented convenience; an integer column silently reading a bool as
        // 0/1 is not — it's a type mix-up, same as f64::from_value already treats it.
        assert!(i64::from_value(&Value::Bool(true)).is_err());
        assert!(i64::from_value(&Value::Bool(false)).is_err());
    }

    #[test]
    fn find_key_parses_every_scalar_type() {
        assert_eq!(String::parse_find_key("hi"), Some("hi".to_string()));
        assert_eq!(i64::parse_find_key(" 42 "), Some(42));
        assert_eq!(i64::parse_find_key("not a number"), None);
        assert_eq!(f64::parse_find_key("1.5"), Some(1.5));
        assert_eq!(bool::parse_find_key("true"), Some(true));
    }

    #[test]
    fn find_key_for_option_always_parses_to_a_present_value_never_a_search_for_null() {
        // A nullable #[unique] column's lookup string still means "find the row
        // with this value," never "find a NULL row" — `find_by` takes a `&str`,
        // which has no way to spell "null" to begin with.
        assert_eq!(
            <Option<String> as FindKey>::parse_find_key("abc"),
            Some(Some("abc".to_string()))
        );
        assert_eq!(<Option<i64> as FindKey>::parse_find_key("7"), Some(Some(7)));
        // An inner value that doesn't parse still reports "no match," not a
        // false-positive `Some(None)` that would (nonsensically) search for NULL.
        assert_eq!(<Option<i64> as FindKey>::parse_find_key("nope"), None);
    }

    #[test]
    fn bool_is_strict_and_three_valued() {
        // Unrecognized text is an error, not a silent `false`.
        assert!(bool::from_value(&Value::Text("ture".into())).is_err());
        assert!(bool::from_value(&Value::Text("".into())).is_err());
        // A non-nullable bool has no value for NULL.
        assert!(bool::from_value(&Value::Null).is_err());
        // Falsy vocabulary still parses.
        assert!(!bool::from_value(&Value::Text("no".into())).unwrap());
        assert!(!bool::from_value(&Value::Text("0".into())).unwrap());
    }

    #[test]
    fn option_carries_the_null_third_state() {
        // NULL and blank text → None (the third state); a real value → Some.
        assert_eq!(Option::<bool>::from_value(&Value::Null).unwrap(), None);
        assert_eq!(
            Option::<bool>::from_value(&Value::Text("  ".into())).unwrap(),
            None
        );
        assert_eq!(
            Option::<bool>::from_value(&Value::Text("yes".into())).unwrap(),
            Some(true)
        );
        // Garbage is still an error, even through Option.
        assert!(Option::<bool>::from_value(&Value::Text("ture".into())).is_err());
        // Works for other inner types too.
        assert_eq!(Option::<i64>::from_value(&Value::Null).unwrap(), None);
        assert_eq!(
            Option::<i64>::from_value(&Value::Text("42".into())).unwrap(),
            Some(42)
        );
    }

    mod cast_scalar_tests {
        use super::*;
        use crate::resource::FieldType;

        #[test]
        fn casts_each_supported_type() {
            assert_eq!(
                cast_scalar(FieldType::Text, "hello"),
                Ok(Value::Text("hello".to_string()))
            );
            assert_eq!(cast_scalar(FieldType::Integer, " 42 "), Ok(Value::Int(42)));
            assert_eq!(cast_scalar(FieldType::Float, "4.5"), Ok(Value::Float(4.5)));
            assert_eq!(cast_scalar(FieldType::Bool, "yes"), Ok(Value::Bool(true)));
            assert_eq!(cast_scalar(FieldType::Bool, "0"), Ok(Value::Bool(false)));
        }

        #[test]
        fn rejects_blank_input_for_every_type() {
            for ft in [
                FieldType::Text,
                FieldType::Integer,
                FieldType::Float,
                FieldType::Bool,
            ] {
                assert_eq!(cast_scalar(ft, "   "), Err("must not be blank"));
            }
        }

        #[test]
        fn rejects_junk_input_with_a_type_specific_message() {
            assert_eq!(
                cast_scalar(FieldType::Integer, "abc"),
                Err("is not a valid integer")
            );
            assert_eq!(
                cast_scalar(FieldType::Float, "abc"),
                Err("is not a valid number")
            );
            assert_eq!(
                cast_scalar(FieldType::Bool, "maybe"),
                Err("is not a valid boolean")
            );
        }

        #[test]
        fn a_decimal_filter_value_parses_exactly() {
            use crate::resource::FieldType;
            assert_eq!(
                cast_scalar(FieldType::Numeric, " 1.50 "),
                Ok(Value::Decimal("1.50".parse().unwrap()))
            );
            assert!(cast_scalar(FieldType::Numeric, "1e3").is_err());
            assert!(cast_scalar(FieldType::Numeric, "").is_err());
        }

        #[test]
        fn a_decimal_reads_text_and_integers_but_never_a_float() {
            use onrush_core::Decimal;
            let d = |s: &str| s.parse::<Decimal>().unwrap();
            assert_eq!(
                Decimal::from_value(&Value::Text("0.10".into())).unwrap(),
                d("0.10")
            );
            assert_eq!(Decimal::from_value(&Value::Int(-4)).unwrap(), d("-4"));
            assert_eq!(
                Decimal::from_value(&Value::Decimal(d("2.5"))).unwrap(),
                d("2.5")
            );
            let err = Decimal::from_value(&Value::Float(0.1))
                .unwrap_err()
                .to_string();
            assert!(err.contains("never an f64"), "{err}");
            assert!(Decimal::from_value(&Value::Null).is_err());
            assert!(Decimal::from_value(&Value::Bool(true)).is_err());
            assert_eq!(
                Option::<Decimal>::from_value(&Value::Text(" ".into())).unwrap(),
                None
            );
            // And a decimal is never an integer or a bool by accident.
            assert!(i64::from_value(&Value::Decimal(d("1"))).is_err());
            assert!(bool::from_value(&Value::Decimal(d("1"))).is_err());
        }

        #[test]
        fn datetime_and_decimal_take_the_text_a_form_takes() {
            // ADR 0012: a date-time is epoch seconds, a minor-units amount is hundredths.
            assert_eq!(
                cast_scalar(FieldType::DateTime, "2026-01-01").unwrap(),
                Value::Int(1_767_225_600)
            );
            assert_eq!(
                cast_scalar(FieldType::DateTime, "1767225600").unwrap(),
                Value::Int(1_767_225_600)
            );
            assert!(cast_scalar(FieldType::DateTime, "yesterday").is_err());
            assert_eq!(
                cast_scalar(FieldType::Decimal, "12.34").unwrap(),
                Value::Int(1234)
            );
            assert!(cast_scalar(FieldType::Decimal, "1.234").is_err());
        }
    }
}
