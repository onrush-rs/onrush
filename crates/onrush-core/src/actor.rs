//! The [`Actor`] — *who* is performing a request or action.
//!
//! Borrowed from Ash: an **actor** is the principal on whose behalf work happens — usually
//! the logged-in user, sometimes a trusted internal caller (a background job, a seed
//! script), sometimes nobody (an anonymous visitor). Making it a first-class value, rather
//! than digging a user id out of the session by string key at each call site, gives
//! authorization one shared vocabulary across every surface (the web/JSON/AI policies, the
//! live pub/sub policy, and — in a later phase — the data layer).
//!
//! It's deliberately a *lightweight principal*, not the full user record: carrying the
//! whole row would tie this foundational crate to an app's `User` type. It carries the id and
//! the [`Claims`] (the role names and typed claims) that the app's claims source resolved, so a sync `#[policy]`
//! can ask [`Actor::has_role`]. A rule that needs more than that loads the record from the
//! repo on demand, keyed off [`Actor::user_id_as`].

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use crate::id::{AnyId, RecordId};

/// The roles and the typed claims of a user, resolved from the database by the app's claims
/// source.
///
/// A [`Claims`] value is either **resolved** (the roles and claims of the user, possibly none)
/// or **unresolved** (nobody has looked yet). [`Actor::user`] makes an actor with unresolved
/// claims. A request actor (`conn.actor()`, the JSON edge, the MCP edge) comes with resolved
/// claims when the app registered a claims source on its `Repo`. Build resolved claims by hand
/// with [`Claims::roles`] (a test, a seed) or read them from the database with
/// `Repo::resolve_actor`.
///
/// A **role** is a coarse name such as `"manager"`. A **claim** is a typed value under a
/// [`ClaimKey`], such as the shops that a manager runs. A claim key holds zero, one or many
/// values.
///
/// `Claims` is `Copy`, so an [`Actor`] stays `Copy`. The two parts are stored apart:
///
/// * Each distinct set of **roles** is stored once for the life of the process (interned). A
///   process holds at most [`Claims::MAX_SETS`] distinct role sets. Past that, a new role set
///   resolves to **no role** and onrush logs an error. Do not put a per-user value (an id) in a
///   role.
/// * The **typed claims** live in a table of at most [`Claims::MAX_CLAIM_SETS`] distinct sets.
///   When the table is full, a new set replaces a set that no actor resolved recently. So
///   per-user claims (the shops of each manager) never fill the table, and they never take the
///   roles of another user. An actor that reads a claim set after its replacement reads no
///   claim, and the data layer refuses the operation with a `500` (fail closed). A request
///   resolves its claims again, so only a request that runs while the table changes many
///   thousand sets can see this.
///
/// ```
/// use onrush_core::{Actor, ClaimKey, Claims};
///
/// const SHOP: ClaimKey<i64> = ClaimKey::new("shop_id");
///
/// let manager = Actor::user(7).with_claims(Claims::roles(["manager"]).with_all(SHOP, [3, 5]));
/// assert!(manager.has_role("manager"));
/// assert!(!manager.has_role("cashier"));
/// assert_eq!(manager.claims_of(SHOP), [3, 5]);
/// assert_eq!(manager.claim(SHOP), None); // two values: ask `claims_of`
/// assert!(!Actor::Anonymous.has_role("manager"));
/// assert!(Actor::Anonymous.claims_of(SHOP).is_empty());
/// ```
#[derive(Clone, Copy, Default)]
pub struct Claims {
    /// `None`: unresolved. Else a sorted, deduplicated, interned set.
    roles: Option<&'static [&'static str]>,
    /// The typed claims: `None` for no claim, else a handle into the claim table. Only set
    /// when `roles` is `Some`.
    values: Option<Handle>,
}

/// The typed claims of one set: claim name to its values. Ordered, so that equal sets are
/// stored once.
type Values = BTreeMap<String, BTreeSet<Repr>>;

/// The stored form of a claim value. Not public API.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Repr {
    Int(i64),
    Uuid(uuid::Uuid),
    Text(String),
    Bool(bool),
}

