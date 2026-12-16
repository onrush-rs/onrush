//! WebAuthn **passkeys** as a **second factor** — the `webauthn-rs` sibling the
//! [`mfa`](crate::mfa) module's "Extending to WebAuthn" section promised. Read that
//! section first: it states the contract this module honors — a successful
//! ceremony ends with the exact same [`mfa::elevate_session`](crate::mfa::elevate_session)
//! call the TOTP/recovery-code handlers make, so [`mfa::RequireMfa`](crate::mfa::RequireMfa)
//! and the session-elevation machinery need no changes at all to cover a third
//! factor type. This module does not change [`mfa::RequireMfa`](crate::mfa::RequireMfa) or
//! [`mfa::elevate_session`](crate::mfa::elevate_session); if you find yourself needing to, that is a sign
//! something here is wrong, not a sign those need to grow a passkey-specific case.
//!
//! Behind the `passkeys` cargo feature (off by default — see `Cargo.toml`'s
//! comment for why). The default-feature build of this crate never links
//! `webauthn-rs`.
//!
//! ## Scope: second factor only, not passwordless
//!
//! A passkey assertion here **elevates an already-logged-in session**, exactly
//! like a TOTP code does today — it never authenticates on its own. The user
//! must already hold a valid session (password login) before
//! [`begin_authentication`]/[`finish_authentication`] mean anything; there is no
//! "log in with just a passkey" entry point.
//!
//! This is a deliberate, narrower scope than what `webauthn-rs` itself is built
//! for — its own [`Passkey`](webauthn_rs::prelude::Passkey) credential type is designed to be a **self-contained**
//! multi-factor authenticator (it always demands user verification and is meant
//! to replace a password, not sit beside one). Pairing that type with a password
//! is explicitly against its own author's guidance. What this module actually
//! registers is `webauthn-rs`'s [`SecurityKey`] type instead — "a cryptographic
//! authenticator acting as a single factor of authentication to supplement a
//! password," in its own doc's words, which is precisely our use case. See
//! "User verification" below for what that changes.
//!
//! **What passwordless (first-factor) support would require later, so this
//! design doesn't foreclose it:** a discoverable-credential registration flow
//! (`require_resident_key(true)`, currently `false`), a way to look up an
//! account from a bare assertion's user handle instead of an already-known
//! `user_id` (every function below takes `user_id` as a trusted parameter —
//! see "Trust boundary" below), a switch to `webauthn-rs`'s [`Passkey`](webauthn_rs::prelude::Passkey)
//! ceremony type or `Required` user verification (see below), and — the
//! sharpest edge — [`elevate_session`](crate::mfa::elevate_session) would no
//! longer be the right call at all, because a passwordless assertion would be
//! establishing the login itself ([`crate::SessionAuth::log_in_revocable`]),
//! not elevating an existing one. None of that is built here. The storage
//! shapes below ([`PasskeyRecord`] especially) do not need to change to add it.
//!
//! ## RP ID and origin: explicit configuration, never derived
//!
//! A `&Webauthn` handle is a required parameter of every function below, and
//! `webauthn-rs`'s own [`WebauthnBuilder::new`] takes `rp_id: &str` and
//! `rp_origin: &Url` as its **only** required arguments — there is no code
//! path in this module, or in the upstream crate, that reads a `Host` or
//! `Origin` request header to fill either one in. Deriving either from the
//! request would be a bypass: an attacker who controls what `Host` header
//! reaches your app (a misconfigured proxy, a second bound hostname) could
//! otherwise mint a `Webauthn` instance scoped to a domain they choose, and
//! `finish_authentication`/`finish_registration` would happily verify
//! assertions against it. Build one `Webauthn` at boot from **configuration**
//! (an env var, not a header) and share it (it's `Clone`, cheaply — wrap in
//! `Arc` if you like) across every call; never construct one per-request from
//! anything the client sent. [`build_webauthn`] is a thin, fallible wrapper
//! around `WebauthnBuilder` for exactly that one boot-time call.
//!
//! ## Ceremony state: a database column, not the session cookie
//!
//! WebAuthn needs server-side state between a ceremony's `begin` and `finish`
//! calls (a challenge nonce, the algorithms offered, the credentials allowed to
//! answer). `webauthn-rs`'s own docs are blunt about where that state must
//! **not** live: "If you store this in a cookie or some other form of client
//! side stored value, the client can replay a previous authentication state
//! and signature without possession of, or interaction with the authenticator,
//! bypassing pretty much all of the security guarantees of webauthn" — and
//! then name the safe alternative themselves: "serialising to a database... any
//! of these prevent the replay attack threat." That is exactly this module's
//! precedent from the other direction, too: the [`mfa`](crate::mfa) module deliberately
//! refused to park a *pending TOTP secret* in the 14-day session cookie (see
//! its § 2/6) for the same reason — a value that must not be replayable or
//! long-outlive its purpose does not belong in a client-held, long-lived
//! artifact. So ceremony state here lives in two nullable columns on the
//! `User` row itself ([`WebauthnUser::webauthn_reg_state`]/
//! [`WebauthnUser::webauthn_auth_state`], each paired with its own
//! `*_expires_at`) — the same "pending slot on the user row" shape
//! [`crate::mfa::TotpUser::totp_pending_secret_encrypted`] already uses, not a
//! new pattern. Two separate slots, not one shared slot, because "enroll a new
//! passkey" and "answer an MFA challenge" are different actions a user can
//! plausibly have in flight at once (two browser tabs; a challenge redirect
//! racing a settings-page enrollment) — sharing one slot would make starting
//! either one silently clobber the other.
//!
//! This is `webauthn-rs`'s own `danger-allow-state-serialisation` feature
//! (enabled in `Cargo.toml`, with the same reasoning quoted there): the
//! feature gate exists to stop a state value from *accidentally* ending up
//! serialisable into something like a cookie, and we use the serialisation it
//! unlocks for exactly the "safe case" the upstream docs describe — a database
//! column, not a cookie.
//!
//! **Single-use and time-limited, both enforced explicitly, neither left to
//! chance:**
//!
//! - *Time-limited*: [`WEBAUTHN_CEREMONY_TTL`] (5 minutes — `webauthn-rs`'s own
//!   `DEFAULT_AUTHENTICATOR_TIMEOUT` is 300 seconds; this matches it rather
//!   than inventing an unrelated number) is stamped as an absolute
//!   `*_expires_at` unix-seconds deadline when a ceremony begins.
//!   [`finish_registration`]/[`finish_authentication`] check it explicitly,
//!   themselves, before doing anything else with the stored state — an expired
//!   ceremony is treated exactly like a missing one (see below), never handed
//!   to `webauthn-rs` to reject.
//! - *Single-use*: the finishing functions clear the ceremony-state column with
//!   the same conditional-`UPDATE` "claim" shape
//!   [`crate::mfa::claim_step`](../mfa/fn.claim_step.html) uses for the TOTP
//!   replay ratchet — `WHERE id = user_id AND <state column> = <the exact
//!   value just read and verified>`. A second attempt to finish the same
//!   ceremony (a replay, or two concurrent finishes racing the same state)
//!   reads back a column that either no longer matches (already cleared, or
//!   superseded by a fresh `begin`) and the claim affects zero rows — treated
//!   as failure, same as any other invalid ceremony. Exactly one caller can
//!   ever win a given stored ceremony state.
//!
//! **Stored in plaintext, unlike [`crate::mfa::TotpUser::totp_pending_secret_encrypted`]**,
//! which this module's own opening paragraphs point to as precedent for
//! "pending state belongs in a nullable column on the user row, not the
//! session." That precedent's *encryption*, deliberately, is not carried
//! over: a WebAuthn ceremony state is a challenge nonce and the credential
//! ids/algorithms offered — reading it tells an attacker nothing a TOTP
//! secret's plaintext would (there is no shared secret here to steal; the
//! private key never leaves the authenticator), and the property that
//! matters — not replayable outside this one ceremony — comes from the
//! single-use claim and expiry above, not from confidentiality. Worth
//! stating outright given how carefully this module argues the encrypted
//! case elsewhere, so the asymmetry reads as a considered choice, not an
//! oversight.
//!
//! **[`begin_authentication`] (and [`begin_registration`]) overwrite the
//! *whole* pending-ceremony column on every call**, not just when no
//! ceremony is already in flight. Two browser tabs — or a challenge page a
//! user reloads — each calling `begin_authentication` race to write
//! `webauthn_auth_state`; the second write wins, and an assertion answering
//! the first tab's now-overwritten challenge fails (correctly — it must, or
//! the single-use claim above means nothing) but confusingly from the first
//! tab's point of view. Not a security problem (nothing is bypassed; the
//! stale tab just fails closed and needs to re-request a challenge), but a
//! rough UX edge worth knowing about before wiring up multi-tab flows.
//!
//! ## Sign-count clone detection
//!
//! **The regression check itself is `webauthn-rs`'s, not this module's** —
//! and it is *stricter* than what this module could safely reimplement from
//! outside the crate. Per the W3C algorithm (which `webauthn-rs-core`
//! implements verbatim), if either the assertion's counter or the stored
//! credential's counter is nonzero, a new counter that is **not strictly
//! greater** than the stored one fails the whole ceremony with
//! `WebauthnError::CredentialPossibleCompromise` — `finish_*_authentication`
//! returns `Err`, not an `AuthenticationResult` for us to second-guess. Two
//! consequences worth stating plainly because they are exactly the two cases
//! this module was asked to get right:
//!
//! - **Regression** (a replayed or lower counter against a credential whose
//!   stored counter is already positive) fails closed, by the upstream crate,
//!   before this module sees anything back.
//! - **A fresh counter of `0` against a stored *positive* counter also fails**
//!   — the check is "nonzero on *either* side ⇒ compare," not "nonzero on the
//!   new side," so `0` can never silently reset an established ratchet back to
//!   a permissively-comparable baseline. A first-ever use presenting `0` (a
//!   real authenticator that never implements a counter) is fine: the stored
//!   counter is also `0` in that case (nothing observed yet — see below), so
//!   neither side is positive and the check does not run at all, forever,
//!   for that credential — exactly the spec's "this authenticator doesn't use
//!   counters" case, not a bypass.
//!
//! **What this module is actually responsible for** — and where a bug here
//! would reopen the check rather than merely mis-log it — is keeping the
//! *stored* counter that gets fed back into the next ceremony genuinely
//! current. [`PasskeyRecord::credential_state`] is the full, opaque,
//! `webauthn-rs`-serialized [`SecurityKey`] passed into
//! [`start_securitykey_authentication`](Webauthn::start_securitykey_authentication)
//! on every `begin_authentication` call, and its embedded counter is what the
//! check above compares against — **not** [`PasskeyRecord::sign_count`], which
//! this module keeps only as an independently queryable/auditable mirror of
//! the same value (so an admin view can show "last count: N" without
//! deserializing the opaque blob, and so tests can assert on it directly). If
//! [`finish_authentication`] only updated `sign_count` and forgot to
//! re-persist `credential_state` (via [`SecurityKey::update_credential`]),
//! `sign_count` would climb while the *actual* enforcement stayed pinned at
//! its registration-time baseline forever — silently reopening exactly the
//! replay window this section describes, with the audit column lying about
//! it. Both are written in the **same** atomic claim (see [`finish_authentication`]'s
//! source) for that reason: there is no commit where one has advanced and the
//! other hasn't.
//!
//! No initial `sign_count`/`backup_eligible`/`backup_state` are recorded at
//! **registration** time — they start `None` ("not yet observed") and are
//! first populated by the first successful **authentication**. This is a
//! deliberate scope cut, not an oversight: reading them at registration would
//! require `webauthn-rs`'s `danger-credential-internals` feature (the initial
//! [`SecurityKey`] `webauthn-rs` hands back after registering exposes no
//! public getter for its internal counter or backup flags — only `cred_id`,
//! `cred_algorithm`, `get_public_key`, `attestation`, and `update_credential`
//! are public), and this module declined to enable that feature for a value
//! that is: (a) not needed for the regression check above, which only cares
//! about what's embedded in `credential_state`, whatever it is; and (b) about
//! to be overwritten by the first real authentication anyway. `None` is an
//! honest "no data yet," not a fabricated `0`/`false`.
//!
//! ## User verification: `Preferred`, not `Discouraged`, not `Required`
//!
//! `webauthn-rs`'s own [`SecurityKey`] ceremony (the one this module uses —
//! see "Scope" above) offers exactly two reachable policies through its public
//! API: `Preferred` (the default) or `Discouraged` — and the latter is not a
//! plain enum variant you can select; it is
//! `Webauthn::danger_set_user_presence_only_security_keys`, a builder method
//! whose own name and doc call it out as a **danger** flag: "This prevent\[s\]
//! UV bypass attacks" is what turning it *off* gives up, and the upstream docs
//! add "If in doubt, do not enable this feature." A `Required` policy exists
//! in the crate, but only via its `Passkey`/`start_passkey_registration`
//! ceremony (see "Scope" above for why this module deliberately does not use
//! that type for a bolt-on second factor). Given the two policies this
//! module's ceremony type can actually reach, `Preferred` is the one this
//! module uses — the crate's own default for "supplement a password," left
//! untouched: opportunistic user verification (a PIN/biometric on the
//! authenticator) is enforced when the device previously demonstrated it
//! could provide one (see `verify_credential_internal`'s `Preferred` arm — a
//! device that registered with UV can't later downgrade to presence-only
//! without failing the ceremony), while a device that only ever offers "press
//! the button" presence (many bare hardware security keys) is not locked out
//! of working as a second factor. `Discouraged` was rejected specifically
//! because upstream fenced it off as dangerous, not because this module
//! independently re-derived that it was unsafe.
//!
//! ## Credential id uniqueness
//!
//! Two independent mechanisms enforce this, and the distinction matters:
//!
//! - [`finish_registration`] passes the caller's own **live** credential ids
//!   as `exclude_credentials` to `start_securitykey_registration`. This is
//!   **not** just a browser-side nicety the client is trusted to honor —
//!   `webauthn-rs` enforces it server-side too: an authenticator that answers
//!   with a credential id on that list fails `finish_securitykey_registration`
//!   with `WebauthnError::CredentialAlteredAlgFromRequest`
//!   (`webauthn-rs-core-0.5.5/src/core.rs:741-748`), which this module's own
//!   "any ceremony failure ⇒ `Invalid`" handling (see [`finish_registration`]'s
//!   doc) turns into `Invalid` — the same answer a missing or expired
//!   ceremony gets. A **same-account** duplicate is rejected here, before a
//!   row is ever attempted.
//! - [`PasskeyRecord::CREDENTIAL_ID_FIELD`] is a `#[unique]` column, and
//!   [`finish_registration`] attempts the insert and handles a conflict. This
//!   is what catches a credential already bound to a **different** account —
//!   the exclude list above is built only from the caller's own rows, so it
//!   cannot see another account's — and it is also the fallback for a
//!   same-account duplicate should the exclude list ever be incomplete.
//!
//! Those two mechanisms produce two *different* raw outcomes:
//! `start_securitykey_registration`'s exclude-list rejection surfaces as
//! `Invalid`; the unique-constraint conflict, unhandled, would surface as
//! [`onrush_orm::Repo::create_with`]'s translated `422` validation error
//! (`"has already been taken"` on `credential_id` — see
//! `onrush_orm::repo::conflict_to_validation`). Left as two different `Result`
//! shapes, `Invalid` vs. a `422 Err`, that pair *is* the leak: it tells an
//! attacker who controls a session, a password, and an authenticator whether
//! the credential they just tried belongs to *this* account or to someone
//! else's, with nothing more than a registration attempt against each
//! candidate account. [`finish_registration`] therefore catches the
//! unique-constraint conflict and folds it into the same `Invalid` the
//! exclude-list path already returns (see its doc), so "this device is
//! already registered somewhere" is one **response**-indistinguishable
//! outcome regardless of whose account holds it. That precision matters:
//! what converges is everything the *client* sees — status, message, body
//! shape (`tests::duplicate_registration_to_self_and_to_another_account_are_indistinguishable`
//! asserts the two `Result`s render byte-identically). Server-side `tracing`
//! lines do **not** converge — the same-account case logs `webauthn-rs`'s
//! ceremony rejection, the other-account case logs a "duplicate credential
//! id" line — and that divergence is accepted deliberately: operators
//! debugging a stuck registration need the real cause, and those lines go to
//! operator-facing logs only. Neither line names the owning account, and an
//! app must not pipe either into anything a user can see.
//!
//! The fold is deliberately **no wider than the duplicate-credential case**:
//! a raw `409` conflict (only reachable when an app's [`PasskeyRecord`] model
//! declares unique columns beyond the required `credential_id`, making the
//! violated column unattributable from the error) is folded only after a
//! probe confirms a row actually holds this credential id; a conflict on an
//! unrelated unique column surfaces as the `Err` it is, as does every
//! non-conflict failure on the write path (connection loss, NOT NULL, CHECK —
//! see `tests::a_conflict_on_an_unrelated_unique_column_is_not_swallowed_as_a_duplicate`).
//!
//! Tripwires: passing `None` instead of the caller's live credential list as
//! the exclude set fails
//! `tests::the_same_credential_cannot_register_twice_to_the_same_user`'s
//! `exclude_credentials.is_some()` assertion, and the fold-in itself is
//! guarded by that test plus
//! `tests::duplicate_registration_to_self_and_to_another_account_are_indistinguishable`.
//! There is deliberately no tripwire for the exclude list's *contents* beyond
//! "present" — silently dropping entries from a non-`None` list would only be
//! caught by the unique-constraint fallback, at the cost of an extra round
//! trip, not by a change in observable behavior.
//!
//! ## The cross-factor gate — read this if you are wiring up enrollment routes
//!
//! A TOTP-only gate reads `totp_verified_at.is_some()` — "does a confirmed factor exist?" — because
//! gating an account with *no* factor at all deadlocks first enrollment
//! against its own challenge redirect (see [`crate::mfa`]'s "What this does
//! not do"). **That predicate stops being correct the moment a second factor
//! type exists**, in the exact shape of bypass this crate has already paid to
//! close once (see [`crate::mfa`]'s § 2/6): a user whose *only* factor is a
//! passkey has `totp_verified_at == None`, so the TOTP-only gate reads them as
//! having "no factor yet" and exempts them from requiring an elevated session.
//! An attacker who holds only the victim's password — no elevated session,
//! nothing but what a stolen password already gets them — can walk straight
//! into `begin_enrollment`/`confirm_enrollment` unchallenged, enroll their own
//! TOTP device, elevate the session with a code only they know, and have just
//! defeated the victim's passkey using a factor the victim never asked for.
//!
//! The fix is what [`has_confirmed_factor`] computes: **"does the account have
//! *any* confirmed factor" — TOTP *or* at least one live passkey — not "does
//! this specific factor's own column say so."** Every enrollment, confirmation,
//! and removal route, for **every** factor type, must gate on this combined
//! predicate (with [`crate::mfa::RequireMfa`] when it's `true`), not on
//! `totp_verified_at.is_some()` alone and not on "does this user have a live
//! `PasskeyRecord`" alone. The library routes (`passkey_routes_with`) call this function
//! everywhere a TOTP-only mount (`mfa_routes_with`) reads `totp_verified_at.is_some()`
//! for this decision; an app that hand-wires these routes must mount the same
//! gate itself.
//!
//! **Why this needs an explicit database round trip, and why that's the right
//! call, not just the only one available:** the TOTP half is free —
//! `totp_verified_at` already sits on the freshly-loaded `User` row, so
//! [`has_confirmed_factor`] checks it first and returns `Ok(true)` without
//! touching the database at all when it's set. The passkey half genuinely
//! cannot be answered from the `User` row alone, because [`PasskeyRecord`] is
//! deliberately one-row-per-credential storage (a user may hold several — see
//! its doc), and there is no single column on `User` that means "has at least
//! one." The tempting alternative — cache a `passkey_count` (or a boolean) on
//! the `User` row, mirroring `totp_verified_at`, and never touch the database
//! for this check at all — was considered and rejected: a cached summary is
//! denormalized state that can drift from the rows it claims to summarize
//! (a crashed transaction, a hand-run migration, a future bug in whatever
//! maintains the counter), and drifting **stale in the "0" direction** is
//! precisely a silent re-opening of the exact bypass this predicate exists to
//! close — a user with real, live passkeys would read back as having none,
//! and fall through to the TOTP-only gate's blind spot again. A predicate
//! that exists specifically to close one authentication bypass should not
//! itself depend on a second piece of state that can independently go stale
//! in the direction that reopens it. One live `COUNT(*)` over this account's
//! [`PasskeyRecord`] rows (short-circuited away whenever TOTP is already
//! confirmed, which is the common case for any account that has TOTP at all)
//! is a cheap, honest price for that guarantee. (An earlier draft of this
//! function chained a `.limit(1)` in front of that count, as if to cap the
//! scan — it did nothing: `onrush_orm`'s generated `rush_query_count` applies
//! only a query's filters and ignores any limit, so the query was always a
//! full `COUNT(*)`. Removed rather than left as decoration that implied an
//! optimization the code didn't have.)
//!
//! ## Removing a passkey
//!
//! Mechanically, removing a passkey is scoped to the owning `user_id` (never a
//! bare, request-supplied record id — see [`crate::api_token::revoke_token`]'s
//! doc for the same owner-scoping shape). Mechanically simple is not
//! invariant-free, though, and the invariant here has two parts:
//!
//! - **Removing any factor at all** — a passkey or the TOTP factor — must
//!   require an elevated session ([`crate::mfa::RequireMfa`]), never a plain
//!   logged-in one. This is the same rule [`crate::mfa`]'s "What this does not
//!   do" states for disabling TOTP, extended to passkeys: the password alone
//!   (or a bare login cookie) is exactly the credential a second factor exists
//!   to distrust, and a password-only "remove my passkey" route lets whoever
//!   holds the password strip the victim's factor and enroll their own.
//! - **Removing the account's *last* remaining confirmed factor** needs the
//!   same elevated session as above **and** must never happen — it is the one
//!   action that takes an MFA-protected account back down to zero factors. A
//!   route that deletes the last row without checking hands a session that
//!   happens to be currently elevated (any time inside its 15-minute
//!   [`crate::mfa::MfaUser::MFA_ELEVATION_TTL`] window — which does not itself
//!   require re-proving the *specific* factor being removed) the ability to
//!   strip the account's protection entirely with nothing further demanded of
//!   it. That is a smaller echo of the same shape of bug this crate has
//!   already had to fix twice: a "reduce an account to a weaker protection
//!   state" action that doesn't cost as much as establishing that protection
//!   did in the first place.
//!
//! Call [`remove_unless_last_factor`] to actually perform the removal — do not
//! hand-roll "check [`has_confirmed_factor`], then `destroy`"; see the next
//! section for exactly why that pair is not safe to write by hand, even though
//! it reads as though it should be.
//!
//! ## The last-factor race
//!
//! [`has_confirmed_factor`] answers "does the account have a confirmed factor
//! *right now*" (or, with `excluding_passkey_id`, "…if this one row were
//! already gone") — a **read**. It is tempting, and was this module's first
//! design, to gate a removal route on that read and then issue a plain
//! `Repo::destroy` when it answers `true`. That is a textbook check-then-act
//! race: two concurrent removal requests for two *different* passkeys each
//! call [`has_confirmed_factor`] excluding their own target row, each sees the
//! *other* passkey's row as the still-live survivor (it hasn't been deleted
//! yet — the other request is at the same stage), each gets `true`, and both
//! then delete. An account that had exactly two passkeys and no TOTP ends up
//! with zero — the exact state [`has_confirmed_factor`] exists to make
//! unreachable, reopened by racing the one route that's supposed to protect
//! it. This is not a rare interleaving: any two "remove a different factor"
//! requests that overlap in flight — two browser tabs, a retried request, an
//! attacker deliberately racing two calls — hit it, and reproduces reliably
//! against a **file-backed** database (in-memory SQLite gives each pooled
//! connection its own database, which hides the race entirely — see this
//! module's own concurrency tests for why they use a temp file).
//!
//! [`remove_unless_last_factor`] closes it. The check and the delete run in one transaction,
//! and that transaction locks the **user row** first. Two removals of the same account then run
//! one after the other, and the second counts against the committed delete of the first. The
//! same lock also closes the race with TOTP. [`crate::mfa::disable_totp`] and
//! [`crate::mfa::disable_totp_keeping_factor`] take it first, so a disable and a removal also run
//! one after the other. Each reads the other factor under the lock, never from a snapshot that
//! the request loaded earlier.
//!
//! An earlier version locked only the passkey rows of the account and took the TOTP state from
//! its caller. That flag was a snapshot, so a TOTP disable that committed after it could leave
//! the account with no factor. This logic lives in the library, not in generated app code: it is
//! a property of the operation, not of one app's routes.
//!
//! ## Turning the feature off is not the mirror image of turning it on
//!
//! For a **new** app, `passkeys` off is genuinely safe: every route, the
//! [`PasskeyRecord`] table, and the resource registration are all
//! `#[cfg(feature = "passkeys")]`-gated, so a passkey row is structurally
//! impossible — [`has_confirmed_factor`]'s passkey half is simply never
//! compiled in, and nothing needs it to be.
//!
//! For an app that has **already stored passkey rows** and then flips the
//! feature off (a one-line `Cargo.toml` edit — no migration, no warning),
//! those rows stay exactly where they are while every function in this
//! module — [`has_confirmed_factor`] included — stops being compiled into
//! the binary at all. A passkey-only account's row is still sitting in the
//! database, undeleted, but the generated app can no longer see it: its
//! `account_has_confirmed_factor` wrapper degrades to `totp_verified_at.is_some()`
//! alone (see `rush gen auth`'s own generated fallback), which reads that
//! account as having **no** confirmed factor. That silently reopens the
//! exact bypass this module exists to close: the "no factor yet" exemption
//! of the TOTP-only gate now applies, and a password-only
//! attacker can enroll their own TOTP device over an account that still, as
//! far as its own database is concerned, has a real passkey protecting it.
//! Nothing in the build fails, warns, or even links a symbol that isn't
//! there anymore — this is a downgrade a one-line manifest edit can trigger
//! by accident. Before disabling `passkeys` on a database that has ever had
//! it on, confirm no account's *only* confirmed factor is a passkey (or
//! migrate/delete those rows first) — the generator's own printed recipe
//! repeats this warning at the point a user would actually flip the flag.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit as _, Mac};
use sha2::Sha256;

