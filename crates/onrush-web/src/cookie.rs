//! A typed, JSON-backed cookie: [`CookieStore<T>`].
//!
//! [`Session`](crate::session::Session) is rush's cookie for exactly one thing — the
//! signed bag of strings that drives login, flash, and CSRF. A [`CookieStore<T>`] is
//! the general-purpose version: any `T: Serialize + DeserializeOwned` (a cart, a set
//! of preferences, a visit counter) stored as JSON in its own cookie, so handlers
//! work with `T` directly instead of hand-rolling the read/serialize/write cycle
//! every time.
//!
//! ```
//! use onrush_web::cookie::cookie_store;
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Default, Serialize, Deserialize, PartialEq, Debug)]
//! struct Prefs {
//!     dark_mode: bool,
//! }
//!
//! # fn main() -> onrush_web::Result<()> {
//! // No cookie yet — `raw` is `None` — so `parse_or_default` falls back to
//! // `Prefs::default()` instead of failing.
//! let store = cookie_store::<Prefs>("prefs", None)
//!     .parse_or_default()
//!     .update(|p| p.dark_mode = true);
//!
//! // Nothing is written until this call.
//! let committed = store.commit()?;
//! assert_eq!(committed.value(), &Prefs { dark_mode: true });
//! # Ok(())
//! # }
//! ```
//!
//! # Plain vs. signed
//!
//! [`cookie_store`] builds a plain JSON store: readable *and writable* by the
//! client, fine for something low-stakes the client already controls (a UI
//! preference). [`signed_cookie_store`] composes the same HMAC-SHA256-over-
//! `SECRET_KEY_BASE` signing [`Session`](crate::session::Session) uses — literally
//! the same recipe, via [`session::sign_domain`](crate::session::sign_domain) (public,
//! so callers outside this crate needing the identical domain-separated MAC — e.g.
//! `onrush-mcp`'s Multi Round-Trip Requests `requestState` — reuse it too instead of
//! inventing a second scheme), not a second signing scheme — so a value
//! the client mustn't be able to forge (a discount code redemption, a step in a
//! multi-page wizard) is tamper-evident the same way the session is. Unlike
//! `Session` — which only ever has one cookie name — a `CookieStore<T>` is
//! general-purpose, so its MAC also binds in the cookie's **name**: a value signed
//! for `pending_discount` will not verify if replayed under `applied_discount`, even
//! with the same secret and even if both stores happen to describe compatible JSON
//! shapes. See `mac_input` (private) for how.
//!
//! # Reading is a separate, fallible step
//!
//! [`cookie_store`]/[`signed_cookie_store`] return an [`UnparsedCookieStore<T>`].
//! Reading the incoming cookie into `T` is a deliberately separate step, because a
//! cookie can be **absent** (never set, or cleared) or **present but malformed**
//! (typically: `T`'s shape changed since the cookie was issued, so its old JSON no
//! longer deserializes). The `parse*` methods mirror `Option`/`Result`'s `unwrap*`
//! family:
//!
//! - [`parse`](UnparsedCookieStore::parse) keeps the two cases apart: `Ok(None)` for
//!   absent, `Err` for malformed.
//! - [`parse_or`](UnparsedCookieStore::parse_or),
//!   [`parse_or_else`](UnparsedCookieStore::parse_or_else), and
//!   [`parse_or_default`](UnparsedCookieStore::parse_or_default) treat absent and
//!   malformed **the same** — both fall back.
//!
//! That collapsing is deliberate, not laziness: a cookie already sitting in a
//! client's browser can't be migrated in place when you change `T`'s fields. If
//! `parse_or_default` instead *failed* on a shape change, every returning visitor
//! with an old cookie would get an error the moment you shipped the change, forever
//! (their browser keeps resending the same stale cookie). Falling back costs that
//! visitor their stored value — a cart, a preference — which is cheap next to
//! breaking the page. Reach for [`parse`](UnparsedCookieStore::parse) only when
//! corruption should be surfaced rather than silently reset (e.g. to log it).
//!
//! The same reasoning extends to a **signed** store's tampering: a cookie whose
//! signature doesn't verify against any secret already reads back as `payload:
//! None` — indistinguishable from a cookie that was never set — before `parse*` is
//! even reached. `parse` never sees "this was forged," only "this wasn't there";
//! that mirrors [`Session::verify`](crate::session::Session::verify), which folds a
//! forged session cookie into an empty session the same way.
//!
//! # Nothing is written until `commit`
//!
//! Once parsed, reads ([`read`](CookieStore::read)/[`get`](CookieStore::get)) and
//! mutations ([`set`](CookieStore::set)/[`update`](CookieStore::update)) touch only
//! the in-memory value — mutators return the store, so they chain. **No
//! `Set-Cookie` is produced until [`commit`](CookieStore::commit)**, which
//! serializes (and signs, for a signed store) the value and hands back a
//! [`Committed<T>`] carrying both the value and the pending header:
//!
//! ```ignore
//! async fn add_item(headers: HeaderMap) -> Result<Response> {
//!     let raw = raw_cookie(&headers, "cart");
//!     let committed = cookie_store::<Cart>("cart", raw)
//!         .parse_or_default()
//!         .update(|cart| cart.items.push("widget".to_owned()))
//!         .commit()?;
//!
//!     let mut resp = page_template(&session, "cart.html", context! { cart => committed.value() });
//!     committed.apply_to(&mut resp); // only now does a Set-Cookie exist
//!     Ok(resp)
//! }
//! ```
//!
//! Dropping a [`CookieStore`] without committing — or calling
//! [`rollback`](CookieStore::rollback) to say so explicitly — discards the pending
//! change: no `Set-Cookie` was ever produced, because nothing before `commit`
//! touches one. This is what makes "only persist the cookie once the rest of the
//! request actually succeeded" the natural shape of the code: do the fallible work
//! first, `commit()` last, and a `?` bailing out **before** `commit()` leaves the
//! cookie exactly as it was — silently and correctly, because there is nothing
//! yet to report.
//!
//! **After** `commit()`/`remove()`, that silence ends: [`Committed`]/[`RemovedCookie`]
//! hold a pending write that hasn't reached a [`Response`] yet, and dropping one
//! without calling [`apply_to`](Committed::apply_to) is logged — a
//! `tracing::error!`, in development and production alike, never a panic — because
//! the drop itself can't tell "a real `.apply_to(...)` was forgotten" apart from
//! "a `?` legitimately bailed out on some later step." Call
//! [`rollback`](Committed::rollback) explicitly at a bail-out point after
//! `commit()`/`remove()` to say the abandonment was deliberate and silence the
//! log there; see the [`Committed`] struct docs for the reasoning.
//!
//! To overwrite a cookie without reading its current contents,
//! [`set`](UnparsedCookieStore::set) on the unparsed store skips the parse step
//! entirely. To clear a cookie — e.g. on logout — [`remove`](CookieStore::remove) /
//! [`UnparsedCookieStore::remove`] queue an expiring removal instead of a value;
//! like `commit`, nothing is written until you [`apply_to`](RemovedCookie::apply_to)
//! the result.
//!
//! # A helper per store
//!
//! As with any per-cookie configuration, the idiomatic pattern is a small function
//! that bakes in the name and attributes so call sites never repeat them:
//!
//! ```ignore
//! fn cart_cookie(headers: &HeaderMap) -> UnparsedCookieStore<Cart> {
//!     cookie_store(CART_COOKIE, raw_cookie(headers, CART_COOKIE)).max_age_secs(30 * 24 * 3600)
//! }
//! ```

