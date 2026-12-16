//! The id vocabulary: [`IdKind`], [`RecordId`] and the type-erased [`AnyId`].
//!
//! The vocabulary for app-definable record keys and user (actor) ids: `i64` (the
//! default) or [`uuid::Uuid`]. This module only defines the types; the framework
//! starts taking them in later releases (the K slices of the v0.18.0 plan).
//! Generic code that knows the key type works with
//! [`RecordId`]; code that sits behind a trait object, or carries "some user id"
//! around (an [`Actor`](crate::Actor), a session value, a topic name), works with
//! the `Copy`, 24-byte [`AnyId`].
//!
//! # Canonical text form
//!
//! [`AnyId`]'s `Display` is decimal for an `Int` and a lowercase hyphenated uuid
//! for a `Uuid`. [`FromStr`] reads exactly that: it tries `i64` first (what a
//! session value or OAuth `sub` has always been), then a *canonical* uuid only.
//! The simple, braced, urn and uppercase uuid forms are refused, so one user never
//! gets two topic names. The integer side is deliberately as lenient as
//! `str::parse::<i64>` (`+7` and `007` read as `7`), because that is exactly how
//! session values and OAuth subjects are read today; onrush always *writes* through
//! `Display`, so its own text is canonical either way. Where a *record* id comes
//! from a URL or a tool argument, the key type's own `FromStr` applies instead, and
//! `Uuid`'s accepts the lenient forms.
//!
//! ```
//! use onrush_core::id::AnyId;
//!
//! let uuid = "67e55044-10b1-426f-9247-bb680e5fe0c8";
//! assert_eq!("42".parse::<AnyId>().unwrap(), 42);
//! assert_eq!("-7".parse::<AnyId>().unwrap(), -7);
//! assert_eq!(uuid.parse::<AnyId>().unwrap().to_string(), uuid);
//! assert!("67E55044-10B1-426F-9247-BB680E5FE0C8".parse::<AnyId>().is_err());
//! assert!("67e5504410b1426f9247bb680e5fe0c8".parse::<AnyId>().is_err());
//! assert!("urn:uuid:67e55044-10b1-426f-9247-bb680e5fe0c8".parse::<AnyId>().is_err());
//! assert!("{67e55044-10b1-426f-9247-bb680e5fe0c8}".parse::<AnyId>().is_err());
//! ```
//!
//! # Writing an id parameter
//!
//! Anything that *writes* an id takes `impl Into<AnyId>`, so a bare literal works:
//!
//! ```
//! use onrush_core::id::AnyId;
//!
//! fn f(_: impl Into<AnyId>) {}
//! f(7);
//! f(7_i64);
//! f(uuid::Uuid::nil());
//! ```
//!
//! Generic code over a key type bounds on [`RecordId`]; a literal still infers `i64`
//! because `i64` is the only integer implementation:
//!
//! ```
//! use onrush_core::id::{IdKind, RecordId};
//!
//! fn g<K: RecordId>(_: K) -> IdKind { K::KIND }
//! assert_eq!(g(7), IdKind::Int);
//! assert_eq!(g(uuid::Uuid::nil()), IdKind::Uuid);
//! ```
//!
//! A kind mismatch converts into [`Error`](crate::Error) as `401`, so `?` works:
//!
//! ```
//! use onrush_core::{Result, id::AnyId};
//!
//! fn owner_column(owner: AnyId) -> Result<i64> {
//!     Ok(i64::try_from(owner)?)
//! }
//! assert_eq!(owner_column(AnyId::from(5)).unwrap(), 5);
//! let err = owner_column(AnyId::from(uuid::Uuid::nil())).unwrap_err();
//! assert_eq!(err.status_code(), 401);
//! ```
//!
//! The `user:{id}` topic idiom compares in `AnyId` space (`ParseAnyIdError` is
//! `PartialEq`, as `ParseIntError` is):
//!
//! ```
//! use onrush_core::id::AnyId;
//!
//! let actor_id = AnyId::from(7);
//! let id = "7";
//! assert!(id.parse::<AnyId>() == Ok(actor_id));
//! ```
//!
//! # What does not exist
//!
//! `AnyId` implements `PartialEq<i64>` and `PartialEq<Uuid>`, but `i64` and `Uuid`
//! deliberately do **not** implement `PartialEq<AnyId>`: comparisons are written one
//! way, `id == 7`, and onrush adds no comparison targets to types it doesn't own.
//!
//! ```compile_fail,E0277
//! use onrush_core::id::AnyId;
//! let _ = 7_i64 == AnyId::from(7);
//! ```
//!
//! ```compile_fail,E0277
//! use onrush_core::id::AnyId;
//! let _ = uuid::Uuid::nil() == AnyId::from(uuid::Uuid::nil());
//! ```
//!
//! Only `i64` and `Uuid` (and, later, app newtypes) are keys; a `String` is not:
//!
//! ```compile_fail,E0277
//! use onrush_core::id::RecordId;
//! fn needs_id<K: RecordId>() {}
//! needs_id::<String>();
//! ```