/// A type that a claim can hold: `i64`, `Uuid`, `String` and `bool`. Sealed.
pub trait ClaimValue: Sized + sealed::Sealed {
    #[doc(hidden)]
    fn to_repr(&self) -> Repr;
    #[doc(hidden)]
    fn from_repr(repr: &Repr) -> Option<Self>;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for i64 {}
    impl Sealed for uuid::Uuid {}
    impl Sealed for String {}
    impl Sealed for bool {}
}

impl ClaimValue for i64 {
    fn to_repr(&self) -> Repr {
        Repr::Int(*self)
    }
    fn from_repr(repr: &Repr) -> Option<Self> {
        match repr {
            Repr::Int(v) => Some(*v),
            _ => None,
        }
    }
}
impl ClaimValue for uuid::Uuid {
    fn to_repr(&self) -> Repr {
        Repr::Uuid(*self)
    }
    fn from_repr(repr: &Repr) -> Option<Self> {
        match repr {
            Repr::Uuid(v) => Some(*v),
            _ => None,
        }
    }
}
impl ClaimValue for String {
    fn to_repr(&self) -> Repr {
        Repr::Text(self.clone())
    }
    fn from_repr(repr: &Repr) -> Option<Self> {
        match repr {
            Repr::Text(v) => Some(v.clone()),
            _ => None,
        }
    }
}
impl ClaimValue for bool {
    fn to_repr(&self) -> Repr {
        Repr::Bool(*self)
    }
    fn from_repr(repr: &Repr) -> Option<Self> {
        match repr {
            Repr::Bool(v) => Some(*v),
            _ => None,
        }
    }
}

/// The name and the value type of one typed claim. Declare it once as a `const`, and use it to
/// write ([`Claims::with`]) and to read ([`Actor::claim`], [`Actor::claims_of`]) the claim, so
/// that both sides agree on the type.
///
/// ```
/// use onrush_core::{ClaimKey, Claims};
///
/// const SHOP: ClaimKey<uuid::Uuid> = ClaimKey::new("shop_id");
/// let claims = Claims::roles(["manager"]).with(SHOP, uuid::Uuid::nil());
/// # let _ = claims;
/// ```
pub struct ClaimKey<T> {
    name: &'static str,
    _type: std::marker::PhantomData<fn() -> T>,
}

impl<T> Clone for ClaimKey<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for ClaimKey<T> {}
impl<T> std::fmt::Debug for ClaimKey<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ClaimKey({})", self.name)
    }
}

impl<T: ClaimValue> ClaimKey<T> {
    /// A claim key. The name must not be blank (a compile error in a `const`).
    pub const fn new(name: &'static str) -> Self {
        assert!(!name.is_empty(), "a claim key needs a name");
        ClaimKey {
            name,
            _type: std::marker::PhantomData,
        }
    }

    /// The name of the claim.
    pub const fn name(&self) -> &'static str {
        self.name
    }
}

impl Claims {
    /// The most distinct role sets one process keeps.
    pub const MAX_SETS: usize = 4096;

    /// The most distinct sets of typed claims one process keeps at a time. A new set past it
    /// replaces a set that no actor resolved recently.
    pub const MAX_CLAIM_SETS: usize = 65_536;

    /// Claims that nobody has resolved yet. A policy that reads a role or a claim of an actor
    /// with these claims fails with a loud error (a `500`), never with a silent "no".
    pub const fn unresolved() -> Self {
        Claims {
            roles: None,
            values: None,
        }
    }

    /// Resolved claims with no role and no claim.
    pub fn none() -> Self {
        Claims {
            roles: Some(&[]),
            values: None,
        }
    }

    /// Resolved claims with exactly these roles and no typed claim. Blank names are dropped.
    pub fn roles<S: Into<String>>(roles: impl IntoIterator<Item = S>) -> Self {
        let set: BTreeSet<String> = roles
            .into_iter()
            .map(Into::into)
            .filter(|r| !r.trim().is_empty())
            .collect();
        if set.is_empty() {
            return Claims::none();
        }
        match intern(set) {
            Some(roles) => Claims {
                roles: Some(roles),
                values: None,
            },
            None => {
                tracing::error!(
                    max = Claims::MAX_SETS,
                    "too many distinct role sets in this process; the actor holds no role"
                );
                Claims::none()
            }
        }
    }