use onrush_core::{AnyId, Error, Result};
use onrush_orm::{Changeset, FieldRef, Repo, Resource};

use webauthn_rs::prelude::CredentialID;
// Every `webauthn-rs` type an app needs to *name* — not just pass around
// opaquely — is re-exported here, `Url` included: `build_webauthn`'s own
// signature is `rp_origin: &Url`, so a caller constructing that argument
// (`Url::parse(&rp_origin_str)` at boot, per "RP ID and origin" above) has to
// name the exact same `Url` type `webauthn-rs` expects. Without this
// re-export an app would need its own direct `url` dependency, version-
// matched to whatever `webauthn-rs` resolved — the same trap a framework
// forcing a version-matched `async-trait` (or similar) onto every
// implementor falls into. `CredentialID`, by contrast, never appears in this
// module's public function signatures (every credential id an app handles
// is the base64url `String` form — see `encode_cred_id`/`decode_cred_id`),
// so it stays a private `use`, not a re-export an app has no reason to name.
pub use webauthn_rs::prelude::{
    CreationChallengeResponse, PublicKeyCredential, RegisterPublicKeyCredential,
    RequestChallengeResponse, SecurityKey, SecurityKeyAuthentication, SecurityKeyRegistration, Url,
    Uuid, Webauthn, WebauthnBuilder, WebauthnError,
};

use crate::mfa::MfaUser;
use crate::tokens;

type HmacSha256 = Hmac<Sha256>;

/// How long a ceremony's server-side state (see the module docs, "Ceremony
/// state") stays valid after `begin_registration`/`begin_authentication` — 5
/// minutes, matching `webauthn-rs`'s own
/// [`DEFAULT_AUTHENTICATOR_TIMEOUT`](webauthn_rs::DEFAULT_AUTHENTICATOR_TIMEOUT)
/// (300 seconds) rather than an unrelated number: there is no point letting
/// server-side state outlive the client-side timeout the authenticator itself
/// was told to honor.
pub const WEBAUTHN_CEREMONY_TTL: Duration = Duration::from_secs(5 * 60);

/// Domain-separation label for deriving each account's WebAuthn "user handle"
/// from `secret_key_base` — see [`webauthn_user_handle`].
const USER_HANDLE_DOMAIN: &[u8] = b"onrush-auth.mfa.webauthn-user-handle.v1";

/// Build a [`Webauthn`] instance from **configuration**, at boot — never per
/// request. See the module docs' "RP ID and origin" section for why `rp_id`/
/// `rp_origin` must come from here, not from a request header. A thin,
/// `onrush_core::Result`-returning wrapper around [`WebauthnBuilder`] so
/// callers don't need to reach for `webauthn-rs`'s own `WebauthnResult`.
pub fn build_webauthn(rp_id: &str, rp_origin: &Url, rp_name: &str) -> Result<Webauthn> {
    WebauthnBuilder::new(rp_id, rp_origin)
        .and_then(|b| b.rp_name(rp_name).build())
        .map_err(|e| Error::internal(format!("invalid WebAuthn relying-party configuration: {e}")))
}

/// Derive this account's stable WebAuthn "user handle" — the opaque
/// `user.id` bytes embedded in every credential this account registers —
/// as `HMAC-SHA256(secret_key_base, USER_HANDLE_DOMAIN || user_id)[..16]`,
/// the same domain-separated-HMAC-off-the-root-secret shape
/// [`crate::mfa`]'s § 7 already uses to derive the TOTP secret's AES key from
/// the same root secret. Deriving rather than storing means no new column is
/// needed on [`WebauthnUser`] for it, and — the property that actually
/// matters here — it is stable forever for a given `(secret_key_base,
/// user_id)` pair without ever exposing the account's sequential database id
/// to an authenticator (the spec's non-normative guidance recommends an
/// unpredictable handle; a raw, small, sequential `i64` fails that even
/// though nothing in the protocol strictly forbids it).
///
/// The HMAC input is the id's bytes: the 8 big-endian bytes of an integer id (exactly what earlier
/// versions hashed, so existing passkeys keep working) or the 16 raw bytes of a `Uuid` id. The two
/// kinds differ in length, so no integer can collide with a uuid.
fn webauthn_user_handle(secret_key_base: &str, user_id: impl Into<AnyId>) -> Uuid {
    let mut mac =
        HmacSha256::new_from_slice(secret_key_base.as_bytes()).expect("HMAC accepts any key size");
    mac.update(USER_HANDLE_DOMAIN);
    match user_id.into() {
        AnyId::Int(n) => mac.update(&n.to_be_bytes()),
        AnyId::Uuid(u) => mac.update(u.as_bytes()),
        // `AnyId` is non-exhaustive. A kind added later is hashed as its canonical text rather
        // than panicking in a login path. The encoding is frozen per kind (it is the handle of
        // every registered passkey); a new kind's input must stay distinguishable from the
        // 8-byte integer and 16-byte uuid inputs.
        other => mac.update(other.to_string().as_bytes()),
    }
    let digest = mac.finalize().into_bytes();
    let mut handle = [0u8; 16];
    handle.copy_from_slice(&digest[..16]);
    Uuid::from_bytes(handle)
}

/// Base64url-encode a [`CredentialID`] for storage/lookup as
/// [`PasskeyRecord::credential_id`].
fn encode_cred_id(id: &CredentialID) -> String {
    URL_SAFE_NO_PAD.encode(id.as_slice())
}

/// Decode a stored, base64url-encoded credential id back into a
/// [`CredentialID`]. `Err` for a corrupt stored value (should never happen
/// from this module's own writes; defense in depth against a hand-edited row).
fn decode_cred_id(stored: &str) -> Result<CredentialID> {
    URL_SAFE_NO_PAD
        .decode(stored)
        .map(CredentialID::from)
        .map_err(|_| Error::internal("corrupt stored passkey credential id"))
}

// --- Traits: what an app implements ---------------------------------------------

/// The WebAuthn-specific storage [`begin_registration`]/[`finish_registration`]/
/// [`begin_authentication`]/[`finish_authentication`] read and write on your
/// `User` model. Implement alongside [`MfaUser`] (and, if you also offer TOTP,
/// alongside [`crate::mfa::TotpUser`] — the two are independent siblings, see
/// the [`mfa`](crate::mfa) module docs' "Extending to WebAuthn"): add the four
/// columns below — two nullable `String`s for the in-progress registration and
/// authentication ceremony state, two nullable `i64`s for their respective
/// expiry timestamps — then this one impl block. See the module docs'
/// "Ceremony state" section for why there are two independent pending slots
/// rather than one shared with TOTP's single pending-secret column.
pub trait WebauthnUser: MfaUser {
    /// Serialized (`danger-allow-state-serialisation`) [`SecurityKeyRegistration`]
    /// for an in-progress registration ceremony, or `None` if none is pending.
    /// Written only by [`begin_registration`]; cleared only by
    /// [`finish_registration`]'s single-use claim (see the module docs).
    fn webauthn_reg_state(&self) -> Option<&str>;
    /// Unix-seconds deadline after which [`webauthn_reg_state`](Self::webauthn_reg_state)
    /// must be treated as expired, regardless of whether the column has
    /// actually been cleared yet.
    fn webauthn_reg_state_expires_at(&self) -> Option<i64>;
    /// Serialized [`SecurityKeyAuthentication`] for an in-progress MFA
    /// challenge, or `None` if none is pending. Written only by
    /// [`begin_authentication`]; cleared only by [`finish_authentication`]'s
    /// single-use claim.
    fn webauthn_auth_state(&self) -> Option<&str>;
    /// Unix-seconds deadline for [`webauthn_auth_state`](Self::webauthn_auth_state).
    fn webauthn_auth_state_expires_at(&self) -> Option<i64>;

    /// Column name for [`webauthn_reg_state`](Self::webauthn_reg_state).
    const WEBAUTHN_REG_STATE_FIELD: FieldRef<Self, Option<String>> =
        FieldRef::new("webauthn_reg_state");
    /// Column name for [`webauthn_reg_state_expires_at`](Self::webauthn_reg_state_expires_at).
    const WEBAUTHN_REG_STATE_EXPIRES_AT_FIELD: FieldRef<Self, Option<i64>> =
        FieldRef::new("webauthn_reg_state_expires_at");
    /// Column name for [`webauthn_auth_state`](Self::webauthn_auth_state).
    const WEBAUTHN_AUTH_STATE_FIELD: FieldRef<Self, Option<String>> =
        FieldRef::new("webauthn_auth_state");
    /// Column name for [`webauthn_auth_state_expires_at`](Self::webauthn_auth_state_expires_at).
    const WEBAUTHN_AUTH_STATE_EXPIRES_AT_FIELD: FieldRef<Self, Option<i64>> =
        FieldRef::new("webauthn_auth_state_expires_at");
    /// Column name for this resource's `#[key]` column — needed to target the
    /// single-use ceremony-state claim at one row, the same reason
    /// [`crate::mfa::TotpUser::ID_FIELD`] exists.
    const ID_FIELD: FieldRef<Self, <Self as Resource>::Id> = FieldRef::new("id");
}

/// One registered passkey credential (§ "Credential id uniqueness"). Implement
/// on a dedicated resource — a separate table, one row per credential — the
/// same one-row-per-credential shape [`crate::api_token::ApiTokenRecord`] and
/// [`crate::mfa::RecoveryCodeRecord`] use, and for the same reason: a user may
/// register several passkeys (a phone, a hardware key, a laptop's platform
/// authenticator), and they are independently nameable/revocable credentials,
/// not columns on one row.
pub trait PasskeyRecord: Resource {
    /// This row's id (its `#[key]` column). Named `record_id` rather than
    /// `id` for the same reason [`crate::mfa::RecoveryCodeRecord::code_id`]
    /// is: `#[derive(toasty::Model)]` already generates an inherent `id()`
    /// method that a same-named trait method would collide with.
    fn record_id(&self) -> <Self as Resource>::Id;
    /// The id of the user this credential belongs to: the same type as this row's key, which is
    /// the user model's key type (an existing `-> i64` impl on an `i64`-keyed model still compiles).
    fn user_id(&self) -> <Self as Resource>::Id;
    /// This credential's id, base64url-encoded (see `encode_cred_id`) —
    /// **must** be a `#[unique]` column; see the module docs' "Credential id
    /// uniqueness" section for why the uniqueness constraint itself, not a
    /// pre-check, is the enforcement.
    fn credential_id(&self) -> &str;
    /// The full, opaque, `webauthn-rs`-serialized [`SecurityKey`] for this
    /// credential — public key, algorithm, and (critically — see the module
    /// docs' "Sign-count clone detection") the counter/backup state that
    /// feeds every future [`begin_authentication`] call. Written once at
    /// registration, then re-written (with an advanced counter) after every
    /// successful authentication by [`finish_authentication`]'s atomic claim.
    fn credential_state(&self) -> &str;
    /// A queryable/auditable mirror of `credential_state`'s embedded counter —
    /// **not** the sign-count regression check's source of truth (that's
    /// `credential_state`'s own embedded value, read by `webauthn-rs`
    /// internally; see the module docs). `None` until the first successful
    /// authentication.
    fn sign_count(&self) -> Option<i64>;
    /// Whether this credential indicated, at last use, that it *may* be
    /// possible for its private key to exist outside one hardware
    /// authenticator (e.g. a synced/cloud-backed passkey). `None` until the
    /// first successful authentication — see the module docs' "Sign-count
    /// clone detection" for why this isn't populated at registration.
    fn backup_eligible(&self) -> Option<bool>;
    /// Whether this credential is *currently* backed up/synced. `None` until
    /// the first successful authentication.
    fn backup_state(&self) -> Option<bool>;
    /// A user-supplied label ("YubiKey 5", "iPhone") — display only, no
    /// uniqueness or format constraint.
    fn nickname(&self) -> &str;
    /// When this credential was registered (unix seconds).
    fn created_at(&self) -> i64;
    /// When this credential last completed a successful authentication (unix
    /// seconds), or `None` if it has never been used to authenticate.
    fn last_used_at(&self) -> Option<i64>;

    /// Column name for [`user_id`](Self::user_id).
    const USER_ID_FIELD: FieldRef<Self, <Self as Resource>::Id> = FieldRef::new("user_id");
    /// Column name for [`credential_id`](Self::credential_id).
    const CREDENTIAL_ID_FIELD: FieldRef<Self, String> = FieldRef::new("credential_id");
    /// Column name for [`credential_state`](Self::credential_state).
    const CREDENTIAL_STATE_FIELD: FieldRef<Self, String> = FieldRef::new("credential_state");
    /// Column name for [`sign_count`](Self::sign_count).
    const SIGN_COUNT_FIELD: FieldRef<Self, Option<i64>> = FieldRef::new("sign_count");
    /// Column name for [`backup_eligible`](Self::backup_eligible).
    const BACKUP_ELIGIBLE_FIELD: FieldRef<Self, Option<bool>> = FieldRef::new("backup_eligible");
    /// Column name for [`backup_state`](Self::backup_state).
    const BACKUP_STATE_FIELD: FieldRef<Self, Option<bool>> = FieldRef::new("backup_state");
    /// Column name for [`nickname`](Self::nickname).
    const NICKNAME_FIELD: FieldRef<Self, String> = FieldRef::new("nickname");
    /// Column name for [`created_at`](Self::created_at).
    const CREATED_AT_FIELD: FieldRef<Self, i64> = FieldRef::new("created_at");
    /// Column name for [`last_used_at`](Self::last_used_at).
    const LAST_USED_AT_FIELD: FieldRef<Self, Option<i64>> = FieldRef::new("last_used_at");
    /// Column name for this resource's `#[key]` column.
    const ID_FIELD: FieldRef<Self, <Self as Resource>::Id> = FieldRef::new("id");
}

// --- Ceremony-state claim (mirrors `mfa::claim_step`) ---------------------------

/// Atomically clear a pending ceremony-state column, but only if it still
/// holds exactly `expected` — the single-use claim the module docs' "Ceremony
/// state" section describes, the same conditional-`UPDATE` shape
/// `mfa::claim_step` uses for the TOTP replay ratchet. Returns whether this
/// call's `UPDATE` matched a row; `false` means the state was already
/// consumed (a replay) or superseded by a fresh `begin_*` call.
async fn claim_ceremony_state<U: WebauthnUser>(
    repo: &Repo,
    user_id: U::Id,
    state_field: FieldRef<U, Option<String>>,
    expires_field: FieldRef<U, Option<i64>>,
    expected: &str,
) -> Result<bool> {
    let affected = repo
        .query::<U>()
        .filter(U::ID_FIELD.eq(user_id))
        .filter(state_field.eq(expected.to_string()))
        // A server-side write on an app-owned model: skip its `#[rush(validate)]` hook
        // (`update_all` refuses a hooked resource), per-field rules still apply.
        .update_all_skipping_hook(
            Changeset::new()
                .put(state_field, None::<String>)
                .put(expires_field, None::<i64>),
        )
        .await?;
    Ok(affected > 0)
}