use std::fmt;
use std::hash::Hash;
use std::str::FromStr;

use serde::de::{self, DeserializeOwned};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// Which kind of value an id is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum IdKind {
    /// A 64-bit integer.
    Int,
    /// A [`uuid::Uuid`].
    Uuid,
}

impl fmt::Display for IdKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            IdKind::Int => "int",
            IdKind::Uuid => "uuid",
        })
    }
}

/// A type usable as a record key or user id.
///
/// Implemented for `i64` and [`uuid::Uuid`]. The bounds, [`KIND`](RecordId::KIND),
/// the canonical text form and the [`AnyId`] mapping are public contract. Apps can
/// implement it only for their own types: the `TryFrom<AnyId>` bound cannot be
/// implemented for a foreign type, so no app can add a second integer impl and
/// break literal inference.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be used as an id",
    label = "not a `RecordId`",
    note = "the `#[key]` / `#[rush(actor)]` column must be `uuid::Uuid` (or `i64` on PostgreSQL)"
)]
pub trait RecordId:
    Copy
    + Eq
    + Ord
    + Hash
    + fmt::Debug
    + fmt::Display
    + FromStr
    + Serialize
    + DeserializeOwned
    + Into<AnyId>
    + TryFrom<AnyId, Error = IdKindMismatch>
    + Send
    + Sync
    + 'static
{
    /// The kind of value this id is.
    const KIND: IdKind;
}

impl RecordId for i64 {
    const KIND: IdKind = IdKind::Int;
}

impl RecordId for Uuid {
    const KIND: IdKind = IdKind::Uuid;
}

/// A type-erased id: an `i64` or a [`Uuid`]. `Copy`, 24 bytes.
///
/// `Display` is the one canonical text form (decimal, or lowercase hyphenated
/// uuid); [`FromStr`] reads it back. Serde is untagged: `Int` is a JSON number and
/// `Uuid` a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum AnyId {
    /// An integer id.
    Int(i64),
    /// A uuid id.
    Uuid(Uuid),
}

impl AnyId {
    /// Which kind this id is.
    pub fn kind(self) -> IdKind {
        match self {
            AnyId::Int(_) => IdKind::Int,
            AnyId::Uuid(_) => IdKind::Uuid,
        }
    }

    /// The integer, if this is an `Int`. Takes `self` so it works as
    /// `id.and_then(AnyId::as_i64)` on an `Option<AnyId>`.
    ///
    /// ```
    /// use onrush_core::id::AnyId;
    /// assert_eq!(Some(AnyId::from(7)).and_then(AnyId::as_i64), Some(7));
    /// ```
    pub fn as_i64(self) -> Option<i64> {
        match self {
            AnyId::Int(n) => Some(n),
            AnyId::Uuid(_) => None,
        }
    }

    /// The uuid, if this is a `Uuid`. Takes `self` so it works as
    /// `id.and_then(AnyId::as_uuid)` on an `Option<AnyId>`.
    ///
    /// ```
    /// use onrush_core::id::AnyId;
    /// let u = uuid::Uuid::nil();
    /// assert_eq!(Some(AnyId::from(u)).and_then(AnyId::as_uuid), Some(u));
    /// ```
    pub fn as_uuid(self) -> Option<Uuid> {
        match self {
            AnyId::Uuid(u) => Some(u),
            AnyId::Int(_) => None,
        }
    }
}

impl From<i64> for AnyId {
    fn from(n: i64) -> Self {
        AnyId::Int(n)
    }
}

