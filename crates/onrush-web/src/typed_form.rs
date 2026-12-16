//! Request types for forms that do more than edit one resource.
use crate::Params;
use onrush_core::{Error, Result};
use std::collections::BTreeMap;

/// Decode a complete form or one indexed row. Derive this on named structs.
pub trait FromParams: Sized {
    fn from_params(params: &Params) -> Result<Self>;
    fn from_params_in(params: &Params, _locale: &str) -> Result<Self> {
        Self::from_params(params)
    }
}

/// One form control. Derive `FormValue` on a fieldless enum to accept its
/// snake_case names or `#[rush(rename = "…")]` values. Implement the trait
/// yourself for locale-specific input or custom error messages.
pub trait FormValue: Sized {
    fn parse_value(value: &str) -> Result<Self>;
    fn parse_in(value: &str, _locale: &str) -> Result<Self> {
        Self::parse_value(value)
    }
    fn from_scalar_in(value: Option<&str>, locale: &str) -> Result<Self> {
        if locale == "en" {
            return Self::from_scalar(value);
        }
        match value {
            Some(v) => Self::parse_in(v, locale),
            None => Self::from_scalar(None),
        }
    }
    fn from_scalar(value: Option<&str>) -> Result<Self> {
        Self::parse_value(value.ok_or_else(missing)?)
    }
}
fn missing() -> Error {
    Error::invalid_builtin("form_missing", "Missing form field.")
}
impl FormValue for String {
    fn parse_value(value: &str) -> Result<Self> {
        Ok(value.to_owned())
    }
}
impl FormValue for bool {
    fn parse_value(value: &str) -> Result<Self> {
        match value {
            "true" | "on" | "1" => Ok(true),
            "false" | "off" | "0" => Ok(false),
            _ => Err(Error::invalid_builtin(
                "form_checkbox",
                "Invalid checkbox value.",
            )),
        }
    }
    fn from_scalar(value: Option<&str>) -> Result<Self> {
        value
            .map(Self::parse_value)
            .transpose()
            .map(Option::unwrap_or_default)
    }
}
impl FormValue for onrush_core::Decimal {
    fn parse_value(value: &str) -> Result<Self> {
        Self::parse_in(value, "en")
    }
    fn parse_in(value: &str, locale: &str) -> Result<Self> {
        crate::form_for::parse_decimal(value, locale)
    }
}
// HTML month controls submit YYYY-MM regardless of the display locale.
impl FormValue for onrush_core::time::BusinessMonth {
    fn parse_value(value: &str) -> Result<Self> {
        value.trim().parse()
    }
}
impl FormValue for onrush_core::time::BusinessDate {
    fn parse_value(value: &str) -> Result<Self> {
        value.trim().parse()
    }
    fn parse_in(value: &str, locale: &str) -> Result<Self> {
        let value = value.trim();
        let polish = locale
            .split('-')
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("pl"));
        if value.len() == 10 && (polish || locale.eq_ignore_ascii_case("en-US")) {
            let mut parts = value.split(if polish { '.' } else { '/' });
            if let (Some(a), Some(b), Some(year), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            {
                let (day, month) = if polish { (a, b) } else { (b, a) };
                return format!("{year}-{month}-{day}").parse();
            }
        }
        Self::parse_value(value)
    }
}
impl<T: FormValue> FormValue for Option<T> {
    fn parse_in(value: &str, locale: &str) -> Result<Self> {
        if value.trim().is_empty() {
            Ok(None)
        } else {
            T::parse_in(value, locale).map(Some)
        }
    }
    fn parse_value(value: &str) -> Result<Self> {
        if value.trim().is_empty() {
            Ok(None)
        } else {
            T::parse_value(value).map(Some)
        }
    }
    fn from_scalar(value: Option<&str>) -> Result<Self> {
        Self::parse_value(value.unwrap_or_default())
    }
}
macro_rules! numbers {
    ($($t:ty),*) => {$(impl FormValue for $t {
        fn parse_value(value:&str)->Result<Self>{value.trim().parse().map_err(|_|Error::invalid_builtin("form_number", "Invalid number."))}
    })*};
}
numbers!(
    i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize
);