    /// These claims plus one more value of the typed claim `key`. Call it again to add a second
    /// value (a manager of two shops). A repeated value counts once. Unresolved claims become
    /// resolved, with this one claim. For many values, prefer [`with_all`](Self::with_all): it
    /// stores one set, where a chain of `with` stores one set for each step.
    ///
    /// ```
    /// use onrush_core::{ClaimKey, Claims};
    /// const SHOP: ClaimKey<i64> = ClaimKey::new("shop_id");
    /// let claims = Claims::roles(["manager"]).with(SHOP, 1).with(SHOP, 2);
    /// # let _ = claims;
    /// ```
    #[must_use]
    pub fn with<T: ClaimValue>(self, key: ClaimKey<T>, value: impl Into<T>) -> Self {
        self.with_all(key, [value])
    }

    /// [`with`](Self::with) for many values at once. An empty list adds nothing.
    #[must_use]
    pub fn with_all<T: ClaimValue, V: Into<T>>(
        self,
        key: ClaimKey<T>,
        values: impl IntoIterator<Item = V>,
    ) -> Self {
        let added: BTreeSet<Repr> = values.into_iter().map(|v| v.into().to_repr()).collect();
        let roles = Some(self.roles.unwrap_or(&[]));
        if added.is_empty() {
            return Claims {
                roles,
                values: self.values,
            };
        }
        let mut set: Values = match self.values {
            None => Values::new(),
            // A set that the table already replaced reads as no claim: the new set holds only
            // the values added here. This needs many thousand new sets between two calls.
            Some(handle) => load(handle).map(|v| (*v).clone()).unwrap_or_default(),
        };
        set.entry(key.name.to_owned()).or_default().extend(added);
        Claims {
            roles,
            values: Some(store(set)),
        }
    }

    /// Whether somebody resolved these claims.
    pub fn is_resolved(&self) -> bool {
        self.roles.is_some()
    }

    /// The role names, sorted. Empty for unresolved claims.
    pub fn role_names(&self) -> impl Iterator<Item = &'static str> {
        self.roles.unwrap_or(&[]).iter().copied()
    }

    /// The values of the typed claim `key`, sorted and without repeats. Empty for unresolved
    /// claims, and for a claim that holds no value of the type of `key`.
    pub fn values_of<T: ClaimValue>(&self, key: ClaimKey<T>) -> Vec<T> {
        self.stored_values()
            .and_then(|set| {
                set.get(key.name)
                    .map(|values| values.iter().filter_map(T::from_repr).collect())
            })
            .unwrap_or_default()
    }

    /// The stored typed claims, or `None` for no claim. A set that the table replaced records
    /// the read like an unresolved one, so that a policy fails loud instead of reading nothing.
    fn stored_values(&self) -> Option<std::sync::Arc<Values>> {
        let handle = self.values?;
        let found = load(handle);
        if found.is_none() {
            UNRESOLVED_READ.with(|flag| flag.set(true));
            tracing::error!(
                max = Claims::MAX_CLAIM_SETS,
                "the claims of this actor left the claim table before a rule read them; \
                 the actor holds no claim"
            );
        }
        found
    }

    /// The typed claims for a rule: records the read when the claims are unresolved.
    fn read_values(&self) -> Option<std::sync::Arc<Values>> {
        if self.roles.is_none() {
            UNRESOLVED_READ.with(|flag| flag.set(true));
            return None;
        }
        self.stored_values()
    }

    /// Whether these claims hold `role`. Unresolved claims record the question (see
    /// [`Actor::has_role`]) and answer `false`.
    fn has(&self, role: &str) -> bool {
        match self.roles {
            Some(set) => set.contains(&role),
            None => {
                UNRESOLVED_READ.with(|flag| flag.set(true));
                false
            }
        }
    }
}

impl std::fmt::Debug for Claims {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.roles, self.values) {
            (None, _) => f.write_str("unresolved"),
            (Some(roles), None) => f.debug_set().entries(roles.iter()).finish(),
            (Some(roles), Some(handle)) => {
                let mut out = f.debug_struct("Claims");
                out.field("roles", &roles);
                match load(handle) {
                    Some(values) => out.field("values", &*values),
                    None => out.field("values", &"(replaced)"),
                };
                out.finish()
            }
        }
    }
}