/// So a bare integer literal passed as `impl Into<AnyId>` compiles.
impl From<i32> for AnyId {
    fn from(n: i32) -> Self {
        AnyId::Int(i64::from(n))
    }
}

impl From<Uuid> for AnyId {
    fn from(u: Uuid) -> Self {
        AnyId::Uuid(u)
    }
}

impl TryFrom<AnyId> for i64 {
    type Error = IdKindMismatch;
    fn try_from(id: AnyId) -> Result<Self, IdKindMismatch> {
        match id {
            AnyId::Int(n) => Ok(n),
            other => Err(IdKindMismatch {
                expected: IdKind::Int,
                got: other.kind(),
            }),
        }
    }
}

impl TryFrom<AnyId> for Uuid {
    type Error = IdKindMismatch;
    fn try_from(id: AnyId) -> Result<Self, IdKindMismatch> {
        match id {
            AnyId::Uuid(u) => Ok(u),
            other => Err(IdKindMismatch {
                expected: IdKind::Uuid,
                got: other.kind(),
            }),
        }
    }
}

// Comparisons live on `AnyId` only: they are written one way (`id == 7`), and
// onrush adds no comparison targets to `i64` or `Uuid`, which it doesn't own.
impl PartialEq<i64> for AnyId {
    fn eq(&self, other: &i64) -> bool {
        matches!(self, AnyId::Int(n) if n == other)
    }
}

impl PartialEq<Uuid> for AnyId {
    fn eq(&self, other: &Uuid) -> bool {
        matches!(self, AnyId::Uuid(u) if u == other)
    }
}

impl fmt::Display for AnyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AnyId::Int(n) => fmt::Display::fmt(n, f),
            AnyId::Uuid(u) => fmt::Display::fmt(&u.hyphenated(), f),
        }
    }
}

impl FromStr for AnyId {
    type Err = ParseAnyIdError;

    fn from_str(s: &str) -> Result<Self, ParseAnyIdError> {
        // Exactly today's session / OAuth parse, so values written before ids were
        // definable read back identically.
        if let Ok(n) = s.parse::<i64>() {
            return Ok(AnyId::Int(n));
        }
        // A uuid only in its canonical form (36 chars, lowercase, hyphenated).
        if s.len() == 36
            && let Ok(u) = Uuid::parse_str(s)
            && u.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == s
        {
            return Ok(AnyId::Uuid(u));
        }
        Err(ParseAnyIdError { _private: () })
    }
}

impl Serialize for AnyId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            AnyId::Int(n) => s.serialize_i64(*n),
            AnyId::Uuid(u) => s.collect_str(&u.hyphenated()),
        }
    }
}

impl<'de> Deserialize<'de> for AnyId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl de::Visitor<'_> for V {
            type Value = AnyId;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an integer id or a canonical uuid string")
            }
            fn visit_i64<E: de::Error>(self, n: i64) -> Result<AnyId, E> {
                Ok(AnyId::Int(n))
            }
            fn visit_u64<E: de::Error>(self, n: u64) -> Result<AnyId, E> {
                i64::try_from(n)
                    .map(AnyId::Int)
                    .map_err(|_| E::custom("integer id out of range for i64"))
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<AnyId, E> {
                s.parse().map_err(E::custom)
            }
        }
        d.deserialize_any(V)
    }
}

/// An id of one kind was found where the other kind was required.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdKindMismatch {
    /// The kind that was required.
    pub expected: IdKind,
    /// The kind that was found.
    pub got: IdKind,
}

impl fmt::Display for IdKindMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "id kind mismatch: expected {}, got {}",
            self.expected, self.got
        )
    }
}

impl std::error::Error for IdKindMismatch {}

/// A mismatched kind means the caller's identity does not belong to this app (in
/// development, typically another app's cookie), so it maps to `401`, never `500`.
impl From<IdKindMismatch> for crate::Error {
    fn from(e: IdKindMismatch) -> Self {
        // The kinds stay in the log: the public message must not tell a client
        // which id kind the app uses.
        tracing::debug!(expected = %e.expected, got = %e.got, "id kind mismatch");
        crate::Error::unauthorized("authentication required")
    }
}

/// `<AnyId as FromStr>::Err`: the text is neither a decimal `i64` nor a canonical
/// lowercase hyphenated uuid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseAnyIdError {
    _private: (),
}

impl fmt::Display for ParseAnyIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a decimal integer id or a canonical (lowercase, hyphenated) uuid")
    }
}