use std::marker::PhantomData;

use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;
use serde::de::DeserializeOwned;

use onrush_core::Error;

use crate::error::Result;

/// The `SameSite` attribute on a cookie a [`CookieStore`] writes. See
/// [`UnparsedCookieStore::same_site`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SameSite {
    /// Never sent on a cross-site request, including top-level navigation.
    Strict,
    /// Sent on top-level cross-site navigation (a link, a redirect) but not on a
    /// cross-site subrequest (an `<img>`, a `fetch`). rush's default — matches the
    /// session cookie's own attribute.
    Lax,
    /// Sent on every request, cross-site included. Requires `Secure`; browsers
    /// reject `SameSite=None` without it.
    None,
}

impl SameSite {
    fn as_str(self) -> &'static str {
        match self {
            SameSite::Strict => "Strict",
            SameSite::Lax => "Lax",
            SameSite::None => "None",
        }
    }
}

/// Cookie attributes a store's writes carry. Defaults mirror the session cookie's
/// own: `Path=/`, `HttpOnly`, `SameSite=Lax`. Not `Secure` by default — development
/// and test run over plain HTTP, same reasoning as
/// [`AppState::hardened_cookies`](crate::state::AppState::hardened_cookies); call
/// [`secure(true)`](UnparsedCookieStore::secure) (or gate it on that same flag) once
/// the app is served over HTTPS.
#[derive(Clone, Debug)]
struct CookieAttrs {
    path: String,
    http_only: bool,
    same_site: SameSite,
    secure: bool,
    max_age: Option<u64>,
    domain: Option<String>,
}

impl Default for CookieAttrs {
    fn default() -> Self {
        CookieAttrs {
            path: "/".to_string(),
            http_only: true,
            same_site: SameSite::Lax,
            secure: false,
            max_age: None,
            domain: None,
        }
    }
}

/// The raw value of the cookie named `name` in a request's `Cookie` header, if
/// present. Feed the result into [`cookie_store`]/[`signed_cookie_store`]; this
/// function only finds the `name=value` pair, the same lookup rush's own session
/// cookie uses internally.
pub fn raw_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|cookies| find_cookie(cookies, name))
}

/// Find one cookie's value within a `Cookie:` header string. Shared with
/// `middleware`'s session-cookie lookup so there's exactly one `Cookie:`-header
/// parser in the crate.
pub(crate) fn find_cookie<'a>(cookies: &'a str, name: &str) -> Option<&'a str> {
    cookies.split(';').find_map(|pair| {
        let pair = pair.trim();
        let (k, v) = pair.split_once('=')?;
        if k == name { Some(v) } else { None }
    })
}

/// Sign `payload` (already base64url text) under cookie `name` the same way
/// `Session` signs its cookie: HMAC-SHA256 keyed by `secret`, base64url-encoded.
/// Delegates straight to [`session::sign_domain`](crate::session::sign_domain) — the
/// point of reusing it is that there is exactly one HMAC recipe (and one
/// delimiter-collision fix) in this crate to audit, not two that must be kept in
/// sync — treating the cookie **name** as that function's domain-separator, so the
/// same secret can't be replayed from one store into another.
fn sign_payload(name: &str, payload: &str, secret: &str) -> String {
    crate::session::sign_domain(secret, name, payload)
}

/// Verify a signed cookie value (`base64url(json).mac`) for cookie `name` against
/// `secrets` (current first, like
/// [`Session::verify_any`](crate::session::Session::verify_any)), returning the
/// decoded JSON bytes on success. `None` covers "not our `payload.mac` shape," "no
/// secret in the ring matches for this name," and "the base64 doesn't decode" alike
/// — deliberately collapsed into one outcome, so a forged or corrupted signed cookie
/// reads exactly like a missing one (see the module docs). Requiring `name` to match
/// is what makes a value signed for one store rejected when replayed under a
/// different store's name, even though both use the same secret.
fn verify_signed_payload(name: &str, value: &str, secrets: &[&str]) -> Option<Vec<u8>> {
    let (payload, mac) = value.split_once('.')?;
    let verifies = secrets
        .iter()
        .any(|secret| crate::session::verify_domain(secret, name, payload, mac));
    if !verifies {
        return None;
    }
    URL_SAFE_NO_PAD.decode(payload).ok()
}

/// Open a plain (unsigned) JSON cookie store named `name`. `raw` is the incoming
/// cookie's raw value, if the request carried one — get it with [`raw_cookie`].
///
/// An unsigned store is readable *and writable* by the client: fine for something
/// low-stakes the client already controls (a UI preference). If the value must not
/// be forgeable, use [`signed_cookie_store`] instead.
pub fn cookie_store<T>(name: impl Into<String>, raw: Option<&str>) -> UnparsedCookieStore<T> {
    // Unlike the signed path, there's no signature to make "doesn't decode" and
    // "not present" indistinguishable here — the raw value *is* the encoded JSON,
    // so a decode failure is squarely "present but malformed," not "absent." Track
    // it separately from `payload` so `parse()` can tell the two apart (see
    // `undecodable`'s doc).
    let (payload, undecodable) = match raw {
        None => (None, false),
        Some(v) => match URL_SAFE_NO_PAD.decode(v) {
            Ok(bytes) => (Some(bytes), false),
            Err(_) => (None, true),
        },
    };
    UnparsedCookieStore {
        name: name.into(),
        payload,
        undecodable,
        attrs: CookieAttrs::default(),
        secret: None,
        _value: PhantomData,
    }
}

