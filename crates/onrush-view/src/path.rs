//! Verified path building — the runtime half of `~p"/orders/#{id}"`-for-onrush.
//!
//! This module is deliberately unaware of `onrush-macros`' `routes!`/`path!` (which
//! live one crate over, so the macro crate can depend on this one rather than the
//! reverse). What it owns is everything those macros expand *into*:
//!
//! - [`build`] — assembles a [`Path`] from interleaved literal/value pairs plus an
//!   optional query string. `path!("/posts/{id}/edit", id)` (Deliverable 2) compiles to
//!   a call to this function; nothing stops you from calling it directly.
//! - [`PathSegment`] — how a value renders into (and whether it gets
//!   percent-encoded into) one path segment. [`Wildcard`] opts a value out of `/`
//!   encoding for a `{*rest}` tail.
//! - the hand-rolled percent encoder ([`encode_segment`]) — no new dependency; the
//!   workspace already hand-rolls percent *decoding* for the dotfile guard in
//!   `onrush-web`'s `router.rs`, so this keeps the same "we own this, it's small"
//!   posture rather than reaching for a crate for a five-line algorithm.
//! - the **declared-route registry** ([`set_table`]/[`table`]/[`matches()`]) the
//!   template `path()` global (Deliverable 3) and the template linter resolve
//!   against — the same "populate a process-global once at boot, read it
//!   everywhere" shape as [`crate::assets`]'s fingerprint manifest.
//!
//! ```
//! use onrush_view::path::{Wildcard, build};
//!
//! // literals.len() == values.len() + 1: literals interleave around the values.
//! let edit = build(&["/posts/", "/edit"], &[&42], &[]);
//! assert_eq!(edit.as_str(), "/posts/42/edit");
//!
//! // A value that would otherwise escape its slot by injecting a `/` is
//! // percent-encoded, not interpreted — this is the security property the
//! // whole module exists for.
//! let evil = build(&["/posts/", ""], &[&"../admin"], &[]);
//! assert_eq!(evil.as_str(), "/posts/..%2Fadmin");
//!
//! // A value that is *itself* exactly `.` or `..` can't be escaped away: `.`
//! // stays in RFC 3986's unreserved set, because there is no encoding of a
//! // dot-segment that survives a client's URL normalization (RFC 3986
//! // §5.2.4, applied by every browser, curl, and the `url` crate `reqwest`
//! // uses) — `%2E`, `%2e%2e`, `.%2e`, … all collapse right back to the bare
//! // spelling. So this renders literally, and the built link resolves to a
//! // *different path on the same origin* — never off-origin, but not the
//! // slot it was placed in either. Validate a value like this before
//! // splicing it in if it comes from untrusted input.
//! let dotdot = build(&["/posts/", "/edit"], &[&".."], &[]);
//! assert_eq!(dotdot.as_str(), "/posts/../edit"); // normalizes to `/edit`
//!
//! // `None` query values are skipped entirely; `Some` values are form-encoded.
//! let listing = build(
//!     &["/posts"],
//!     &[],
//!     &[("page", Some("2".to_string())), ("q", None)],
//! );
//! assert_eq!(listing.as_str(), "/posts?page=2");
//!
//! // A `Wildcard` tail keeps its `/` separators literal (everything else still
//! // percent-encodes), for `{*rest}`-style catch-all segments.
//! let upload = build(&["/uploads/", ""], &[&Wildcard("a/b.png")], &[]);
//! assert_eq!(upload.as_str(), "/uploads/a/b.png");
//!
//! // A `Wildcard` value can walk *within* the origin — a `..` component
//! // renders literally, same reasoning as the bare `".."` case above, and a
//! // wildcard tail exposes an arbitrary sub-path by design anyway — but it
//! // can never leave the origin: a leading `/` can't combine with the
//! // route's own trailing `/` to become `//` (a protocol-relative absolute
//! // URL — an open redirect in an href/Location).
//! let traversal = build(&["/uploads/", ""], &[&Wildcard("../../etc/passwd")], &[]);
//! assert_eq!(traversal.as_str(), "/uploads/../../etc/passwd");
//! let open_redirect = build(&["/", ""], &[&Wildcard("/evil.com/x")], &[]);
//! assert_eq!(open_redirect.as_str(), "/%2Fevil.com/x");
//!
//! // The same open-redirect guard applies to an *ordinary* (non-`Wildcard`)
//! // placeholder that happens to render empty: without it, an empty first
//! // value here would let the route's own leading `/` and the next
//! // literal's `/` collapse into a live `//` — a protocol-relative URL to
//! // host `evil.com`, not a path.
//! let ordinary_empty = build(&["/", "/", ""], &[&"", &"evil.com"], &[]);
//! assert_eq!(ordinary_empty.as_str(), "/%2Fevil.com");
//! assert!(!ordinary_empty.as_str().starts_with("//"));
//! ```

use std::borrow::Cow;
use std::fmt;
use std::ops::Deref;
use std::sync::{OnceLock, RwLock};

// --- `Path` --------------------------------------------------------------------

/// A verified URL path (optionally carrying a query string), built by [`build`].
///
/// Behaves like a `String` for the common cases — `Display`, `Deref<Target =
/// str>`, `AsRef<str>` — and serializes as its plain string, so it drops straight
/// into a minijinja `context!` (`{{ path }}`) or a redirect helper that takes
/// `impl AsRef<str>`/`&str` with no unwrapping ceremony.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Path(String);

impl Path {
    /// Borrow the built path as a plain `&str`.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Deref for Path {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for Path {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<Path> for String {
    fn from(path: Path) -> String {
        path.0
    }
}

impl serde::Serialize for Path {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

// --- `PathSegment` ---------------------------------------------------------------

/// A value that can be rendered into one path segment of a built [`Path`].
///
/// Blanket-implemented for every `T: Display`, so ordinary values (`&str`,
/// `String`, `i64`, a `#[derive(...)] enum` with a hand-written `Display`, …) work
/// as `path!`/[`build`] arguments with no wrapping. [`Wildcard`] is the one deliberate
/// exception — it overrides [`encode`](PathSegment::encode) so a `{*rest}` tail's
/// internal `/` separators survive.
pub trait PathSegment {
    /// Render the value to a string, before encoding.
    fn render(&self) -> Cow<'_, str>;