// --- Registration -----------------------------------------------------------------

/// Start registering a new passkey for `user_id`. **Requires the caller's
/// current password** (verified here, the same floor
/// [`crate::mfa::begin_enrollment`] uses for TOTP, for the same reason: a
/// stolen session cookie alone must not be enough to enroll an attacker's own
/// authenticator). Wrong password ⇒ `Err(Error::unauthorized(_))`, nothing
/// generated or persisted.
///
/// This answers "was that the password?" on every call, so it needs the same
/// rate-limit wiring [`crate::mfa::begin_enrollment`]'s doc describes — key a
/// [`crate::RateLimiter`] by `user_id` (or share the login action's limiter
/// key), `try_attempt` before the call, `clear` on success.
///
/// The password check is this function's own floor, **not the whole gate**:
/// when the account already has a confirmed factor (TOTP or another
/// passkey — see [`has_confirmed_factor`]), the route calling this must also
/// require an **elevated** session ([`crate::mfa::RequireMfa`]), or a
/// password-only session can register its own passkey over the victim's
/// existing factor. See the module docs' "The cross-factor gate".
///
/// On success: derives this account's WebAuthn user handle (see
/// `webauthn_user_handle`), excludes every credential id this account has
/// already registered (see the module docs' "Credential id uniqueness"), and
/// starts a `webauthn-rs` security-key registration ceremony. The resulting
/// [`CreationChallengeResponse`] is what the caller serializes to JSON and
/// hands to the browser's `navigator.credentials.create()`; the paired
/// ceremony state is persisted into
/// [`WebauthnUser::webauthn_reg_state`]/`_expires_at` — **and nothing else**;
/// no [`PasskeyRecord`] row exists until [`finish_registration`] proves
/// possession.
///
/// `account_name` is shown to the user by their authenticator/browser UI
/// (e.g. their email) — used for both WebAuthn's `user.name` and
/// `user.displayName`, mirroring how [`crate::mfa::begin_enrollment`] takes
/// one `account_name` for its provisioning URI.
pub async fn begin_registration<U: WebauthnUser, P: PasskeyRecord + Resource<Id = U::Id>>(
    repo: &Repo,
    secret_key_base: &str,
    webauthn: &Webauthn,
    user_id: U::Id,
    current_password: &str,
    account_name: &str,
) -> Result<CreationChallengeResponse> {
    let log = crate::IdLog::new(user_id);
    let user = repo.fetch_or_404::<U>(user_id).await?;
    if !crate::verify_password_async(current_password, user.password_hash()).await? {
        return Err(Error::unauthorized(
            "re-enter your current password to register a passkey",
        ));
    }

    let existing: Vec<P> = repo
        .query::<P>()
        .filter(P::USER_ID_FIELD.eq(user_id))
        .all()
        .await?;
    let exclude: Vec<CredentialID> = existing
        .iter()
        .filter_map(|r| decode_cred_id(r.credential_id()).ok())
        .collect();

    let handle = webauthn_user_handle(secret_key_base, user_id);
    let (ccr, reg_state) = webauthn
        .start_securitykey_registration(
            handle,
            account_name,
            account_name,
            Some(exclude),
            None,
            None,
        )
        .map_err(|e| {
            tracing::error!(error = %e, user_id = log.int(), user_uuid = log.uuid(), "failed to start passkey registration ceremony");
            Error::internal("could not start passkey registration")
        })?;

    let serialized = serde_json::to_string(&reg_state)
        .map_err(|_| Error::internal("failed to serialize passkey registration state"))?;
    let now = tokens::now_secs();
    repo.update_with::<U>(
        user_id,
        Changeset::new()
            .put(U::WEBAUTHN_REG_STATE_FIELD, serialized)
            .put(
                U::WEBAUTHN_REG_STATE_EXPIRES_AT_FIELD,
                now + WEBAUTHN_CEREMONY_TTL.as_secs() as i64,
            ),
    )
    .await?;

    Ok(ccr)
}

/// What [`finish_registration`] did.
#[derive(Debug)]
#[non_exhaustive]
pub enum RegisterOutcome<K> {
    /// The ceremony failed, expired, or the credential is a duplicate. Nothing was written.
    Invalid,
    /// The account holds a confirmed factor and the session is not elevated. Nothing was
    /// written. The ceremony is spent: the user starts again after the challenge.
    NeedsElevation,
    /// The passkey is stored.
    Registered {
        /// The key of the new passkey row.
        id: K,
        /// Whether this was the first confirmed factor of the account. Only then may a
        /// session that was not elevated become elevated.
        first_factor: bool,
    },
}

/// What the locked write step did.
enum Written<P> {
    Row(P, bool),
    Refused,
    Gone,
}

/// Finish registering a passkey with the browser's response to
/// [`begin_registration`]'s challenge. [`RegisterOutcome::Invalid`] for: no pending
/// registration ceremony, an expired one, a corrupt stored state, a lost
/// single-use claim (replay, or superseded by a fresh `begin_registration`),
/// or a ceremony that fails `webauthn-rs`'s own verification (wrong origin,
/// wrong RP id, bad signature, …) — the caller cannot distinguish any of
/// these, matching this crate's usual "don't distinguish invalid-shaped
/// outcomes" posture (see [`crate::mfa::confirm_enrollment`]'s doc for the
/// same shape). [`RegisterOutcome::Registered`] on success.
///
/// One observable asymmetry with [`finish_authentication`] worth naming
/// plainly rather than leaving implicit: this function loads the user with
/// [`onrush_orm::Repo::fetch_or_404`] (a vanished `user_id` is a `404 Err`),
/// while `finish_authentication` uses plain [`onrush_orm::Repo::fetch`] (a
/// vanished `user_id` folds into its ordinary `Ok(false)`). Both are
/// defensible on their own — a route in front of `finish_registration`
/// normally already proved the session's `user_id` exists moments earlier,
/// so a 404 here means something is genuinely wrong; `finish_authentication`
/// deliberately never distinguishes *any* failure mode (see its own doc) —
/// but the two functions do not currently give a caller the same answer for
/// "the account behind this session vanished mid-ceremony." Not a bypass in
/// either direction; flagged here so a future change to one doesn't
/// accidentally read as parity with the other when it isn't.
///
/// This function performs **no authentication of its own** beyond the
/// cryptographic ceremony itself — no password check, no session check.
/// `user_id` must be the value the **caller's own session** already
/// established (never a request-supplied id — see the "Trust boundary" note
/// below). Per the module docs' "The cross-factor gate", the route checks the
/// elevation, as [`crate::mfa::RequireMfa`] does, and passes the result as
/// `elevated`.
///
/// **The factor gate.** A route may skip the elevation check when the account
/// has no confirmed factor: a first factor needs no elevation. A snapshot of
/// the user decides that, and a parallel request can confirm a factor after the
/// snapshot. So the write decides again. It opens a transaction, locks the user
/// row, and counts the factors of the stored row: the TOTP state and the
/// passkeys. If a factor exists and `elevated` is false, it inserts nothing and
/// returns [`RegisterOutcome::NeedsElevation`]. The ceremony state is spent
/// then, so the user begins again after the challenge.
/// [`RegisterOutcome::Registered`] carries `first_factor`. Elevate a session
/// that was not elevated only when it is true. The TOTP side is
/// [`crate::mfa::confirm_enrollment`], which takes the same lock first. The
/// order is always the user row, then the passkey rows.
///
/// On a valid ceremony: atomically claims (single-use) the pending
/// registration state, then inserts a new [`PasskeyRecord`] row. A duplicate
/// [`PasskeyRecord::credential_id`] (this device already registered — to this
/// account or another one) reaches this insert only for the *other-account*
/// case (a same-account duplicate is already rejected earlier, by
/// `webauthn-rs`'s own `exclude_credentials` enforcement — see the module
/// docs' "Credential id uniqueness"); the resulting unique-constraint
/// conflict is caught here and folded into the same `Invalid` the
/// exclude-list path already returns, **not** surfaced as the `422`/`409`
/// [`onrush_orm::Repo::create_with`] would otherwise produce. That fold-in is
/// deliberate, not lossy error handling: propagating the raw conflict would
/// make this function an oracle for which account already holds a given
/// credential (see the module docs' "Credential id uniqueness" for the exact
/// shape of that leak). No PasskeyRecord row exists after either duplicate
/// case. The fold is exactly that wide and no wider: a failure on this write
/// path that is *not* a duplicate credential id — a conflict on some other
/// unique column the app declared, a connection error, any non-validation
/// failure — still surfaces as the `Err` it is, so a caller can always tell
/// "this device is already registered" apart from "the write failed".
///
/// **Trust boundary:** `user_id` is trusted as given. A caller must supply
/// the id from its own authenticated session (e.g.
/// `Session::current_user_id_as::<K>()`), never one read from the request
/// body — the same rule every `user_id`-taking function in this crate
/// already follows (see [`crate::api_token::revoke_token`]'s doc for the
/// same shape stated explicitly).
pub async fn finish_registration<U, P>(
    repo: &Repo,
    webauthn: &Webauthn,
    user_id: U::Id,
    nickname: &str,
    credential: &RegisterPublicKeyCredential,
    elevated: bool,
) -> Result<RegisterOutcome<P::Id>>
where
    U: crate::mfa::TotpUser + WebauthnUser,
    P: PasskeyRecord + Resource<Id = U::Id>,
{
    let log = crate::IdLog::new(user_id);
    let user = repo.fetch_or_404::<U>(user_id).await?;
    let Some(stored) = user.webauthn_reg_state() else {
        return Ok(RegisterOutcome::Invalid);
    };
    let Some(expires_at) = user.webauthn_reg_state_expires_at() else {
        return Ok(RegisterOutcome::Invalid);
    };
    if tokens::now_secs() >= expires_at {
        return Ok(RegisterOutcome::Invalid);
    }
    let reg_state: SecurityKeyRegistration = match serde_json::from_str(stored) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, user_id = log.int(), user_uuid = log.uuid(), "corrupt passkey registration state (treating as invalid)");
            return Ok(RegisterOutcome::Invalid);
        }
    };
    let stored_owned = stored.to_string();

    let security_key = match webauthn.finish_securitykey_registration(credential, &reg_state) {
        Ok(sk) => sk,
        Err(e) => {
            tracing::warn!(error = %e, user_id = log.int(), user_uuid = log.uuid(), "passkey registration ceremony failed (treating as invalid)");
            return Ok(RegisterOutcome::Invalid);
        }
    };

    if !claim_ceremony_state::<U>(
        repo,
        user_id,
        U::WEBAUTHN_REG_STATE_FIELD,
        U::WEBAUTHN_REG_STATE_EXPIRES_AT_FIELD,
        &stored_owned,
    )
    .await?
    {
        // Lost the race: already consumed by another finish, or superseded by
        // a concurrent begin_registration overwriting the pending state.
        return Ok(RegisterOutcome::Invalid);
    }

    let credential_id = encode_cred_id(security_key.cred_id());
    let credential_state = serde_json::to_string(&security_key)
        .map_err(|_| Error::internal("failed to serialize passkey credential state"))?;
    let now = tokens::now_secs();

    let changes = Changeset::new()
        .put(P::USER_ID_FIELD, user_id)
        .put(P::CREDENTIAL_ID_FIELD, credential_id.clone())
        .put(P::CREDENTIAL_STATE_FIELD, credential_state)
        .put(P::NICKNAME_FIELD, nickname)
        .put(P::CREATED_AT_FIELD, now);
    let written = repo
        .transaction(async |tx| {
            // The lock first, then the passkey rows: the order of every factor write.
            tx.lock_row::<U>(user_id).await?;
            let Some(stored) = tx.fetch::<U>(user_id).await? else {
                return Ok(Written::Gone);
            };
            let has_factor =
                stored.totp_verified_at().is_some() || has_passkey_in_tx::<P>(tx, user_id).await?;
            if has_factor && !elevated {
                return Ok(Written::Refused);
            }
            let row = tx.create_with::<P>(changes).await?;
            Ok(Written::Row(row, !has_factor))
        })
        .await;
    let (record, first_factor) = match written {
        Ok(Written::Row(row, first)) => (row, first),
        Ok(Written::Refused) => return Ok(RegisterOutcome::NeedsElevation),
        Ok(Written::Gone) => return Ok(RegisterOutcome::Invalid),
        Err(Error::Validation(errors)) if errors.get(&P::CREDENTIAL_ID_FIELD).is_some() => {
            // This credential id is already registered — to some account.
            // Which one is exactly the distinction that must not leak (see
            // the module docs' "Credential id uniqueness"): fold this into
            // the same `Invalid` the exclude-list rejection above already
            // returns for a same-account duplicate, so the two converge on
            // one observable response. This arm is precise, not a broad
            // catch: `create_with` was handed a raw `Changeset::new()` (no
            // declared validators run on it), so the only `Validation` error
            // this call can produce is `conflict_to_validation`'s rewrite of
            // a unique violation — and that rewrite only happens when
            // `CREDENTIAL_ID_FIELD` is the resource's sole unique identity,
            // in which case the violated constraint can only be this one.
            // Deliberately no detail beyond "duplicate" in this log line —
            // a log an app forwards is still a leak.
            tracing::info!(
                user_id = log.int(),
                user_uuid = log.uuid(),
                "duplicate passkey credential id at registration"
            );
            return Ok(RegisterOutcome::Invalid);
        }
        Err(err @ Error::Conflict(_)) => {
            // The raw-`409` shape `conflict_to_validation` leaves alone when
            // the resource declares more than one unique identity (or a
            // composite one) — reachable only if the app's `PasskeyRecord`
            // model adds unique columns beyond the required `credential_id`.
            // The error deliberately carries no column name (`map_toasty_err`
            // discards driver text), so WHICH constraint fired is unknowable
            // from the error alone — and folding every such conflict into
            // `Invalid` would make a conflict on an unrelated column (say, a
            // unique nickname) masquerade as "ceremony invalid", a real
            // failure swallowed into a failure of the wrong kind. Probe
            // instead: a live row holding this credential id — anyone's —
            // proves the duplicate-credential case, which must fold (the
            // ownership oracle); no such row means an unrelated constraint
            // fired, which must surface unchanged. The probe has one honest
            // edge: if the row holding this credential id is deleted between
            // the failed insert and this query, the conflict surfaces as a
            // `409` even though it was a credential duplicate — that needs
            // the owner to remove the credential in that exact window, so it
            // is not a signal an attacker can repeatably harvest.
            let holder: Option<P> = repo
                .query::<P>()
                .filter(P::CREDENTIAL_ID_FIELD.eq(credential_id))
                .first()
                .await?;
            if holder.is_none() {
                return Err(err);
            }
            tracing::info!(
                user_id = log.int(),
                user_uuid = log.uuid(),
                "duplicate passkey credential id at registration"
            );
            return Ok(RegisterOutcome::Invalid);
        }
        Err(e) => return Err(e),
    };

    Ok(RegisterOutcome::Registered {
        id: record.record_id(),
        first_factor,
    })
}

// --- Authentication (the MFA challenge) --------------------------------------------

/// Begin an MFA challenge against every passkey `user_id` has registered.
/// `Ok(None)` if the account has no (deserializable) passkeys to challenge
/// against — mirrors [`crate::mfa::verify_and_consume_totp_code`]'s
/// "unconfirmed/absent factor" non-distinction: a caller building a challenge
/// page should treat this as "no passkey option available right now," not as
/// an error. Note "deserializable": a row whose [`PasskeyRecord::credential_state`]
/// is corrupt is silently skipped here (logged, not surfaced), so it's
/// possible for [`has_confirmed_factor`] to report `true` (it counts rows,
/// not deserializability) while this returns `Ok(None)` for the same
/// account — a lockout (the account can't complete an MFA challenge), never
/// a bypass, but worth knowing if you're debugging why a user who "has a
/// passkey" per one function can't challenge against it per this one.
///
/// On success, persists the ceremony state into
/// [`WebauthnUser::webauthn_auth_state`]/`_expires_at` (see the module docs'
/// "Ceremony state") and returns the [`RequestChallengeResponse`] to
/// serialize to JSON for `navigator.credentials.get()`. This **overwrites**
/// any ceremony already pending for this account, whether or not it has been
/// answered — two browser tabs (or a reload) each starting a challenge race,
/// and only the request answering the most recent one succeeds; the earlier
/// tab fails closed (see the module docs' "Ceremony state" for why this is a
/// UX rough edge, not a bypass).
pub async fn begin_authentication<U: WebauthnUser, P: PasskeyRecord + Resource<Id = U::Id>>(
    repo: &Repo,
    webauthn: &Webauthn,
    user_id: U::Id,
) -> Result<Option<RequestChallengeResponse>> {
    let log = crate::IdLog::new(user_id);
    let records: Vec<P> = repo
        .query::<P>()
        .filter(P::USER_ID_FIELD.eq(user_id))
        .all()
        .await?;

    let mut creds = Vec::with_capacity(records.len());
    for record in &records {
        match serde_json::from_str::<SecurityKey>(record.credential_state()) {
            Ok(sk) => creds.push(sk),
            Err(e) => {
                let rlog = crate::IdLog::new(record.record_id());
                tracing::warn!(
                    error = %e,
                    user_id = log.int(),
                    user_uuid = log.uuid(),
                    record_id = rlog.int(),
                    record_uuid = rlog.uuid(),
                    "corrupt stored passkey credential state (skipping)"
                );
            }
        }
    }
    if creds.is_empty() {
        return Ok(None);
    }

    let (rcr, auth_state) = webauthn
        .start_securitykey_authentication(&creds)
        .map_err(|e| {
            tracing::error!(error = %e, user_id = log.int(), user_uuid = log.uuid(), "failed to start passkey authentication ceremony");
            Error::internal("could not start passkey authentication")
        })?;

    let serialized = serde_json::to_string(&auth_state)
        .map_err(|_| Error::internal("failed to serialize passkey authentication state"))?;
    let now = tokens::now_secs();
    repo.update_with::<U>(
        user_id,
        Changeset::new()
            .put(U::WEBAUTHN_AUTH_STATE_FIELD, serialized)
            .put(
                U::WEBAUTHN_AUTH_STATE_EXPIRES_AT_FIELD,
                now + WEBAUTHN_CEREMONY_TTL.as_secs() as i64,
            ),
    )
    .await?;

    Ok(Some(rcr))
}

