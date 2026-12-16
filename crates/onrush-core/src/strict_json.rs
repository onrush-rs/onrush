//! Import JSON without silently losing a repeated field.
//! A map usually keeps just the last value for a key. Check every object
//! before decoding the original text into the requested Rust type.
use serde::de::{
    Deserialize, DeserializeOwned, Deserializer, Error, MapAccess, SeqAccess, Visitor,
};
use std::collections::BTreeSet;
use std::fmt;

struct UniqueKeys;

impl<'de> Deserialize<'de> for UniqueKeys {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(UniqueKeys)
    }
}

impl<'de> Visitor<'de> for UniqueKeys {
    type Value = Self;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON with unique object keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        // Each object gets its own set. Sibling objects may reuse a key.
        let mut keys = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(A::Error::custom("duplicate_key"));
            }
            map.next_value::<Self>()?;
        }
        Ok(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }
}

/// Reject duplicate keys at any depth. Errors contain the kind and location,
/// without copying the input into logs.
pub fn parse<T: DeserializeOwned>(source: &str) -> Result<T, String> {
    fn location(e: serde_json::Error) -> String {
        let kind = if e.to_string().starts_with("duplicate_key ") {
            "duplicate_key"
        } else {
            "format"
        };
        format!("{kind} {}:{}", e.line(), e.column())
    }
    serde_json::from_str::<UniqueKeys>(source).map_err(location)?;
    serde_json::from_str(source).map_err(location)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keys_are_compared_after_unescaping_and_only_in_their_object() {
        let err = parse::<serde_json::Value>(r#"[{"cash":1,"\u0063ash":2}]"#).unwrap_err();
        assert!(err.starts_with("duplicate_key 1:"));
        assert!(parse::<serde_json::Value>(r#"[{"cash":1},{"cash":2}]"#).is_ok());
        assert!(
            parse::<serde_json::Value>("{} {}")
                .unwrap_err()
                .starts_with("format ")
        );
    }
}