    /// Whether [`build`] should percent-encode the rendered value (via
    /// [`encode_segment`]) before splicing it in. `true` for everything by
    /// default — the safe choice, since an un-encoded `/` could otherwise
    /// smuggle in extra path segments. [`Wildcard`] is the only built-in type that
    /// overrides this.
    fn encode(&self) -> bool {
        true
    }
}

impl<T: fmt::Display> PathSegment for T {
    fn render(&self) -> Cow<'_, str> {
        Cow::Owned(self.to_string())
    }
}

/// Wraps a value so [`build`] splices it in **without encoding `/`** — everything
/// else in [`encode_segment`]'s unreserved set still applies, `/` alone is left
/// literal. This is what a `{*rest}` wildcard tail needs: the whole point of a
/// catch-all segment is that it can itself contain `/`-separated path components
/// (`/uploads/{*key}` with `key = "a/b.png"` should render `/uploads/a/b.png`, not
/// `/uploads/a%2Fb.png`).
///
/// Only use this for a value that is genuinely going into a wildcard tail — an
/// ordinary `{id}`-style segment must keep the default encoding, or a value like
/// `"../admin"` could escape its slot.
///
/// Preserving `/` means a `..` *component* renders literally too — a wildcard
/// tail already exposes an arbitrary sub-path by design (that's the whole
/// point of `{*rest}`), and no percent-encoding of a dot-segment would survive
/// a client's URL normalization anyway (see [`encode_segment`]'s doc for why).
/// So `Wildcard("../../etc/passwd")` renders as literal `../../etc/passwd`,
/// and the built link resolves the same way any URL containing that text
/// would — walking up past the mount point, but never off the origin.
/// Validate a wildcard value that comes from untrusted input before splicing
/// it in, the same as any other placeholder. What this type *does*
/// independently guard is a **leading** `/`: `Wildcard("/evil.com")` can't
/// combine with the route's own trailing `/` into an open-redirect `//` (see
/// `encode_wildcard`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wildcard<T>(pub T);

impl<T: fmt::Display> PathSegment for Wildcard<T> {
    fn render(&self) -> Cow<'_, str> {
        Cow::Owned(self.0.to_string())
    }

    fn encode(&self) -> bool {
        false
    }
}

// --- the hand-rolled percent encoder ---------------------------------------------

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Percent-encode one path segment: every byte outside RFC 3986's "unreserved"
/// set (`A-Za-z0-9-._~`) becomes `%XX` — uppercase hex, one escape per UTF-8 byte
/// — **including `/`**. That's the security property this module exists for: a
/// value can never introduce an extra path segment, so `path!("/posts/{}",
/// "../admin")` renders `/posts/..%2Fadmin`, not a path that resolves to
/// `/admin`.
///
/// `.` stays in the unreserved set and is never escaped — including when the
/// *entire* rendered value is `.` or `..` — and that is deliberate, not an
/// oversight. A URL path segment simply cannot express a literal `.`/`..`:
/// RFC 3986 §5.2.4's `remove_dot_segments`, which the WHATWG URL parser
/// applies (every browser, curl, and the `url` crate `reqwest` uses),
/// collapses `%2E`, `%2e%2e`, `.%2e`, `%2e.`, and every other percent-encoded
/// spelling right back to the bare `.`/`..` before the request is ever sent —
/// identically to the unescaped form. Escaping the dots would not close
/// anything; it would only make the value invisible to a naive server-side
/// filter that string-matches for `..` while the client still normalizes it
/// away underneath — the classic `%2e%2e%2f` filter-bypass shape.
///
/// So this module does not claim a guarantee it can't keep. What [`build`]
/// actually guarantees is that a built [`Path`] can never leave its own
/// origin (no protocol-relative `//`, no scheme, no CR/LF — see `build`'s own
/// doc for the `//` guard). A placeholder value of exactly `.` or `..` makes
/// the built link resolve to a *different path on the same origin* instead of
/// the slot it was placed in — the same property Phoenix's `~p` has. A caller
/// splicing untrusted data into a segment should validate it. In
/// [`dev_mode`](onrush_core::error::dev_mode) this function also logs a
/// `tracing::warn!` when it happens, so the mistake is loud in development
/// instead of silently producing a link to the wrong place.
///
/// Hand-rolled rather than pulling in a crate: it's a dozen lines, and the
/// workspace already hand-rolls the inverse (percent *decoding*, for the
/// dotfile guard in `onrush-web`'s `router.rs`) for the same "small and
/// load-bearing enough to own" reason.
pub fn encode_segment(s: &str) -> String {
    if (s == "." || s == "..") && onrush_core::error::dev_mode() {
        tracing::warn!(
            value = s,
            "onrush_view::path::build: a placeholder rendered as a bare dot-segment — no \
             URL encoding can express `.`/`..` literally in a path segment, so the built \
             link resolves to a different path on the same origin, not the slot it was \
             placed in. If this value came from untrusted input, validate it before \
             building the path."
        );
    }
    percent_encode(s)
}

/// Like [`encode_segment`], but leaves `/` literal *between* components — what
/// [`Wildcard`] renders a value through, so a `{*rest}` tail's internal
/// separators survive. Each `/`-delimited component is still encoded on its
/// own via [`encode_segment`] (so a space, `#`, etc. inside one component is
/// still escaped), but a `.`/`..` component is not — same reasoning as
/// [`encode_segment`]'s doc: no percent-encoding of a dot-segment survives a
/// client's URL normalization, and a wildcard tail exposes an arbitrary
/// sub-path by design anyway, so `Wildcard("../../etc/passwd")` renders as
/// literal `../../etc/passwd`. See [`Wildcard`]'s own doc for the guarantee
/// this does provide.
///
/// One guarantee this function *does* add on top of plain per-segment
/// encoding: a **leading `/`** in the value is escaped to `%2F`, so the
/// result can never combine with the route literal's own trailing `/` (e.g.
/// a root catch-all `"/{*rest}"`) to start with `//` — which a browser/
/// `reqwest` reads as a protocol-relative absolute URL in an
/// `href`/`Location:`, i.e. an open redirect to `Wildcard("/evil.com/x")`'s
/// host. Only the leading slash is touched; internal separators still render
/// literally.
fn encode_wildcard(s: &str) -> String {
    let mut out = String::new();
    for (i, component) in s.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(&encode_segment(component));
    }
    if let Some(rest) = out.strip_prefix('/') {
        out = format!("%2F{rest}");
    }
    out
}

