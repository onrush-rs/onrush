//! Store typed documents in text columns. Use `JsonDoc<T>` on a resource or
//! [`JsonColumn`] to keep an existing String field. Both use [`Changeset::put_json`].
use crate::{Changeset, FieldRef, ServerSet, Settable};
use onrush_core::{Error, Result};
use serde::{Serialize, de::DeserializeOwned};
use std::marker::PhantomData;

/// A JSON document in a text column. The original column keeps its write class and visibility.
pub struct JsonColumn<R, T, W = ServerSet> {
    field: FieldRef<R, String, W>,
    get: fn(&R) -> &str,
    marker: PhantomData<fn() -> T>,
}
impl<R, T, W> JsonColumn<R, T, W> {
    /// Pair the field with its getter, e.g. `JsonColumn::new(Self::BODY, |row| &row.body)`.
    pub const fn new(field: FieldRef<R, String, W>, get: fn(&R) -> &str) -> Self {
        Self {
            field,
            get,
            marker: PhantomData,
        }
    }
    /// Decode without including private values in errors.
    pub fn read(&self, row: &R) -> Result<T>
    where
        T: DeserializeOwned,
    {
        serde_json::from_str((self.get)(row))
            .map_err(|_| Error::internal(format!("Invalid JSON in {}", self.field.name())))
    }
}
mod sealed {
    use super::*;
    pub trait Sealed {}
    impl<R, T, W> Sealed for JsonColumn<R, T, W> {}
    impl<R, T, W> Sealed for FieldRef<R, toasty::Json<T>, W> {}
    impl<R, T, W> Sealed for FieldRef<R, Option<toasty::Json<T>>, W> {}
}
/// A JSON write target. Only a settable document handle or text adapter qualifies.
pub trait DocumentField<R, T>: sealed::Sealed {
    #[doc(hidden)]
    fn column_name(self) -> &'static str;
}
impl<R, T, W: Settable> DocumentField<R, T> for JsonColumn<R, T, W> {
    fn column_name(self) -> &'static str {
        self.field.name()
    }
}
impl<R, T, W: Settable> DocumentField<R, T> for FieldRef<R, toasty::Json<T>, W> {
    fn column_name(self) -> &'static str {
        self.name()
    }
}
impl<R, T, W: Settable> DocumentField<R, T> for FieldRef<R, Option<toasty::Json<T>>, W> {
    fn column_name(self) -> &'static str {
        self.name()
    }
}
impl<R> Changeset<R> {
    /// Encode a document of the column's declared type before the write.
    pub fn put_json<T: Serialize>(
        self,
        column: impl DocumentField<R, T>,
        value: &T,
    ) -> Result<Self> {
        let name = column.column_name();
        let text = serde_json::to_string(value)
            .map_err(|_| Error::internal(format!("Cannot encode JSON for {name}")))?;
        Ok(Self::from_raw(self.into_raw().put(name, text)))
    }
}

impl<T> crate::FieldTypeOf for toasty::Json<T> {
    const FIELD_TYPE: crate::FieldType = crate::FieldType::Text;
}
impl<T: DeserializeOwned> crate::FromValue for toasty::Json<T> {
    fn from_value(value: &crate::Value) -> Result<Self> {
        let crate::Value::Text(text) = value else {
            return Err(Error::internal("Expected a JSON document"));
        };
        serde_json::from_str(text)
            .map(toasty::Json)
            .map_err(|_| Error::internal("Invalid stored JSON document"))
    }
}
impl<T: Serialize> From<toasty::Json<T>> for crate::Value {
    fn from(doc: toasty::Json<T>) -> Self {
        // Only used for a read-only projection of an already stored value.
        serde_json::to_string(&doc.0)
            .map(Self::Text)
            .unwrap_or(Self::Null)
    }
}

/// Preserve the text wire format of existing readonly documents.
#[doc(hidden)]
pub trait Wire {
    fn encoded(&self) -> serde_json::Result<Option<String>>;
}
impl<T: Serialize> Wire for toasty::Json<T> {
    fn encoded(&self) -> serde_json::Result<Option<String>> {
        serde_json::to_string(&self.0).map(Some)
    }
}
impl<T: Serialize> Wire for Option<toasty::Json<T>> {
    fn encoded(&self) -> serde_json::Result<Option<String>> {
        self.as_ref()
            .map(|d| serde_json::to_string(&d.0))
            .transpose()
    }
}
#[doc(hidden)]
pub fn wire(value: &impl Wire) -> serde_json::Result<Option<String>> {
    value.encoded()
}