/// The one stored copy of each distinct role set.
fn intern(set: BTreeSet<String>) -> Option<&'static [&'static str]> {
    use std::sync::{Mutex, OnceLock};
    static SETS: OnceLock<Mutex<std::collections::HashMap<Vec<String>, &'static [&'static str]>>> =
        OnceLock::new();
    let key: Vec<String> = set.into_iter().collect();
    let mut sets = SETS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(found) = sets.get(&key) {
        return Some(found);
    }
    if sets.len() >= Claims::MAX_SETS {
        return None;
    }
    let names: Vec<&'static str> = key
        .iter()
        .map(|name| &*Box::leak(name.clone().into_boxed_str()))
        .collect();
    let stored: &'static [&'static str] = Box::leak(names.into_boxed_slice());
    sets.insert(key, stored);
    Some(stored)
}

/// A place in the claim table. `generation` changes each time the slot takes a new set, so a
/// handle to a replaced set never reads the set that replaced it.
#[derive(Clone, Copy, Debug)]
struct Handle {
    slot: u32,
    generation: u32,
}

struct Slot {
    generation: u32,
    values: std::sync::Arc<Values>,
    /// Set when an actor stores this set; cleared when the replacement hand passes. A set is
    /// replaced only when the hand finds it clear (the "clock" algorithm).
    recent: bool,
}

/// The typed claim sets in use, at most [`Claims::MAX_CLAIM_SETS`].
#[derive(Default)]
struct ClaimTable {
    slots: Vec<Slot>,
    index: std::collections::HashMap<std::sync::Arc<Values>, u32>,
    hand: usize,
}

fn table() -> &'static std::sync::RwLock<ClaimTable> {
    static TABLE: std::sync::OnceLock<std::sync::RwLock<ClaimTable>> = std::sync::OnceLock::new();
    TABLE.get_or_init(Default::default)
}

/// Store `values` (or find the equal set that is already stored) and return its handle.
fn store(values: Values) -> Handle {
    let mut table = table()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(&slot) = table.index.get(&values) {
        let entry = &mut table.slots[slot as usize];
        entry.recent = true;
        return Handle {
            slot,
            generation: entry.generation,
        };
    }
    let values = std::sync::Arc::new(values);
    if table.slots.len() < Claims::MAX_CLAIM_SETS {
        let slot = table.slots.len() as u32;
        table.slots.push(Slot {
            generation: 0,
            values: values.clone(),
            recent: true,
        });
        table.index.insert(values, slot);
        return Handle {
            slot,
            generation: 0,
        };
    }
    // Full: move the hand past the recent sets (clearing their mark) to the first set that no
    // actor stored since the last pass, and replace it. Two passes at most.
    let len = table.slots.len();
    loop {
        let at = table.hand;
        table.hand = (at + 1) % len;
        if table.slots[at].recent {
            table.slots[at].recent = false;
            continue;
        }
        let old = std::mem::replace(&mut table.slots[at].values, values.clone());
        table.index.remove(&old);
        let entry = &mut table.slots[at];
        entry.generation = entry.generation.wrapping_add(1);
        entry.recent = true;
        let generation = entry.generation;
        table.index.insert(values, at as u32);
        return Handle {
            slot: at as u32,
            generation,
        };
    }
}

/// The set behind `handle`, or `None` when the table replaced it.
fn load(handle: Handle) -> Option<std::sync::Arc<Values>> {
    let table = table()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = table.slots.get(handle.slot as usize)?;
    (entry.generation == handle.generation).then(|| entry.values.clone())
}

thread_local! {
    /// Set when a role or claim was read from unresolved claims on this thread.
    static UNRESOLVED_READ: Cell<bool> = const { Cell::new(false) };
}

/// Run a synchronous policy `f` and report whether it read a role or claim of an actor whose claims were
/// never resolved. The data layer wraps every policy call in it and turns `true` into an error.
/// Not public API.
#[doc(hidden)]
pub fn track_unresolved_reads<T>(f: impl FnOnce() -> T) -> (T, bool) {
    let before = UNRESOLVED_READ.with(|flag| flag.replace(false));
    let out = f();
    let tripped = UNRESOLVED_READ.with(|flag| flag.replace(before));
    UNRESOLVED_READ.with(|flag| flag.set(before || tripped));
    (out, tripped)
}