impl Params {
    /// Parse the controls declared in a form type. Extra controls are ignored.
    pub fn parse_form<T: FromParams>(&self) -> Result<T> {
        T::from_params(self)
    }
    /// Pass the request locale to all controls, including nested rows.
    pub fn parse_form_in<T: FromParams>(&self, locale: &str) -> Result<T> {
        T::from_params_in(self, locale)
    }
    #[doc(hidden)]
    pub fn required_value(&self, name: &str) -> Result<&str> {
        self.single(name)?.ok_or_else(missing)
    }
    /// Decode sparse rows in numeric order. Keep the index on validation errors.
    pub fn typed_rows<T: FromParams>(&self, name: &str) -> Result<BTreeMap<usize, T>> {
        self.typed_rows_in(name, "en")
    }
    pub fn typed_rows_in<T: FromParams>(
        &self,
        name: &str,
        locale: &str,
    ) -> Result<BTreeMap<usize, T>> {
        let mut errors = FormFields::default();
        let mut out = BTreeMap::new();
        for (i, row) in self.rows(name)? {
            if let Some(value) = errors.capture(
                name,
                row.parse_form_in(locale).map_err(|e| e.in_row(name, i)),
            )? {
                out.insert(i, value);
            }
        }
        errors.finish()?;
        Ok(out)
    }
    /// Repeated controls arrive in order, with a copy of the last value at the bare key.
    pub fn repeated<T: FormValue>(&self, name: &str) -> Result<Vec<T>> {
        self.repeated_in(name, "en")
    }
    pub fn repeated_in<T: FormValue>(&self, name: &str, locale: &str) -> Result<Vec<T>> {
        let prefix = format!("{name}[");
        let count = self
            .0
            .range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
            .count();
        let values = self.get_all(name);
        if count != 0
            && (count < 2 || values.len() != count || values.last().copied() != self.get(name))
        {
            return Err(Error::invalid_builtin(
                "form_repeated",
                "Malformed repeated form field.",
            ));
        }
        let mut errors = FormFields::default();
        let mut out = Vec::new();
        for (i, v) in values.into_iter().enumerate() {
            if let Some(value) = errors.capture(&format!("{name}[{i}]"), T::parse_in(v, locale))? {
                out.push(value);
            }
        }
        errors.finish()?;
        Ok(out)
    }
    /// Decode fields such as hours_42. Validate the id against the caller's scope before use.
    pub fn prefixed<T: FormValue>(&self, prefix: &str) -> Result<BTreeMap<i64, T>> {
        self.prefixed_in(prefix, "en")
    }
    pub fn prefixed_in<T: FormValue>(
        &self,
        prefix: &str,
        locale: &str,
    ) -> Result<BTreeMap<i64, T>> {
        let mut errors = FormFields::default();
        let mut result = BTreeMap::new();
        for (k, v) in self.0.range(prefix.to_owned()..) {
            let Some(suffix) = k.strip_prefix(prefix) else {
                break;
            };
            let id = suffix
                .parse::<i64>()
                .ok()
                .filter(|n| n.to_string() == suffix)
                .ok_or_else(|| Error::invalid_builtin("form_id", "Invalid form field id."))?;
            if let Some(value) = errors.capture(k, T::parse_in(v, locale))? {
                result.insert(id, value);
            }
        }
        errors.finish()?;
        Ok(result)
    }
}

/// Internal support for derived forms. Keep collecting validation errors, but stop
/// at any other error so that a permission or storage failure always reaches the caller.
#[doc(hidden)]
#[derive(Default)]
pub struct FormFields(onrush_core::error::ValidationErrors);
impl FormFields {
    pub fn invalid_choice() -> Error {
        Error::invalid_builtin("form_choice", "Invalid choice.")
    }

    pub fn capture<T>(&mut self, key: &str, result: Result<T>) -> Result<Option<T>> {
        match result.map_err(|e| e.in_field(key)) {
            Ok(v) => Ok(Some(v)),
            Err(Error::Validation(errors)) if !errors.is_empty() => {
                self.0.absorb_new(&errors);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
    pub fn finish(self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Error::Validation(self.0))
        }
    }
    pub fn required(value: Option<&str>) -> Result<&str> {
        value
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| Error::invalid_builtin("blank", "can't be blank"))
    }
}