/// Open a signed JSON cookie store named `name`, tamper-evident the same way
/// [`Session`](crate::session::Session) is. `secrets` is checked current-first —
/// pass [`AppState::secrets()`](crate::state::AppState::secrets) to accept a cookie
/// signed during a `SECRET_KEY_BASE` rotation, the same as `Session` does. A new
/// cookie is always (re-)signed with `secrets[0]` on [`CookieStore::commit`].
///
/// # Panics
///
/// Panics if `secrets` is empty — a boot-time wiring bug, not a runtime one:
/// silently falling back to an unsigned store would be a signing scheme quietly
/// turning itself off.
pub fn signed_cookie_store<T>(
    name: impl Into<String>,
    raw: Option<&str>,
    secrets: &[&str],
) -> UnparsedCookieStore<T> {
    assert!(
        !secrets.is_empty(),
        "signed_cookie_store requires at least one secret — pass &[app_secret] or, inside a \
         handler, &state.secrets()"
    );
    let name = name.into();
    UnparsedCookieStore {
        // A signature that doesn't verify against any secret in the ring is
        // deliberately *not* `undecodable` — see the module docs' "tamper reads as
        // absent" reasoning. `undecodable` exists only for the unsigned path.
        payload: raw.and_then(|v| verify_signed_payload(&name, v, secrets)),
        undecodable: false,
        attrs: CookieAttrs::default(),
        secret: Some(secrets[0].to_string()),
        name,
        _value: PhantomData,
    }
}

/// A cookie not yet read into `T`. Built with [`cookie_store`] (plain JSON) or
/// [`signed_cookie_store`] (JSON + HMAC signature). Call one of the `parse*`
/// methods to get a [`CookieStore<T>`] you can read and mutate.
#[must_use = "call a `parse*` method (or `set`/`remove`) — an unparsed store does nothing on its own"]
pub struct UnparsedCookieStore<T> {
    name: String,
    payload: Option<Vec<u8>>,
    /// `true` only for an unsigned store whose raw cookie text failed to
    /// base64-decode: present, but unusable before JSON even enters the picture.
    /// `parse()` reports this as `Err` (malformed), not `Ok(None)` (absent) — see
    /// the module docs. Always `false` for a signed store: there, "doesn't verify"
    /// already collapses into `payload: None`, i.e. read as absent.
    undecodable: bool,
    attrs: CookieAttrs,
    secret: Option<String>,
    _value: PhantomData<T>,
}

impl<T> UnparsedCookieStore<T> {
    /// Override the `Path` attribute written on [`commit`](CookieStore::commit)
    /// (default `/`).
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.attrs.path = path.into();
        self
    }

    /// Override `HttpOnly` (default `true` — turn it off only if client-side JS
    /// genuinely needs to read the cookie).
    pub fn http_only(mut self, http_only: bool) -> Self {
        self.attrs.http_only = http_only;
        self
    }

    /// Override `SameSite` (default [`SameSite::Lax`]).
    pub fn same_site(mut self, same_site: SameSite) -> Self {
        self.attrs.same_site = same_site;
        self
    }

    /// Override `Secure` (default `false`; see the struct docs on why). Set `true`
    /// once the app is served over HTTPS.
    pub fn secure(mut self, secure: bool) -> Self {
        self.attrs.secure = secure;
        self
    }

    /// Set `Max-Age` in seconds (default unset — a session cookie the browser drops
    /// when it closes).
    pub fn max_age_secs(mut self, secs: u64) -> Self {
        self.attrs.max_age = Some(secs);
        self
    }

    /// Set the `Domain` attribute (default unset — host-only, the tighter and
    /// usually-correct choice).
    pub fn domain(mut self, domain: impl Into<String>) -> Self {
        self.attrs.domain = Some(domain.into());
        self
    }

    /// Overwrite the cookie with `value` without reading its current contents —
    /// skips the parse step entirely. Still requires
    /// [`commit`](CookieStore::commit) to actually write anything.
    pub fn set(self, value: T) -> CookieStore<T> {
        CookieStore {
            name: self.name,
            value,
            attrs: self.attrs,
            secret: self.secret,
        }
    }

    /// Queue an expiring removal of this cookie, without reading it first — e.g. on
    /// logout, when you just want it gone. The `Path`/`Domain` configured on this
    /// store are reapplied so the removal matches what the cookie was set with (a
    /// removal with a different `Path` won't clear it — the browser matches a
    /// removal the same way it matches any other cookie write).
    pub fn remove(self) -> Result<RemovedCookie> {
        RemovedCookie::new(self.name, self.attrs)
    }
}

impl<T: DeserializeOwned> UnparsedCookieStore<T> {
    /// Parse the incoming cookie, distinguishing "absent" from "present but
    /// malformed":
    ///
    /// - `Ok(None)` — no cookie by this name (or, for a signed store, one whose
    ///   signature didn't verify against any secret — see the module docs).
    /// - `Ok(Some(store))` — the cookie parsed as `T`.
    /// - `Err(_)` — the cookie was present (and, if signed, verified) but unusable
    ///   as `T`: either its bytes aren't valid base64 (an unsigned store only —
    ///   see the module docs on why a signed store never reports this), or they
    ///   decode fine but the JSON doesn't deserialize as `T`, typically because
    ///   `T`'s shape changed since the cookie was issued.
    ///
    /// Reach for this when corruption should be surfaced rather than silently
    /// reset; [`parse_or_default`](Self::parse_or_default) and its siblings are
    /// what most call sites want instead.
    pub fn parse(self) -> Result<Option<CookieStore<T>>> {
        if self.undecodable {
            return Err(Error::bad_request(format!(
                "cookie `{}` is present but is not valid base64, so it can't be this store's \
                 JSON payload at all — probably corrupt, or a leftover from something else \
                 writing under this cookie name. Use parse_or_default() (or parse_or/\
                 parse_or_else) if this should just reset instead of failing",
                self.name,
            )));
        }
        let Some(bytes) = self.payload else {
            return Ok(None);
        };
        let value = serde_json::from_slice(&bytes).map_err(|e| {
            Error::bad_request(format!(
                "cookie `{}` is present but does not deserialize as `{}`: {e} — probably a \
                 cookie issued before this type's shape changed. Use parse_or_default() (or \
                 parse_or/parse_or_else) if a stale cookie should just reset instead of failing \
                 every visitor who still has the old one",
                self.name,
                std::any::type_name::<T>(),
            ))
        })?;
        Ok(Some(CookieStore {
            name: self.name,
            value,
            attrs: self.attrs,
            secret: self.secret,
        }))
    }

    /// Parse the incoming cookie, falling back to `fallback` when it's absent *or*
    /// malformed. See the module docs for why the two are treated the same. Use
    /// [`parse`](Self::parse) instead if you need to tell them apart.
    pub fn parse_or(self, fallback: T) -> CookieStore<T> {
        self.parse_or_else(move || fallback)
    }

    /// Like [`parse_or`](Self::parse_or), computing the fallback lazily.
    pub fn parse_or_else(self, fallback: impl FnOnce() -> T) -> CookieStore<T> {
        let value = self
            .payload
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(fallback);
        CookieStore {
            name: self.name,
            value,
            attrs: self.attrs,
            secret: self.secret,
        }
    }