/// Who an action is being performed by.
///
/// `#[non_exhaustive]` so richer principals (e.g. an API key or service identity) can be
/// added later without breaking `match`es — handle the cases you care about plus a `_`.
///
/// Equality compares **identity only**: two `User` actors are equal when their ids are equal,
/// whatever their claims hold.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub enum Actor {
    /// No authenticated principal — an anonymous visitor. The default.
    #[default]
    Anonymous,
    /// An authenticated user, identified by primary key. The id is type-erased
    /// ([`AnyId`]): `i64` or `Uuid`, whichever the app's user model uses. Build one with
    /// [`Actor::user`]; read it back with [`user_any_id`](Actor::user_any_id) or
    /// [`user_id_as`](Actor::user_id_as). The claims hold the roles and typed claims of the user.
    User {
        /// The user id.
        id: AnyId,
        /// The roles and claims of the user, when resolved.
        claims: Claims,
    },
    /// A trusted internal caller (background jobs, seeds, migrations) that runs outside a
    /// request and skips every `#[policy]` and every owner rule. An `#[invariant]` (a data
    /// rule) still binds it. Set it deliberately in code; it is never produced from external
    /// input.
    System,
}

impl PartialEq for Actor {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Actor::Anonymous, Actor::Anonymous) | (Actor::System, Actor::System) => true,
            (Actor::User { id: a, .. }, Actor::User { id: b, .. }) => a == b,
            _ => false,
        }
    }
}
impl Eq for Actor {}

impl Actor {
    /// An authenticated user with the given id: `Actor::user(7_i64)` or
    /// `Actor::user(uuid)`. A bare integer literal works (`Actor::user(7)`); one that does
    /// not fit in an `i32` needs an `_i64` suffix (`Actor::user(5_000_000_000_i64)`).
    ///
    /// The claims are **unresolved**. Resolve them with `Repo::resolve_actor`, or set them with
    /// [`with_claims`](Actor::with_claims).
    pub fn user(id: impl Into<AnyId>) -> Actor {
        Actor::User {
            id: id.into(),
            claims: Claims::unresolved(),
        }
    }

    /// This actor with `claims`. A no-op for `Anonymous` and `System`.
    #[must_use]
    pub fn with_claims(self, claims: Claims) -> Actor {
        match self {
            Actor::User { id, .. } => Actor::User { id, claims },
            other => other,
        }
    }

    /// The claims of a user actor. `None` for `Anonymous` and `System`.
    pub fn claims(&self) -> Option<Claims> {
        match self {
            Actor::User { claims, .. } => Some(*claims),
            _ => None,
        }
    }

    /// Whether this is a user actor whose claims were never resolved.
    pub fn claims_unresolved(&self) -> bool {
        matches!(self, Actor::User { claims, .. } if !claims.is_resolved())
    }

    /// Whether this user holds `role`. For use in `#[policy]` functions.
    ///
    /// * `Anonymous` and `System` hold no role. `System` skips policies instead.
    /// * A user whose claims are **unresolved** also answers `false`, but the data layer sees
    ///   the read and refuses the whole operation with a `500` that names the fix. A policy
    ///   never denies by accident.
    pub fn has_role(&self, role: &str) -> bool {
        match self {
            Actor::User { claims, .. } => claims.has(role),
            _ => false,
        }
    }

    /// The one value of the typed claim `key`, or `None`. Use it for a claim that holds one
    /// value (a tenant). A claim that holds **several** values also gives `None`, so a rule never
    /// picks one of them by chance: read it with [`claims_of`](Actor::claims_of). `Anonymous`,
    /// `System` and a user with no such claim give `None`. An unresolved user gives `None` too,
    /// but the data layer sees the read and refuses the whole operation with a `500` (as for
    /// [`has_role`](Actor::has_role)).
    pub fn claim<T: ClaimValue>(&self, key: ClaimKey<T>) -> Option<T> {
        let mut values = self.claims_of(key).into_iter();
        match (values.next(), values.next()) {
            (Some(one), None) => Some(one),
            _ => None,
        }
    }