/// The percent-encoding loop [`encode_segment`] and `encode_wildcard`
/// (per-component) share: everything outside the unreserved set becomes
/// `%XX`, **including `/`** — a wildcard tail's `/` survives only because
/// `encode_wildcard` calls this once per `/`-delimited component and
/// rejoins with a literal `/` itself, never because this function treats `/`
/// specially.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    out
}

/// Form-encode one query key or value (`application/x-www-form-urlencoded`):
/// the same unreserved set as [`encode_segment`], but a space becomes `+` rather
/// than `%20` — the conventional query-string spelling, and the one browsers send
/// back from a `<form method="get">`. Everything else (including `/`, `&`, `=`,
/// and `?` — all of which would otherwise be misread as query-string syntax) goes
/// through `%XX` the same as a path segment.
fn encode_query_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    out
}

// --- `build` ---------------------------------------------------------------------

/// Assemble a [`Path`] from interleaved literals/values plus an optional query
/// string — the thing `path!` (Deliverable 2) expands a call into.
///
/// `literals` and `values` interleave as `literals[0] + values[0] + literals[1] +
/// … + values[n-1] + literals[n]`, so `literals.len()` must equal `values.len() +
/// 1` (a plain literal with no placeholders is `build(&["/about"], &[], &[])`).
/// Each value renders through [`PathSegment`] and is percent-encoded via
/// [`encode_segment`] unless [`PathSegment::encode`] opts out (as [`Wildcard`]
/// does).
///
/// `query` pairs render in order: `Some(v)` becomes `k=v` (both form-encoded —
/// see `encode_query_component`); `None` is skipped entirely, so an all-`None`
/// or empty `query` never appends a trailing `?`. The first emitted pair is
/// preceded by `?`, every subsequent one by `&`.
///
/// This guarantee is not limited to [`Wildcard`]: an *ordinary* placeholder
/// that renders to the empty string is just as capable of producing a
/// protocol-relative `//host` open redirect, because `""` has nothing for
/// [`encode_segment`] to escape and so vanishes between its surrounding
/// literals. `path!("/{}/{}", "", "evil.com")` — pattern `/{owner}/{repo}`,
/// literals `["/", "/", ""]` — would otherwise collapse the route's own
/// leading `/` and the following literal `/` into a live `//`, which a
/// browser/`reqwest` reads as an absolute URL to host `evil.com` rather than
/// a path. `build` closes this once, after assembling the path portion and
/// before the query string is appended, by rewriting a resulting leading
/// `//` to `/%2F` — the same fix `encode_wildcard` applies inside a
/// wildcard value's own rendering, just applied at the top level so it
/// covers every placeholder kind. (In practice this can only ever matter for
/// an unreachable route: axum/matchit never match an empty `{name}`
/// segment, so a real request could not have produced the empty value in
/// the first place — but `build` has no way to know that about its caller,
/// so it closes the hole unconditionally rather than trusting reachability.)
///
/// # Panics
///
/// Panics if `literals.len() != values.len() + 1` — a mismatch here is a bug in
/// the caller (or in `path!`'s expansion), not a runtime condition an app should
/// need to handle.
pub fn build(
    literals: &[&str],
    values: &[&dyn PathSegment],
    query: &[(&str, Option<String>)],
) -> Path {
    assert_eq!(
        literals.len(),
        values.len() + 1,
        "path::build(): literals.len() ({}) must equal values.len() + 1 ({})",
        literals.len(),
        values.len() + 1,
    );

    let mut out = String::new();
    out.push_str(literals[0]);
    for (value, literal) in values.iter().zip(&literals[1..]) {
        let rendered = value.render();
        if value.encode() {
            out.push_str(&encode_segment(&rendered));
        } else {
            out.push_str(&encode_wildcard(&rendered));
        }
        out.push_str(literal);
    }

    // Guard against a protocol-relative `//host` open redirect from an
    // *ordinary* (non-`Wildcard`) placeholder, not just a wildcard one.
    // `encode_wildcard` already escapes a wildcard value's own leading `/`
    // (see its doc comment), but that guard lives inside the value's own
    // rendering and can't see the route's surrounding literals. An ordinary
    // placeholder that renders to the empty string is invisible to
    // `encode_segment` too (`""` has no dot-segment and no non-unreserved
    // byte to escape), so a pattern like `/{owner}/{repo}` — literals
    // `["/", "/", ""]` — called with an empty first value and `"evil.com"` as
    // the second collapses the route's own leading `/` and its next literal
    // `/` into a live `//`, which a browser/`reqwest` reads as an absolute
    // URL to host `evil.com` rather than a path. This can never happen for a
    // route that's actually reachable (axum/matchit never match an empty
    // `{name}` segment, so such a built path could only ever 404), but
    // `build` has no way to know the caller only ever supplies reachable
    // values — so it closes the hole unconditionally, the same way
    // `encode_wildcard` closes it for the wildcard case, by rewriting a
    // resulting leading `//` to `/%2F` right after path assembly and before
    // the query string is appended.
    if out.starts_with("//") {
        out.replace_range(1..2, "%2F");
    }

    let mut first = true;
    for (key, value) in query {
        let Some(value) = value else {
            continue;
        };
        out.push(if first { '?' } else { '&' });
        first = false;
        out.push_str(&encode_query_component(key));
        out.push('=');
        out.push_str(&encode_query_component(value));
    }

    Path(out)
}

// --- `path!`'s query-value coercion ---------------------------------------------------