/// Verify a submitted passkey assertion against `user_id`'s pending
/// authentication ceremony. `Ok(true)` only for an assertion that is
/// cryptographically valid **and** passes `webauthn-rs`'s own sign-count
/// regression check (see the module docs' "Sign-count clone detection") —
/// `Ok(false)` for everything else (no pending ceremony, expired, corrupt
/// state, lost single-use claim, wrong origin, wrong RP id, bad signature,
/// counter regression, an assertion whose credential id has no matching
/// [`PasskeyRecord`] for this user). None of these are distinguished in the
/// return value, the same non-distinction
/// [`crate::mfa::verify_and_consume_totp_code`] makes for a wrong TOTP code.
///
/// Unlike a TOTP code, a passkey assertion is not a low-entropy value an
/// attacker can usefully guess — forging one requires the credential's
/// private key, not a 10⁶-space search — so this function does not need
/// [`crate::RateLimiter`] wiring the way `verify_and_consume_totp_code` does.
///
/// Does not touch the session — call [`crate::mfa::elevate_session`] yourself
/// on `Ok(true)`, with a freshly-loaded `U` (the same shape every other
/// challenge function in this crate already follows; see
/// [`crate::mfa::verify_and_consume_totp_code`]'s doc).
pub async fn finish_authentication<U: WebauthnUser, P: PasskeyRecord + Resource<Id = U::Id>>(
    repo: &Repo,
    webauthn: &Webauthn,
    user_id: U::Id,
    credential: &PublicKeyCredential,
) -> Result<bool> {
    let log = crate::IdLog::new(user_id);
    let Some(user) = repo.fetch::<U>(user_id).await? else {
        return Ok(false);
    };
    let Some(stored) = user.webauthn_auth_state() else {
        return Ok(false);
    };
    let Some(expires_at) = user.webauthn_auth_state_expires_at() else {
        return Ok(false);
    };
    if tokens::now_secs() >= expires_at {
        return Ok(false);
    }
    let auth_state: SecurityKeyAuthentication = match serde_json::from_str(stored) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, user_id = log.int(), user_uuid = log.uuid(), "corrupt passkey authentication state (treating as invalid)");
            return Ok(false);
        }
    };
    let stored_owned = stored.to_string();

    let auth_result = match webauthn.finish_securitykey_authentication(credential, &auth_state) {
        Ok(r) => r,
        Err(WebauthnError::CredentialPossibleCompromise) => {
            // Sign-count regression (or a fresh 0 against a stored positive
            // counter) — webauthn-rs's own check, see the module docs. Loud,
            // because this specifically may mean a cloned authenticator.
            tracing::warn!(
                user_id = log.int(),
                user_uuid = log.uuid(),
                "passkey sign-count regression detected (possible cloned credential); rejecting"
            );
            return Ok(false);
        }
        Err(e) => {
            tracing::warn!(error = %e, user_id = log.int(), user_uuid = log.uuid(), "passkey authentication ceremony failed (treating as invalid)");
            return Ok(false);
        }
    };

    if !claim_ceremony_state::<U>(
        repo,
        user_id,
        U::WEBAUTHN_AUTH_STATE_FIELD,
        U::WEBAUTHN_AUTH_STATE_EXPIRES_AT_FIELD,
        &stored_owned,
    )
    .await?
    {
        // Replay, or superseded by a fresh begin_authentication.
        return Ok(false);
    }

    let cred_id_b64 = encode_cred_id(auth_result.cred_id());
    let Some(record) = repo
        .query::<P>()
        .filter(P::USER_ID_FIELD.eq(user_id))
        .filter(P::CREDENTIAL_ID_FIELD.eq(cred_id_b64))
        .first()
        .await?
    else {
        // Defense in depth, mirrors verify_and_consume_totp_code's own
        // belt-and-braces check: webauthn-rs verified an assertion against a
        // credential from `auth_state`, which was built from this user's own
        // records at begin_authentication time, so this should be
        // unreachable in normal operation. Fail closed if it ever isn't.
        tracing::warn!(
            user_id = log.int(),
            user_uuid = log.uuid(),
            "authenticated passkey has no matching PasskeyRecord for this user"
        );
        return Ok(false);
    };

    let old_state_json = record.credential_state().to_string();
    let mut security_key: SecurityKey = match serde_json::from_str(&old_state_json) {
        Ok(sk) => sk,
        Err(e) => {
            tracing::warn!(error = %e, user_id = log.int(), user_uuid = log.uuid(), "corrupt stored passkey credential state at authentication");
            return Ok(false);
        }
    };
    // Applies the >-comparison update this module's docs describe: bumps the
    // embedded counter only if strictly greater, updates backup flags. The
    // regression itself was already rejected above by webauthn-rs; this is
    // purely persisting the (already-validated) new state forward.
    let _ = security_key.update_credential(&auth_result);
    let new_state_json = serde_json::to_string(&security_key)
        .map_err(|_| Error::internal("failed to serialize passkey credential state"))?;

    let now = tokens::now_secs();
    let affected = repo
        .query::<P>()
        .filter(P::ID_FIELD.eq(record.record_id()))
        .filter(P::CREDENTIAL_STATE_FIELD.eq(old_state_json))
        // A server-side write on an app-owned model: skip its `#[rush(validate)]` hook
        // (`update_all` refuses a hooked resource), per-field rules still apply.
        .update_all_skipping_hook(
            Changeset::new()
                .put(P::CREDENTIAL_STATE_FIELD, new_state_json)
                .put(P::SIGN_COUNT_FIELD, auth_result.counter() as i64)
                .put(P::BACKUP_ELIGIBLE_FIELD, auth_result.backup_eligible())
                .put(P::BACKUP_STATE_FIELD, auth_result.backup_state())
                .put(P::LAST_USED_AT_FIELD, now),
        )
        .await?;

    Ok(affected > 0)
}

// --- The cross-factor predicate (see the module docs) ----------------------------

/// Does this account have **any** confirmed MFA factor — TOTP or at least one
/// registered passkey? See the module docs' "The cross-factor gate" for why
/// this, not `totp_verified_at.is_some()` alone, is the predicate every
/// enrollment/removal route for every factor must gate on once passkeys
/// exist.
///
/// **This is a present-tense predicate — "does the account have a confirmed
/// factor right now" — not a post-removal one.** For an enrollment/confirmation
/// route that's exactly what's wanted: pass `excluding_passkey_id: None`, and
/// every currently-live row counts. For a *removal* route deciding whether
/// deleting one specific factor would take the account to zero, a bare "does
/// this account still have a factor" answer is not enough — you also need to
/// know whether the row about to be deleted is *itself* the only one counted.
/// `excluding_passkey_id` exists for exactly that: pass the
/// [`PasskeyRecord::record_id`] of the passkey a removal route is about to
/// delete (or `None` when removing TOTP instead, or when just checking the
/// current state) and this function answers the post-removal question
/// honestly — the row named is left out of the count, so deleting an
/// account's *only* passkey and then calling this with
/// `excluding_passkey_id: None` would wrongly still see the (not yet deleted)
/// row; calling it *before* the delete with the row's id excluded gives the
/// right answer for a *single* removal considered on its own. `totp_confirmed`
/// must likewise reflect the state *after* the removal in question (`false`
/// when the removal itself is disabling TOTP).
///
/// **What this predicate does *not* give you is a safe removal on its own.**
/// "Right answer for a single removal considered on its own" stops being true
/// the instant a second removal is racing it: two concurrent calls, each
/// excluding a *different* passkey id, can each see the other's row as the
/// still-live survivor and both answer `true`, and a caller that then deletes
/// unconditionally on that answer has reintroduced the exact TOCTOU
/// [`remove_unless_last_factor`] exists to close. Use this function for
/// present-tense checks (an enrollment/confirmation gate, or rendering a "this
/// is your last factor" warning); use [`remove_unless_last_factor`] to
/// actually perform a removal. It locks the user row (`SELECT … FOR UPDATE` on
/// PostgreSQL), then checks and deletes in one transaction. A second removal that
/// races it waits for that lock instead of reading its own stale snapshot.
///
/// `totp_confirmed` is whatever the caller already knows about the TOTP side
/// — typically `user.totp_verified_at().is_some()` when the `User` model
/// implements [`crate::mfa::TotpUser`], or simply `false` for an app that
/// only offers passkeys. Passed in rather than requiring a `TotpUser` bound
/// here so this function works for a passkeys-only app too. When `true`, this
/// function returns `Ok(true)` **without a database round trip** — see the
/// module docs for why the passkey half can't offer the same shortcut safely.
pub async fn has_confirmed_factor<P: PasskeyRecord>(
    repo: &Repo,
    user_id: P::Id,
    totp_confirmed: bool,
    excluding_passkey_id: Option<P::Id>,
) -> Result<bool> {
    if totp_confirmed {
        return Ok(true);
    }
    let mut query = repo.query::<P>().filter(P::USER_ID_FIELD.eq(user_id));
    if let Some(excluded) = excluding_passkey_id {
        query = query.filter(P::ID_FIELD.ne(excluded));
    }
    // No `.limit(1)` here: `rush_query_count` (what `.count()` compiles down
    // to) applies filters only and ignores any limit on the query — adding
    // one would document an optimization that isn't there (see
    // `onrush-macros/src/lib.rs`'s `rush_query_count`). This is a full
    // `COUNT(*)` over the (usually tiny) set of a user's passkeys, not a
    // `SELECT ... LIMIT 1`.
    let count = query.count().await?;
    Ok(count > 0)
}

// --- The atomic removal (see the module docs' "The last-factor race") -----------

/// Does this account hold a confirmed passkey? Reads on the open transaction `tx`. The caller
/// holds the user-row lock, so the answer cannot change before the transaction ends. This is
/// the guard that [`crate::mfa::disable_totp_keeping_factor`] takes.
pub async fn has_passkey_in_tx<P: PasskeyRecord>(
    tx: &mut onrush_orm::TxRepo<'_>,
    user_id: P::Id,
) -> Result<bool> {
    let count = tx.count_where::<P>(P::USER_ID_FIELD.eq(user_id)).await?;
    Ok(count > 0)
}