    /// Like [`parse_or`](Self::parse_or), falling back to `T::default()`.
    pub fn parse_or_default(self) -> CookieStore<T>
    where
        T: Default,
    {
        self.parse_or_else(T::default)
    }
}

/// A cookie whose value is known: freshly parsed (via a `parse*` method) or
/// supplied directly via [`UnparsedCookieStore::set`]. Read it with
/// [`read`](Self::read)/[`get`](Self::get), mutate it with
/// [`set`](Self::set)/[`update`](Self::update) — all in memory only — then call
/// [`commit`](Self::commit) to actually produce a `Set-Cookie`.
///
/// Dropping a `CookieStore` (or calling [`rollback`](Self::rollback)) writes
/// nothing: no method before `commit` touches anything outside this struct. That's
/// what makes "persist the cookie only once the rest of the request succeeded" the
/// natural way to write a handler — do the fallible work first, `commit()` last.
#[must_use = "call `commit()` (or `remove()`) — a CookieStore writes nothing on its own, and \
              dropping it discards the pending value"]
pub struct CookieStore<T> {
    name: String,
    value: T,
    attrs: CookieAttrs,
    secret: Option<String>,
}

impl<T> CookieStore<T> {
    /// Borrow the current value.
    pub fn read(&self) -> &T {
        &self.value
    }

    /// Clone the current value.
    pub fn get(&self) -> T
    where
        T: Clone,
    {
        self.value.clone()
    }

    /// Replace the value. Chainable.
    pub fn set(mut self, value: T) -> Self {
        self.value = value;
        self
    }

    /// Mutate the value in place. Chainable.
    pub fn update(mut self, f: impl FnOnce(&mut T)) -> Self {
        f(&mut self.value);
        self
    }

    /// Discard the store — including any pending in-memory changes — without
    /// writing anything. Behaviorally identical to just letting the store drop;
    /// spelled out for call sites where "this was deliberately not persisted"
    /// should be visible in the code, not implicit in a value going out of scope.
    pub fn rollback(self) {}

    /// Queue an expiring removal of this cookie instead of writing the current
    /// value. Like [`commit`](Self::commit), nothing is written until you
    /// [`apply_to`](RemovedCookie::apply_to) the result.
    pub fn remove(self) -> Result<RemovedCookie> {
        RemovedCookie::new(self.name, self.attrs)
    }
}

impl<T: Serialize> CookieStore<T> {
    /// Serialize the value to JSON (and sign it, for a store opened with
    /// [`signed_cookie_store`]), producing the pending `Set-Cookie`. **This is the
    /// only method in the `parse`/read/mutate chain that produces a write** —
    /// nothing before it touches anything outside this struct. Returns the value
    /// back alongside the pending header as a [`Committed<T>`]; call
    /// [`apply_to`](Committed::apply_to) to actually attach it to a [`Response`].
    pub fn commit(self) -> Result<Committed<T>> {
        let json = serde_json::to_vec(&self.value).map_err(|e| {
            Error::internal(format!(
                "cookie `{}` value failed to serialize to JSON: {e}",
                self.name
            ))
        })?;
        let payload = URL_SAFE_NO_PAD.encode(json);
        let cookie_value = match &self.secret {
            Some(secret) => format!("{payload}.{}", sign_payload(&self.name, &payload, secret)),
            None => payload,
        };
        let header_value = set_cookie_header(&self.name, &cookie_value, &self.attrs)?;
        Ok(Committed {
            value: self.value,
            header_value,
            guard: ApplyGuard::new(self.name, "commit()"),
        })
    }
}

/// Backs the drop-time "was this ever attached to a response" check shared by
/// [`Committed`] and [`RemovedCookie`] — see the [`Committed`] struct docs for
/// why it exists. Kept as its own field rather than a `Drop` impl directly on
/// `Committed<T>`: a type can't have a field moved out of it piecewise (as
/// [`Committed::into_value`] needs to) if the type itself implements `Drop`,
/// but a *field's* own `Drop` carries no such restriction — so the check lives
/// here instead, one level down.
struct ApplyGuard {
    cookie_name: String,
    method: &'static str,
    applied: std::sync::atomic::AtomicBool,
}