/// Wraps a `path!` `?key = value` argument so [`build`]'s query slice can accept
/// either a bare value (`?page = 2`, always present) or an `Option<T>` value
/// (`?q = maybe_search`, skipped on `None`) through the *same* `?key = value`
/// syntax — `onrush_macros::routes!`'s generated `path!` is this type's only
/// caller (wrapping every query argument in `QueryArg(..)` before calling
/// [`QueryArg::query_value`] / [`FallbackQueryValue::query_value`]).
///
/// This is deliberately **not** a single pair of blanket trait impls
/// (`impl<T: PathSegment> Foo for T` and `impl<T: PathSegment> Foo for
/// Option<T>`) — that looks like it should work but doesn't: `Option` isn't
/// `#[fundamental]`, so a downstream crate implementing `Display` for
/// `Option<TheirOwnType>` is perfectly legal, which means rustc can't prove
/// the two blanket impls never overlap and rejects them as conflicting
/// (E0119). It's also not `std::option::Option::from` (which ships *both* a
/// `Some`-wrapping blanket impl *and* the reflexive identity blanket
/// `impl<T> From<T> for T` — for an already-`Option<T>` argument, both are
/// simultaneously plausible targets and inference can't pick one without an
/// explicit type annotation, which a macro-generated call site doesn't have).
///
/// Instead, resolution rides Rust's ordinary "an inherent method is preferred
/// over a trait method" rule, not trait-impl overlap at all:
/// [`QueryArg::query_value`] is an *inherent* method, defined only for
/// `QueryArg<Option<T>>`; [`FallbackQueryValue`] is a blanket *trait*
/// providing the same method name for every other `QueryArg<T>`. A trait
/// method is only ever considered once no inherent method matches, so there
/// is nothing to disambiguate — the wrapped value's concrete type (always
/// fully known at a `path!` call site — it's never inferred from context) is all
/// that decides which one applies.
pub struct QueryArg<T>(pub T);

impl<T: PathSegment> QueryArg<Option<T>> {
    /// `Some(v)` renders `v`; `None` renders `None` (skip this query param
    /// entirely — see [`build`]'s query semantics).
    pub fn query_value(&self) -> Option<String> {
        self.0.as_ref().map(|v| v.render().into_owned())
    }
}

/// The fallback for a bare (non-`Option`) [`QueryArg`] — brought into scope
/// only inside `path!`'s own generated code (never part of a prelude): a plain
/// value always renders present.
pub trait FallbackQueryValue {
    fn query_value(&self) -> Option<String>;
}

impl<T: PathSegment> FallbackQueryValue for QueryArg<T> {
    fn query_value(&self) -> Option<String> {
        Some(self.0.render().into_owned())
    }
}

// --- normalized-pattern helpers ---------------------------------------------------

/// Collapse a declared route pattern's placeholders to their normalized form:
/// every `{name}` becomes `{}`, every `{*name}` becomes `{*}`. `/posts/{id}/edit`
/// normalizes to `/posts/{}/edit`; `/uploads/{*key}` normalizes to `/uploads/{*}`.
///
/// This is the form [`matches()`] compares on — it's what lets a declared pattern
/// (which names its placeholders, for readability and for the generated `path!`
/// doc comments) and a call-site literal or linted template candidate (which
/// don't carry names at all) agree on whether they're "the same route".
///
/// Assumes well-formed input (every `{` has a matching `}`) — the only producers
/// of a pattern this function sees are `routes!`'s compile-time validation
/// (Deliverable 2, which rejects malformed placeholders before this ever runs)
/// and the template linter's own `{{ … }}`-hole normalization (Deliverable 3).
pub fn normalize_pattern(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '{' {
            out.push(c);
            continue;
        }
        let wildcard = chars.peek() == Some(&'*');
        if wildcard {
            chars.next();
        }
        // Consume through the matching `}`, discarding the placeholder's name.
        // An unterminated `{` (malformed input) just runs out here — nothing left
        // to normalize after it.
        for c in chars.by_ref() {
            if c == '}' {
                break;
            }
        }
        out.push('{');
        if wildcard {
            out.push('*');
        }
        out.push('}');
    }
    out
}

// --- runtime pattern splitting (the template `path()` global's counterpart to
// `routes!`'s compile-time `validate_and_split`) ------------------------------------

/// The kind of placeholder found while splitting a pattern string into literal
/// fragments — the runtime counterpart of `onrush_macros::routes!`'s compile-time
/// `Placeholder` enum. [`split_pattern`] is the only producer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceholderKind {
    /// An ordinary `{}`/`{name}` placeholder — percent-encoded (including any
    /// `/`) when [`build`] splices the argument in.
    Named,
    /// A `{*}`/`{*name}` wildcard tail — spliced in via [`Wildcard`], so `/`
    /// survives.
    Wildcard,
}

/// Split `pattern` into the interleaved literal fragments and placeholder kinds
/// [`build`] wants (`literals.len() == kinds.len() + 1`) — the runtime
/// counterpart of `onrush_macros::routes!`'s compile-time `validate_and_split`,
/// used by the template `path()` global (`onrush_view::templating`), which
/// doesn't know its pattern string until the template renders and so can't lean
/// on a proc macro's compile-time parse.
///
/// Unlike the macro's version, this does **not** validate placeholder names,
/// reject stray `{`/`}` shapes as a compile error, or care whether a `{*…}`
/// wildcard is the pattern's last segment — the template `path()` global
/// resolves the *normalized* result against [`matches()`] right afterward, and an
/// unresolvable pattern is reported there (as a dev-mode render error / a
/// production `tracing::warn!`, per that global's doc), which already catches
/// every mistake this function might otherwise reject. What this function
/// itself refuses is only a structurally unparseable pattern — an unmatched `{`
/// or a bare `}` — returned as `None` so the caller can report *that* distinctly
/// (a template typo, not an unknown-route situation).
///
/// Accepts both named (`"/posts/{id}"`) and already-normalized (`"/posts/{}"`)
/// spellings; either way, the placeholder's name (if any) is discarded — only
/// its position and whether it's a wildcard matter here. The template call site
/// binds a value by position or by name; [`placeholder_names`] gives the names.
pub fn split_pattern(pattern: &str) -> Option<(Vec<String>, Vec<PlaceholderKind>)> {
    let mut literals = vec![String::new()];
    let mut kinds = Vec::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '}' => return None, // unmatched closing brace
            '{' => {
                let wildcard = chars.peek() == Some(&'*');
                if wildcard {
                    chars.next();
                }
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return None; // unterminated `{`
                }
                kinds.push(if wildcard {
                    PlaceholderKind::Wildcard
                } else {
                    PlaceholderKind::Named
                });
                literals.push(String::new());
            }
            c => literals.last_mut().unwrap().push(c),
        }
    }
    Some((literals, kinds))
}

/// The placeholder names of `pattern`, in order, as [`split_pattern`] sees its slots. A
/// normalized placeholder (`{}`, `{*}`) has the empty name. `None` for a malformed pattern.
pub fn placeholder_names(pattern: &str) -> Option<Vec<String>> {
    split_pattern(pattern)?;
    let mut names = Vec::new();
    let mut rest = pattern;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let close = after.find('}')?;
        names.push(after[..close].trim_start_matches('*').to_string());
        rest = &after[close + 1..];
    }
    Some(names)
}