/// Remove one passkey of `user_id`, unless that leaves the account with no confirmed factor.
///
/// Returns `Ok(true)` when it removed the row. It returns `Ok(false)` when no such passkey
/// exists, when the passkey belongs to another account, or when the row is the last factor.
/// The three cases read back the same on purpose. For a specific "last factor" message, fetch
/// the row and check its owner first. Do not call [`has_confirmed_factor`] first: that brings
/// back the race that this function closes.
///
/// One transaction does all the work:
///
/// 1. It locks the user row (`SELECT … FOR UPDATE` on PostgreSQL).
/// 2. It reads the TOTP state of the user under that lock.
/// 3. It checks that the passkey belongs to `user_id`.
/// 4. Without confirmed TOTP, it counts the other passkeys of the account.
/// 5. It decides and deletes.
///
/// [`crate::mfa::disable_totp`] and [`crate::mfa::disable_totp_keeping_factor`] take the same
/// lock first. So two removals, or a removal and a TOTP disable, run one after the other.
/// Each sees the committed result of the other. A snapshot of the user that the request loaded
/// earlier decides nothing. TOTP counts as a factor only while the locked row says that it is
/// confirmed.
///
/// Every write that removes a factor must take the same lock. A plain `Repo::destroy` of a
/// passkey does not take it.
pub async fn remove_unless_last_factor<U, P>(
    repo: &Repo,
    user_id: U::Id,
    passkey_id: U::Id,
) -> Result<bool>
where
    U: crate::mfa::TotpUser,
    P: PasskeyRecord + Resource<Id = U::Id>,
{
    repo.transaction(async |tx| {
        tx.lock_row::<U>(user_id).await?;
        let Some(user) = tx.fetch::<U>(user_id).await? else {
            return Ok(false);
        };
        // Only a passkey of this account.
        let Some(row) = tx.fetch::<P>(passkey_id).await? else {
            return Ok(false);
        };
        if row.user_id() != user_id {
            return Ok(false);
        }
        if user.totp_verified_at().is_none() {
            // Count the others: the row to delete is one of the passkeys of the account.
            let others = tx
                .count_where::<P>(P::USER_ID_FIELD.eq(user_id).and(P::ID_FIELD.ne(passkey_id)))
                .await?;
            if others == 0 {
                return Ok(false);
            }
        }
        tx.destroy::<P>(passkey_id).await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`finish_registration`] from an elevated session, in the shape the tests read: the
    /// key of the new row, or `None` when nothing was written.
    async fn finish_elevated<U, P>(
        repo: &Repo,
        webauthn: &Webauthn,
        user_id: U::Id,
        nickname: &str,
        credential: &RegisterPublicKeyCredential,
    ) -> Result<Option<P::Id>>
    where
        U: crate::mfa::TotpUser + WebauthnUser,
        P: PasskeyRecord + Resource<Id = U::Id>,
    {
        Ok(
            match finish_registration::<U, P>(repo, webauthn, user_id, nickname, credential, true)
                .await?
            {
                RegisterOutcome::Registered { id, .. } => Some(id),
                RegisterOutcome::Invalid | RegisterOutcome::NeedsElevation => None,
            },
        )
    }
    use onrush_orm::toasty;

    #[derive(Clone, toasty::Model, Resource)]
    struct User {
        #[key]
        #[auto]
        id: i64,
        #[unique]
        #[rush(required)]
        email: String,
        #[rush(private)]
        password_hash: String,
        #[rush(private)]
        auth_version: Option<i64>,
        #[rush(private)]
        webauthn_reg_state: Option<String>,
        #[rush(private)]
        webauthn_reg_state_expires_at: Option<i64>,
        #[rush(private)]
        webauthn_auth_state: Option<String>,
        #[rush(private)]
        webauthn_auth_state_expires_at: Option<i64>,
        #[rush(private)]
        totp_secret_encrypted: Option<String>,
        #[rush(private)]
        totp_pending_secret_encrypted: Option<String>,
        #[rush(private)]
        totp_verified_at: Option<i64>,
        #[rush(private)]
        totp_last_used_step: Option<i64>,
    }
    impl crate::AuthUser for User {
        fn password_hash(&self) -> &str {
            &self.password_hash
        }
        fn auth_version(&self) -> i64 {
            self.auth_version.unwrap_or(0)
        }
    }
    impl MfaUser for User {}
    impl crate::mfa::TotpUser for User {
        fn totp_secret_encrypted(&self) -> Option<&str> {
            self.totp_secret_encrypted.as_deref()
        }
        fn totp_pending_secret_encrypted(&self) -> Option<&str> {
            self.totp_pending_secret_encrypted.as_deref()
        }
        fn totp_verified_at(&self) -> Option<i64> {
            self.totp_verified_at
        }
        fn totp_last_used_step(&self) -> Option<i64> {
            self.totp_last_used_step
        }
    }
    impl WebauthnUser for User {
        fn webauthn_reg_state(&self) -> Option<&str> {
            self.webauthn_reg_state.as_deref()
        }
        fn webauthn_reg_state_expires_at(&self) -> Option<i64> {
            self.webauthn_reg_state_expires_at
        }
        fn webauthn_auth_state(&self) -> Option<&str> {
            self.webauthn_auth_state.as_deref()
        }
        fn webauthn_auth_state_expires_at(&self) -> Option<i64> {
            self.webauthn_auth_state_expires_at
        }
    }

    #[derive(Clone, toasty::Model, Resource)]
    struct Passkey {
        #[key]
        #[auto]
        id: i64,
        #[rush(private)]
        user_id: i64,
        #[unique]
        #[rush(private)]
        credential_id: String,
        #[rush(private)]
        credential_state: String,
        #[rush(private)]
        sign_count: Option<i64>,
        #[rush(private)]
        backup_eligible: Option<bool>,
        #[rush(private)]
        backup_state: Option<bool>,
        nickname: String,
        #[rush(private)]
        created_at: i64,
        #[rush(private)]
        last_used_at: Option<i64>,
    }
    impl PasskeyRecord for Passkey {
        fn record_id(&self) -> i64 {
            self.id
        }
        fn user_id(&self) -> i64 {
            self.user_id
        }
        fn credential_id(&self) -> &str {
            &self.credential_id
        }
        fn credential_state(&self) -> &str {
            &self.credential_state
        }
        fn sign_count(&self) -> Option<i64> {
            self.sign_count
        }
        fn backup_eligible(&self) -> Option<bool> {
            self.backup_eligible
        }
        fn backup_state(&self) -> Option<bool> {
            self.backup_state
        }
        fn nickname(&self) -> &str {
            &self.nickname
        }
        fn created_at(&self) -> i64 {
            self.created_at
        }
        fn last_used_at(&self) -> Option<i64> {
            self.last_used_at
        }
    }

    const SECRET_KEY_BASE: &str = "test-secret-key-base-0000000000000000000000";
    const RP_ID: &str = "example.com";
    const ORIGIN: &str = "https://example.com";

    fn webauthn() -> Webauthn {
        build_webauthn(RP_ID, &Url::parse(ORIGIN).unwrap(), "Test App").unwrap()
    }

    async fn repo() -> Option<Repo> {
        let repo = crate::test_support::connect_i64(|| {
            Repo::builder().register::<User>().register::<Passkey>()
        })
        .await?;
        crate::test_support::reset(&repo, &["passkeys", "users"]).await;
        Some(repo)
    }

    async fn make_user(repo: &Repo) -> i64 {
        let mut params = std::collections::BTreeMap::new();
        params.insert("email".to_string(), "ada@example.com".to_string());
        let user: User = repo
            .create_with::<User>(Changeset::new().cast(&params, User::EMAIL).put(
                User::PASSWORD_HASH,
                crate::hash_password("hunter2!!!!").unwrap(),
            ))
            .await
            .unwrap();
        user.id
    }

    /// Like [`make_user`], but with a caller-chosen email — for tests that
    /// need two distinct accounts with recognizable, non-colliding names.
    async fn make_named_user(repo: &Repo, email: &str) -> i64 {
        let mut params = std::collections::BTreeMap::new();
        params.insert("email".to_string(), email.to_string());
        let user: User = repo
            .create_with::<User>(Changeset::new().cast(&params, User::EMAIL).put(
                User::PASSWORD_HASH,
                crate::hash_password("hunter2!!!!").unwrap(),
            ))
            .await
            .unwrap();
        user.id
    }

    // --- Helper unit tests ---------------------------------------------------

    #[test]
    fn user_handle_is_stable_and_secret_dependent() {
        let a = webauthn_user_handle(SECRET_KEY_BASE, 1);
        let b = webauthn_user_handle(SECRET_KEY_BASE, 1);
        assert_eq!(a, b, "same inputs must derive the same handle");
        let c = webauthn_user_handle(SECRET_KEY_BASE, 2);
        assert_ne!(a, c, "different users must not share a handle");
        let d = webauthn_user_handle("a-different-secret-key-base", 1);
        assert_ne!(a, d, "the handle must depend on secret_key_base");
    }

    #[test]
    fn golden_user_handle_matches_the_v0_17_bytes() {
        // Minted by the v0.17.0 `webauthn_user_handle` (4c85fab). A changed handle would
        // orphan every registered passkey: authenticators bind credentials to it.
        const SECRET: &str = "k8-golden-secret-key-base-0000000000000000";
        assert_eq!(
            webauthn_user_handle(SECRET, 42).to_string(),
            "4b16fe05-b677-664b-468f-df03dae93ede"
        );
        assert_eq!(
            webauthn_user_handle(SECRET, 1).to_string(),
            "a8638037-59a6-b976-5477-a5bef71caff9"
        );
    }

    #[test]
    fn cred_id_round_trips_through_base64() {
        let raw = vec![1u8, 2, 3, 4, 250, 251];
        let id = CredentialID::from(raw.clone());
        let encoded = encode_cred_id(&id);
        let decoded = decode_cred_id(&encoded).unwrap();
        assert_eq!(decoded.as_slice(), raw.as_slice());
    }

    #[test]
    fn corrupt_stored_cred_id_fails_cleanly() {
        assert!(decode_cred_id("not valid base64url!!").is_err());
    }

    // --- The cross-factor predicate ------------------------------------------

    #[tokio::test]
    async fn totp_confirmed_short_circuits_without_a_passkey_record() {
        let Some(repo) = repo().await else { return };
        let uid = make_user(&repo).await;
        // No PasskeyRecord row exists at all, so this DOES catch a removed
        // short-circuit: without it, the function would run the count query
        // regardless of `totp_confirmed`, find zero rows, and return `false`
        // — flipping this assertion to a failure. (An earlier version of
        // this comment claimed the opposite — that a dereferenced database
        // would "still correctly ... return true" — which is wrong: zero
        // rows means `count > 0` is `false`, not `true`. Corrected here.)
        assert!(
            has_confirmed_factor::<Passkey>(&repo, uid, true, None)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn passkey_only_user_is_not_exempt_from_the_cross_factor_gate() {
        // The exact bug this predicate exists to close: a user with a live
        // passkey and totp_confirmed=false (never enrolled TOTP) must NOT
        // read as "no confirmed factor" the way a bare
        // `totp_verified_at.is_some()` check would.
        let Some(repo) = repo().await else { return };
        let uid = make_user(&repo).await;

        assert!(
            !has_confirmed_factor::<Passkey>(&repo, uid, false, None)
                .await
                .unwrap(),
            "an account with no factors at all must not be reported as having one"
        );

        repo.create_with::<Passkey>(
            Changeset::new()
                .put(Passkey::USER_ID, uid)
                .put(Passkey::CREDENTIAL_ID, "fake-credential-id")
                .put(Passkey::CREDENTIAL_STATE, "{}")
                .put(Passkey::NICKNAME, "Test key")
                .put(Passkey::CREATED_AT, 0i64),
        )
        .await
        .unwrap();

        assert!(
            has_confirmed_factor::<Passkey>(&repo, uid, false, None)
                .await
                .unwrap(),
            "a passkey-only user must be reported as having a confirmed factor"
        );
    }

    #[tokio::test]
    async fn has_confirmed_factor_is_scoped_to_the_owning_user() {
        let Some(repo) = repo().await else { return };
        let uid_a = make_user(&repo).await;
        let mut params = std::collections::BTreeMap::new();
        params.insert("email".to_string(), "grace@example.com".to_string());
        let uid_b: User = repo
            .create_with::<User>(Changeset::new().cast(&params, User::EMAIL).put(
                User::PASSWORD_HASH,
                crate::hash_password("hunter2!!!!").unwrap(),
            ))
            .await
            .unwrap();

        repo.create_with::<Passkey>(
            Changeset::new()
                .put(Passkey::USER_ID, uid_a)
                .put(Passkey::CREDENTIAL_ID, "cred-for-a")
                .put(Passkey::CREDENTIAL_STATE, "{}")
                .put(Passkey::NICKNAME, "A's key")
                .put(Passkey::CREATED_AT, 0i64),
        )
        .await
        .unwrap();

        assert!(
            has_confirmed_factor::<Passkey>(&repo, uid_a, false, None)
                .await
                .unwrap()
        );
        assert!(
            !has_confirmed_factor::<Passkey>(&repo, uid_b.id, false, None)
                .await
                .unwrap(),
            "another user's passkey must not count toward this user's factor"
        );
    }

    #[tokio::test]
    async fn excluding_passkey_id_answers_the_post_removal_question_not_the_current_one() {
        // The doc's whole point: `has_confirmed_factor(.., None)` answers
        // "does this account have a factor right now" — which stays `true`
        // right up until the very row a removal route is about to delete is
        // also the last one. `excluding_passkey_id` is what makes the
        // post-removal question answerable *before* the delete runs.
        let Some(repo) = repo().await else { return };
        let uid = make_user(&repo).await;
        let only: Passkey = repo
            .create_with::<Passkey>(
                Changeset::new()
                    .put(Passkey::USER_ID, uid)
                    .put(Passkey::CREDENTIAL_ID, "only-cred")
                    .put(Passkey::CREDENTIAL_STATE, "{}")
                    .put(Passkey::NICKNAME, "Only key")
                    .put(Passkey::CREATED_AT, 0i64),
            )
            .await
            .unwrap();

        assert!(
            has_confirmed_factor::<Passkey>(&repo, uid, false, None)
                .await
                .unwrap(),
            "the row is still live: the current-state question reads true"
        );
        assert!(
            !has_confirmed_factor::<Passkey>(&repo, uid, false, Some(only.id))
                .await
                .unwrap(),
            "excluding the account's only passkey must answer the post-removal \
             question honestly: false, this is the last factor"
        );

        // A second passkey changes the post-removal answer for the FIRST
        // one, without needing to touch the second.
        repo.create_with::<Passkey>(
            Changeset::new()
                .put(Passkey::USER_ID, uid)
                .put(Passkey::CREDENTIAL_ID, "second-cred")
                .put(Passkey::CREDENTIAL_STATE, "{}")
                .put(Passkey::NICKNAME, "Second key")
                .put(Passkey::CREATED_AT, 0i64),
        )
        .await
        .unwrap();
        assert!(
            has_confirmed_factor::<Passkey>(&repo, uid, false, Some(only.id))
                .await
                .unwrap(),
            "a second passkey means removing the first still leaves one"
        );
    }

    #[tokio::test]
    async fn excluding_a_foreign_or_missing_passkey_id_cannot_manufacture_an_answer() {
        // `excluding_passkey_id` is one more AND-filter inside the same
        // user-scoped query — it can only ever shrink THIS user's own count,
        // never touch another account's. An id belonging to someone else, or
        // to no row at all, must leave the answer exactly what it was; and
        // the TOTP short-circuit outranks any exclusion.
        let Some(repo) = repo().await else { return };
        let uid_a = make_user(&repo).await;
        let uid_b = make_named_user(&repo, "grace@example.com").await;
        let a_key: Passkey = repo
            .create_with::<Passkey>(
                Changeset::new()
                    .put(Passkey::USER_ID, uid_a)
                    .put(Passkey::CREDENTIAL_ID, "cred-a")
                    .put(Passkey::CREDENTIAL_STATE, "{}")
                    .put(Passkey::NICKNAME, "A's key")
                    .put(Passkey::CREATED_AT, 0i64),
            )
            .await
            .unwrap();
        let b_key: Passkey = repo
            .create_with::<Passkey>(
                Changeset::new()
                    .put(Passkey::USER_ID, uid_b)
                    .put(Passkey::CREDENTIAL_ID, "cred-b")
                    .put(Passkey::CREDENTIAL_STATE, "{}")
                    .put(Passkey::NICKNAME, "B's key")
                    .put(Passkey::CREATED_AT, 0i64),
            )
            .await
            .unwrap();

        assert!(
            has_confirmed_factor::<Passkey>(&repo, uid_a, false, Some(b_key.id))
                .await
                .unwrap(),
            "excluding another user's passkey id must not shrink this user's count"
        );
        assert!(
            has_confirmed_factor::<Passkey>(&repo, uid_a, false, Some(999_999))
                .await
                .unwrap(),
            "excluding a nonexistent id must exclude nothing"
        );
        assert!(
            has_confirmed_factor::<Passkey>(&repo, uid_b, false, None)
                .await
                .unwrap(),
            "a question about A must leave B's answer untouched"
        );
        assert!(
            !has_confirmed_factor::<Passkey>(&repo, uid_a, false, Some(a_key.id))
                .await
                .unwrap(),
            "sanity: excluding A's genuinely-only row still answers false"
        );
        assert!(
            has_confirmed_factor::<Passkey>(&repo, uid_a, true, Some(a_key.id))
                .await
                .unwrap(),
            "confirmed TOTP outranks the exclusion: removing the only passkey \
             while TOTP stays confirmed still reads as having a factor"
        );
    }

    // --- remove_unless_last_factor: the non-concurrent contract -----------------
    //
    // The concurrent case — two racing removals of two *different* passkeys —
    // is `concurrent_removals_of_different_passkeys_never_both_win`, in the
    // file-backed-SQLite concurrency section further below (it needs the same
    // `FileDb` harness `concurrent_finishes_of_the_same_authentication_ceremony_only_one_wins`
    // does).

    async fn seed_passkey(repo: &Repo, user_id: i64, credential_id: &str) -> Passkey {
        repo.create_with::<Passkey>(
            Changeset::new()
                .put(Passkey::USER_ID, user_id)
                .put(Passkey::CREDENTIAL_ID, credential_id)
                .put(Passkey::CREDENTIAL_STATE, "{}")
                .put(Passkey::NICKNAME, "Test key")
                .put(Passkey::CREATED_AT, 0i64),
        )
        .await
        .unwrap()
    }

    /// Mark the TOTP factor of `uid` as confirmed, as `confirm_enrollment` leaves it.
    async fn confirm_totp(repo: &Repo, uid: i64) {
        repo.update_with::<User>(
            uid,
            Changeset::new()
                .put(User::TOTP_SECRET_ENCRYPTED, "sealed")
                .put(User::TOTP_VERIFIED_AT, 1i64),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn remove_unless_last_factor_removes_when_a_sibling_survives() {
        let Some(repo) = repo().await else { return };
        let uid = make_user(&repo).await;
        let a = seed_passkey(&repo, uid, "cred-a").await;
        let _b = seed_passkey(&repo, uid, "cred-b").await;

        let removed = remove_unless_last_factor::<User, Passkey>(&repo, uid, a.id)
            .await
            .unwrap();
        assert!(removed);
        assert!(repo.fetch::<Passkey>(a.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn remove_unless_last_factor_refuses_the_last_passkey() {
        let Some(repo) = repo().await else { return };
        let uid = make_user(&repo).await;
        let only = seed_passkey(&repo, uid, "only-cred").await;

        let removed = remove_unless_last_factor::<User, Passkey>(&repo, uid, only.id)
            .await
            .unwrap();
        assert!(!removed, "the account's last factor must not be removed");
        assert!(
            repo.fetch::<Passkey>(only.id).await.unwrap().is_some(),
            "the row must survive a refused removal"
        );
    }

    #[tokio::test]
    async fn remove_unless_last_factor_waives_the_guard_when_totp_confirmed() {
        let Some(repo) = repo().await else { return };
        let uid = make_user(&repo).await;
        let only = seed_passkey(&repo, uid, "only-cred").await;

        // A confirmed TOTP factor alone justifies removing the account's only passkey. The
        // function reads it from the locked user row, never from its caller.
        confirm_totp(&repo, uid).await;
        let removed = remove_unless_last_factor::<User, Passkey>(&repo, uid, only.id)
            .await
            .unwrap();
        assert!(
            removed,
            "a confirmed TOTP factor must let the last passkey go"
        );
        assert!(repo.fetch::<Passkey>(only.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn remove_unless_last_factor_is_scoped_to_the_owning_user() {
        // Same owner-scoping shape as `api_token::revoke_token`'s doc: a
        // `user_id` that doesn't own the target row must match nothing, not
        // fall back to "some other account's row happened to match" or
        // "answer via a different account's sibling count".
        let Some(repo) = repo().await else { return };
        let owner = make_user(&repo).await;
        let attacker = make_named_user(&repo, "grace@example.com").await;
        let victims = seed_passkey(&repo, owner, "victims-cred").await;
        // A sibling, so the last-factor guard alone would allow the delete: only the owner
        // filter protects the row.
        let sibling = seed_passkey(&repo, owner, "victims-second-cred").await;

        let removed = remove_unless_last_factor::<User, Passkey>(&repo, attacker, victims.id)
            .await
            .unwrap();
        assert!(
            !removed,
            "a user_id that doesn't own the row must not be able to remove it"
        );
        assert!(repo.fetch::<Passkey>(sibling.id).await.unwrap().is_some());
        assert!(
            repo.fetch::<Passkey>(victims.id).await.unwrap().is_some(),
            "the victim's row must survive a cross-account removal attempt"
        );
    }

    #[tokio::test]
    async fn remove_unless_last_factor_missing_row_returns_false() {
        let Some(repo) = repo().await else { return };
        let uid = make_user(&repo).await;

        let removed = remove_unless_last_factor::<User, Passkey>(&repo, uid, 999_999)
            .await
            .unwrap();
        assert!(!removed);
    }

    // --- Ceremony state: expiry and single-use, tested directly -----------------
    //
    // These exercise `claim_ceremony_state` and the expiry check without a real
    // cryptographic ceremony (the full flow is exercised end-to-end further
    // below, via the fake authenticator) — this is the removal-verifiable core
    // of "single-use and time-limited", isolated from unrelated crypto.

    #[tokio::test]
    async fn a_replayed_ceremony_state_claim_fails() {
        let Some(repo) = repo().await else { return };
        let uid = make_user(&repo).await;
        repo.update_with::<User>(
            uid,
            Changeset::new()
                .put(User::WEBAUTHN_REG_STATE_FIELD, "some-state-blob")
                .put(
                    User::WEBAUTHN_REG_STATE_EXPIRES_AT_FIELD,
                    tokens::now_secs() + 300,
                ),
        )
        .await
        .unwrap();

        assert!(
            claim_ceremony_state::<User>(
                &repo,
                uid,
                User::WEBAUTHN_REG_STATE_FIELD,
                User::WEBAUTHN_REG_STATE_EXPIRES_AT_FIELD,
                "some-state-blob",
            )
            .await
            .unwrap(),
            "the first claim of a live ceremony state must succeed"
        );

        assert!(
            !claim_ceremony_state::<User>(
                &repo,
                uid,
                User::WEBAUTHN_REG_STATE_FIELD,
                User::WEBAUTHN_REG_STATE_EXPIRES_AT_FIELD,
                "some-state-blob",
            )
            .await
            .unwrap(),
            "replaying the same (now-cleared) ceremony state must fail"
        );

        let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
        assert!(user.webauthn_reg_state.is_none());
        assert!(user.webauthn_reg_state_expires_at.is_none());
    }

    #[tokio::test]
    async fn finish_registration_rejects_an_expired_ceremony() {
        // A genuinely valid, deserializable ceremony state with a backdated
        // expiry. An earlier version of this test stored the literal string
        // "irrelevant-because-expired" as the state — not valid JSON, so
        // `serde_json::from_str` failed regardless of whether the expiry
        // check ran at all, and `finish_registration` returned `Ok(None)`
        // either way. Deleting the expiry check at the top of the function
        // left that version green; this one, with a state that actually
        // deserializes, would not be.
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let ccr = begin_registration::<User, Passkey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid,
            "hunter2!!!!",
            "ada@example.com",
        )
        .await
        .unwrap();
        let fake = fake_authenticator::FakeAuthenticator::new();
        let credential = fake.register(&ccr, ORIGIN, RP_ID, 0);

        // Backdate the ceremony's expiry into the past; the stored state
        // itself stays genuinely valid and deserializable.
        repo.update_with::<User>(
            uid,
            Changeset::new().put(
                User::WEBAUTHN_REG_STATE_EXPIRES_AT_FIELD,
                tokens::now_secs() - 1,
            ),
        )
        .await
        .unwrap();

        let result =
            finish_elevated::<User, Passkey>(&repo, &webauthn, uid, "nickname", &credential)
                .await
                .unwrap();
        assert!(
            result.is_none(),
            "an expired registration ceremony with an otherwise-valid state must be rejected"
        );

        // Untouched: the pending state was never claimed (expiry is checked
        // before the single-use claim), so it's still sitting there, still
        // expired, not somehow re-armed or cleared.
        let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
        assert!(user.webauthn_reg_state.is_some());
        assert!(user.webauthn_reg_state_expires_at.unwrap() < tokens::now_secs());
    }

    // --- Full ceremony round trip (fake authenticator) ---------------------------

    // One authenticator for the unit tests here and the router tests (`tests/router_passkeys.rs`).
    mod fake_authenticator {
        include!("../tests/support/fake_authenticator.rs");
    }

    use fake_authenticator::FakeAuthenticator;

    async fn register_passkey(
        repo: &Repo,
        webauthn: &Webauthn,
        uid: i64,
        fake: &FakeAuthenticator,
    ) -> i64 {
        let ccr = begin_registration::<User, Passkey>(
            repo,
            SECRET_KEY_BASE,
            webauthn,
            uid,
            "hunter2!!!!",
            "ada@example.com",
        )
        .await
        .unwrap();
        let credential = fake.register(&ccr, ORIGIN, RP_ID, 0);
        finish_elevated::<User, Passkey>(repo, webauthn, uid, "Test key", &credential)
            .await
            .unwrap()
            .expect("registration must succeed")
    }

    /// Like [`register_passkey`], but for a caller-chosen `uid`/`email` pair
    /// — for tests registering two different accounts (with two different
    /// [`FakeAuthenticator`]s) in the same test.
    async fn register_for(
        repo: &Repo,
        webauthn: &Webauthn,
        uid: i64,
        email: &str,
        fake: &FakeAuthenticator,
    ) -> i64 {
        let ccr = begin_registration::<User, Passkey>(
            repo,
            SECRET_KEY_BASE,
            webauthn,
            uid,
            "hunter2!!!!",
            email,
        )
        .await
        .unwrap();
        let credential = fake.register(&ccr, ORIGIN, RP_ID, 0);
        finish_elevated::<User, Passkey>(repo, webauthn, uid, "key", &credential)
            .await
            .unwrap()
            .expect("registration must succeed")
    }

    /// The factor gate is decided on the stored row. With TOTP confirmed, a caller that is not
    /// elevated gets `NeedsElevation`: no row, and the ceremony state is spent. With no factor,
    /// the same call stores the passkey and reports a first factor.
    #[tokio::test]
    async fn finish_registration_decides_the_factor_gate_on_the_stored_row() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let fake = FakeAuthenticator::new();
        let begin_and_answer = async |uid: i64| {
            let ccr = begin_registration::<User, Passkey>(
                &repo,
                SECRET_KEY_BASE,
                &webauthn,
                uid,
                "hunter2!!!!",
                "ada@example.com",
            )
            .await
            .unwrap();
            fake.register(&ccr, ORIGIN, RP_ID, 0)
        };

        let uid = make_user(&repo).await;
        confirm_totp(&repo, uid).await;
        let credential = begin_and_answer(uid).await;
        let refused =
            finish_registration::<User, Passkey>(&repo, &webauthn, uid, "k", &credential, false)
                .await
                .unwrap();
        assert!(matches!(refused, RegisterOutcome::NeedsElevation));
        assert_eq!(repo.count::<Passkey>().await.unwrap(), 0);
        let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
        assert!(user.webauthn_reg_state.is_none(), "the ceremony is spent");

        let other = make_named_user(&repo, "grace@example.com").await;
        let credential = begin_and_answer(other).await;
        let first =
            finish_registration::<User, Passkey>(&repo, &webauthn, other, "k", &credential, false)
                .await
                .unwrap();
        assert!(matches!(
            first,
            RegisterOutcome::Registered {
                first_factor: true,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn register_then_authenticate_round_trip() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        let record_id = register_passkey(&repo, &webauthn, uid, &fake).await;

        let record = repo.fetch::<Passkey>(record_id).await.unwrap().unwrap();
        assert_eq!(record.user_id, uid);
        assert!(record.sign_count.is_none(), "no auth has happened yet");

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .expect("a registered passkey must produce a challenge");
        let credential = fake.authenticate(&rcr, ORIGIN, RP_ID, 1);
        let ok = finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &credential)
            .await
            .unwrap();
        assert!(
            ok,
            "a valid assertion from the registered device must succeed"
        );

        let record = repo.fetch::<Passkey>(record_id).await.unwrap().unwrap();
        assert_eq!(record.sign_count, Some(1));
        assert!(record.last_used_at.is_some());
    }

    #[tokio::test]
    async fn begin_registration_refuses_the_wrong_password() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let err = begin_registration::<User, Passkey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid,
            "not the password",
            "ada@example.com",
        )
        .await
        .unwrap_err();
        assert_eq!(err.status_code(), 401);
    }

    #[tokio::test]
    async fn begin_authentication_is_none_with_no_registered_passkeys() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap();
        assert!(rcr.is_none());
    }

    // --- Removal-verified protections ------------------------------------------
    //
    // Each test below is the "it works" half; the module's bar (see the task
    // brief this module was built against) is that removing the protection
    // makes the corresponding test fail — verified by hand for each, see the
    // final report's removal table.

    #[tokio::test]
    async fn a_replayed_finish_authentication_request_fails() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        let credential = fake.authenticate(&rcr, ORIGIN, RP_ID, 1);

        assert!(
            finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &credential)
                .await
                .unwrap(),
            "the first presentation of a valid assertion must succeed"
        );
        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &credential)
                .await
                .unwrap(),
            "replaying the exact same assertion/ceremony must fail"
        );
    }

    #[tokio::test]
    async fn an_expired_authentication_ceremony_fails() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        let credential = fake.authenticate(&rcr, ORIGIN, RP_ID, 1);

        // Backdate the ceremony's expiry into the past, simulating a client
        // that took too long to respond.
        let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
        repo.update_with::<User>(
            uid,
            Changeset::new().put(
                User::WEBAUTHN_AUTH_STATE_EXPIRES_AT_FIELD,
                tokens::now_secs() - 1,
            ),
        )
        .await
        .unwrap();
        assert!(
            user.webauthn_auth_state.is_some(),
            "sanity: state was pending"
        );

        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &credential)
                .await
                .unwrap(),
            "an assertion answering an expired ceremony must fail"
        );
    }

    #[tokio::test]
    async fn a_wrong_origin_assertion_is_rejected() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        // Cryptographically valid, but claims an origin the Webauthn instance
        // was never configured to accept.
        let credential = fake.authenticate(&rcr, "https://evil.example", RP_ID, 1);

        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &credential)
                .await
                .unwrap(),
            "an assertion claiming an unconfigured origin must be rejected"
        );
    }

    #[tokio::test]
    async fn a_wrong_rp_id_assertion_is_rejected() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        // Valid origin, but the authenticatorData's rpIdHash is computed over
        // a different RP id than the Webauthn instance is configured for.
        let credential = fake.authenticate(&rcr, ORIGIN, "not-example.com", 1);

        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &credential)
                .await
                .unwrap(),
            "an assertion hashed against the wrong RP id must be rejected"
        );
    }

    #[tokio::test]
    async fn sign_count_regression_is_rejected() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        // First, a legitimate authentication at counter 5.
        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        assert!(
            finish_authentication::<User, Passkey>(
                &repo,
                &webauthn,
                uid,
                &fake.authenticate(&rcr, ORIGIN, RP_ID, 5)
            )
            .await
            .unwrap()
        );

        // Now present a LOWER counter (3) in a fresh, otherwise-valid
        // ceremony — the clone-detection scenario: a cloned credential replaying
        // an earlier state.
        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        let regressed = fake.authenticate(&rcr, ORIGIN, RP_ID, 3);
        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &regressed)
                .await
                .unwrap(),
            "a lower sign count than what's stored must be rejected"
        );

        // The stored counter must still read 5 — the rejected attempt must
        // not have been persisted.
        let record = repo
            .query::<Passkey>()
            .filter(FieldRef::<Passkey, i64>::new("user_id").eq(uid))
            .first()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.sign_count, Some(5));
    }

    #[tokio::test]
    async fn sign_count_zero_does_not_reset_a_positive_stored_counter() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        assert!(
            finish_authentication::<User, Passkey>(
                &repo,
                &webauthn,
                uid,
                &fake.authenticate(&rcr, ORIGIN, RP_ID, 7)
            )
            .await
            .unwrap()
        );

        // A FRESH counter of 0 must not be accepted (and must not silently
        // reset the ratchet to 0, which would let a future replay of an
        // early, already-spent counter succeed again).
        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        let zeroed = fake.authenticate(&rcr, ORIGIN, RP_ID, 0);
        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &zeroed)
                .await
                .unwrap(),
            "a fresh counter of 0 must not override a stored positive counter"
        );

        let record = repo
            .query::<Passkey>()
            .filter(FieldRef::<Passkey, i64>::new("user_id").eq(uid))
            .first()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            record.sign_count,
            Some(7),
            "the stored counter must be unchanged by the rejected zero"
        );
    }

    #[tokio::test]
    async fn a_credential_already_registered_to_another_user_cannot_be_registered_again() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid_a = make_user(&repo).await;
        let mut params = std::collections::BTreeMap::new();
        params.insert("email".to_string(), "grace@example.com".to_string());
        let uid_b: User = repo
            .create_with::<User>(Changeset::new().cast(&params, User::EMAIL).put(
                User::PASSWORD_HASH,
                crate::hash_password("hunter2!!!!").unwrap(),
            ))
            .await
            .unwrap();
        let uid_b = uid_b.id;

        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid_a, &fake).await;

        // The SAME physical authenticator (same keypair/cred_id) attempts to
        // register to a DIFFERENT account.
        let ccr = begin_registration::<User, Passkey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid_b,
            "hunter2!!!!",
            "grace@example.com",
        )
        .await
        .unwrap();
        let credential = fake.register(&ccr, ORIGIN, RP_ID, 0);
        let result =
            finish_elevated::<User, Passkey>(&repo, &webauthn, uid_b, "stolen", &credential)
                .await
                .unwrap();
        assert!(
            result.is_none(),
            "a credential already bound to another account must be refused — folded into \
             the same `Ok(None)` a same-account duplicate produces (see \
             `duplicate_registration_to_self_and_to_another_account_are_indistinguishable`), \
             not surfaced as a distinguishable `422`"
        );

        // Only the original registration exists.
        let count = repo
            .query::<Passkey>()
            .filter(FieldRef::<Passkey, i64>::new("user_id").eq(uid_b))
            .count()
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn the_same_credential_cannot_register_twice_to_the_same_user() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        let ccr = begin_registration::<User, Passkey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid,
            "hunter2!!!!",
            "ada@example.com",
        )
        .await
        .unwrap();
        // The browser is TOLD to exclude it (this is the assertion that
        // would fail if `begin_registration` ever passed `None` instead of
        // the caller's live credential ids as the exclude set), but nothing
        // about the check itself is client-side: `webauthn-rs` enforces the
        // exclusion server-side too (see the module docs' "Credential id
        // uniqueness").
        assert!(
            ccr.public_key.exclude_credentials.is_some(),
            "exclude_credentials must be populated"
        );
        let credential = fake.register(&ccr, ORIGIN, RP_ID, 0);
        let result = finish_elevated::<User, Passkey>(&repo, &webauthn, uid, "dupe", &credential)
            .await
            .unwrap();
        assert!(
            result.is_none(),
            "re-registering the same device to the same account must be rejected"
        );
        let n = repo
            .query::<Passkey>()
            .filter(FieldRef::<Passkey, i64>::new("user_id").eq(uid))
            .count()
            .await
            .unwrap();
        assert_eq!(n, 1, "no duplicate row");
    }

    #[tokio::test]
    async fn duplicate_registration_to_self_and_to_another_account_are_indistinguishable() {
        // The HIGH-severity fix this module was missing: without it, a
        // same-account duplicate returns `Ok(None)` (rejected by
        // `webauthn-rs`'s own `exclude_credentials` enforcement, before any
        // insert is attempted) while a different-account duplicate returns
        // `Err(Error::Validation(_))` with a 422 status — a credential-
        // ownership oracle an attacker with their own account, its password,
        // and use of an authenticator could probe. Both must now produce the
        // exact same `Ok(None)`.
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid_a = make_user(&repo).await;
        let uid_b = make_named_user(&repo, "grace@example.com").await;
        let fake = FakeAuthenticator::new();
        register_for(&repo, &webauthn, uid_a, "ada@example.com", &fake).await;

        // (a) same account, registering the same device again.
        let ccr = begin_registration::<User, Passkey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid_a,
            "hunter2!!!!",
            "ada@example.com",
        )
        .await
        .unwrap();
        let self_result = finish_elevated::<User, Passkey>(
            &repo,
            &webauthn,
            uid_a,
            "d",
            &fake.register(&ccr, ORIGIN, RP_ID, 0),
        )
        .await;

        // (b) a different account, registering the same physical device.
        let ccr = begin_registration::<User, Passkey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid_b,
            "hunter2!!!!",
            "grace@example.com",
        )
        .await
        .unwrap();
        let other_result = finish_elevated::<User, Passkey>(
            &repo,
            &webauthn,
            uid_b,
            "d",
            &fake.register(&ccr, ORIGIN, RP_ID, 0),
        )
        .await;

        assert!(
            matches!(self_result, Ok(None)),
            "same-account duplicate: {self_result:?}"
        );
        assert!(
            matches!(other_result, Ok(None)),
            "other-account duplicate: {other_result:?}"
        );
        assert_eq!(
            format!("{self_result:?}"),
            format!("{other_result:?}"),
            "the two must be byte-identical or registration is an enumeration oracle"
        );
    }

    /// A [`PasskeyRecord`] model with a second `#[unique]` column beyond the
    /// required `credential_id` — the shape that makes `onrush_orm` unable to
    /// attribute a unique violation to one field, so the conflict reaches
    /// [`finish_registration`] as a raw `Error::Conflict` instead of the
    /// field-keyed validation error. Exists to pin down how wide the
    /// duplicate-credential fold-in is (see the test below).
    #[derive(Clone, toasty::Model, Resource)]
    struct QuirkPasskey {
        #[key]
        #[auto]
        id: i64,
        #[rush(private)]
        user_id: i64,
        #[unique]
        #[rush(private)]
        credential_id: String,
        #[rush(private)]
        credential_state: String,
        #[rush(private)]
        sign_count: Option<i64>,
        #[rush(private)]
        backup_eligible: Option<bool>,
        #[rush(private)]
        backup_state: Option<bool>,
        #[unique]
        nickname: String,
        #[rush(private)]
        created_at: i64,
        #[rush(private)]
        last_used_at: Option<i64>,
    }
    impl PasskeyRecord for QuirkPasskey {
        fn record_id(&self) -> i64 {
            self.id
        }
        fn user_id(&self) -> i64 {
            self.user_id
        }
        fn credential_id(&self) -> &str {
            &self.credential_id
        }
        fn credential_state(&self) -> &str {
            &self.credential_state
        }
        fn sign_count(&self) -> Option<i64> {
            self.sign_count
        }
        fn backup_eligible(&self) -> Option<bool> {
            self.backup_eligible
        }
        fn backup_state(&self) -> Option<bool> {
            self.backup_state
        }
        fn nickname(&self) -> &str {
            &self.nickname
        }
        fn created_at(&self) -> i64 {
            self.created_at
        }
        fn last_used_at(&self) -> Option<i64> {
            self.last_used_at
        }
    }

    #[tokio::test]
    async fn a_conflict_on_an_unrelated_unique_column_is_not_swallowed_as_a_duplicate() {
        // The risk a broad catch on this write path would create: a real
        // failure that is NOT a duplicate credential — here, a conflict on a
        // second unique column the app declared — being folded into the same
        // `Ok(None)` as "this device is already registered", i.e. reported to
        // the caller as an ordinary invalid ceremony. The caller must be able
        // to tell the two apart; only the duplicate-credential case may fold.
        let Some(repo) = crate::test_support::connect_i64(|| {
            Repo::builder()
                .register::<User>()
                .register::<QuirkPasskey>()
        })
        .await
        else {
            return;
        };
        crate::test_support::reset(&repo, &["quirk_passkeys", "users"]).await;
        let webauthn = webauthn();
        let uid_a = make_user(&repo).await;
        let uid_b = make_named_user(&repo, "grace@example.com").await;

        // Device 1 registers to A under the nickname "shared".
        let d1 = FakeAuthenticator::new();
        let ccr = begin_registration::<User, QuirkPasskey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid_a,
            "hunter2!!!!",
            "ada@example.com",
        )
        .await
        .unwrap();
        finish_elevated::<User, QuirkPasskey>(
            &repo,
            &webauthn,
            uid_a,
            "shared",
            &d1.register(&ccr, ORIGIN, RP_ID, 0),
        )
        .await
        .unwrap()
        .expect("first registration must succeed");

        // A DIFFERENT device registers to B, colliding only on the nickname.
        // That conflict is not a duplicate credential and must surface as the
        // `Err` it is — distinguishable from `Ok(None)` — not be swallowed.
        let d2 = FakeAuthenticator::new();
        let ccr = begin_registration::<User, QuirkPasskey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid_b,
            "hunter2!!!!",
            "grace@example.com",
        )
        .await
        .unwrap();
        let nickname_conflict = finish_elevated::<User, QuirkPasskey>(
            &repo,
            &webauthn,
            uid_b,
            "shared",
            &d2.register(&ccr, ORIGIN, RP_ID, 0),
        )
        .await;
        match nickname_conflict {
            Err(Error::Conflict(_)) => {}
            other => {
                panic!("a nickname-column conflict must surface as Err(Conflict), got: {other:?}")
            }
        }

        // The SAME device as A's, to B, under a fresh nickname: a genuine
        // duplicate credential. On this two-unique-column model it arrives as
        // the same raw `Error::Conflict` shape as the nickname collision —
        // the probe is what tells them apart — and must still fold to
        // `Ok(None)`, or the ownership oracle is back for this model shape.
        let ccr = begin_registration::<User, QuirkPasskey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid_b,
            "hunter2!!!!",
            "grace@example.com",
        )
        .await
        .unwrap();
        let credential_dupe = finish_elevated::<User, QuirkPasskey>(
            &repo,
            &webauthn,
            uid_b,
            "fresh-nickname",
            &d1.register(&ccr, ORIGIN, RP_ID, 0),
        )
        .await
        .unwrap();
        assert!(
            credential_dupe.is_none(),
            "a genuine duplicate credential must still fold to Ok(None)"
        );

        // B ended up with no rows in either failure mode.
        let rows = repo
            .query::<QuirkPasskey>()
            .filter(FieldRef::<QuirkPasskey, i64>::new("user_id").eq(uid_b))
            .count()
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }

    // --- Concurrency: file-backed SQLite, per the task brief --------------------
    //
    // In-memory SQLite gives each pooled connection its own database and hides
    // races entirely (see `mfa`'s own concurrency tests' doc). A file-backed
    // database is what makes two `Repo`s genuinely contend on the same row.

    struct FileDb {
        path: std::path::PathBuf,
        /// The first `repo()` call resets the shared tables on a server database.
        first: std::sync::atomic::AtomicBool,
    }
    impl FileDb {
        fn new(tag: &str) -> Self {
            let dir = onrush_test::unique_temp_dir(&format!("auth-passkey-{tag}"));
            std::fs::create_dir_all(&dir).unwrap();
            FileDb {
                path: dir.join("passkey.sqlite"),
                first: std::sync::atomic::AtomicBool::new(true),
            }
        }
        fn url(&self) -> String {
            format!("sqlite:{}", self.path.display())
        }
        async fn repo(&self) -> Option<Repo> {
            // On `TEST_DATABASE_URL` (PostgreSQL) the pools really contend on one row;
            // otherwise a file-backed SQLite database does the same job.
            let first = self.first.swap(false, std::sync::atomic::Ordering::SeqCst);
            crate::test_support::connect_shared_i64(
                || Repo::builder().register::<User>().register::<Passkey>(),
                &self.url(),
                first,
                &["passkeys", "users"],
            )
            .await
        }
    }
    impl Drop for FileDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.path.parent().unwrap());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_finishes_of_the_same_authentication_ceremony_only_one_wins() {
        // Asserts the end-to-end property — at most one of two racing
        // finishes reports success — NOT which mechanism enforces it. Two
        // independent guards each suffice here (the single-use ceremony
        // claim, and the optimistic `credential_state` write-back filter),
        // so this test stays green with either one removed; it is a tripwire
        // only for losing BOTH. The single-use claim's own tripwires are
        // `a_replayed_ceremony_state_claim_fails` and
        // `a_replayed_finish_authentication_request_fails` (a sequential
        // replay recomputes an identical `credential_state`, so the
        // write-back filter alone would wave it through).
        let file = FileDb::new("double-finish");
        let Some(repo_a) = file.repo().await else {
            return;
        };
        let Some(repo_b) = file.repo().await else {
            return;
        };
        let webauthn = webauthn();

        let uid = make_user(&repo_a).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo_a, &webauthn, uid, &fake).await;

        let rcr = begin_authentication::<User, Passkey>(&repo_a, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        let credential = fake.authenticate(&rcr, ORIGIN, RP_ID, 1);

        let (repo_a2, repo_b2) = (repo_a.clone(), repo_b.clone());
        let (webauthn_a, webauthn_b) = (webauthn.clone(), webauthn.clone());
        let (cred_a, cred_b) = (credential.clone(), credential.clone());
        let task_a = tokio::spawn(async move {
            finish_authentication::<User, Passkey>(&repo_a2, &webauthn_a, uid, &cred_a).await
        });
        let task_b = tokio::spawn(async move {
            finish_authentication::<User, Passkey>(&repo_b2, &webauthn_b, uid, &cred_b).await
        });
        let result_a = task_a.await.unwrap().unwrap();
        let result_b = task_b.await.unwrap().unwrap();

        let winners = [result_a, result_b].into_iter().filter(|&r| r).count();
        assert_eq!(winners, 1, "exactly one concurrent finish must win");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_removals_of_different_passkeys_never_both_win() {
        // The bug the module docs' "The last-factor race" describes, end to
        // end: an account with exactly two passkeys and no TOTP, two
        // concurrent "remove my other passkey" requests each targeting a
        // *different* row. A `has_confirmed_factor`-then-`destroy` pair would
        // let both win (each sees the other's row as the still-live
        // survivor); `remove_unless_last_factor` must not. 25 rounds, each
        // against a fresh account, on file-backed SQLite (in-memory hides the
        // race — see this module's own doc on why).
        const ROUNDS: i64 = 25;
        let file = FileDb::new("last-factor-race");
        let mut zeroed = 0;
        for round in 0..ROUNDS {
            let Some(repo) = file.repo().await else {
                return;
            };
            let uid = make_named_user(&repo, &format!("racer-{round}@example.com")).await;
            let a = seed_passkey(&repo, uid, &format!("race-a-{round}")).await;
            let b = seed_passkey(&repo, uid, &format!("race-b-{round}")).await;

            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
            let mut tasks = Vec::new();
            for target in [a.id, b.id] {
                let Some(repo) = file.repo().await else {
                    return;
                };
                let barrier = barrier.clone();
                tasks.push(tokio::spawn(async move {
                    barrier.wait().await;
                    remove_unless_last_factor::<User, Passkey>(&repo, uid, target)
                        .await
                        .unwrap()
                }));
            }
            for task in tasks {
                task.await.unwrap();
            }

            let survivors = repo
                .query::<Passkey>()
                .filter(FieldRef::<Passkey, i64>::new("user_id").eq(uid))
                .count()
                .await
                .unwrap();
            if survivors == 0 {
                zeroed += 1;
            }
        }
        assert_eq!(
            zeroed, 0,
            "two concurrent removals of two different passkeys must never both \
             succeed ({zeroed}/{ROUNDS} rounds left the account with zero factors)"
        );
    }

    // --- Adversarial tripwires ---------------------------------------------------
    //
    // Each of these is a removal-verified protection: the module's bar (see the
    // module docs) is that deleting the code path being tested makes the
    // corresponding test below fail. See the final report's removal table for
    // which line each one covers.

    // --- Does an assertion prove THIS user's possession? -------------------------

    #[tokio::test]
    async fn another_users_credential_cannot_elevate_this_session() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid_a = make_user(&repo).await;
        let uid_b = make_named_user(&repo, "mallory@example.com").await;
        let fake_a = FakeAuthenticator::new();
        let fake_b = FakeAuthenticator::new();
        register_for(&repo, &webauthn, uid_a, "ada@example.com", &fake_a).await;
        register_for(&repo, &webauthn, uid_b, "mallory@example.com", &fake_b).await;

        // Attacker holds B's (password-only) session; starts B's own challenge
        // and answers it with the credential registered to A.
        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid_b)
            .await
            .unwrap()
            .unwrap();
        let assertion = fake_a.authenticate(&rcr, ORIGIN, RP_ID, 1);
        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid_b, &assertion)
                .await
                .unwrap(),
            "user A's credential must never elevate user B's session"
        );
    }

    #[tokio::test]
    async fn a_planted_auth_state_cannot_borrow_another_users_credential() {
        // Neutralises the FIRST user-scoping binding (the per-user allow-list
        // baked into auth_state at begin_authentication) so that only the
        // SECOND binding — the (user_id, credential_id)-scoped PasskeyRecord
        // lookup in finish_authentication — is load bearing. The two cover
        // for each other; this and the test above must each independently
        // fail if either binding is removed.
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid_a = make_user(&repo).await;
        let uid_b = make_named_user(&repo, "mallory@example.com").await;
        let fake_a = FakeAuthenticator::new();
        register_for(&repo, &webauthn, uid_a, "ada@example.com", &fake_a).await;

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid_a)
            .await
            .unwrap()
            .unwrap();
        let assertion = fake_a.authenticate(&rcr, ORIGIN, RP_ID, 1);

        let a = repo.fetch::<User>(uid_a).await.unwrap().unwrap();
        let state = a.webauthn_auth_state.clone().unwrap();
        let exp = a.webauthn_auth_state_expires_at.unwrap();
        repo.update_with::<User>(
            uid_b,
            Changeset::new()
                .put(User::WEBAUTHN_AUTH_STATE_FIELD, state)
                .put(User::WEBAUTHN_AUTH_STATE_EXPIRES_AT_FIELD, exp),
        )
        .await
        .unwrap();

        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid_b, &assertion)
                .await
                .unwrap(),
            "an assertion webauthn-rs verified against ANOTHER user's credential must \
             not elevate this user"
        );
    }

    // --- The sign-count claim -----------------------------------------------------

    #[tokio::test]
    async fn a_counter_zero_authenticator_can_authenticate_repeatedly() {
        // The common real-world case (platform/synced authenticators report 0
        // forever). The spec says the regression check must never run for
        // these — three consecutive counter-0 authentications must all
        // succeed.
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        let record_id = register_passkey(&repo, &webauthn, uid, &fake).await;

        for attempt in 0..3 {
            let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
                .await
                .unwrap()
                .unwrap();
            let credential = fake.authenticate(&rcr, ORIGIN, RP_ID, 0);
            assert!(
                finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &credential)
                    .await
                    .unwrap(),
                "attempt {attempt}: a counter-less authenticator must keep working"
            );
        }
        let record = repo.fetch::<Passkey>(record_id).await.unwrap().unwrap();
        assert_eq!(record.sign_count, Some(0));
        assert!(record.last_used_at.is_some());
    }

    #[tokio::test]
    async fn the_credential_state_blob_not_the_sign_count_mirror_gates_the_ratchet() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        let record_id = register_passkey(&repo, &webauthn, uid, &fake).await;

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        assert!(
            finish_authentication::<User, Passkey>(
                &repo,
                &webauthn,
                uid,
                &fake.authenticate(&rcr, ORIGIN, RP_ID, 9)
            )
            .await
            .unwrap()
        );
        let record = repo.fetch::<Passkey>(record_id).await.unwrap().unwrap();
        assert_eq!(record.sign_count, Some(9), "mirror must have advanced");

        // Drive the auditable mirror backwards by hand (a hand-run migration,
        // an admin tool, a future bug). The enforcement must not care.
        repo.update_with::<Passkey>(record_id, Changeset::new().put(Passkey::SIGN_COUNT, 1i64))
            .await
            .unwrap();

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !finish_authentication::<User, Passkey>(
                &repo,
                &webauthn,
                uid,
                &fake.authenticate(&rcr, ORIGIN, RP_ID, 5)
            )
            .await
            .unwrap(),
            "the blob, not the mirror, must gate the ratchet"
        );

        // And a genuinely-advanced counter still works.
        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        assert!(
            finish_authentication::<User, Passkey>(
                &repo,
                &webauthn,
                uid,
                &fake.authenticate(&rcr, ORIGIN, RP_ID, 10)
            )
            .await
            .unwrap()
        );
        let record = repo.fetch::<Passkey>(record_id).await.unwrap().unwrap();
        assert_eq!(
            record.sign_count,
            Some(10),
            "mirror must be re-synced from the assertion, healing the drift"
        );
    }

    #[tokio::test]
    async fn credential_state_write_back_is_what_rejects_an_already_spent_counter() {
        // The direct removal test for `credential_state` write-back: without it
        // the stored blob stays at its registration-time 0 and ANY positive
        // counter, including one already spent, keeps passing.
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        for c in [4u32, 8] {
            let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
                .await
                .unwrap()
                .unwrap();
            assert!(
                finish_authentication::<User, Passkey>(
                    &repo,
                    &webauthn,
                    uid,
                    &fake.authenticate(&rcr, ORIGIN, RP_ID, c)
                )
                .await
                .unwrap()
            );
        }
        // 8 is now spent; re-presenting it in a FRESH ceremony must fail.
        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !finish_authentication::<User, Passkey>(
                &repo,
                &webauthn,
                uid,
                &fake.authenticate(&rcr, ORIGIN, RP_ID, 8)
            )
            .await
            .unwrap(),
            "an already-spent counter must not pass a fresh ceremony"
        );
    }

    // --- Ceremony state: cross-slot confusion, boundary expiry --------------------

    #[tokio::test]
    async fn registration_ceremony_state_cannot_answer_an_authentication_finish() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        // Start a registration ceremony, then move its state into the
        // AUTHENTICATION slot.
        let ccr = begin_registration::<User, Passkey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid,
            "hunter2!!!!",
            "ada@example.com",
        )
        .await
        .unwrap();
        let u = repo.fetch::<User>(uid).await.unwrap().unwrap();
        let reg_state = u.webauthn_reg_state.clone().unwrap();
        repo.update_with::<User>(
            uid,
            Changeset::new()
                .put(User::WEBAUTHN_AUTH_STATE_FIELD, reg_state)
                .put(
                    User::WEBAUTHN_AUTH_STATE_EXPIRES_AT_FIELD,
                    tokens::now_secs() + 300,
                ),
        )
        .await
        .unwrap();

        // Sign the registration ceremony's challenge as an ASSERTION: take a
        // real assertion challenge and swap in the registration challenge.
        let mut rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        // begin_authentication just overwrote the auth slot; put the reg state back.
        let u2 = repo.fetch::<User>(uid).await.unwrap().unwrap();
        let reg_state2 = u2.webauthn_reg_state.clone().unwrap();
        repo.update_with::<User>(
            uid,
            Changeset::new()
                .put(User::WEBAUTHN_AUTH_STATE_FIELD, reg_state2)
                .put(
                    User::WEBAUTHN_AUTH_STATE_EXPIRES_AT_FIELD,
                    tokens::now_secs() + 300,
                ),
        )
        .await
        .unwrap();
        rcr.public_key.challenge = ccr.public_key.challenge.clone();
        let assertion = fake.authenticate(&rcr, ORIGIN, RP_ID, 3);
        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &assertion)
                .await
                .unwrap(),
            "a registration ceremony state must not be usable as an authentication one"
        );
    }

    #[tokio::test]
    async fn authentication_ceremony_state_cannot_answer_a_registration_finish() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        let u = repo.fetch::<User>(uid).await.unwrap().unwrap();
        let auth_state = u.webauthn_auth_state.clone().unwrap();
        repo.update_with::<User>(
            uid,
            Changeset::new()
                .put(User::WEBAUTHN_REG_STATE_FIELD, auth_state.clone())
                .put(
                    User::WEBAUTHN_REG_STATE_EXPIRES_AT_FIELD,
                    tokens::now_secs() + 300,
                ),
        )
        .await
        .unwrap();

        let other = FakeAuthenticator::new();
        let mut ccr = begin_registration::<User, Passkey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid,
            "hunter2!!!!",
            "ada@example.com",
        )
        .await
        .unwrap();
        // begin_registration just overwrote the reg slot; put the auth state back.
        let u2 = repo.fetch::<User>(uid).await.unwrap().unwrap();
        let auth_state2 = u2
            .webauthn_auth_state
            .clone()
            .unwrap_or_else(|| auth_state.clone());
        repo.update_with::<User>(
            uid,
            Changeset::new()
                .put(User::WEBAUTHN_REG_STATE_FIELD, auth_state2)
                .put(
                    User::WEBAUTHN_REG_STATE_EXPIRES_AT_FIELD,
                    tokens::now_secs() + 300,
                ),
        )
        .await
        .unwrap();
        ccr.public_key.challenge = rcr.public_key.challenge.clone();
        let credential = other.register(&ccr, ORIGIN, RP_ID, 0);
        assert!(
            finish_elevated::<User, Passkey>(&repo, &webauthn, uid, "x", &credential)
                .await
                .unwrap()
                .is_none(),
            "an authentication ceremony state must not be usable as a registration one"
        );
    }

    #[tokio::test]
    async fn authentication_ceremony_expiry_is_rejected_at_exactly_the_boundary() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        let credential = fake.authenticate(&rcr, ORIGIN, RP_ID, 1);
        repo.update_with::<User>(
            uid,
            Changeset::new().put(
                User::WEBAUTHN_AUTH_STATE_EXPIRES_AT_FIELD,
                tokens::now_secs(),
            ),
        )
        .await
        .unwrap();
        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &credential)
                .await
                .unwrap(),
            "expires_at == now must be treated as expired (>=, not >)"
        );
    }

    #[tokio::test]
    async fn authentication_state_without_an_expiry_fails_closed() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await;

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        let credential = fake.authenticate(&rcr, ORIGIN, RP_ID, 1);
        repo.update_with::<User>(
            uid,
            Changeset::new().put(User::WEBAUTHN_AUTH_STATE_EXPIRES_AT_FIELD, None::<i64>),
        )
        .await
        .unwrap();
        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &credential)
                .await
                .unwrap(),
            "a NULL expiry must fail closed, not open"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_finishes_of_the_same_registration_ceremony_only_one_wins() {
        let file = FileDb::new("double-register");
        let Some(repo_a) = file.repo().await else {
            return;
        };
        let Some(repo_b) = file.repo().await else {
            return;
        };
        let webauthn = webauthn();
        let uid = make_user(&repo_a).await;
        let fake = FakeAuthenticator::new();

        let ccr = begin_registration::<User, Passkey>(
            &repo_a,
            SECRET_KEY_BASE,
            &webauthn,
            uid,
            "hunter2!!!!",
            "ada@example.com",
        )
        .await
        .unwrap();
        let credential = fake.register(&ccr, ORIGIN, RP_ID, 0);

        let (r1, r2) = (repo_a.clone(), repo_b.clone());
        let (w1, w2) = (webauthn.clone(), webauthn.clone());
        let (c1, c2) = (credential.clone(), credential.clone());
        let t1 = tokio::spawn(async move {
            finish_elevated::<User, Passkey>(&r1, &w1, uid, "k1", &c1).await
        });
        let t2 = tokio::spawn(async move {
            finish_elevated::<User, Passkey>(&r2, &w2, uid, "k2", &c2).await
        });
        let o1 = t1.await.unwrap();
        let o2 = t2.await.unwrap();
        let winners = [&o1, &o2]
            .into_iter()
            .filter(|r| matches!(r, Ok(Some(_))))
            .count();
        let rows = repo_a
            .query::<Passkey>()
            .filter(FieldRef::<Passkey, i64>::new("user_id").eq(uid))
            .count()
            .await
            .unwrap();
        assert_eq!(
            winners, 1,
            "exactly one registration finish must win: {o1:?} {o2:?}"
        );
        assert_eq!(rows, 1, "exactly one PasskeyRecord must exist");
    }

    #[tokio::test]
    async fn a_second_device_cannot_answer_the_same_registration_ceremony() {
        // What the registration single-use claim (distinct from the
        // credential_id uniqueness constraint) is actually for: one
        // password-authenticated begin_registration must mint at most one
        // credential, not one per device that can reach the challenge. Using
        // two DIFFERENT authenticators (two different credential ids) is
        // what isolates this from `#[unique] credential_id`, which would
        // mask the single-use claim's removal if both attempts used the same
        // device (see `concurrent_finishes_of_the_same_registration_ceremony_only_one_wins`,
        // which does reuse one device and so does not by itself catch this).
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let ccr = begin_registration::<User, Passkey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid,
            "hunter2!!!!",
            "ada@example.com",
        )
        .await
        .unwrap();
        let d1 = FakeAuthenticator::new();
        let d2 = FakeAuthenticator::new();
        assert!(
            finish_elevated::<User, Passkey>(
                &repo,
                &webauthn,
                uid,
                "d1",
                &d1.register(&ccr, ORIGIN, RP_ID, 0)
            )
            .await
            .unwrap()
            .is_some()
        );
        let second = finish_elevated::<User, Passkey>(
            &repo,
            &webauthn,
            uid,
            "d2",
            &d2.register(&ccr, ORIGIN, RP_ID, 0),
        )
        .await
        .unwrap();
        assert!(
            second.is_none(),
            "a second device must not answer a spent registration ceremony"
        );
        let n = repo
            .query::<Passkey>()
            .filter(FieldRef::<Passkey, i64>::new("user_id").eq(uid))
            .count()
            .await
            .unwrap();
        assert_eq!(n, 1, "exactly one credential per registration ceremony");
    }

    // --- The cross-factor gate: exact divergences from a bare row count ----------

    #[tokio::test]
    async fn a_passkey_mid_registration_is_not_a_confirmed_factor() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        begin_registration::<User, Passkey>(
            &repo,
            SECRET_KEY_BASE,
            &webauthn,
            uid,
            "hunter2!!!!",
            "ada@example.com",
        )
        .await
        .unwrap();
        assert!(
            !has_confirmed_factor::<Passkey>(&repo, uid, false, None)
                .await
                .unwrap(),
            "an in-flight registration must not count as a confirmed factor"
        );
        assert!(
            has_confirmed_factor::<Passkey>(&repo, uid, true, None)
                .await
                .unwrap(),
            "TOTP-confirmed + passkey mid-registration is still 'has a factor'"
        );
    }

    #[tokio::test]
    async fn a_corrupt_passkey_still_counts_as_a_confirmed_factor_but_cannot_answer_a_challenge() {
        // Divergence: has_confirmed_factor counts rows; begin_authentication
        // counts DESERIALIZABLE rows. A user in this state is gated out of
        // enrollment (correctly cautious) while having no way to elevate — a
        // lockout, not a bypass.
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        repo.create_with::<Passkey>(
            Changeset::new()
                .put(Passkey::USER_ID, uid)
                .put(Passkey::CREDENTIAL_ID, "cid")
                .put(Passkey::CREDENTIAL_STATE, "{ not json }")
                .put(Passkey::NICKNAME, "broken")
                .put(Passkey::CREATED_AT, 0i64),
        )
        .await
        .unwrap();
        assert!(
            has_confirmed_factor::<Passkey>(&repo, uid, false, None)
                .await
                .unwrap(),
            "the gate says this account has a factor"
        );
        assert!(
            begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
                .await
                .unwrap()
                .is_none(),
            "...but no challenge can be issued: lockout, not a bypass"
        );
    }

    // --- Registration: RP id/origin source, UV downgrade --------------------------

    #[tokio::test]
    async fn rp_id_and_origin_come_only_from_configuration() {
        // There is no builder path that widens the origin from a request; the
        // two dangerous widenings both default off and are not reachable from
        // build_webauthn.
        let w = build_webauthn(RP_ID, &Url::parse(ORIGIN).unwrap(), "Test App").unwrap();
        let debugged = format!("{w:?}");
        assert!(
            debugged.contains("allow_subdomains_origin: false"),
            "{debugged}"
        );
        assert!(debugged.contains("allow_any_port: false"), "{debugged}");
        // rp_id must be a suffix of the origin, enforced at construction.
        assert!(build_webauthn("evil.example", &Url::parse(ORIGIN).unwrap(), "x").is_err());
    }

    #[tokio::test]
    async fn a_device_that_registered_with_uv_cannot_downgrade_to_presence_only_authentication() {
        let Some(repo) = repo().await else { return };
        let webauthn = webauthn();
        let uid = make_user(&repo).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&repo, &webauthn, uid, &fake).await; // registers with UP|UV

        let rcr = begin_authentication::<User, Passkey>(&repo, &webauthn, uid)
            .await
            .unwrap()
            .unwrap();
        // 0x01 == FLAG_UP alone: presence asserted, verification not.
        let presence_only = fake.authenticate_with_flags(&rcr, ORIGIN, RP_ID, 1, 0x01);
        assert!(
            !finish_authentication::<User, Passkey>(&repo, &webauthn, uid, &presence_only)
                .await
                .unwrap(),
            "a UV-capable device must not be able to answer with presence only"
        );
    }

    // --- K8: passkeys over a `Uuid`-keyed user and passkey table ---------------------------------

    mod uuid_passkeys {
        use super::fake_authenticator::FakeAuthenticator;
        use super::*;
        use onrush_orm::uuid::Uuid;

        #[derive(Clone, toasty::Model, Resource)]
        #[table = "k8_pk_users"]
        struct UUser {
            #[key]
            #[auto]
            id: Uuid,
            #[unique]
            #[rush(required)]
            email: String,
            #[rush(private)]
            password_hash: String,
            #[rush(private)]
            auth_version: Option<i64>,
            #[rush(private)]
            webauthn_reg_state: Option<String>,
            #[rush(private)]
            webauthn_reg_state_expires_at: Option<i64>,
            #[rush(private)]
            webauthn_auth_state: Option<String>,
            #[rush(private)]
            webauthn_auth_state_expires_at: Option<i64>,
            #[rush(private)]
            totp_secret_encrypted: Option<String>,
            #[rush(private)]
            totp_pending_secret_encrypted: Option<String>,
            #[rush(private)]
            totp_verified_at: Option<i64>,
            #[rush(private)]
            totp_last_used_step: Option<i64>,
        }
        impl crate::AuthUser for UUser {
            fn password_hash(&self) -> &str {
                &self.password_hash
            }
            fn auth_version(&self) -> i64 {
                self.auth_version.unwrap_or(0)
            }
        }
        impl MfaUser for UUser {}
        impl crate::mfa::TotpUser for UUser {
            fn totp_secret_encrypted(&self) -> Option<&str> {
                self.totp_secret_encrypted.as_deref()
            }
            fn totp_pending_secret_encrypted(&self) -> Option<&str> {
                self.totp_pending_secret_encrypted.as_deref()
            }
            fn totp_verified_at(&self) -> Option<i64> {
                self.totp_verified_at
            }
            fn totp_last_used_step(&self) -> Option<i64> {
                self.totp_last_used_step
            }
        }
        impl WebauthnUser for UUser {
            fn webauthn_reg_state(&self) -> Option<&str> {
                self.webauthn_reg_state.as_deref()
            }
            fn webauthn_reg_state_expires_at(&self) -> Option<i64> {
                self.webauthn_reg_state_expires_at
            }
            fn webauthn_auth_state(&self) -> Option<&str> {
                self.webauthn_auth_state.as_deref()
            }
            fn webauthn_auth_state_expires_at(&self) -> Option<i64> {
                self.webauthn_auth_state_expires_at
            }
        }

        #[derive(Clone, toasty::Model, Resource)]
        #[table = "k8_pk_passkeys"]
        struct UPasskey {
            #[key]
            #[auto]
            id: Uuid,
            #[rush(private)]
            user_id: Uuid,
            #[unique]
            #[rush(private)]
            credential_id: String,
            #[rush(private)]
            credential_state: String,
            #[rush(private)]
            sign_count: Option<i64>,
            #[rush(private)]
            backup_eligible: Option<bool>,
            #[rush(private)]
            backup_state: Option<bool>,
            nickname: String,
            #[rush(private)]
            created_at: i64,
            #[rush(private)]
            last_used_at: Option<i64>,
        }
        impl PasskeyRecord for UPasskey {
            fn record_id(&self) -> Uuid {
                self.id
            }
            fn user_id(&self) -> Uuid {
                self.user_id
            }
            fn credential_id(&self) -> &str {
                &self.credential_id
            }
            fn credential_state(&self) -> &str {
                &self.credential_state
            }
            fn sign_count(&self) -> Option<i64> {
                self.sign_count
            }
            fn backup_eligible(&self) -> Option<bool> {
                self.backup_eligible
            }
            fn backup_state(&self) -> Option<bool> {
                self.backup_state
            }
            fn nickname(&self) -> &str {
                &self.nickname
            }
            fn created_at(&self) -> i64 {
                self.created_at
            }
            fn last_used_at(&self) -> Option<i64> {
                self.last_used_at
            }
        }

        async fn repo() -> Option<Repo> {
            let repo = crate::test_support::connect_uuid(|| {
                Repo::builder().register::<UUser>().register::<UPasskey>()
            })
            .await?;
            crate::test_support::reset(&repo, &["k8_pk_passkeys", "k8_pk_users"]).await;
            Some(repo)
        }

        async fn make_user(repo: &Repo, email: &str) -> Uuid {
            let user: UUser = repo
                .create_with::<UUser>(Changeset::new().put(UUser::EMAIL, email).put(
                    UUser::PASSWORD_HASH,
                    crate::hash_password("hunter2!!!!").unwrap(),
                ))
                .await
                .unwrap();
            user.id
        }

        async fn register(
            repo: &Repo,
            webauthn: &Webauthn,
            uid: Uuid,
            fake: &FakeAuthenticator,
        ) -> Uuid {
            let ccr = begin_registration::<UUser, UPasskey>(
                repo,
                SECRET_KEY_BASE,
                webauthn,
                uid,
                "hunter2!!!!",
                "ada@example.com",
            )
            .await
            .unwrap();
            let credential = fake.register(&ccr, ORIGIN, RP_ID, 0);
            finish_elevated::<UUser, UPasskey>(repo, webauthn, uid, "key", &credential)
                .await
                .unwrap()
                .expect("registration must succeed")
        }

        async fn seed(repo: &Repo, user_id: Uuid, credential_id: &str) -> UPasskey {
            repo.create_with::<UPasskey>(
                Changeset::new()
                    .put(UPasskey::USER_ID, user_id)
                    .put(UPasskey::CREDENTIAL_ID, credential_id)
                    .put(UPasskey::CREDENTIAL_STATE, "{}")
                    .put(UPasskey::NICKNAME, "k")
                    .put(UPasskey::CREATED_AT, tokens::now_secs()),
            )
            .await
            .unwrap()
        }

        /// Set the TOTP state of `uid`: confirmed (`Some`) or off (`None`).
        async fn set_totp(repo: &Repo, uid: Uuid, verified_at: Option<i64>) {
            repo.update_with::<UUser>(
                uid,
                Changeset::new()
                    .put(
                        UUser::TOTP_SECRET_ENCRYPTED,
                        verified_at.map(|_| "sealed".to_string()),
                    )
                    .put(UUser::TOTP_VERIFIED_AT, verified_at),
            )
            .await
            .unwrap();
        }

        async fn confirm_totp(repo: &Repo, uid: Uuid) {
            set_totp(repo, uid, Some(1)).await;
        }

        async fn clear_totp(repo: &Repo, uid: Uuid) {
            set_totp(repo, uid, None).await;
        }

        #[test]
        fn a_uuid_handle_hashes_the_16_raw_bytes_and_never_collides_with_an_integer() {
            let id: Uuid = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60".parse().unwrap();
            // Recomputed independently of `webauthn_user_handle`.
            let mut mac = HmacSha256::new_from_slice(SECRET_KEY_BASE.as_bytes()).unwrap();
            mac.update(USER_HANDLE_DOMAIN);
            mac.update(id.as_bytes());
            let digest = mac.finalize().into_bytes();
            let mut expected = [0u8; 16];
            expected.copy_from_slice(&digest[..16]);
            assert_eq!(
                webauthn_user_handle(SECRET_KEY_BASE, id),
                Uuid::from_bytes(expected)
            );
            // Stable, secret-dependent, and distinct per user and per kind.
            assert_eq!(
                webauthn_user_handle(SECRET_KEY_BASE, id),
                webauthn_user_handle(SECRET_KEY_BASE, id)
            );
            assert_ne!(
                webauthn_user_handle(SECRET_KEY_BASE, id),
                webauthn_user_handle("another-secret-key-base", id)
            );
            assert_ne!(
                webauthn_user_handle(SECRET_KEY_BASE, id),
                webauthn_user_handle(SECRET_KEY_BASE, Uuid::now_v7())
            );
            assert_ne!(
                webauthn_user_handle(SECRET_KEY_BASE, id),
                webauthn_user_handle(SECRET_KEY_BASE, 42)
            );
        }

        #[tokio::test]
        async fn register_then_authenticate_round_trip_over_a_uuid_user() {
            let Some(repo) = repo().await else { return };
            let webauthn = webauthn();
            let uid = make_user(&repo, "ada@example.com").await;
            let fake = FakeAuthenticator::new();
            let record_id = register(&repo, &webauthn, uid, &fake).await;

            let record = repo.fetch::<UPasskey>(record_id).await.unwrap().unwrap();
            assert_eq!(record.user_id, uid);

            let rcr = begin_authentication::<UUser, UPasskey>(&repo, &webauthn, uid)
                .await
                .unwrap()
                .expect("a registered passkey must produce a challenge");
            let credential = fake.authenticate(&rcr, ORIGIN, RP_ID, 1);
            assert!(
                finish_authentication::<UUser, UPasskey>(&repo, &webauthn, uid, &credential)
                    .await
                    .unwrap()
            );
            // Single use: the replay of the same ceremony fails.
            assert!(
                !finish_authentication::<UUser, UPasskey>(&repo, &webauthn, uid, &credential)
                    .await
                    .unwrap()
            );
            let record = repo.fetch::<UPasskey>(record_id).await.unwrap().unwrap();
            assert_eq!(record.sign_count, Some(1));
        }

        #[tokio::test]
        async fn another_uuid_users_credential_cannot_answer_for_this_user() {
            let Some(repo) = repo().await else { return };
            let webauthn = webauthn();
            let ada = make_user(&repo, "ada@example.com").await;
            let bob = make_user(&repo, "bob@example.com").await;
            let ada_key = FakeAuthenticator::new();
            register(&repo, &webauthn, ada, &ada_key).await;

            // Bob has no passkey: no challenge, and Ada's assertion does not finish Bob's.
            assert!(
                begin_authentication::<UUser, UPasskey>(&repo, &webauthn, bob)
                    .await
                    .unwrap()
                    .is_none()
            );
            let rcr = begin_authentication::<UUser, UPasskey>(&repo, &webauthn, ada)
                .await
                .unwrap()
                .unwrap();
            let credential = ada_key.authenticate(&rcr, ORIGIN, RP_ID, 1);
            assert!(
                !finish_authentication::<UUser, UPasskey>(&repo, &webauthn, bob, &credential)
                    .await
                    .unwrap()
            );
            // A uuid that names nobody folds into the same `false`.
            assert!(
                !finish_authentication::<UUser, UPasskey>(
                    &repo,
                    &webauthn,
                    Uuid::now_v7(),
                    &credential
                )
                .await
                .unwrap()
            );
            // A vanished user on registration is the documented 404.
            let err = begin_registration::<UUser, UPasskey>(
                &repo,
                SECRET_KEY_BASE,
                &webauthn,
                Uuid::now_v7(),
                "hunter2!!!!",
                "ghost@example.com",
            )
            .await
            .unwrap_err();
            assert_eq!(err.status_code(), 404);
        }

        #[tokio::test]
        async fn remove_unless_last_factor_is_typed_scoped_and_refuses_the_last_uuid_passkey() {
            let Some(repo) = repo().await else { return };
            let ada = make_user(&repo, "ada@example.com").await;
            let bob = make_user(&repo, "bob@example.com").await;
            let first = seed(&repo, ada, "cred-a1").await;
            let second = seed(&repo, ada, "cred-a2").await;
            let bobs = seed(&repo, bob, "cred-b1").await;
            // Bob has a sibling, so the last-factor guard would NOT refuse: only the owner
            // filter stands between Ada and his row.
            let bobs2 = seed(&repo, bob, "cred-b2").await;

            // Not Ada's to remove, with or without TOTP on her account.
            for totp_confirmed in [false, true] {
                if totp_confirmed {
                    confirm_totp(&repo, ada).await;
                }
                assert!(
                    !remove_unless_last_factor::<UUser, UPasskey>(&repo, ada, bobs.id)
                        .await
                        .unwrap()
                );
                assert!(repo.fetch::<UPasskey>(bobs.id).await.unwrap().is_some());
                assert!(repo.fetch::<UPasskey>(bobs2.id).await.unwrap().is_some());
            }
            clear_totp(&repo, ada).await;
            // A missing uuid reads the same.
            assert!(
                !remove_unless_last_factor::<UUser, UPasskey>(&repo, ada, Uuid::now_v7())
                    .await
                    .unwrap()
            );

            // The post-removal question, then the removal, then the refusal of the last one.
            assert!(
                has_confirmed_factor::<UPasskey>(&repo, ada, false, Some(first.id))
                    .await
                    .unwrap()
            );
            assert!(
                remove_unless_last_factor::<UUser, UPasskey>(&repo, ada, first.id)
                    .await
                    .unwrap()
            );
            assert!(
                !has_confirmed_factor::<UPasskey>(&repo, ada, false, Some(second.id))
                    .await
                    .unwrap()
            );
            assert!(
                !remove_unless_last_factor::<UUser, UPasskey>(&repo, ada, second.id)
                    .await
                    .unwrap(),
                "the last factor must not be removable"
            );
            assert!(repo.fetch::<UPasskey>(second.id).await.unwrap().is_some());
            // With TOTP confirmed on the locked row, the last passkey may go.
            confirm_totp(&repo, ada).await;
            assert!(
                remove_unless_last_factor::<UUser, UPasskey>(&repo, ada, second.id)
                    .await
                    .unwrap()
            );
            // Bob's passkey was never touched, and the predicate is scoped to its owner.
            assert!(
                has_confirmed_factor::<UPasskey>(&repo, bob, false, None)
                    .await
                    .unwrap()
            );
            assert!(
                !has_confirmed_factor::<UPasskey>(&repo, ada, false, None)
                    .await
                    .unwrap()
            );
        }

        // --- Concurrency over uuid keys: file-backed SQLite (or PostgreSQL) -------------
        //
        // The twins of the i64 races above. Those return early on SQLite (an i64-keyed
        // model set is refused there), so these are what runs the races in the normal
        // SQLite test job. In-memory SQLite hides races: each pooled connection is its own
        // empty database.

        struct UuidFileDb {
            path: std::path::PathBuf,
            first: std::sync::atomic::AtomicBool,
        }
        impl UuidFileDb {
            fn new(tag: &str) -> Self {
                let dir = onrush_test::unique_temp_dir(&format!("auth-passkey-uuid-{tag}"));
                std::fs::create_dir_all(&dir).unwrap();
                UuidFileDb {
                    path: dir.join("passkey.sqlite"),
                    first: std::sync::atomic::AtomicBool::new(true),
                }
            }
            async fn repo(&self) -> Repo {
                let first = self.first.swap(false, std::sync::atomic::Ordering::SeqCst);
                crate::test_support::connect_shared_uuid(
                    || Repo::builder().register::<UUser>().register::<UPasskey>(),
                    &format!("sqlite:{}", self.path.display()),
                    first,
                    &["k8_pk_passkeys", "k8_pk_users"],
                )
                .await
                .expect("a uuid-keyed model set connects on every backend")
            }
        }
        impl Drop for UuidFileDb {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(self.path.parent().unwrap());
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn concurrent_finishes_of_the_same_authentication_ceremony_only_one_wins() {
            let file = UuidFileDb::new("double-finish");
            let repo_a = file.repo().await;
            let repo_b = file.repo().await;
            let webauthn = webauthn();
            let uid = make_user(&repo_a, "ada@example.com").await;
            let fake = FakeAuthenticator::new();
            register(&repo_a, &webauthn, uid, &fake).await;

            let rcr = begin_authentication::<UUser, UPasskey>(&repo_a, &webauthn, uid)
                .await
                .unwrap()
                .unwrap();
            let credential = fake.authenticate(&rcr, ORIGIN, RP_ID, 1);

            let (repo_a2, repo_b2) = (repo_a.clone(), repo_b.clone());
            let (webauthn_a, webauthn_b) = (webauthn.clone(), webauthn.clone());
            let (cred_a, cred_b) = (credential.clone(), credential.clone());
            let task_a = tokio::spawn(async move {
                finish_authentication::<UUser, UPasskey>(&repo_a2, &webauthn_a, uid, &cred_a).await
            });
            let task_b = tokio::spawn(async move {
                finish_authentication::<UUser, UPasskey>(&repo_b2, &webauthn_b, uid, &cred_b).await
            });
            let result_a = task_a.await.unwrap().unwrap();
            let result_b = task_b.await.unwrap().unwrap();

            let winners = [result_a, result_b].into_iter().filter(|&r| r).count();
            assert_eq!(winners, 1, "exactly one concurrent finish must win");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn concurrent_finishes_of_the_same_registration_ceremony_only_one_wins() {
            let file = UuidFileDb::new("double-register");
            let repo_a = file.repo().await;
            let repo_b = file.repo().await;
            let webauthn = webauthn();
            let uid = make_user(&repo_a, "ada@example.com").await;
            let fake = FakeAuthenticator::new();

            let ccr = begin_registration::<UUser, UPasskey>(
                &repo_a,
                SECRET_KEY_BASE,
                &webauthn,
                uid,
                "hunter2!!!!",
                "ada@example.com",
            )
            .await
            .unwrap();
            let credential = fake.register(&ccr, ORIGIN, RP_ID, 0);

            let (r1, r2) = (repo_a.clone(), repo_b.clone());
            let (w1, w2) = (webauthn.clone(), webauthn.clone());
            let (c1, c2) = (credential.clone(), credential.clone());
            let t1 = tokio::spawn(async move {
                finish_elevated::<UUser, UPasskey>(&r1, &w1, uid, "k1", &c1).await
            });
            let t2 = tokio::spawn(async move {
                finish_elevated::<UUser, UPasskey>(&r2, &w2, uid, "k2", &c2).await
            });
            let o1 = t1.await.unwrap();
            let o2 = t2.await.unwrap();
            let winners = [&o1, &o2]
                .into_iter()
                .filter(|r| matches!(r, Ok(Some(_))))
                .count();
            let rows = repo_a
                .query::<UPasskey>()
                .filter(FieldRef::<UPasskey, Uuid>::new("user_id").eq(uid))
                .count()
                .await
                .unwrap();
            assert_eq!(
                winners, 1,
                "exactly one registration finish must win: {o1:?} {o2:?}"
            );
            assert_eq!(rows, 1, "exactly one passkey record must exist");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn concurrent_removals_of_different_passkeys_never_both_win() {
            // Two passkeys, no TOTP, two concurrent "remove the other one" requests: a
            // check-then-destroy pair would let both win. 25 rounds, each on a fresh account.
            const ROUNDS: usize = 25;
            let file = UuidFileDb::new("last-factor-race");
            let mut zeroed = 0;
            for round in 0..ROUNDS {
                let repo = file.repo().await;
                let uid = make_user(&repo, &format!("racer-{round}@example.com")).await;
                let a = seed(&repo, uid, &format!("race-a-{round}")).await;
                let b = seed(&repo, uid, &format!("race-b-{round}")).await;

                let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
                let mut tasks = Vec::new();
                for target in [a.id, b.id] {
                    let repo = file.repo().await;
                    let barrier = barrier.clone();
                    tasks.push(tokio::spawn(async move {
                        barrier.wait().await;
                        remove_unless_last_factor::<UUser, UPasskey>(&repo, uid, target)
                            .await
                            .unwrap()
                    }));
                }
                for task in tasks {
                    task.await.unwrap();
                }

                let survivors = repo
                    .query::<UPasskey>()
                    .filter(FieldRef::<UPasskey, Uuid>::new("user_id").eq(uid))
                    .count()
                    .await
                    .unwrap();
                if survivors == 0 {
                    zeroed += 1;
                }
            }
            assert_eq!(
                zeroed, 0,
                "two concurrent removals of two different passkeys must never both \
                 succeed ({zeroed}/{ROUNDS} rounds left the account with zero factors)"
            );
        }
    }

    // --- Overridden column consts: every library read, write and filter goes through them ---

    mod renamed_columns {
        use super::fake_authenticator::FakeAuthenticator;
        use super::*;

        #[derive(Clone, toasty::Model, Resource)]
        #[table = "rn_pk_users"]
        struct RUser {
            #[key]
            #[auto]
            id: i64,
            #[unique]
            #[rush(required)]
            email: String,
            #[rush(private)]
            password_hash: String,
            #[rush(private)]
            auth_version: Option<i64>,
            #[rush(private)]
            wa_reg: Option<String>,
            #[rush(private)]
            wa_reg_until: Option<i64>,
            #[rush(private)]
            wa_auth: Option<String>,
            #[rush(private)]
            wa_auth_until: Option<i64>,
            #[rush(private)]
            otp_secret: Option<String>,
            #[rush(private)]
            otp_pending: Option<String>,
            #[rush(private)]
            otp_verified: Option<i64>,
            #[rush(private)]
            otp_step: Option<i64>,
        }
        impl crate::AuthUser for RUser {
            fn password_hash(&self) -> &str {
                &self.password_hash
            }
            fn auth_version(&self) -> i64 {
                self.auth_version.unwrap_or(0)
            }
        }
        impl MfaUser for RUser {}
        impl crate::mfa::TotpUser for RUser {
            const TOTP_SECRET_FIELD: FieldRef<Self, Option<String>> = FieldRef::new("otp_secret");
            const TOTP_PENDING_SECRET_FIELD: FieldRef<Self, Option<String>> =
                FieldRef::new("otp_pending");
            const TOTP_VERIFIED_AT_FIELD: FieldRef<Self, Option<i64>> =
                FieldRef::new("otp_verified");
            const TOTP_LAST_USED_STEP_FIELD: FieldRef<Self, Option<i64>> =
                FieldRef::new("otp_step");
            fn totp_secret_encrypted(&self) -> Option<&str> {
                self.otp_secret.as_deref()
            }
            fn totp_pending_secret_encrypted(&self) -> Option<&str> {
                self.otp_pending.as_deref()
            }
            fn totp_verified_at(&self) -> Option<i64> {
                self.otp_verified
            }
            fn totp_last_used_step(&self) -> Option<i64> {
                self.otp_step
            }
        }
        impl WebauthnUser for RUser {
            const WEBAUTHN_REG_STATE_FIELD: FieldRef<Self, Option<String>> =
                FieldRef::new("wa_reg");
            const WEBAUTHN_REG_STATE_EXPIRES_AT_FIELD: FieldRef<Self, Option<i64>> =
                FieldRef::new("wa_reg_until");
            const WEBAUTHN_AUTH_STATE_FIELD: FieldRef<Self, Option<String>> =
                FieldRef::new("wa_auth");
            const WEBAUTHN_AUTH_STATE_EXPIRES_AT_FIELD: FieldRef<Self, Option<i64>> =
                FieldRef::new("wa_auth_until");
            fn webauthn_reg_state(&self) -> Option<&str> {
                self.wa_reg.as_deref()
            }
            fn webauthn_reg_state_expires_at(&self) -> Option<i64> {
                self.wa_reg_until
            }
            fn webauthn_auth_state(&self) -> Option<&str> {
                self.wa_auth.as_deref()
            }
            fn webauthn_auth_state_expires_at(&self) -> Option<i64> {
                self.wa_auth_until
            }
        }

        #[derive(Clone, toasty::Model, Resource)]
        #[table = "rn_pk_keys"]
        struct RKey {
            #[key]
            #[auto]
            id: i64,
            #[rush(private)]
            owner: i64,
            #[unique]
            #[rush(private)]
            cred: String,
            #[rush(private)]
            blob: String,
            #[rush(private)]
            counter: Option<i64>,
            #[rush(private)]
            be: Option<bool>,
            #[rush(private)]
            bs: Option<bool>,
            label: String,
            #[rush(private)]
            made_at: i64,
            #[rush(private)]
            seen_at: Option<i64>,
        }
        impl PasskeyRecord for RKey {
            const USER_ID_FIELD: FieldRef<Self, i64> = FieldRef::new("owner");
            const CREDENTIAL_ID_FIELD: FieldRef<Self, String> = FieldRef::new("cred");
            const CREDENTIAL_STATE_FIELD: FieldRef<Self, String> = FieldRef::new("blob");
            const SIGN_COUNT_FIELD: FieldRef<Self, Option<i64>> = FieldRef::new("counter");
            const BACKUP_ELIGIBLE_FIELD: FieldRef<Self, Option<bool>> = FieldRef::new("be");
            const BACKUP_STATE_FIELD: FieldRef<Self, Option<bool>> = FieldRef::new("bs");
            const NICKNAME_FIELD: FieldRef<Self, String> = FieldRef::new("label");
            const CREATED_AT_FIELD: FieldRef<Self, i64> = FieldRef::new("made_at");
            const LAST_USED_AT_FIELD: FieldRef<Self, Option<i64>> = FieldRef::new("seen_at");
            fn record_id(&self) -> i64 {
                self.id
            }
            fn user_id(&self) -> i64 {
                self.owner
            }
            fn credential_id(&self) -> &str {
                &self.cred
            }
            fn credential_state(&self) -> &str {
                &self.blob
            }
            fn sign_count(&self) -> Option<i64> {
                self.counter
            }
            fn backup_eligible(&self) -> Option<bool> {
                self.be
            }
            fn backup_state(&self) -> Option<bool> {
                self.bs
            }
            fn nickname(&self) -> &str {
                &self.label
            }
            fn created_at(&self) -> i64 {
                self.made_at
            }
            fn last_used_at(&self) -> Option<i64> {
                self.seen_at
            }
        }

        async fn register(
            repo: &Repo,
            webauthn: &Webauthn,
            uid: i64,
            fake: &FakeAuthenticator,
        ) -> i64 {
            let ccr = begin_registration::<RUser, RKey>(
                repo,
                SECRET_KEY_BASE,
                webauthn,
                uid,
                "hunter2!!!!",
                "ada@example.com",
            )
            .await
            .unwrap();
            let row = repo.fetch::<RUser>(uid).await.unwrap().unwrap();
            assert!(row.wa_reg.is_some() && row.wa_reg_until.is_some());
            let credential = fake.register(&ccr, ORIGIN, RP_ID, 0);
            finish_elevated::<RUser, RKey>(repo, webauthn, uid, "key", &credential)
                .await
                .unwrap()
                .expect("registration must succeed")
        }

        #[tokio::test]
        async fn register_authenticate_and_remove_through_renamed_columns() {
            let Some(repo) = crate::test_support::connect_i64(|| {
                Repo::builder().register::<RUser>().register::<RKey>()
            })
            .await
            else {
                return;
            };
            crate::test_support::reset(&repo, &["rn_pk_keys", "rn_pk_users"]).await;
            let webauthn = webauthn();
            let user: RUser = repo
                .create_with::<RUser>(Changeset::new().put(RUser::EMAIL, "ada@example.com").put(
                    RUser::PASSWORD_HASH,
                    crate::hash_password("hunter2!!!!").unwrap(),
                ))
                .await
                .unwrap();
            let uid = user.id;
            let fake = FakeAuthenticator::new();
            let first = register(&repo, &webauthn, uid, &fake).await;
            let row = repo.fetch::<RUser>(uid).await.unwrap().unwrap();
            assert_eq!((row.wa_reg, row.wa_reg_until), (None, None));
            let key = repo.fetch::<RKey>(first).await.unwrap().unwrap();
            assert_eq!((key.owner, key.label.as_str()), (uid, "key"));
            assert!(!key.cred.is_empty() && !key.blob.is_empty() && key.made_at > 0);

            let rcr = begin_authentication::<RUser, RKey>(&repo, &webauthn, uid)
                .await
                .unwrap()
                .expect("a registered passkey must produce a challenge");
            let row = repo.fetch::<RUser>(uid).await.unwrap().unwrap();
            assert!(row.wa_auth.is_some() && row.wa_auth_until.is_some());
            let credential = fake.authenticate(&rcr, ORIGIN, RP_ID, 1);
            assert!(
                finish_authentication::<RUser, RKey>(&repo, &webauthn, uid, &credential)
                    .await
                    .unwrap()
            );
            assert!(
                !finish_authentication::<RUser, RKey>(&repo, &webauthn, uid, &credential)
                    .await
                    .unwrap()
            );
            let key = repo.fetch::<RKey>(first).await.unwrap().unwrap();
            assert_eq!(key.counter, Some(1));
            assert!(key.seen_at.is_some() && key.be.is_some() && key.bs.is_some());

            assert!(
                has_confirmed_factor::<RKey>(&repo, uid, false, None)
                    .await
                    .unwrap()
            );
            assert!(
                !has_confirmed_factor::<RKey>(&repo, uid, false, Some(first))
                    .await
                    .unwrap()
            );
            // The last factor stays; with a second key, the first goes.
            assert!(
                !remove_unless_last_factor::<RUser, RKey>(&repo, uid, first)
                    .await
                    .unwrap()
            );
            register(&repo, &webauthn, uid, &FakeAuthenticator::new()).await;
            assert!(
                remove_unless_last_factor::<RUser, RKey>(&repo, uid, first)
                    .await
                    .unwrap()
            );
            assert!(repo.fetch::<RKey>(first).await.unwrap().is_none());
        }
    }
}