    /// Every value of the typed claim `key`, sorted: the shops that a manager runs. Empty for
    /// `Anonymous`, `System` and a user with no such claim. An empty list as a filter
    /// (`Product::SHOP_ID.is_in(actor.claims_of(SHOP))`) matches nothing, so the rule fails
    /// closed. See [`claim`](Actor::claim) for an unresolved user.
    pub fn claims_of<T: ClaimValue>(&self, key: ClaimKey<T>) -> Vec<T> {
        match self {
            Actor::User { claims, .. } => claims
                .read_values()
                .and_then(|set| {
                    set.get(key.name())
                        .map(|values| values.iter().filter_map(T::from_repr).collect())
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// Whether this user holds `value` under the typed claim `key`.
    pub fn has_claim<T: ClaimValue>(&self, key: ClaimKey<T>, value: impl Into<T>) -> bool {
        let repr = value.into().to_repr();
        match self {
            Actor::User { claims, .. } => claims.read_values().is_some_and(|set| {
                set.get(key.name())
                    .is_some_and(|values| values.contains(&repr))
            }),
            _ => false,
        }
    }

    /// Whether this user holds at least one of `roles`. See [`has_role`](Actor::has_role).
    pub fn has_any_role(&self, roles: &[&str]) -> bool {
        roles
            .iter()
            .fold(false, |any, role| self.has_role(role) | any)
    }

    /// The authenticated user's id, whatever its kind, if this actor is a
    /// [`User`](Actor::User).
    pub fn user_any_id(&self) -> Option<AnyId> {
        match self {
            Actor::User { id, .. } => Some(*id),
            _ => None,
        }
    }

    /// The authenticated user's id as `K` (`i64`, `Uuid` or an app id type), if this actor
    /// is a [`User`](Actor::User) whose id is of `K`'s kind. `None` for any other actor and
    /// for a user of the other kind.
    pub fn user_id_as<K: RecordId>(&self) -> Option<K> {
        self.user_any_id().and_then(|id| K::try_from(id).ok())
    }

    /// Whether this actor is the user `id`. An id of the other kind (a uuid against an `i64`
    /// user) is `false`, never a panic or a coercion. `Anonymous` and `System` are nobody:
    /// `System` skips policies, so it never reaches this check.
    ///
    /// ```
    /// use onrush_core::Actor;
    /// assert!(Actor::user(7).is(7_i64));
    /// assert!(!Actor::user(7).is(8_i64));
    /// assert!(!Actor::Anonymous.is(7_i64));
    /// ```
    pub fn is(&self, id: impl Into<AnyId>) -> bool {
        self.user_any_id() == Some(id.into())
    }

    /// Whether this actor is an authenticated user (not anonymous). [`System`](Actor::System)
    /// counts as authenticated — it's a trusted caller.
    pub fn is_authenticated(&self) -> bool {
        !matches!(self, Actor::Anonymous)
    }

    /// Whether this actor is the trusted internal [`System`](Actor::System) caller.
    pub fn is_system(&self) -> bool {
        matches!(self, Actor::System)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_and_unresolved_reads() {
        let manager = Actor::user(1).with_claims(Claims::roles(["manager", " "]));
        assert!(manager.has_role("manager"));
        assert!(!manager.has_role("admin"));
        assert!(manager.has_any_role(&["admin", "manager"]));
        assert_eq!(
            manager.claims().unwrap().role_names().collect::<Vec<_>>(),
            ["manager"]
        );
        assert_eq!(manager, Actor::user(1));
        assert_ne!(manager, Actor::user(2));
        let (_, tripped) = track_unresolved_reads(|| manager.has_role("x"));
        assert!(!tripped);
        let plain = Actor::user(1);
        assert!(plain.claims_unresolved());
        let (answer, tripped) = track_unresolved_reads(|| plain.has_role("manager"));
        assert!(!answer && tripped);
        let (_, tripped) =
            track_unresolved_reads(|| Actor::Anonymous.has_role("a") | Actor::System.has_role("a"));
        assert!(!tripped);
        // The probe nests: a read made inside stays visible to the outer probe.
        let (_, outer) = track_unresolved_reads(|| {
            let (_, inner) = track_unresolved_reads(|| plain.has_role("a"));
            assert!(inner);
        });
        assert!(outer);
    }

    const SHOP: ClaimKey<i64> = ClaimKey::new("shop_id");
    const NAME: ClaimKey<String> = ClaimKey::new("shop_id");

    #[test]
    fn typed_claims_hold_many_sorted_values() {
        let manager = Actor::user(1).with_claims(
            Claims::roles(["manager"])
                .with(SHOP, 5)
                .with(SHOP, 3)
                .with(SHOP, 5),
        );
        assert_eq!(manager.claims_of(SHOP), [3, 5]);
        // Two values: `claim` picks none of them.
        assert_eq!(manager.claim(SHOP), None);
        let one = Actor::user(1).with_claims(Claims::none().with(SHOP, 4));
        assert_eq!(one.claim(SHOP), Some(4));
        assert!(manager.has_claim(SHOP, 5));
        assert!(!manager.has_claim(SHOP, 4));
        assert!(manager.has_role("manager"));
        // Another type under the same name reads nothing.
        assert!(manager.claims_of(NAME).is_empty());
        // `with_all` adds many, and an empty list adds nothing.
        let all = Claims::none()
            .with_all(SHOP, [1, 2])
            .with_all(SHOP, Vec::<i64>::new());
        assert_eq!(Actor::user(2).with_claims(all).claims_of(SHOP), [1, 2]);
        // Equal sets are one stored set.
        let (a, b) = (
            Claims::roles(["a"]).with(SHOP, 1).values.unwrap(),
            Claims::roles(["a"]).with(SHOP, 1).values.unwrap(),
        );
        assert_eq!((a.slot, a.generation), (b.slot, b.generation));
        // Roles-only claims have no claim.
        let plain = Actor::user(3).with_claims(Claims::roles(["manager"]));
        assert_eq!(plain.claim(SHOP), None);
        assert!(plain.claims_of(SHOP).is_empty());
        let (none, tripped) = track_unresolved_reads(|| Actor::Anonymous.claims_of(SHOP));
        assert!(none.is_empty() && !tripped);
        let (_, tripped) = track_unresolved_reads(|| Actor::System.claim(SHOP));
        assert!(!tripped);
    }

    #[test]
    fn a_claim_read_of_unresolved_claims_trips_the_probe() {
        let plain = Actor::user(1);
        let (value, tripped) = track_unresolved_reads(|| plain.claim(SHOP));
        assert!(value.is_none() && tripped);
        let (_, tripped) = track_unresolved_reads(|| plain.claims_of(SHOP));
        assert!(tripped);
        let (_, tripped) = track_unresolved_reads(|| plain.has_claim(SHOP, 1));
        assert!(tripped);
        // A resolved actor with no claims does not trip it.
        let (_, tripped) =
            track_unresolved_reads(|| Actor::user(1).with_claims(Claims::none()).claim(SHOP));
        assert!(!tripped);
    }

    #[test]
    fn defaults_to_anonymous() {
        assert_eq!(Actor::default(), Actor::Anonymous);
        assert!(!Actor::Anonymous.is_authenticated());
    }

    #[test]
    fn user_id_and_flags() {
        assert_eq!(Actor::user(7).user_id_as::<i64>(), Some(7));
        assert!(Actor::user(7).is_authenticated());
        assert!(!Actor::user(7).is_system());
        assert_eq!(Actor::System.user_id_as::<i64>(), None);
        assert!(Actor::System.is_authenticated());
        assert!(Actor::System.is_system());
        assert_eq!(Actor::Anonymous.user_id_as::<i64>(), None);
    }

    #[test]
    fn the_id_is_carried_erased_and_read_back_by_kind() {
        let uuid = uuid::Uuid::now_v7();
        let int = Actor::user(7_i64);
        let id = Actor::user(uuid);
        assert_eq!(int.user_any_id(), Some(AnyId::Int(7)));
        assert_eq!(id.user_any_id(), Some(AnyId::Uuid(uuid)));
        assert_eq!(int.user_id_as::<i64>(), Some(7));
        assert_eq!(int.user_id_as::<uuid::Uuid>(), None);
        assert_eq!(id.user_id_as::<uuid::Uuid>(), Some(uuid));
        assert_eq!(id.user_id_as::<i64>(), None);
        assert!(id.is_authenticated());
        assert_eq!(Actor::System.user_any_id(), None);
        assert_eq!(Actor::Anonymous.user_id_as::<i64>(), None);
        assert_ne!(Actor::user(1_i64), Actor::user(uuid));
    }
}