// --- declared-table registry -------------------------------------------------------

/// The process-wide declared-route table [`matches()`]/[`table`] read and
/// [`set_table`] replaces — same "populate once at boot, read everywhere" shape
/// as [`crate::assets`]'s fingerprint manifest.
static TABLE: OnceLock<RwLock<Vec<(String, String)>>> = OnceLock::new();

fn table_cell() -> &'static RwLock<Vec<(String, String)>> {
    TABLE.get_or_init(|| RwLock::new(Vec::new()))
}

/// Replace the declared-route table with `patterns` — `(method, pattern)` pairs,
/// in **declared** form (`"/posts/{id}/edit"`, not the `{}`-normalized form
/// [`matches()`] compares on). `declare`d entries (Deliverable 2) carry the method
/// `"*"`.
///
/// Idempotent in the sense that matters: calling it again **replaces** the table
/// rather than appending to it, so a hot-reloaded app, a test that mounts the
/// router more than once, or multiple `routes!` invocations in the same binary
/// don't accumulate duplicate or stale entries. `routes!`'s generated `routes()`
/// fn calls this once, with `ROUTE_PATTERNS`.
pub fn set_table(patterns: &[(&'static str, &'static str)]) {
    let entries = patterns
        .iter()
        .map(|(method, pattern)| (method.to_string(), pattern.to_string()))
        .collect();
    *table_cell()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = entries;
}

/// The currently declared route table (a clone) — `(method, pattern)` pairs in
/// whatever form [`set_table`] was last called with (declared, not normalized).
pub fn table() -> Vec<(String, String)> {
    table_cell()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Whether `pattern` — already in normalized `{}`/`{*}` form — matches some
/// entry in the declared-route table, comparing against each entry's own
/// [`normalize_pattern`]-normalized form (method is ignored: this answers "does
/// any declared route look like this", not "under which verb").
pub fn matches(pattern: &str) -> bool {
    table_cell()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|(_, declared)| normalize_pattern(declared) == pattern)
}

/// When `pattern` resolves to a declared route by shape but is spelled with
/// placeholder names that differ from the declaration, the declared spelling(s).
///
/// `pattern` may be written normalized (`/posts/{}`) or exactly as declared
/// (`/posts/{id}`); anything in between (`/posts/{post}`, a named placeholder
/// next to an unnamed one) is a name mismatch, the runtime counterpart of the
/// compile error `path!` raises for the same call. Returns `None` when there is
/// no mismatch, including when the pattern matches no declared route at all
/// (that is the separate "unknown pattern" report) and when the table is empty.
pub fn name_mismatch(pattern: &str) -> Option<Vec<String>> {
    let normalized = normalize_pattern(pattern);
    if normalized == pattern {
        return None;
    }
    let table = table_cell()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut declared: Vec<String> = Vec::new();
    for (_, d) in table.iter() {
        if normalize_pattern(d) == normalized {
            if d == pattern {
                return None;
            }
            if !declared.contains(d) {
                declared.push(d.clone());
            }
        }
    }
    if declared.is_empty() {
        None
    } else {
        Some(declared)
    }
}

/// Whether `candidate` — a **concrete** path (e.g. `"/posts/1"`,
/// `"/uploads/covers/1.png"` — a value a browser would actually request, not a
/// `{}`-shaped pattern) is served by some entry in the declared-route table,
/// walked segment by segment: a `{}`/`{name}` placeholder segment consumes
/// exactly one non-empty candidate segment, and a `{*}`/`{*name}` wildcard
/// segment — which must be the pattern's last segment, same as `routes!`'s
/// compile-time rule — consumes one or more of the candidate's remaining
/// segments (each non-empty).
///
/// This is [`matches()`]'s counterpart for the linter's *other* candidate shape.
/// A template's `href` can spell a link two ways: `href="/posts/{{ p.id }}"`
/// (still hole-shaped once `{{ … }}` is normalized to `{}` — [`matches()`]
/// resolves this one by exact string equality against each entry's own
/// [`normalize_pattern`]-normalized form) or `href="/posts/1"` (already a
/// concrete value — no amount of normalizing turns `"/posts/1"` into
/// `"/posts/{}"`, so `matches` alone always misses it even though `/posts/1`
/// is exactly what `/posts/{id}` serves). `matches_concrete` is what resolves
/// the second shape; template-linting call sites should accept a candidate
/// that satisfies *either*.
pub fn matches_concrete(candidate: &str) -> bool {
    let cand_segments: Vec<&str> = candidate.split('/').collect();
    table_cell()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|(_, declared)| pattern_matches_segments(declared, &cand_segments))
}

/// [`matches_concrete`]'s worker: does `pattern` (declared form — placeholder
/// names, if any, still attached, e.g. `"/posts/{id}"`; already-normalized
/// `"/posts/{}"` works identically since only a segment's `{`/`}`/`{*` shape is
/// examined, never its inner name) match `cand_segments` (`candidate.split('/')`)?
fn pattern_matches_segments(pattern: &str, cand_segments: &[&str]) -> bool {
    let pat_segments: Vec<&str> = pattern.split('/').collect();
    for (i, pseg) in pat_segments.iter().enumerate() {
        if pseg.starts_with("{*") && pseg.ends_with('}') {
            // A wildcard tail must be the pattern's last segment — same rule
            // `routes!` enforces at compile time — and it swallows one or more
            // of whatever candidate segments remain; zero remaining (e.g.
            // `"/uploads"` against `"/uploads/{*key}"`) is not a match.
            return i == pat_segments.len() - 1
                && cand_segments.len() > i
                && cand_segments[i..].iter().all(|s| !s.is_empty());
        }
        let is_placeholder = pseg.starts_with('{') && pseg.ends_with('}');
        match cand_segments.get(i) {
            Some(cseg) if is_placeholder => {
                if cseg.is_empty() {
                    return false; // a placeholder segment must consume something
                }
            }
            Some(cseg) if *cseg != *pseg => return false,
            Some(_) => {}
            None => return false, // pattern has more segments than the candidate
        }
    }
    // No wildcard segment matched (and returned) above, so an exact match
    // requires the candidate to have exactly as many segments as the pattern —
    // `"/posts/1/2"` must not match `"/posts/{id}"`.
    cand_segments.len() == pat_segments.len()
}