impl std::error::Error for ParseAnyIdError {}

#[cfg(test)]
mod tests {
    use super::*;

    const U: &str = "67e55044-10b1-426f-9247-bb680e5fe0c8";

    fn u() -> Uuid {
        Uuid::parse_str(U).unwrap()
    }

    #[test]
    fn size_and_copy() {
        assert_eq!(std::mem::size_of::<AnyId>(), 24);
        fn is_copy<T: Copy>() {}
        is_copy::<AnyId>();
    }

    #[test]
    fn display_fromstr_round_trip() {
        for id in [AnyId::Int(42), AnyId::Int(-7), AnyId::Uuid(u())] {
            assert_eq!(id.to_string().parse::<AnyId>().unwrap(), id);
        }
        assert_eq!(AnyId::Uuid(u()).to_string(), U);
        assert_eq!(AnyId::Int(-7).to_string(), "-7");
    }

    #[test]
    fn parse_forms() {
        assert_eq!("42".parse::<AnyId>().unwrap(), AnyId::Int(42));
        assert_eq!("-7".parse::<AnyId>().unwrap(), AnyId::Int(-7));
        assert_eq!(U.parse::<AnyId>().unwrap(), AnyId::Uuid(u()));
        for bad in [
            "67e5504410b1426f9247bb680e5fe0c8",
            "{67e55044-10b1-426f-9247-bb680e5fe0c8}",
            "urn:uuid:67e55044-10b1-426f-9247-bb680e5fe0c8",
            "67E55044-10B1-426F-9247-BB680E5FE0C8",
            "",
            " 42",
            "4.2",
            "9223372036854775808",
        ] {
            assert!(bad.parse::<AnyId>().is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn serde_untagged() {
        assert_eq!(serde_json::to_string(&AnyId::Int(42)).unwrap(), "42");
        assert_eq!(
            serde_json::to_string(&AnyId::Uuid(u())).unwrap(),
            format!("\"{U}\"")
        );
        assert_eq!(serde_json::from_str::<AnyId>("42").unwrap(), AnyId::Int(42));
        assert_eq!(
            serde_json::from_str::<AnyId>(&format!("\"{U}\"")).unwrap(),
            AnyId::Uuid(u())
        );
        assert!(serde_json::from_str::<AnyId>("\"ABC\"").is_err());
        assert!(serde_json::from_str::<AnyId>("1.5").is_err());
        assert!(serde_json::from_str::<AnyId>("18446744073709551615").is_err());
    }

    #[test]
    fn try_from_mismatch() {
        let err = i64::try_from(AnyId::Uuid(u())).unwrap_err();
        assert_eq!(
            err,
            IdKindMismatch {
                expected: IdKind::Int,
                got: IdKind::Uuid
            }
        );
        let msg = err.to_string();
        assert!(msg.contains("int") && msg.contains("uuid"), "{msg}");
        let err = Uuid::try_from(AnyId::Int(1)).unwrap_err();
        assert_eq!((err.expected, err.got), (IdKind::Uuid, IdKind::Int));

        let e: crate::Error = err.into();
        assert_eq!(e.status_code(), 401);
        assert!(matches!(e, crate::Error::Unauthorized(_)));
        // The public text never reveals which id kind the app uses.
        let public = e.to_string();
        assert!(
            !public.contains("uuid") && !public.contains("int"),
            "{public}"
        );
    }

    #[test]
    fn eq_against_raw() {
        assert!(AnyId::Int(7) == 7);
        assert!(AnyId::Int(7) != 8);
        assert!(AnyId::Uuid(u()) == u());
        assert!(AnyId::Int(7) != u());
        assert!(AnyId::Uuid(u()) != 7);
    }

    #[test]
    fn accessors_and_kind() {
        assert_eq!(AnyId::from(3).as_i64(), Some(3));
        assert_eq!(AnyId::from(3).as_uuid(), None);
        assert_eq!(AnyId::from(u()).as_uuid(), Some(u()));
        assert_eq!(AnyId::from(u()).as_i64(), None);
        assert_eq!(AnyId::from(3).kind(), IdKind::Int);
        assert_eq!(<i64 as RecordId>::KIND, IdKind::Int);
        assert_eq!(<Uuid as RecordId>::KIND, IdKind::Uuid);
    }
}