impl ApplyGuard {
    fn new(cookie_name: String, method: &'static str) -> Self {
        ApplyGuard {
            cookie_name,
            method,
            applied: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn mark_applied(&self) {
        self.applied
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Drop for ApplyGuard {
    fn drop(&mut self) {
        if self.applied.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        // Deliberately a log, in *both* development and production — never a
        // panic. An earlier version of this guard panicked in development, on
        // the theory that a forgotten `.apply_to(...)` deserves to fail loudly
        // the moment it's introduced. But a `?` bailing out on some later
        // fallible step, after a perfectly legitimate `commit()`/`remove()`
        // (`let c = store.commit()?; later_step()?;`), drops this guard on
        // exactly the same code path — and `std::thread::panicking()` only
        // covers an *already-unwinding* panic, not a `?`-propagated `Err`, so
        // there was no way to tell "the developer forgot apply_to" apart from
        // "the request legitimately failed after commit." Panicking there
        // destroyed the real error and replaced it with a misleading message
        // about a forgotten cookie write. A log can't destroy anything — it
        // fires alongside whatever else is happening, so a truly forgotten
        // `.apply_to(...)` is still reported (just not fatally), and a
        // legitimate post-commit bail-out is reported too, harmlessly; call
        // `.rollback()` explicitly at a bail-out point to say the abandonment
        // was deliberate and silence the message there.
        tracing::error!(
            cookie = self.cookie_name,
            method = self.method,
            "a CookieStore commit/removal was dropped without .apply_to(&mut response) — its \
             Set-Cookie header was never sent to the client. If this fired after a `?` bailed \
             out following a legitimate commit()/remove(), call `.rollback()` explicitly at \
             that point instead, to say so and silence this message; otherwise \
             `.apply_to(...)` was forgotten."
        );
    }
}

/// The result of [`CookieStore::commit`]: the value that was written, and the
/// `Set-Cookie` header carrying it. Nothing has touched a [`Response`] yet — call
/// [`apply_to`](Self::apply_to) to attach it to the one you're building.
///
/// `#[must_use]` alone can't enforce *which* method gets called on this value —
/// it's satisfied by any use at all, including a legitimate-looking
/// `committed.value()` read (e.g. to render the new cart into a template) that
/// never touches `apply_to`. Unlike [`Session`](crate::session::Session), whose
/// write is guaranteed automatically by the pipeline's `finalize` step regardless
/// of what the handler does, a `CookieStore` has no pipeline watching it — so
/// this type backs the guarantee with a runtime check instead: dropping a
/// `Committed` that never had `apply_to` (or the explicit [`rollback`](Self::rollback))
/// called logs a `tracing::error!`, in development *and* production alike, so a
/// handler that commits and forgets is *usually* loud instead of silently
/// writing nothing.
///
/// **This is a diagnostic, not a guarantee.** It is advisory, not
/// compile-time: nothing in the type system stops a handler from building a
/// `Committed<T>`, dropping it, and returning a response with no
/// `Set-Cookie` at all — the check only makes that mistake *visible*, and
/// only where something is listening. With no `tracing` subscriber
/// installed, `tracing::error!` is a no-op, so the drop is completely
/// silent. A compile-time version — mirroring how [`Session`](crate::session::Session)'s
/// write is applied automatically by the pipeline's `finalize` step
/// regardless of what the handler does — was considered and set aside:
/// `Session` can do that because there is exactly one of it per request, in
/// a fixed extension slot, whereas `CookieStore<T>` is deliberately
/// unbounded (any number of independently named, differently typed stores
/// per request), so the same trick would mean type-erasing every pending
/// commit into request extensions and re-discovering them by name in a
/// generic finalize step — a redesign of how `CookieStore` is threaded
/// through the pipeline, not a fix to this one check. See the "Typed cookie
/// stores" section of the sessions/CSRF guide for the same point aimed at
/// call sites, not implementers.
///
/// This deliberately never panics, in either environment. A `?` bailing out on
/// some later fallible step, after a perfectly legitimate `commit()`
/// (`let c = store.commit()?; later_step()?;`), drops the pending `Committed`
/// on exactly the same code path a truly forgotten `apply_to` does — nothing
/// about the drop itself can tell "the developer forgot `apply_to`" apart from
/// "the request legitimately failed after `commit()`." A panic there would
/// destroy whatever real error triggered the `?` and replace it with a
/// misleading message about a forgotten cookie write; a log can't destroy
/// anything, so both cases are reported without either one hijacking the
/// request's actual outcome. If a bail-out after `commit()` is a routine,
/// expected path in your handler, call [`rollback`](Self::rollback) there
/// explicitly to say the abandonment was deliberate and silence the log for it.
#[must_use = "call `.apply_to(&mut response)` — a Committed value on its own attaches nothing \
              to a response"]
pub struct Committed<T> {
    value: T,
    header_value: HeaderValue,
    guard: ApplyGuard,
}

impl<T> Committed<T> {
    /// The value that was written.
    pub fn value(&self) -> &T {
        &self.value
    }

    /// The value that was written, taking ownership. Does **not** mark the
    /// pending write as applied — moving the value out is not the same as
    /// sending the cookie, so the drop-time check (see the struct docs) still
    /// fires if `apply_to` is never called either. Call
    /// [`rollback`](Self::rollback) instead if abandoning the write is
    /// deliberate.
    pub fn into_value(self) -> T {
        self.value
    }

    /// Append the `Set-Cookie` header this commit produced onto `response`. The
    /// only method that satisfies the drop-time "was this actually attached
    /// anywhere" check — see the struct docs.
    pub fn apply_to(&self, response: &mut Response) {
        self.guard.mark_applied();
        response
            .headers_mut()
            .append(header::SET_COOKIE, self.header_value.clone());
    }

    /// Explicitly discard a commit without attaching it anywhere — e.g. a
    /// handler that computed the pending `Set-Cookie` speculatively and then
    /// decided, on some other branch, not to send it. Spelled out so that
    /// decision reads as deliberate in the code, and so the drop-time check
    /// (see the struct docs) doesn't fire a false alarm for it.
    pub fn rollback(self) {
        self.guard.mark_applied();
    }
}

impl<T> std::ops::Deref for Committed<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

/// A queued cookie removal, from [`CookieStore::remove`] or
/// [`UnparsedCookieStore::remove`]. Like [`Committed`], nothing is written until you
/// [`apply_to`](Self::apply_to) it — and, like [`Committed`], dropping one that
/// never had `apply_to` called is loud rather than silent; see the [`Committed`]
/// struct docs for why `#[must_use]` alone isn't enough here.
#[must_use = "call `.apply_to(&mut response)` — a RemovedCookie on its own attaches nothing to \
              a response"]
pub struct RemovedCookie {
    header_value: HeaderValue,
    guard: ApplyGuard,
}

impl RemovedCookie {
    fn new(name: String, attrs: CookieAttrs) -> Result<Self> {
        let header_value = removal_header(&name, &attrs)?;
        Ok(RemovedCookie {
            header_value,
            guard: ApplyGuard::new(name, "remove()"),
        })
    }

    /// Append the removal's `Set-Cookie` header onto `response`.
    pub fn apply_to(&self, response: &mut Response) {
        self.guard.mark_applied();
        response
            .headers_mut()
            .append(header::SET_COOKIE, self.header_value.clone());
    }

    /// Explicitly discard a queued removal without attaching it anywhere — see
    /// [`Committed::rollback`].
    pub fn rollback(self) {
        self.guard.mark_applied();
    }
}

/// Reject a `name`/`path`/`domain` component that would corrupt the
/// `Set-Cookie` header's own `key=value; key=value` structure if interpolated
/// raw. `HeaderValue::from_str` (the fallback check in
/// [`set_cookie_header`]/[`removal_header`]) rejects CR/LF and other control
/// bytes — a header value can't carry those at all — but `;` and `=` are
/// perfectly legal *header* bytes, so it happily accepts them; it's only
/// illegal *inside a single cookie attribute*: a `;` injects an extra
/// attribute (e.g. a `name` of `"session; Secure"` would smuggle in a bare
/// `Secure` flag no `.secure(true)` call asked for), and a `=` blurs where
/// this attribute's own value ends and the next one begins. This is the check
/// that actually backs the "characters HTTP headers can't carry" promise in
/// both callers' error messages below.
fn validate_component(cookie_name: &str, attr: &str, value: &str) -> Result<()> {
    if value.contains(';') || value.contains('=') {
        return Err(Error::internal(format!(
            "cookie `{cookie_name}`'s `{attr}` ({value:?}) contains `;` or `=`, which would \
             corrupt the Set-Cookie header's own attribute syntax if written raw — remove those \
             characters (a `;` would inject an extra attribute; a `=` would blur where this \
             one's value ends)"
        )));
    }
    Ok(())
}

/// Validate the `name`/`path`/`domain` [`CookieAttrs`] carries before either
/// header-building function interpolates them into the raw header string —
/// shared so the two callers can't drift on which components get checked.
fn validate_attrs(name: &str, attrs: &CookieAttrs) -> Result<()> {
    validate_component(name, "name", name)?;
    validate_component(name, "path", &attrs.path)?;
    if let Some(domain) = &attrs.domain {
        validate_component(name, "domain", domain)?;
    }
    Ok(())
}

/// Build the `Set-Cookie` header for writing `value` under `name` with `attrs`.
fn set_cookie_header(name: &str, value: &str, attrs: &CookieAttrs) -> Result<HeaderValue> {
    validate_attrs(name, attrs)?;
    let mut cookie = format!("{name}={value}");
    push_attrs(&mut cookie, attrs);
    if let Some(max_age) = attrs.max_age {
        cookie.push_str(&format!("; Max-Age={max_age}"));
    }
    HeaderValue::from_str(&cookie).map_err(|e| {
        Error::internal(format!(
            "cookie `{name}` produced an invalid Set-Cookie header ({e}) — check the name and \
             any custom `.domain(...)` for characters HTTP headers can't carry"
        ))
    })
}

/// Build the `Set-Cookie` header for an expiring removal of `name`.
fn removal_header(name: &str, attrs: &CookieAttrs) -> Result<HeaderValue> {
    validate_attrs(name, attrs)?;
    let mut cookie = format!("{name}=");
    push_attrs(&mut cookie, attrs);
    cookie.push_str("; Max-Age=0");
    HeaderValue::from_str(&cookie).map_err(|e| {
        Error::internal(format!(
            "cookie `{name}` produced an invalid Set-Cookie removal header ({e}) — check the \
             name and any custom `.domain(...)` for characters HTTP headers can't carry"
        ))
    })
}

fn push_attrs(cookie: &mut String, attrs: &CookieAttrs) {
    cookie.push_str("; Path=");
    cookie.push_str(&attrs.path);
    if let Some(domain) = &attrs.domain {
        cookie.push_str("; Domain=");
        cookie.push_str(domain);
    }
    if attrs.http_only {
        cookie.push_str("; HttpOnly");
    }
    cookie.push_str("; SameSite=");
    cookie.push_str(attrs.same_site.as_str());
    if attrs.secure {
        cookie.push_str("; Secure");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "test-secret-key-base-0000000000000000000000";

    #[derive(Default, Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Cart {
        items: Vec<String>,
    }

    /// Round-trips a committed value back through `raw_cookie` + a fresh store, the
    /// way a second request would see it.
    fn round_trip_raw(committed: &Committed<Cart>) -> String {
        let mut resp = Response::new(axum::body::Body::empty());
        committed.apply_to(&mut resp);
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        // `name=value; attr; attr…` — take just the value, the way a browser would
        // echo it back on the next request.
        set_cookie
            .split(';')
            .next()
            .unwrap()
            .split_once('=')
            .unwrap()
            .1
            .to_string()
    }

    #[test]
    fn round_trip_unsigned() {
        let committed = cookie_store::<Cart>("cart", None)
            .parse_or_default()
            .update(|c| c.items.push("widget".to_string()))
            .commit()
            .unwrap();
        let raw = round_trip_raw(&committed);

        let store = cookie_store::<Cart>("cart", Some(&raw))
            .parse()
            .unwrap()
            .expect("cookie round-tripped");
        assert_eq!(store.read().items, vec!["widget".to_string()]);
    }

    #[test]
    fn round_trip_signed() {
        let committed = signed_cookie_store::<Cart>("cart", None, &[SECRET])
            .parse_or_default()
            .update(|c| c.items.push("widget".to_string()))
            .commit()
            .unwrap();
        let raw = round_trip_raw(&committed);

        let store = signed_cookie_store::<Cart>("cart", Some(&raw), &[SECRET])
            .parse()
            .unwrap()
            .expect("cookie round-tripped");
        assert_eq!(store.read().items, vec!["widget".to_string()]);
    }

    #[test]
    fn signed_cookie_with_wrong_shape_is_malformed_not_absent() {
        // A validly-signed cookie whose JSON simply isn't a `Cart` (shape drift,
        // not tampering) must surface as `Err`, not `Ok(None)` — only a *bad
        // signature* reads as absent (see `tampered_signed_cookie_reads_as_absent`).
        let payload = URL_SAFE_NO_PAD.encode(br#"{"totally":"different"}"#);
        let mac = sign_payload("cart", &payload, SECRET);
        let value = format!("{payload}.{mac}");

        assert!(
            signed_cookie_store::<Cart>("cart", Some(&value), &[SECRET])
                .parse()
                .is_err()
        );
        assert!(
            signed_cookie_store::<Cart>("cart", Some(&value), &[SECRET])
                .parse_or_default()
                .read()
                .items
                .is_empty()
        );
    }

    #[test]
    fn absent_cookie_parse_variants() {
        assert!(
            cookie_store::<Cart>("cart", None)
                .parse()
                .unwrap()
                .is_none()
        );
        assert_eq!(
            cookie_store::<Cart>("cart", None)
                .parse_or(Cart {
                    items: vec!["fallback".into()]
                })
                .read()
                .items,
            vec!["fallback".to_string()]
        );
        assert_eq!(
            cookie_store::<Cart>("cart", None)
                .parse_or_else(|| Cart {
                    items: vec!["lazy".into()]
                })
                .read()
                .items,
            vec!["lazy".to_string()]
        );
        assert!(
            cookie_store::<Cart>("cart", None)
                .parse_or_default()
                .read()
                .items
                .is_empty()
        );
    }

    #[test]
    fn malformed_cookie_parse_variants() {
        // Not valid base64 at all.
        let garbage = "not-valid-base64!!";
        assert!(
            cookie_store::<Cart>("cart", Some(garbage)).parse().is_err(),
            "parse() must surface a malformed cookie as Err"
        );
        assert_eq!(
            cookie_store::<Cart>("cart", Some(garbage))
                .parse_or(Cart {
                    items: vec!["fallback".into()]
                })
                .read()
                .items,
            vec!["fallback".to_string()]
        );
        assert_eq!(
            cookie_store::<Cart>("cart", Some(garbage))
                .parse_or_else(|| Cart {
                    items: vec!["lazy".into()]
                })
                .read()
                .items,
            vec!["lazy".to_string()]
        );
        assert!(
            cookie_store::<Cart>("cart", Some(garbage))
                .parse_or_default()
                .read()
                .items
                .is_empty()
        );

        // Valid base64, but not JSON that deserializes as `Cart` — the shape-drift
        // case `parse_or*` exists for.
        let wrong_shape = URL_SAFE_NO_PAD.encode(br#"{"totally":"different"}"#);
        assert!(
            cookie_store::<Cart>("cart", Some(&wrong_shape))
                .parse()
                .is_err()
        );
        assert!(
            cookie_store::<Cart>("cart", Some(&wrong_shape))
                .parse_or_default()
                .read()
                .items
                .is_empty()
        );
    }

    #[test]
    fn tampered_signed_cookie_reads_as_absent_not_an_error() {
        let committed = signed_cookie_store::<Cart>("cart", None, &[SECRET])
            .parse_or_default()
            .update(|c| c.items.push("widget".to_string()))
            .commit()
            .unwrap();
        let raw = round_trip_raw(&committed);

        // Flip one character of the base64url *payload* to another character in the
        // same alphabet, so the string stays valid UTF-8 and still decodes as
        // base64 — the only thing that can catch this is the MAC check. (Flipping a
        // raw byte with XOR, as an earlier version of this test did, usually breaks
        // UTF-8/base64 validity outright: `verify_signed_payload` then bails at the
        // `decode(...).ok()?` before the MAC is ever compared, so the test would
        // stay green even with signature verification fully disabled — proving
        // nothing about tamper detection.)
        let mut bytes = raw.into_bytes();
        let payload_len = bytes.iter().position(|&b| b == b'.').unwrap();
        assert!(payload_len > 1, "payload too short to tamper a middle byte");
        let i = payload_len / 2;
        bytes[i] = if bytes[i] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(bytes).unwrap();

        // Tampering reads back exactly like a missing cookie: `Ok(None)`, never `Err`.
        let parsed = signed_cookie_store::<Cart>("cart", Some(&tampered), &[SECRET]).parse();
        assert!(parsed.unwrap().is_none());
    }

    #[test]
    fn forged_payload_with_stolen_mac_is_rejected() {
        // The realistic forgery: keep a *validly-issued* MAC, but swap in different
        // (also validly-shaped) JSON as the payload. If the MAC only bound the
        // payload's length or position rather than its content, this could slip
        // through; it must not.
        let genuine = signed_cookie_store::<Cart>("cart", None, &[SECRET])
            .parse_or_default()
            .update(|c| c.items.push("one widget".to_string()))
            .commit()
            .unwrap();
        let raw = round_trip_raw(&genuine);
        let (_, original_mac) = raw.split_once('.').unwrap();

        let evil_payload = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&Cart {
                items: vec!["stolen".to_string()],
            })
            .unwrap(),
        );
        let forged = format!("{evil_payload}.{original_mac}");

        let parsed = signed_cookie_store::<Cart>("cart", Some(&forged), &[SECRET]).parse();
        assert!(parsed.unwrap().is_none());
    }

    #[test]
    fn signed_value_does_not_replay_across_a_different_cookie_name() {
        // Two stores sharing a secret but not a name — e.g. `pending_discount` and
        // `applied_discount` — must not accept each other's signed values, even
        // though both verify fine under their own name. The MAC binds the cookie
        // name (see `mac_input`), so copying a `cart` cookie's value onto a
        // `wishlist` request must fail to verify, not silently succeed.
        let committed = signed_cookie_store::<Cart>("cart", None, &[SECRET])
            .parse_or_default()
            .update(|c| c.items.push("widget".to_string()))
            .commit()
            .unwrap();
        let raw = round_trip_raw(&committed);

        let parsed = signed_cookie_store::<Cart>("wishlist", Some(&raw), &[SECRET]).parse();
        assert!(parsed.unwrap().is_none());
    }

    #[test]
    fn wrong_secret_is_rejected_like_a_missing_cookie() {
        let committed = signed_cookie_store::<Cart>("cart", None, &[SECRET])
            .parse_or_default()
            .update(|c| c.items.push("widget".to_string()))
            .commit()
            .unwrap();
        let raw = round_trip_raw(&committed);

        let parsed =
            signed_cookie_store::<Cart>("cart", Some(&raw), &["a-different-secret"]).parse();
        assert!(parsed.unwrap().is_none());
    }

    #[test]
    fn secret_ring_accepts_previous_secret() {
        const NEW: &str = "new-secret-key-base-1111111111111111111111";
        let committed = signed_cookie_store::<Cart>("cart", None, &[SECRET])
            .parse_or_default()
            .update(|c| c.items.push("widget".to_string()))
            .commit()
            .unwrap();
        let raw = round_trip_raw(&committed);

        // Old secret still verifies while it's kept in the ring, current secret first.
        let store = signed_cookie_store::<Cart>("cart", Some(&raw), &[NEW, SECRET])
            .parse()
            .unwrap()
            .expect("verifies against the previous secret in the ring");
        assert_eq!(store.read().items, vec!["widget".to_string()]);
    }

    #[test]
    #[should_panic(expected = "requires at least one secret")]
    fn signed_store_panics_on_empty_secret_ring() {
        let _ = signed_cookie_store::<Cart>("cart", None, &[]);
    }

    #[test]
    fn set_skips_parsing() {
        let store = cookie_store::<Cart>("cart", Some("this is not valid base64!!!")).set(Cart {
            items: vec!["fresh".into()],
        });
        assert_eq!(store.read().items, vec!["fresh".to_string()]);
    }

    #[test]
    fn read_get_set_update_chain() {
        let store = cookie_store::<Cart>("cart", None)
            .parse_or_default()
            .update(|c| c.items.push("a".to_string()))
            .update(|c| c.items.push("b".to_string()));
        assert_eq!(store.read().items, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(store.get(), store.read().clone());

        let store = store.set(Cart {
            items: vec!["replaced".to_string()],
        });
        assert_eq!(store.read().items, vec!["replaced".to_string()]);
    }

    #[test]
    fn commit_then_apply_to_is_the_only_path_to_a_set_cookie_header() {
        // `apply_to` is the only method that ever mutates a `Response`, and it only
        // exists on `Committed`/`RemovedCookie` — so this pins that a fresh response
        // starts with no Set-Cookie, and only gains one once `apply_to` runs.
        let committed = cookie_store::<Cart>("cart", None)
            .parse_or_default()
            .update(|c| c.items.push("widget".to_string()))
            .commit()
            .unwrap();
        let mut resp = Response::new(axum::body::Body::empty());
        assert!(resp.headers().get(header::SET_COOKIE).is_none());
        committed.apply_to(&mut resp);
        assert!(resp.headers().get(header::SET_COOKIE).is_some());
    }

    /// The real-world guarantee the brief asks for: a handler that mutates a store
    /// and then bails out (drops it / calls `rollback()`) before `commit()` renders
    /// a response with **no** `Set-Cookie`, while a handler that runs the same
    /// mutation all the way to `commit()` + `apply_to()` does emit one. Exercised
    /// through a real `axum::Router` + `oneshot`, not by inspecting an untouched
    /// `Response` (which would trivially have no header regardless of what the
    /// store did — that was the previous version of this test's mistake).
    #[tokio::test]
    async fn no_set_cookie_without_commit_at_handler_level() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::get;
        use tower::ServiceExt;

        async fn bails_out_before_commit() -> Response {
            let store = cookie_store::<Cart>("cart", None)
                .parse_or_default()
                .update(|c| c.items.push("widget".to_string()));
            // Simulate the rest of the request failing: explicitly say the pending
            // change is discarded, then respond as if nothing happened to the
            // cookie — because nothing did.
            store.rollback();
            (StatusCode::INTERNAL_SERVER_ERROR, "simulated failure").into_response()
        }

        async fn succeeds_and_commits() -> Response {
            let committed = cookie_store::<Cart>("cart", None)
                .parse_or_default()
                .update(|c| c.items.push("widget".to_string()))
                .commit()
                .unwrap();
            let mut resp = (StatusCode::OK, "ok").into_response();
            committed.apply_to(&mut resp);
            resp
        }

        let app = axum::Router::new()
            .route("/bail", get(bails_out_before_commit))
            .route("/commit", get(succeeds_and_commits));

        let bailed = app
            .clone()
            .oneshot(Request::builder().uri("/bail").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(bailed.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            bailed.headers().get(header::SET_COOKIE).is_none(),
            "a handler that rolls back before commit() must not emit Set-Cookie"
        );

        let committed = app
            .oneshot(
                Request::builder()
                    .uri("/commit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(committed.status(), StatusCode::OK);
        assert!(
            committed.headers().get(header::SET_COOKIE).is_some(),
            "a handler that commits must emit Set-Cookie"
        );
    }

    #[test]
    fn commit_sets_default_attributes() {
        let committed = cookie_store::<Cart>("cart", None)
            .parse_or_default()
            .commit()
            .unwrap();
        let mut resp = Response::new(axum::body::Body::empty());
        committed.apply_to(&mut resp);
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(set_cookie.starts_with("cart="));
        assert!(set_cookie.contains("Path=/"));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Lax"));
        assert!(!set_cookie.contains("Secure"));
        assert!(!set_cookie.contains("Max-Age"));
        assert!(!set_cookie.contains("Domain"));
    }

    #[test]
    fn attribute_overrides_are_honored() {
        let committed = cookie_store::<Cart>("cart", None)
            .path("/cart")
            .http_only(false)
            .same_site(SameSite::Strict)
            .secure(true)
            .max_age_secs(3600)
            .domain("example.com")
            .parse_or_default()
            .commit()
            .unwrap();
        let mut resp = Response::new(axum::body::Body::empty());
        committed.apply_to(&mut resp);
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(set_cookie.contains("Path=/cart"));
        assert!(!set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        assert!(set_cookie.contains("; Secure"));
        assert!(set_cookie.contains("Max-Age=3600"));
        assert!(set_cookie.contains("Domain=example.com"));
    }

    #[test]
    fn remove_queues_an_expiring_removal() {
        let removed = cookie_store::<Cart>("cart", None)
            .parse_or_default()
            .remove()
            .unwrap();
        let mut resp = Response::new(axum::body::Body::empty());
        assert!(resp.headers().get(header::SET_COOKIE).is_none());
        removed.apply_to(&mut resp);
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(set_cookie.starts_with("cart="));
        assert!(set_cookie.contains("Max-Age=0"));
    }

    #[test]
    fn unparsed_remove_skips_reading() {
        let removed = cookie_store::<Cart>("cart", Some("garbage, not valid base64"))
            .remove()
            .unwrap();
        let mut resp = Response::new(axum::body::Body::empty());
        removed.apply_to(&mut resp);
        assert!(
            resp.headers()
                .get(header::SET_COOKIE)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("Max-Age=0")
        );
    }

    #[test]
    fn a_semicolon_in_the_cookie_name_is_rejected_not_smuggled_in() {
        // A name containing `;` would otherwise be interpolated raw into the
        // header, injecting `Secure` as its own attribute nobody asked for
        // (`HeaderValue::from_str` allows `;` — it's a legal header byte — so
        // without this check the malformed multi-attribute cookie would be sent).
        let err = cookie_store::<Cart>("cart; Secure", None)
            .parse_or_default()
            .commit()
            .err()
            .unwrap();
        let message = err.to_string();
        assert!(message.contains("cart; Secure"), "{message}");
    }

    #[test]
    fn an_equals_sign_in_the_cookie_name_is_rejected() {
        let err = cookie_store::<Cart>("cart=evil", None)
            .parse_or_default()
            .commit()
            .err()
            .unwrap();
        assert!(err.to_string().contains("cart=evil"));
    }

    #[test]
    fn a_semicolon_in_a_custom_path_is_rejected() {
        let err = cookie_store::<Cart>("cart", None)
            .path("/cart; Domain=evil.example")
            .parse_or_default()
            .commit()
            .err()
            .unwrap();
        let message = err.to_string();
        assert!(message.contains("path"), "{message}");
        assert!(message.contains("Domain=evil.example"), "{message}");
    }

    #[test]
    fn a_semicolon_in_a_custom_domain_is_rejected() {
        let err = cookie_store::<Cart>("cart", None)
            .domain("example.com; Secure")
            .parse_or_default()
            .commit()
            .err()
            .unwrap();
        let message = err.to_string();
        assert!(message.contains("domain"), "{message}");
    }

    #[test]
    fn attribute_validation_also_guards_remove() {
        // `remove()` builds its own header independently of `commit()` — must be
        // validated too, not just the write path.
        let err = cookie_store::<Cart>("cart; Secure", None)
            .remove()
            .err()
            .unwrap();
        assert!(err.to_string().contains("cart; Secure"));
    }

    #[test]
    fn ordinary_names_and_attributes_are_unaffected() {
        // Sanity: the validation is narrowly targeted at `;`/`=`, not overly broad.
        let committed = cookie_store::<Cart>("my-cart_v2", None)
            .path("/app/cart")
            .domain("sub.example.com")
            .parse_or_default()
            .commit()
            .unwrap();
        assert!(committed.value().items.is_empty());
        committed.rollback(); // never attached to a response in this test — deliberate
    }

    #[test]
    fn find_cookie_extracts_named() {
        let header = "cart=abc.def; other=1";
        assert_eq!(find_cookie(header, "cart"), Some("abc.def"));
        assert_eq!(find_cookie(header, "other"), Some("1"));
        assert_eq!(find_cookie(header, "missing"), None);
    }

    /// Compile-time pin: `Committed<T>`/`RemovedCookie` must stay `Sync`. Their
    /// shared `ApplyGuard` field uses an `AtomicBool` specifically so this holds
    /// — a `Cell<bool>` would silently drop `Sync` from both public types (a
    /// `Committed`/`RemovedCookie` behind an `Arc`, or inside a struct that must
    /// itself be `Sync`, would then fail to compile downstream with no local
    /// signal of why).
    fn assert_sync<T: Sync>() {}
    #[test]
    fn committed_and_removed_cookie_stay_sync() {
        assert_sync::<Committed<Cart>>();
        assert_sync::<RemovedCookie>();
    }
}