/// A test-only serialization lock over the process-global [`TABLE`] — `#[test]`
/// functions run concurrently by default, and [`set_table`] *replaces* the whole
/// table rather than scoping a change to one test, so two tests touching the
/// table at once (whether both live in this module or one lives in
/// `templating.rs`'s `path()` tests, which share this same crate's test binary
/// and so the same `static TABLE`) would race each other's assertions. Every
/// test that calls [`set_table`] — directly, or indirectly through
/// [`templating`](crate::templating)'s `path()` global — must hold this lock for
/// its whole body.
#[cfg(test)]
pub(crate) fn table_test_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- encode_segment: the security-relevant cases ------------------------------

    #[test]
    fn encode_segment_escapes_slash_so_a_value_cannot_add_a_path_segment() {
        assert_eq!(encode_segment("../admin"), "..%2Fadmin");
        assert_eq!(encode_segment("a/b"), "a%2Fb");
    }

    #[test]
    fn encode_segment_escapes_spaces() {
        assert_eq!(encode_segment("hello world"), "hello%20world");
    }

    #[test]
    fn encode_segment_escapes_unicode_as_utf8_bytes() {
        // 'é' is 0xC3 0xA9 in UTF-8.
        assert_eq!(encode_segment("café"), "caf%C3%A9");
    }

    #[test]
    fn encode_segment_leaves_the_unreserved_set_alone() {
        assert_eq!(
            encode_segment("Az09-._~"),
            "Az09-._~",
            "the unreserved set must round-trip unchanged"
        );
    }

    #[test]
    fn encode_segment_uses_uppercase_hex() {
        // 0x1f (unit separator) -> %1F, not %1f.
        assert_eq!(encode_segment("\u{1f}"), "%1F");
    }

    #[test]
    fn encode_segment_leaves_a_whole_value_dot_segment_unescaped() {
        // `.` is unreserved and stays that way even when the *entire* value
        // is a dot-segment: no percent-encoding of `.`/`..` survives a
        // client's RFC 3986 §5.2.4 `remove_dot_segments` anyway (every
        // browser, curl, and `reqwest` collapse `%2E`/`%2E%2E` right back to
        // the bare spelling), so escaping it would only hide it from a naive
        // server-side filter, not from the client. See `encode_segment`'s
        // doc for the guarantee this module actually provides instead.
        assert_eq!(encode_segment("."), ".");
        assert_eq!(encode_segment(".."), "..");
        assert_eq!(encode_segment("..still-a-name"), "..still-a-name");
        assert_eq!(encode_segment("..."), "...");
    }

    #[test]
    fn build_renders_a_dot_dot_value_in_the_middle_of_a_pattern_literally() {
        // `.`/`..` are not escaped (see `encode_segment`'s doc): the built
        // link resolves to a different path on the *same origin* — here,
        // `/posts/../edit` normalizes to `/edit` in any client — rather than
        // `/posts/<id>/edit`. `build` never claims otherwise; only an
        // off-origin `//` is guarded against.
        let path = build(&["/posts/", "/edit"], &[&".."], &[]);
        assert_eq!(path.as_str(), "/posts/../edit");
    }

    #[test]
    fn build_renders_a_dot_dot_value_at_the_tail_of_a_pattern_literally() {
        let path = build(&["/posts/", ""], &[&".."], &[]);
        assert_eq!(path.as_str(), "/posts/..");
    }

    #[test]
    fn build_renders_a_single_dot_value_literally() {
        let path = build(&["/posts/", "/edit"], &[&"."], &[]);
        assert_eq!(path.as_str(), "/posts/./edit");
    }

    // --- build(): the segment-interleaving contract --------------------------------

    #[test]
    fn build_interleaves_literals_and_values() {
        let path = build(&["/posts/", "/comments/", ""], &[&42, &7], &[]);
        assert_eq!(path.as_str(), "/posts/42/comments/7");
    }

    #[test]
    fn build_with_no_placeholders_is_the_bare_literal() {
        let path = build(&["/about"], &[], &[]);
        assert_eq!(path.as_str(), "/about");
    }

    #[test]
    fn build_percent_encodes_a_value_that_would_otherwise_escape_its_slot() {
        let path = build(&["/posts/", ""], &[&"../admin"], &[]);
        assert_eq!(path.as_str(), "/posts/..%2Fadmin");
    }

    #[test]
    #[should_panic(expected = "literals.len()")]
    fn build_panics_on_a_literals_values_length_mismatch() {
        build(&["/a", "/b", "/c"], &[&1], &[]);
    }

    // --- Wildcard: `/` survives, everything else still encodes ---------------------

    #[test]
    fn wildcard_preserves_slashes_in_a_catch_all_tail() {
        let path = build(&["/uploads/", ""], &[&Wildcard("a/b/c.png")], &[]);
        assert_eq!(path.as_str(), "/uploads/a/b/c.png");
    }

    #[test]
    fn wildcard_still_encodes_non_slash_specials() {
        let path = build(&["/uploads/", ""], &[&Wildcard("a b/c#d")], &[]);
        assert_eq!(path.as_str(), "/uploads/a%20b/c%23d");
    }

    #[test]
    fn ordinary_segment_encodes_slashes_that_wildcard_would_preserve() {
        // Same input, both ways — proves the two really differ only on `/`.
        let plain = build(&["/x/", ""], &[&"a/b"], &[]);
        let wild = build(&["/x/", ""], &[&Wildcard("a/b")], &[]);
        assert_eq!(plain.as_str(), "/x/a%2Fb");
        assert_eq!(wild.as_str(), "/x/a/b");
    }

    #[test]
    fn wildcard_dot_dot_components_render_literally_too() {
        // Reachable from any `get "/uploads/{*key}" => ...` route via
        // `path!("/uploads/{*}", user_key)`. `..` components are not escaped —
        // same reasoning as the ordinary-segment case (no encoding of a
        // dot-segment survives client-side URL normalization, RFC 3986
        // §5.2.4), and a wildcard tail exposes an arbitrary sub-path by
        // design anyway — so this renders exactly what was passed in, and
        // the resulting link walks up past `/uploads/` on the same origin,
        // same as it would for any URL containing this literal text.
        let path = build(&["/uploads/", ""], &[&Wildcard("../../etc/passwd")], &[]);
        assert_eq!(path.as_str(), "/uploads/../../etc/passwd");
    }

    #[test]
    fn wildcard_escapes_a_leading_slash_so_it_cannot_become_protocol_relative() {
        // Reachable from a root catch-all `get "/{*rest}" => ...`. Without
        // this, `Wildcard("/evil.com/x")` spliced after the route literal's
        // own trailing `/` would render `//evil.com/x` — a protocol-relative
        // absolute URL (open redirect) in an href/Location.
        let path = build(&["/", ""], &[&Wildcard("/evil.com/x")], &[]);
        assert_eq!(path.as_str(), "/%2Fevil.com/x");
        assert!(!path.as_str().starts_with("//"));
    }

    // --- ordinary (non-`Wildcard`) segments: the same open-redirect guard ----------

    #[test]
    fn build_escapes_a_leading_double_slash_from_an_empty_ordinary_segment() {
        // Pattern `/{owner}/{repo}` normalizes to literals `["/", "/", ""]`.
        // An empty first value would otherwise let the route's leading `/`
        // and the next literal `/` collapse into a live `//` — read by a
        // browser/`reqwest` as a protocol-relative absolute URL to host
        // `evil.com`, not a path. This is the exact class `Wildcard`'s
        // leading-slash guard already closed; `build` must close it here
        // too, since an ordinary placeholder never routes through
        // `encode_wildcard` at all.
        let path = build(&["/", "/", ""], &[&"", &"evil.com"], &[]);
        assert_eq!(path.as_str(), "/%2Fevil.com");
        assert!(!path.as_str().starts_with("//"));
    }

    #[test]
    fn build_escapes_a_leading_double_slash_from_an_empty_ordinary_segment_mid_pattern() {
        // Pattern `/{id}/edit` with an empty `id` — same shape, a literal
        // suffix instead of a second value.
        let path = build(&["/", "/edit"], &[&""], &[]);
        assert_eq!(path.as_str(), "/%2Fedit");
        assert!(!path.as_str().starts_with("//"));
    }

    #[test]
    fn wildcard_leaves_internal_slashes_and_ordinary_dots_alone() {
        // The two guarantees above are narrow: a normal multi-segment value
        // with a version-looking component keeps rendering exactly as before.
        let path = build(&["/uploads/", ""], &[&Wildcard("v1.2/a/b.png")], &[]);
        assert_eq!(path.as_str(), "/uploads/v1.2/a/b.png");
    }

    // --- query strings ---------------------------------------------------------------

    #[test]
    fn query_some_renders_with_leading_question_mark() {
        let path = build(&["/posts"], &[], &[("page", Some("2".to_string()))]);
        assert_eq!(path.as_str(), "/posts?page=2");
    }

    #[test]
    fn query_none_is_skipped_entirely() {
        let path = build(&["/posts"], &[], &[("page", None)]);
        assert_eq!(path.as_str(), "/posts", "a None value must not append `?`");
    }

    #[test]
    fn query_empty_list_has_no_trailing_question_mark() {
        let path = build(&["/posts"], &[], &[]);
        assert_eq!(path.as_str(), "/posts");
    }

    #[test]
    fn query_all_none_has_no_trailing_question_mark() {
        let path = build(&["/posts"], &[], &[("page", None), ("q", None)]);
        assert_eq!(path.as_str(), "/posts");
    }

    #[test]
    fn query_first_param_gets_question_mark_rest_get_ampersand() {
        let path = build(
            &["/posts"],
            &[],
            &[
                ("page", Some("2".to_string())),
                ("q", None), // skipped — must not consume the `&`/`?` sequencing
                ("sort", Some("new".to_string())),
            ],
        );
        assert_eq!(path.as_str(), "/posts?page=2&sort=new");
    }

    #[test]
    fn query_space_uses_plus_form_encoding() {
        let path = build(&["/search"], &[], &[("q", Some("rust web".to_string()))]);
        assert_eq!(path.as_str(), "/search?q=rust+web");
    }

    #[test]
    fn query_value_containing_ampersand_and_equals_is_escaped() {
        // A literal `&`/`=` inside a value must not be readable as query syntax.
        let path = build(&["/search"], &[], &[("q", Some("a&b=c".to_string()))]);
        assert_eq!(path.as_str(), "/search?q=a%26b%3Dc");
    }

    #[test]
    fn query_key_is_also_encoded() {
        let path = build(&["/search"], &[], &[("weird key", Some("v".to_string()))]);
        assert_eq!(path.as_str(), "/search?weird+key=v");
    }

    // --- Path's trait surface ---------------------------------------------------------

    #[test]
    fn path_derefs_and_displays_as_its_string() {
        let path = build(&["/x"], &[], &[]);
        assert_eq!(&*path, "/x");
        assert_eq!(path.as_ref(), "/x");
        assert_eq!(format!("{path}"), "/x");
        assert_eq!(String::from(path), "/x");
    }

    #[test]
    fn path_serializes_as_a_plain_string() {
        let path = build(&["/x"], &[], &[]);
        let json = serde_json::to_string(&path).unwrap();
        assert_eq!(json, "\"/x\"");
    }

    #[test]
    fn path_equality_and_clone() {
        let a = build(&["/x"], &[], &[]);
        let b = a.clone();
        assert_eq!(a, b);
    }

    // --- QueryArg: the path!-query-value coercion --------------------------------------

    #[test]
    fn query_arg_bare_value_always_renders_present() {
        assert_eq!(QueryArg(2).query_value(), Some("2".to_string()));
        assert_eq!(QueryArg("rust").query_value(), Some("rust".to_string()));
    }

    #[test]
    fn query_arg_option_some_renders_the_inner_value() {
        assert_eq!(QueryArg(Some(2)).query_value(), Some("2".to_string()));
        assert_eq!(
            QueryArg(Some("rust")).query_value(),
            Some("rust".to_string())
        );
    }

    #[test]
    fn query_arg_option_none_renders_absent() {
        assert_eq!(QueryArg(None::<i32>).query_value(), None);
        assert_eq!(QueryArg(None::<&str>).query_value(), None);
    }

    // --- normalize_pattern -------------------------------------------------------------

    #[test]
    fn normalize_pattern_collapses_named_placeholders() {
        assert_eq!(normalize_pattern("/posts/{id}/edit"), "/posts/{}/edit");
    }

    #[test]
    fn normalize_pattern_collapses_wildcards() {
        assert_eq!(normalize_pattern("/uploads/{*key}"), "/uploads/{*}");
    }

    #[test]
    fn normalize_pattern_handles_multiple_placeholders() {
        assert_eq!(
            normalize_pattern("/posts/{post_id}/comments/{id}"),
            "/posts/{}/comments/{}"
        );
    }

    #[test]
    fn normalize_pattern_is_idempotent_on_an_already_normalized_pattern() {
        assert_eq!(normalize_pattern("/posts/{}/edit"), "/posts/{}/edit");
        assert_eq!(normalize_pattern("/uploads/{*}"), "/uploads/{*}");
    }

    #[test]
    fn normalize_pattern_leaves_a_plain_literal_alone() {
        assert_eq!(normalize_pattern("/about"), "/about");
        assert_eq!(normalize_pattern("/"), "/");
    }

    // --- split_pattern: the template path() global's runtime pattern parser --------

    #[test]
    fn split_pattern_plain_literal() {
        let (lits, kinds) = split_pattern("/about").unwrap();
        assert_eq!(lits, vec!["/about".to_string()]);
        assert!(kinds.is_empty());
    }

    #[test]
    fn split_pattern_normalized_placeholder() {
        let (lits, kinds) = split_pattern("/posts/{}/edit").unwrap();
        assert_eq!(lits, vec!["/posts/".to_string(), "/edit".to_string()]);
        assert_eq!(kinds, vec![PlaceholderKind::Named]);
    }

    #[test]
    fn split_pattern_named_placeholder_discards_the_name() {
        // The name is discarded — same literals/kinds as the normalized spelling.
        let named = split_pattern("/posts/{id}/edit").unwrap();
        let normalized = split_pattern("/posts/{}/edit").unwrap();
        assert_eq!(named, normalized);
    }

    #[test]
    fn split_pattern_wildcard() {
        let (lits, kinds) = split_pattern("/uploads/{*}").unwrap();
        assert_eq!(lits, vec!["/uploads/".to_string(), "".to_string()]);
        assert_eq!(kinds, vec![PlaceholderKind::Wildcard]);

        let named_wildcard = split_pattern("/uploads/{*key}").unwrap();
        assert_eq!(named_wildcard, (lits, kinds));
    }

    #[test]
    fn split_pattern_multiple_placeholders() {
        let (lits, kinds) = split_pattern("/posts/{}/comments/{}").unwrap();
        assert_eq!(
            lits,
            vec![
                "/posts/".to_string(),
                "/comments/".to_string(),
                "".to_string(),
            ]
        );
        assert_eq!(kinds, vec![PlaceholderKind::Named, PlaceholderKind::Named]);
    }

    #[test]
    fn split_pattern_rejects_unterminated_brace() {
        assert_eq!(split_pattern("/posts/{id"), None);
    }

    #[test]
    fn split_pattern_rejects_unmatched_closing_brace() {
        assert_eq!(split_pattern("/posts/}"), None);
    }

    // --- declared-table registry ---------------------------------------------------------
    //
    // One test function for the whole registry: `set_table` REPLACES the
    // process-global table, so interleaving assertions across separate #[test] fns
    // (which cargo runs concurrently by default) would race. Keeping every
    // set/table/matches assertion in one function sidesteps that entirely, the
    // same reasoning the repo already applies to other env-mutating globals.
    #[test]
    fn declared_table_registry_set_table_table_and_matches() {
        let _guard = table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Starts empty-or-whatever-a-prior-run-in-this-process-left — establish a
        // known state first rather than asserting on the initial value.
        set_table(&[
            ("GET", "/posts/{id}/edit"),
            ("POST", "/posts/{id}/comments"),
            ("GET", "/uploads/{*key}"),
            ("*", "/login"), // a `declare`d entry: method "*"
        ]);

        // table() returns exactly what was set, in declared (not normalized) form.
        let t = table();
        assert_eq!(t.len(), 4);
        assert!(t.contains(&("GET".to_string(), "/posts/{id}/edit".to_string())));
        assert!(t.contains(&("*".to_string(), "/login".to_string())));

        // matches() takes an already-normalized pattern and compares against every
        // entry's normalized form — the placeholder's name doesn't matter.
        assert!(matches("/posts/{}/edit"));
        assert!(matches("/posts/{}/comments"));
        assert!(matches("/uploads/{*}"));
        assert!(matches("/login"));

        // An undeclared pattern, a near-miss, and a wildcard/named mismatch all fail.
        assert!(!matches("/posts/{}/destroy"));
        assert!(!matches("/postz"));
        assert!(!matches("/uploads/{}")); // declared as a wildcard, not a plain segment

        // set_table REPLACES, it does not accumulate: a second call drops the first
        // table entirely.
        set_table(&[("GET", "/about")]);
        assert_eq!(table(), vec![("GET".to_string(), "/about".to_string())]);
        assert!(matches("/about"));
        assert!(!matches("/posts/{}/edit"), "the old table must be gone");
    }

    #[test]
    fn matches_concrete_walks_segments_against_named_and_wildcard_placeholders() {
        let _guard = table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_table(&[("GET", "/posts/{id}"), ("GET", "/uploads/{*key}")]);

        // The two shapes this function exists for: a concrete value in a named
        // placeholder's slot, and a concrete multi-segment value in a wildcard's.
        assert!(matches_concrete("/posts/1"));
        assert!(matches_concrete("/uploads/covers/1.png"));

        // Near-misses named in the review: an extra segment past a named
        // placeholder doesn't match (it isn't declared — `/posts/{id}/2` would
        // be a different route), and a wildcard needs at least one segment
        // after it.
        assert!(!matches_concrete("/posts/1/2"));
        assert!(!matches_concrete("/uploads"));

        // An empty segment can't satisfy a placeholder (named or wildcard), and
        // an undeclared path plainly doesn't match.
        assert!(!matches_concrete("/posts/"));
        assert!(!matches_concrete("/nope"));

        // A pattern-shaped (not concrete) candidate is `matches`' job, not this
        // function's — it's exercised together with `matches` at the linter
        // call site, not here.
        assert!(matches("/posts/{}"));
    }
}
