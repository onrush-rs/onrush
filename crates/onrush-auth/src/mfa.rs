//! Two-factor authentication: **TOTP** (RFC 6238) with **recovery codes**, and the
//! **session elevation** both ride on.
//!
//! This is the first of two second-factor mechanisms rush will offer — WebAuthn
//! passkeys are the second, coming later. They share one app-facing shape: a
//! successful challenge (whichever factor) calls [`elevate_session`], and a
//! sensitive route guards itself with [`RequireMfa`]. Neither of those two pieces
//! knows or cares *which* factor ran — see "Extending to WebAuthn" below.
//!
//! ## 1. Algorithm: HMAC-**SHA1**, not SHA256
//!
//! RFC 6238 lets TOTP run over SHA1, SHA256, or SHA512, and SHA1 is the default.
//! That default is not a historical wart to route around: **Google Authenticator
//! ignores the URI's `algorithm` parameter entirely and always computes SHA1**
//! (as do most other authenticator apps still in wide use). Shipping SHA256-only
//! would produce an app that looks like it supports TOTP but silently fails
//! every code from the most common client. So: SHA1, full stop, not configurable.
//! `sha1` is a new direct dependency of this crate (see `Cargo.toml`'s comment —
//! it was already resolved transitively, so this is a new edge, not a new build).
//! Digits (6) and period (30s) are likewise fixed, not configurable, for the same
//! reason: a mismatched digit count or period between server and client is a
//! silent, total lockout, not a partial degradation, and there is no real-world
//! benefit to offering the knob.
//!
//! ## 2 & 6. Enrollment: re-auth, then a *pending* secret, then proof of possession
//!
//! [`begin_enrollment`] **requires the caller's current password** — verified
//! inside the function itself (Argon2, via [`crate::verify_password`]), not left
//! as a step a handler could forget. This is what stops a stolen session cookie
//! from being enough to enroll an attacker's own authenticator and lock the real
//! owner out: whoever calls `begin_enrollment` must independently know the
//! password, exactly the same bar login itself sets. (A "recently logged in"
//! timestamp was the other candidate design; it was rejected because it does
//! *not* raise the bar against a stolen cookie used shortly after a real login —
//! password re-entry does.)
//!
//! On success, `begin_enrollment` generates a new secret, encrypts it (see § 7),
//! and persists it immediately into [`TotpUser::totp_pending_secret_encrypted`]
//! — a column **entirely separate** from the active
//! [`totp_secret_encrypted`](TotpUser::totp_secret_encrypted). This is the
//! module's central invariant, so it is worth stating plainly: **`begin_enrollment`
//! never writes `totp_secret_encrypted`, `totp_verified_at`, or
//! `totp_last_used_step` — not once, under any outcome.** Those three columns
//! belong to the *active*, already-proven factor, and only [`confirm_enrollment`]
//! ever touches them, atomically, on the one call that proves the *new* secret.
//! Concretely, this means: a confirmed factor keeps working — the same secret,
//! the same replay ratchet, the same ten recovery codes — for the *entire*
//! duration of a re-enrollment, however long the user takes (or doesn't take) to
//! confirm it. [`verify_and_consume_totp_code`] refuses to accept *any* code —
//! even a correct one — against a pending secret, structurally, not just by
//! convention: it only ever decrypts and checks `totp_secret_encrypted`, and a
//! pending secret is never written there. Only [`confirm_enrollment`] may
//! consume the first code for a pending secret, and only that call promotes it.
//!
//! This is a deliberate fix to a real, shipped bug: an earlier version of this
//! module stored the pending secret in the *same* column as the active one (no
//! side-by-side pair), so the instant `begin_enrollment` ran, it necessarily
//! NULLed `totp_verified_at` and blew away the old secret and every recovery
//! code — *before* anything about the new factor was proven. A generated app
//! gated its "does this account already have 2FA" checks on
//! `totp_verified_at.is_some()` (it has to gate on *something*, or first-time
//! enrollment would deadlock against its own challenge redirect — see
//! the gate of [`mfa_routes_with`](crate::mfa_routes_with)), so the moment *anyone*
//! called `begin_enrollment` — attacker or the legitimate user themselves,
//! password alone, no elevated session needed — the account fell into the same
//! bucket as "never enrolled." A password-only attacker could then walk in
//! behind a legitimate user's own abandoned or fumbled re-enrollment attempt (or
//! simply trigger one, since starting it needs nothing but the password) and
//! finish it with their own authenticator, permanently — the victim was left
//! with no working factor and no recovery codes, and password reset correctly
//! does not touch `totp_*` (§ "What this does not do" — that's not this bug),
//! so there was no self-service way back. The fix is exactly the second,
//! separate pending column this doc used to (wrongly) claim already existed:
//! now it does, and the claim is true.
//!
//! [`confirm_enrollment`] on a valid code **atomically promotes**: it copies the
//! pending ciphertext into `totp_secret_encrypted`, sets `totp_verified_at` to
//! now, sets `totp_last_used_step` to the confirming code's step, and clears
//! `totp_pending_secret_encrypted` — one write under the user-row lock (see
//! `claim_promotion`), so there is no instant where the pending secret is "proven"
//! but the active columns haven't caught up, and no instant where a second,
//! concurrent confirm could win against the same pending secret. **Only after
//! that promotion commits** does `confirm_enrollment` delete the *old*
//! enrollment's recovery codes and mint a fresh ten (§ 3) — never before, and
//! never as a side effect of merely *starting* a re-enrollment. A user
//! re-enrolling because their codes leaked is protected by the old codes right
//! up until the moment the new factor is proven, not merely until they start
//! typing; a user who mistypes the confirmation code once (or ten times, into a
//! rate limit — see "Rate limiting" below) keeps their old, working factor and
//! all ten old codes, with nothing to regenerate or start over.
//!
//! Re-running `begin_enrollment` simply overwrites the pending secret — it
//! still touches nothing active — so starting a new enrollment discards a
//! previous *unconfirmed* one (there is only ever one live pending secret at a
//! time) but never demotes a *confirmed* one, and never deletes a recovery code
//! on its own. Whether a pending enrollment should also expire on a timer is
//! addressed in the [`confirm_enrollment`] doc below: short answer, deliberately
//! no — the active factor and its recovery codes are never at risk from an
//! abandoned pending secret, only [`confirm_enrollment`]'s own rate limit
//! matters there, and that's already mandatory (see "Rate limiting").
//!
//! ## 3. Recovery codes: 10 codes, ~59 bits each, hashed like passwords
//!
//! [`confirm_enrollment`] mints [`RECOVERY_CODE_COUNT`] single-use codes
//! alongside marking the factor active, and returns them **once** — the caller
//! must show them to the user immediately; they are never recoverable again
//! (only their hashes are stored). Each code is [`RECOVERY_CODE_LEN`] characters
//! drawn from a 31-symbol alphabet (`A`–`Z` minus `I`/`L`/`O`, `2`–`9` minus
//! `0`/`1` — the characters people reliably tell apart when handwritten or read
//! off a screen), giving `log2(31) * 12 ≈ 59.4` bits of entropy per code — far
//! beyond what online guessing can reach (recovery codes go through the same
//! [`RateLimiter`](crate::RateLimiter) wiring as TOTP codes; see § "Rate
//! limiting" below) and, since they're hashed, immune to offline guessing from a
//! database leak the same way a password is. Ten codes is a usability call: few
//! enough that "print/save these ten codes" is a believable one-time ask, many
//! enough that losing a couple to normal attrition (used one, lost the sticky
//! note) doesn't strand the user before they re-enroll.
//!
//! Codes are hashed with [`crate::hash_password`] (Argon2id — the exact function
//! passwords use, because a recovery code **is** password-equivalent: it logs
//! someone in without the password). That has a real cost:
//! [`consume_recovery_code`] has no lookup key (a random-salt Argon2 hash isn't
//! one), so it loads every one of the caller's *unused* codes and runs a full
//! Argon2 verify against each until one matches or the list is exhausted — worst
//! case (wrong code) [`RECOVERY_CODE_COUNT`] Argon2 verifies, on the order of a
//! few hundred milliseconds. That is an acceptable cost for a rare, already
//! rate-limited, already-past-the-password action; it would not be acceptable on
//! a hot path.
//!
//! ## 4. Session elevation, and why it can't outlive a revocation
//!
//! [`elevate_session`] stamps two things into the session: an expiry
//! ([`MfaUser::MFA_ELEVATION_TTL`] from now) and the user's **`auth_version` at
//! the moment of elevation**. [`RequireMfa`] — the extractor a sensitive route
//! guards itself with — checks *both*, and it checks them the same way
//! [`crate::CurrentUser`] checks login validity at all: by **loading the user
//! row fresh** and comparing `auth_version` right then, not trusting whatever
//! the session claimed earlier. Concretely: `RequireMfa<U>` first runs the exact
//! login-validity check `CurrentUser<U>` does (session id → fetch → does the
//! session's stamped `auth_version` match the row's *current* one, else log out
//! and reject) — and *only if that already passes* does it go on to check
//! elevation. So a password change or a forced logout
//! ([`crate::revoke_sessions`], which bumps `auth_version`) invalidates the
//! elevated session the same instant it invalidates the login itself; there is
//! no separate code path for elevation to leak through. This is also why
//! [`elevate_session`] takes the *user*, not a bare id — it wants the
//! freshly-loaded row's `auth_version`, not a value the caller might be holding
//! stale.
//!
//! One consequence worth being explicit about: elevation is bounded by **both**
//! its own TTL and the ordinary session TTL/revocation — whichever is stricter
//! wins. It cannot be checked without a database fetch (same limitation
//! [`crate::RequireUser`]'s docs already note for plain login state) — there is
//! no cheap, cookie-only "is this session elevated" check that stays
//! revocation-safe, because revocation-safety is exactly what the fetch buys.
//!
//! ## 5. Replay: a monotonic step counter, not a used-code cache
//!
//! A TOTP code is valid across a window (§ below) of adjacent 30-second steps,
//! specifically so a small amount of clock drift between server and phone
//! doesn't lock people out. That same tolerance is what makes replay a real
//! question: without a check, the code from step *N* would keep validating for
//! the rest of step *N*'s acceptance window even after it had already been used
//! once.
//!
//! The fix is **not** a cache of used codes (which would need unbounded storage,
//! since codes must be remembered for as long as they'd otherwise be valid, and
//! still wouldn't catch a *different* code from an earlier step in the window).
//! It's a single persisted integer, `totp_last_used_step` — the RFC 6238 time
//! step of the most recent code the *active* secret has successfully proven.
//! Both callers that consume a code against the active secret and can advance
//! this column — [`verify_and_consume_totp_code`] (an ordinary challenge) and
//! [`confirm_enrollment`] (promoting a pending secret into active) — go
//! through two private functions. `claim_step` (a challenge) accepts a step only if
//! it's **strictly greater** than the stored value, with the same
//! conditional-update trick [`crate::revoke_sessions`] uses (`WHERE
//! totp_last_used_step IS NULL OR totp_last_used_step < step`) so two
//! concurrent requests racing the *same* valid code — or, for
//! `confirm_enrollment`, two concurrent confirms of the *same* pending
//! enrollment — can't both win. `claim_promotion` (a confirm) writes the column
//! under the user-row lock. **These two are the module's only writers of
//! this column, full stop** — [`begin_enrollment`] never touches it at all
//! (§ 2/6's fix: `begin_enrollment` writes only the pending-secret column, and
//! this ratchet has no pending counterpart — there is nothing to claim until a
//! secret is proven). This is on purpose: an early version had
//! `confirm_enrollment` write it by hand, unconditionally, which both re-armed
//! already-spent codes and let a second confirm mint a second set of recovery
//! codes. Routing every write through one function is what makes that class of
//! bug structurally impossible to reintroduce, rather than merely documented
//! against. Cost: one integer column, one extra `UPDATE` per successful
//! verification — and, because it's a ratchet rather than a per-code cache, it
//! also rejects an *earlier* step's code once a later one has been used, which
//! a used-code cache alone would not. The cost on the clock side is the
//! ordinary TOTP assumption: server and client agree on the time to within the
//! window below.
//!
//! **Does promotion resetting this ratchet to the confirming code's own step
//! permit replaying a step already spent against the *old*, now-retired
//! secret?** No — and it's worth spelling out why, since "the ratchet moved"
//! is exactly the shape of bug this column exists to prevent. `claim_promotion`
//! writes `totp_secret_encrypted` (the new ciphertext) and `totp_last_used_step`
//! (the new ratchet value) in the *same* atomic `UPDATE` during promotion, so
//! there is no instant where one has changed and the other hasn't — the
//! ratchet's meaning is always "the newest step *this* ciphertext has proven,"
//! and the ciphertext it's paired with changes in lockstep with it. A code
//! computed under the old secret can never satisfy `matching_step` again
//! after promotion regardless of what the ratchet reads, because
//! `matching_step` recomputes HOTP over whatever `decrypt_secret_any` returns
//! for `totp_secret_encrypted` *as it currently stands* — the new secret's
//! bytes, not the old one's; the old secret's codes stop matching because the
//! key changed, not because of anything the ratchet does.
//!
//! "The key changed" is doing real work in that sentence, so name the exact
//! invariant it rests on: **a pending secret is always `SECRET_BYTES` fresh
//! bytes from the CSPRNG, minted inside [`begin_enrollment`] and nowhere
//! else** — never re-used, never derived from a prior secret, never accepted
//! from a caller. That is what makes "the same secret active twice, with a
//! lowered ratchet in between" impossible, which is the precise scenario the
//! promotion-time guard relaxation would otherwise expose: promote a secret
//! this account has already spent steps against, and every one of those spent
//! steps still inside the clock window becomes replayable. Nothing inside
//! this module can construct that state — but anything writing
//! `totp_pending_secret_encrypted` from *outside* it (an operator restoring a
//! row, a copy between environments, a future "re-use my existing secret"
//! feature) can, and would reopen exactly that replay window. If such a
//! writer ever exists, the relaxation scoped to promotion above stops being
//! sound as-is.
//!
//! Notably, `claim_step`'s `totp_last_used_step IS NULL OR
//! totp_last_used_step < step` guard is **deliberately skipped** for a
//! promotion (`claim_promotion` does not compare the steps) (it still applies, unchanged, to an ordinary challenge
//! claim). An earlier draft of this fix kept it unconditionally and broke a
//! completely legitimate case: `step` is a wall-clock-derived number shared by
//! every secret, not a per-secret sequence — so a re-enrollment confirmed
//! within the same 30-second step as the *previous* enrollment's confirmation
//! (easy to hit: a user fixing a typo, or simply fast hands) computes a `step`
//! equal to or less than whatever the *old, different* secret's ratchet had
//! already reached, and the guard rejected it as if it were a replay of
//! something. It never was one — replaying would mean presenting a code
//! already spent *for this same secret*, and a freshly-promoted secret has no
//! prior history to replay against. Comparing one secret's fresh first step
//! to a *different* secret's already-spent one is comparing two unrelated
//! numbers that happen to share a wall clock. The property that actually
//! makes replay impossible doesn't need that comparison at all: **at most one
//! `confirm_enrollment` call can ever win the promotion for a given pending
//! secret**, because `claim_promotion` checks, under the user-row lock, that
//! the pending column still holds the ciphertext this call decrypted and
//! validated. Exactly one caller passes that check (the winning write clears
//! that column to `NULL`, so every other racer, which waits for the lock, sees
//! a different value) — the same one-winner shape the pre-existing
//! concurrent-confirm test already exercised, now doing double duty as the
//! promotion guard instead of a `totp_verified_at IS NULL` check. Once a
//! secret *is* active, its own ratchet then behaves exactly as described
//! above for every subsequent challenge — the relaxation is scoped to the one
//! promoting write, not to the column's ordinary behavior.
//!
//! Window: `WINDOW_STEPS` steps either side of "now" (±30 seconds at the
//! default period), the conventional TOTP clock-drift tolerance. A code is
//! checked against the computed value for each step in that range with a
//! constant-time byte comparison (§ 8); the ratchet above is what makes
//! "accepted this once" and "accepted forever within the window" different
//! outcomes.
//!
//! ## 7. Secret storage: encrypted, not hashed — and what a DB leak gets you
//!
//! A TOTP secret can't be hashed like a password: verifying a code means
//! *recomputing* HMAC-SHA1 over it, which requires the plaintext back. So the
//! only way a database compromise doesn't hand out live, working codes for
//! every enrolled account is **encryption**, keyed by something that isn't in
//! the database — `SECRET_KEY_BASE`, the same secret sessions and tokens are
//! already signed with.
//!
//! Concretely: [`begin_enrollment`] encrypts the secret with AES-256-GCM, keyed
//! by `HMAC-SHA256(SECRET_KEY_BASE, "onrush-auth.mfa.totp-secret-encryption.v1")`
//! — a domain-separated derivation from the same key-derivation shape
//! `onrush_web::session::sign_domain` already uses for other purposes, so the
//! TOTP encryption key can never collide with a session/token MAC even though
//! it's drawn from the same root secret. A fresh random 96-bit nonce is
//! generated per encryption (via `rand`, matching how this crate already mints
//! CSRF tokens and nonces elsewhere) and stored alongside the ciphertext; GCM's
//! authentication tag means a tampered or truncated ciphertext fails to decrypt
//! rather than silently returning garbage that would then get treated as a real
//! secret. Decryption tries [`AppState::secrets`](onrush_web::AppState::secrets)'s
//! whole rotation ring (current secret first, then any previous one still kept
//! around), the same shape [`crate::tokens::verify_any_as`] and
//! `Session::verify_any` already use — so rotating `SECRET_KEY_BASE` doesn't
//! instantly break everyone's 2FA. Unlike the session cookie, nothing here
//! opportunistically re-encrypts a row that decrypted under an *old* secret;
//! that is a deliberate scope cut (see the module-level "What this does not do"
//! note at the bottom), mirroring `tokens`'s own choice not to re-issue.
//!
//! **What an attacker with database read access alone gets**: encrypted
//! secrets — random-looking bytes, useless without `SECRET_KEY_BASE`. Argon2
//! hashes of recovery codes and passwords, not crackable at scale. Nothing that
//! generates a valid code or a valid recovery code.
//!
//! **What an attacker with database read access *and* `SECRET_KEY_BASE` gets**:
//! everything — every user's TOTP secret decrypts, so they can generate valid
//! codes for any account, same as they could already forge session cookies and
//! password-reset links with that secret alone. This is not a new exposure this
//! feature introduces; `SECRET_KEY_BASE` compromise is already equivalent to
//! full authentication compromise in this framework (it signs every session and
//! every reset/confirmation token), and 2FA cannot change that — no secret can
//! be *both* recoverable by the server and inaccessible to whoever holds the
//! server's own key. What 2FA *does* add in this scenario: an attacker also
//! needs the password (Argon2-hashed, not reversible from the DB) to complete a
//! login even after forging a session — forging a session bypasses the
//! password, but starting a *fresh* login still doesn't, and
//! [`begin_enrollment`] re-checks the password regardless of session state
//! (§ 6). (Enrollment and disable routes must *also* demand an elevated
//! session — see "What this does not do" below — but that is no barrier to
//! this particular attacker, who can decrypt any secret and mint valid codes
//! at will.)
//!
//! ## 8. Constant-time comparison
//!
//! TOTP codes are compared with [`onrush_core::crypto::constant_time_eq`] — the
//! length-checked, branchless-XOR comparison every signing layer in the framework
//! shares, so there is exactly one implementation to audit rather than a copy per
//! module that could drift. Recovery codes are compared via [`crate::verify_password`], whose
//! Argon2 verification is constant-time internally (documented on that
//! function). Neither the outer step-window search (§ 5, at most three
//! iterations) nor the outer "which of up to ten recovery codes matched" search
//! is itself constant-time — only the underlying byte/hash comparisons are. That
//! mirrors this crate's existing token-verification code
//! ([`crate::tokens::verify_as`]), and is a deliberate, narrower reading of
//! "constant time" than "the whole function is one time no matter what": the
//! *comparison primitive* is where a timing side-channel would leak a
//! secret byte-by-byte, and that's what's guarded.
//!
//! ## Rate limiting
//!
//! This module does not call [`crate::RateLimiter`] itself — deliberately, the
//! same separation [`crate::authenticate`] keeps from the login route's own
//! rate-limit wiring. `RateLimiter` locks out *by identity*, keyed to whatever
//! the app's challenge route treats as the caller (the user id already
//! established by the first factor is a natural key here — unlike the login
//! route, there's no username-enumeration concern, since the caller is already
//! past password verification). Wire it the same way the generated login action
//! does: call `try_attempt` before
//! [`verify_and_consume_totp_code`]/[`consume_recovery_code`] and refuse when it
//! returns `false`. Call `clear` on `Ok(true)`. A six-digit TOTP code is one guess in
//! 10⁶ per attempt; without a lockout, that is well within brute-forcing range
//! over an unthrottled login-shaped endpoint.
//!
//! **[`confirm_enrollment`] needs the same wiring, and is easy to miss because
//! it doesn't look like a login-shaped "challenge" route.** It still accepts a
//! six-digit code and answers "right or wrong," which makes it exactly as much
//! of a 10⁶ guessing oracle as the two functions above — a session, with no
//! password, is enough to attempt it. Key the limiter the same way (by
//! `user_id`), `try_attempt` before the call, `clear` on `ConfirmOutcome::Confirmed`.
//!
//! **[`begin_enrollment`] needs a limiter too, and for a different credential:
//! it verifies the account *password* on every call.** Left unthrottled it is
//! a password-guessing oracle running at full Argon2 speed for anyone holding
//! a stolen session — and the login route's limiter never sees one of those
//! attempts, because they never touch the login route. Key a limiter by
//! `user_id` here as well: `try_attempt` before the call, `clear` on `Ok`. Sharing the login action's limiter
//! key is better still — then a password guess spends the same lockout budget
//! wherever it's made.
//!
//! ## Extending to WebAuthn
//!
//! [`MfaUser`] — the trait [`RequireMfa`] and [`elevate_session`] are generic
//! over — carries only [`MfaUser::MFA_ELEVATION_TTL`] and
//! [`MfaUser::MFA_CHALLENGE_PATH`]; it says nothing about *how* a session earns
//! elevation. [`TotpUser`] (below) is a separate, more specific trait for this
//! factor's own storage. A future `WebauthnUser: MfaUser` sibling would add its
//! own storage methods, and its own challenge handler would end with the exact
//! same `elevate_session(&session, &user)` call this module's TOTP/recovery-code
//! handlers make — no change to [`RequireMfa`], to the session-elevation
//! machinery, or to any app route already guarded with it.
//!
#![cfg_attr(
    feature = "passkeys",
    doc = " That sibling now exists: [`crate::passkey`] (behind the `passkeys` cargo"
)]
#![cfg_attr(
    not(feature = "passkeys"),
    doc = " That sibling now exists: `crate::passkey` (behind the `passkeys` cargo"
)]
//! feature), with its own `WebauthnUser: MfaUser` trait and a
#![cfg_attr(
    feature = "passkeys",
    doc = " [`crate::passkey::PasskeyRecord`] resource, exactly as described above —"
)]
#![cfg_attr(
    not(feature = "passkeys"),
    doc = " `crate::passkey::PasskeyRecord` resource, exactly as described above —"
)]
//! [`RequireMfa`] and [`elevate_session`] were not touched to add it. **If
#![cfg_attr(
    feature = "passkeys",
    doc = " your app offers both factors, read [`crate::passkey`]'s \"The cross-factor"
)]
#![cfg_attr(
    not(feature = "passkeys"),
    doc = " your app offers both factors, read `crate::passkey`'s \"The cross-factor"
)]
//! gate" section before touching either factor's enrollment routes**: once a
//! second factor type exists, gating enrollment/removal on
//! `totp_verified_at.is_some()` alone (below) is no longer correct — a
//! passkey-only user reads as having "no factor yet" and falls through the
//! exemption this section describes next, letting a password-only attacker
//! enroll TOTP unchallenged and walk past the victim's passkey.
#![cfg_attr(
    feature = "passkeys",
    doc = " [`crate::passkey::has_confirmed_factor`] is the corrected, combined"
)]
#![cfg_attr(
    not(feature = "passkeys"),
    doc = " `crate::passkey::has_confirmed_factor` is the corrected, combined"
)]
//! predicate; every enrollment/removal route for *every* factor must gate on
//! it once passkeys are in play, not on this module's TOTP-only check alone.
//!
//! ## What this does not do
//!
//! Regenerating recovery codes is not part of this module's API. [`disable_totp`] turns the
//! factor off (it clears the columns, deletes the recovery codes and adds one to
//! `auth_version`), but it checks no credential: the route in front of it must.
//!
//! The rule that governs every such route — and the routes in front of this module's own
//! enrollment functions — is this: **when a confirmed factor exists, any route that
//! begins, confirms, or removes an enrollment must require an elevated
//! session ([`RequireMfa`], or an explicit [`SessionAuth::mfa_elevated`]
//! check) — not just the password.** The password alone is the exact credential a
//! second factor exists to distrust; a password-only "disable TOTP" route
//! lets whoever holds the password disable the victim's factor and then
//! enroll their own — a full takeover, the same outcome § 2/6's
//! pending-column fix closes for the enrollment path. [`begin_enrollment`]'s
//! own password re-check (§ 6) is a floor (a stolen session cookie alone must
//! not be enough), never the whole gate, and [`confirm_enrollment`] trusts
//! the `elevated` flag that its caller passes — mounting both behind plain login
//! ([`crate::CurrentUser`]) leaves the § 2/6 takeover fully intact. The one
//! exemption is an account with **no** confirmed factor yet: there is nothing
//! to elevate against, and gating that case would deadlock first-time
//! enrollment against its own challenge redirect. A route decides the
//! exemption on a snapshot, so [`confirm_enrollment`] and
//! `passkey::finish_registration` decide it again under the user-row
//! lock and return `NeedsElevation` when a factor appeared. This is exactly the guard
//! `mfa_routes_with` and `passkey_routes_with` mount (tested by their
//! `password_alone_cannot_*` suites) — on the TOTP enrollment GET and both POSTs,
//! the disable GET and POST (which also re-check the password), the passkey registration GET
//! and both of *its* POSTs, and passkey removal; an app that hand-wires these routes must
//! mount the same gate itself.
//!
//! **Disabling TOTP and a concurrent passkey removal.** Both lock the user row first.
//! [`disable_totp`], [`disable_totp_keeping_factor`] and
#![cfg_attr(
    feature = "passkeys",
    doc = " [`crate::passkey::remove_unless_last_factor`] each open a transaction, lock the row, and read"
)]
#![cfg_attr(
    not(feature = "passkeys"),
    doc = " `crate::passkey::remove_unless_last_factor` each open a transaction, lock the row, and read"
)]
//! the state under that lock. Then they decide and write. So the operations run one after the
//! other, and a snapshot that a request loaded earlier decides nothing. With
//! [`AuthConfig::keep_last_factor`](crate::router::AuthConfig::keep_last_factor), the account
//! cannot end with no factor. Without it, the disable route may still leave no factor when it
//! runs last: nothing in this crate requires a second factor.
//!
//! **This "no confirmed factor yet" exemption is stated here in terms of
//! TOTP alone because that is all this module knows about.** The instant a
//! second factor type is in play (see "Extending to WebAuthn" above), "no
//! confirmed factor yet" must mean "neither TOTP nor a passkey is confirmed,"
#![cfg_attr(
    feature = "passkeys",
    doc = " answered by [`crate::passkey::has_confirmed_factor`] — not by this"
)]
#![cfg_attr(
    not(feature = "passkeys"),
    doc = " answered by `crate::passkey::has_confirmed_factor` — not by this"
)]
//! module's `totp_verified_at.is_some()` read in isolation, which is exactly
//! wrong once a passkey-only account exists. See that function's doc for the
//! predicate and why it costs a database round trip on the passkey side.

use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit as _};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit as _, Mac};
use rand::{Rng, RngExt};
use sha1::Sha1;
use sha2::Sha256;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::response::Response;

use onrush_core::crypto::constant_time_eq;
use onrush_core::{Error, Result};
use onrush_orm::{Changeset, FieldRef, Repo, Resource};
use onrush_web::{AppState, Session};

use crate::{AuthUser, SessionAuth, load_current_user, tokens};

type HmacSha1 = Hmac<Sha1>;
type HmacSha256 = Hmac<Sha256>;

// --- Fixed TOTP parameters (§ 1: not configurable, on purpose) ---------------

/// The TOTP time step, in seconds — RFC 6238's default, and what every mainstream
/// authenticator app assumes regardless of what a provisioning URI says.
const STEP_SECONDS: i64 = 30;

/// Code length. RFC 6238's default; the near-universal choice.
const DIGITS: u32 = 6;

/// How many steps either side of "now" a submitted code is checked against — the
/// conventional TOTP clock-drift allowance (see the module docs' § 5).
const WINDOW_STEPS: i64 = 1;

/// Secret length in bytes (160 bits) — RFC 4226's recommended HOTP/TOTP key
/// size, and what authenticator apps are built to expect.
const SECRET_BYTES: usize = 20;

// --- Recovery codes (§ 3) -----------------------------------------------------

/// How many single-use recovery codes [`confirm_enrollment`] mints.
pub const RECOVERY_CODE_COUNT: usize = 10;

/// Characters per recovery code (before the display-only hyphen grouping).
pub const RECOVERY_CODE_LEN: usize = 12;

/// Recovery-code alphabet: `A`-`Z` minus `I`/`L`/`O`, and `2`-`9` minus `0`/`1` —
/// the characters people reliably tell apart handwritten or read off a screen.
/// 31 symbols, so `log2(31) * RECOVERY_CODE_LEN ≈ 59.4` bits of entropy per code.
///
/// **Public** so a caller classifying raw input as "shaped like a recovery
/// code" before spending any verification work (the `/mfa/challenge` handler of the library router
/// does exactly this) can match against
/// this exact alphabet instead of hand-duplicating the literal. A duplicated
/// copy can drift silently (nothing fails until an off-alphabet code is
/// generated and then misclassified); referencing this constant can't.
pub const RECOVERY_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

// --- Secret encryption at rest (§ 7) ------------------------------------------

/// Domain-separation label for deriving the AES-256-GCM key from
/// `SECRET_KEY_BASE`, so this derived key can never collide with a session or
/// token MAC computed from the same root secret.
const KEY_DOMAIN: &[u8] = b"onrush-auth.mfa.totp-secret-encryption.v1";

/// AES-GCM's standard nonce size (96 bits).
const NONCE_LEN: usize = 12;

/// `HMAC-SHA256(secret_key_base, KEY_DOMAIN)` as a 32-byte AES-256 key. HMAC
/// here is being used as a single-subkey key-derivation step (the same
/// "domain-separated HMAC off the root secret" idea
/// [`onrush_web::session::sign_domain`] already applies to MACs), not as its
/// usual authentication role — appropriate because `SECRET_KEY_BASE` is already
/// expected to be high-entropy, and only one subkey is ever derived from it
/// here.
fn derive_key(secret_key_base: &str) -> [u8; 32] {
    let mut mac =
        HmacSha256::new_from_slice(secret_key_base.as_bytes()).expect("HMAC accepts any key size");
    mac.update(KEY_DOMAIN);
    mac.finalize().into_bytes().into()
}

/// Encrypt `plaintext` (the raw TOTP secret) under the **current**
/// `secret_key_base`, returning `base64url(nonce || ciphertext‖tag)`. Always
/// encrypts under the current secret — never an older one from the rotation
/// ring, so a freshly (re-)enrolled secret is never at rest under a key an
/// operator may be in the process of retiring.
fn encrypt_secret(secret_key_base: &str, plaintext: &[u8]) -> Result<String> {
    let key_bytes = derive_key(secret_key_base);
    let key = Key::<Aes256Gcm>::from_slice(&key_bytes);
    let cipher = Aes256Gcm::new(key);
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext)
        .map_err(|_| Error::internal("failed to encrypt TOTP secret"))?;
    let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(URL_SAFE_NO_PAD.encode(out))
}

/// Decrypt a secret produced by [`encrypt_secret`], trying each of `secrets` in
/// order (current first) — the § 7 rotation ring, mirroring
/// `Session::verify_any`/[`crate::tokens::verify_any_as`]. `Err` if `stored` is
/// malformed, or decrypts under none of the given secrets (wrong key, or the
/// ciphertext/tag was tampered with).
fn decrypt_secret_any(secrets: &[&str], stored: &str) -> Result<Vec<u8>> {
    let raw = URL_SAFE_NO_PAD
        .decode(stored)
        .map_err(|_| Error::internal("corrupt TOTP secret"))?;
    if raw.len() <= NONCE_LEN {
        return Err(Error::internal("corrupt TOTP secret"));
    }
    let (nonce_bytes, ciphertext) = raw.split_at(NONCE_LEN);
    let nonce = Nonce::from_slice(nonce_bytes);
    for secret_key_base in secrets {
        let key_bytes = derive_key(secret_key_base);
        let key = Key::<Aes256Gcm>::from_slice(&key_bytes);
        let cipher = Aes256Gcm::new(key);
        if let Ok(plaintext) = cipher.decrypt(nonce, ciphertext) {
            return Ok(plaintext);
        }
    }
    Err(Error::internal(
        "TOTP secret does not decrypt under any known SECRET_KEY_BASE",
    ))
}

// --- HOTP/TOTP core (RFC 4226 / RFC 6238) -------------------------------------

/// RFC 4226 HOTP: `Truncate(HMAC-SHA1(secret, counter)) mod 10^DIGITS`, as a
/// zero-padded decimal string.
fn hotp_code(secret: &[u8], counter: u64) -> String {
    let mut mac = HmacSha1::new_from_slice(secret).expect("HMAC accepts any key size");
    mac.update(&counter.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    // Dynamic truncation (RFC 4226 §5.3): the low nibble of the last byte picks
    // a 4-byte window, whose top bit is then dropped to keep the result a
    // non-negative i32-range value before the decimal truncation below.
    let offset = (hash[hash.len() - 1] & 0x0f) as usize;
    let bin = ((u32::from(hash[offset]) & 0x7f) << 24)
        | (u32::from(hash[offset + 1]) << 16)
        | (u32::from(hash[offset + 2]) << 8)
        | u32::from(hash[offset + 3]);
    let code = bin % 10u32.pow(DIGITS);
    format!("{code:0width$}", width = DIGITS as usize)
}

/// RFC 6238's step counter: whole 30-second periods since the Unix epoch.
fn step_for(unix_time: i64) -> i64 {
    unix_time.div_euclid(STEP_SECONDS)
}

/// Strip whitespace a user might paste around a code (authenticator apps often
/// display TOTP codes as e.g. "123 456").
fn normalize_totp_code(code: &str) -> String {
    code.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Search the accepted window (§ 5: [`WINDOW_STEPS`] either side of `now`) for a
/// step whose HOTP code matches `submitted`, comparing in constant time (§ 8).
/// Returns the **matched step** — cryptographically correct, but not yet
/// *claimed*: this function has no memory of what was consumed before, so it
/// can't tell a fresh code from a replay. That's [`claim_step`]'s job, and both
/// callers in this module route every match through it before treating it as
/// acceptable; there's no second way to consume a step that skips the claim.
fn matching_step(secret: &[u8], now: i64, submitted: &str) -> Option<i64> {
    if submitted.len() != DIGITS as usize || !submitted.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let current = step_for(now);
    for delta in -WINDOW_STEPS..=WINDOW_STEPS {
        let step = current + delta;
        if step < 0 {
            continue;
        }
        let candidate = hotp_code(secret, step as u64);
        if constant_time_eq(candidate.as_bytes(), submitted.as_bytes()) {
            return Some(step);
        }
    }
    None
}

// --- Provisioning URI ----------------------------------------------------------

/// Percent-encode per RFC 3986's unreserved-character set (letters, digits,
/// `-`/`.`/`_`/`~` pass through; everything else becomes `%XX`). Used for the
/// issuer/account-name portions of the `otpauth://` URI, which may contain
/// spaces, colons, or other characters the URI's own `:` label separator and
/// `&`/`=` query delimiters can't tolerate unescaped.
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Build the `otpauth://totp/...` provisioning URI (Google's Key URI Format)
/// that a QR code encodes for an authenticator app to scan. `issuer` is the
/// app's name (shown above the account in the authenticator's list);
/// `account_name` identifies the user (typically their email).
fn provisioning_uri(issuer: &str, account_name: &str, secret_base32: &str) -> String {
    let label = format!(
        "{}:{}",
        percent_encode(issuer),
        percent_encode(account_name)
    );
    format!(
        "otpauth://totp/{label}?secret={secret}&issuer={issuer}&algorithm=SHA1&digits={digits}&period={period}",
        secret = secret_base32,
        issuer = percent_encode(issuer),
        digits = DIGITS,
        period = STEP_SECONDS,
    )
}

// --- Recovery code generation ---------------------------------------------------

/// Generate [`RECOVERY_CODE_COUNT`] fresh recovery codes, each formatted with
/// hyphens every 4 characters for readability (e.g. `ABCD-EFGH-JKMN`). The
/// hyphens are display-only: [`normalize_recovery_code`] strips them again
/// before hashing/comparing, so the *canonical* (hashed) form is always the
/// bare `RECOVERY_CODE_LEN`-character string.
fn generate_recovery_codes() -> Vec<String> {
    (0..RECOVERY_CODE_COUNT)
        .map(|_| generate_one_recovery_code())
        .collect()
}

fn generate_one_recovery_code() -> String {
    let mut rng = rand::rng();
    let raw: Vec<u8> = (0..RECOVERY_CODE_LEN)
        .map(|_| RECOVERY_CODE_ALPHABET[rng.random_range(0..RECOVERY_CODE_ALPHABET.len())])
        .collect();
    raw.chunks(4)
        .map(|chunk| std::str::from_utf8(chunk).expect("alphabet is ASCII"))
        .collect::<Vec<_>>()
        .join("-")
}

/// Canonicalize a submitted recovery code before hashing/comparing: drop
/// whitespace and hyphens, uppercase the rest. Applied on both sides (what
/// [`confirm_enrollment`] hashes, and what [`consume_recovery_code`] hashes to
/// compare), so display formatting never affects matching.
fn normalize_recovery_code(input: &str) -> String {
    input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

// --- Traits: what an app implements ---------------------------------------------

/// The factor-agnostic half of MFA: session elevation. Implement this (in
/// addition to [`TotpUser`] for this factor, or a future WebAuthn-specific
/// trait) to use [`RequireMfa`] and [`elevate_session`] — see the module docs'
/// "Extending to WebAuthn" section for why this is split out from [`TotpUser`].
pub trait MfaUser: AuthUser {
    /// How long a session stays elevated after a successful challenge, before
    /// [`RequireMfa`] demands another one. 15 minutes: long enough to complete a
    /// sensitive multi-step action (e.g. "review and rotate every API token"),
    /// short enough that a browser left signed in on a shared or unattended
    /// machine doesn't hand out an indefinite elevated window.
    const MFA_ELEVATION_TTL: Duration = Duration::from_secs(15 * 60);

    /// Where [`RequireMfa`] redirects a browser that hasn't (or no longer has)
    /// an elevated session. Defaults to `/mfa/challenge`.
    const MFA_CHALLENGE_PATH: &'static str = "/mfa/challenge";

    /// The name that an authenticator app and a passkey manager show for this account: the
    /// identity value, normally the email. The auth router (`mfa_routes`) reads it. The default
    /// is `None`, and the router then shows the key of the row.
    fn account_label(&self) -> Option<String> {
        None
    }
}

/// The TOTP-specific storage [`begin_enrollment`]/[`confirm_enrollment`]/
/// [`verify_and_consume_totp_code`] read and write. Implement alongside
/// [`MfaUser`] on your user model: add the four columns below — two nullable
/// `String`s for the active and pending encrypted secrets (§ 2/6 — these are
/// deliberately separate columns, not one shared slot), two nullable `i64`s
/// for the active factor's verification timestamp and replay ratchet — then
/// this one impl block. **`rush gen auth` generates all of this** — the four
/// columns, this impl, the [`MfaUser`] impl, a dedicated
/// `{Name}RecoveryCode` resource with its [`RecoveryCodeRecord`] impl, and
/// the mount of the library routes (`mfa_routes_with`), which hold the
/// elevated-session guard the module docs' "What this does not do" section requires — the same way
/// it pairs `AuthUser` with `password_hash`. Write the columns and impls by
/// hand only for a user model that generator didn't produce, and read that
/// section first if you do: the columns are the easy part, the route gating
/// is the part that hand-wiring gets wrong.
pub trait TotpUser: MfaUser {
    /// The **active**, confirmed TOTP secret, encrypted (§ 7) — `None` until
    /// the first enrollment is confirmed. Written *only* by
    /// [`confirm_enrollment`]'s atomic promotion (§ 2/6); [`begin_enrollment`]
    /// never touches this column, so a confirmed factor here keeps working
    /// unchanged for as long as a replacement enrollment is pending.
    fn totp_secret_encrypted(&self) -> Option<&str>;

    /// The **pending** TOTP secret awaiting confirmation, encrypted (§ 7) — a
    /// column entirely separate from
    /// [`totp_secret_encrypted`](Self::totp_secret_encrypted) (§ 2/6, this
    /// module's central fix).
    /// [`begin_enrollment`] writes only this column; [`confirm_enrollment`]
    /// reads it, and on a valid code, atomically copies it into
    /// `totp_secret_encrypted` and clears this one back to `None`. `None`
    /// means there is nothing to confirm right now — either nothing has ever
    /// been started, or the most recent enrollment already settled (confirmed
    /// or superseded by a later `begin_enrollment`).
    fn totp_pending_secret_encrypted(&self) -> Option<&str>;

    /// When the **active** secret was confirmed with a first valid code.
    /// `None` means no factor has ever been confirmed — check
    /// [`totp_pending_secret_encrypted`](Self::totp_pending_secret_encrypted)
    /// separately to tell "never enrolled" apart from "a first enrollment is
    /// pending" (both must fail a challenge identically, § 2, but they are no
    /// longer ambiguous in storage the way an earlier version of this column
    /// pair was). Once set, stays `Some` — and unchanged — through any number
    /// of pending re-enrollments; only a successful [`confirm_enrollment`]
    /// promotion ever updates it again (to the new confirmation time).
    fn totp_verified_at(&self) -> Option<i64>;

    /// The most recent TOTP time step the **active** secret has successfully
    /// proven — the replay ratchet (§ 5). `None` before the first successful
    /// challenge or confirmation. Has no pending-secret counterpart: there is
    /// nothing to ratchet until [`confirm_enrollment`] promotes a secret into
    /// `totp_secret_encrypted` for the first time.
    fn totp_last_used_step(&self) -> Option<i64>;

    /// Column name for [`totp_secret_encrypted`](Self::totp_secret_encrypted).
    const TOTP_SECRET_FIELD: FieldRef<Self, Option<String>> =
        FieldRef::new("totp_secret_encrypted");
    /// Column name for
    /// [`totp_pending_secret_encrypted`](Self::totp_pending_secret_encrypted).
    const TOTP_PENDING_SECRET_FIELD: FieldRef<Self, Option<String>> =
        FieldRef::new("totp_pending_secret_encrypted");
    /// Column name for [`totp_verified_at`](Self::totp_verified_at).
    const TOTP_VERIFIED_AT_FIELD: FieldRef<Self, Option<i64>> = FieldRef::new("totp_verified_at");
    /// Column name for [`totp_last_used_step`](Self::totp_last_used_step).
    const TOTP_LAST_USED_STEP_FIELD: FieldRef<Self, Option<i64>> =
        FieldRef::new("totp_last_used_step");
    /// Column name for this resource's `#[key]` column — `claim_step` needs
    /// it to target the conditional `UPDATE` at one row. Named like every
    /// other column const here rather than assumed to be `"id"`, so a model
    /// that names its key column something else still works.
    const ID_FIELD: FieldRef<Self, <Self as Resource>::Id> = FieldRef::new("id");
}

/// One issued recovery code (§ 3). Implement on a dedicated resource — a
/// separate table, one row per code — the same shape [`crate::api_token`]'s
/// `ApiTokenRecord` uses for issued API tokens, and for the same reason: a
/// user's ten codes are ten independently single-use credentials, not one
/// column.
pub trait RecoveryCodeRecord: Resource {
    /// This row's id (its `#[key]` column) — needed to claim it atomically by
    /// id once [`consume_recovery_code`] has found the matching hash by
    /// scanning, the same way [`crate::api_token::revoke_token`] takes an
    /// explicit id rather than assuming one naming convention. Named
    /// `code_id` rather than `id` because `#[derive(toasty::Model)]` already
    /// generates an inherent `id()` on the same struct — a same-named trait
    /// method would collide with it (ambiguous, not overridden).
    fn code_id(&self) -> <Self as Resource>::Id;
    /// The id of the user this code belongs to: the same type as this row's key, which is the
    /// user model's key type (an existing `-> i64` impl on an `i64`-keyed model still compiles).
    fn user_id(&self) -> <Self as Resource>::Id;
    /// The Argon2 hash of this code (see [`crate::hash_password`]).
    fn code_hash(&self) -> &str;
    /// When this code was consumed, or `None` if it's still live.
    fn used_at(&self) -> Option<i64>;

    /// Column name for [`user_id`](Self::user_id).
    const USER_ID_FIELD: FieldRef<Self, <Self as Resource>::Id> = FieldRef::new("user_id");
    /// Column name for [`code_hash`](Self::code_hash).
    const CODE_HASH_FIELD: FieldRef<Self, String> = FieldRef::new("code_hash");
    /// Column name for [`used_at`](Self::used_at).
    const USED_AT_FIELD: FieldRef<Self, Option<i64>> = FieldRef::new("used_at");
    /// Column name for this resource's `#[key]` column — [`consume_recovery_code`]
    /// needs it to claim a matched row atomically by id. Named like every
    /// other column const here rather than assumed to be `"id"`, so a model
    /// that names its key column something else still works.
    const ID_FIELD: FieldRef<Self, <Self as Resource>::Id> = FieldRef::new("id");
}

// --- Enrollment (§ 2, § 6) ------------------------------------------------------

/// What [`begin_enrollment`] hands back for the app to show the user — the
/// secret is already persisted (pending) by the time this returns; nothing here
/// needs to be stored by the caller.
#[derive(Debug, Clone)]
pub struct Enrollment {
    /// The secret, base32-encoded, for manual entry (the fallback when a user
    /// can't scan a QR code).
    pub secret_base32: String,
    /// The `otpauth://totp/...` URI — render this as a QR code (this crate
    /// doesn't draw one; any QR-rendering crate/JS library takes a URI string).
    pub provisioning_uri: String,
}

/// Start enrolling `user_id` in TOTP. **Requires the caller's current
/// password** (§ 6) — verified here, in constant time via
/// [`crate::verify_password`], not left to the caller to have checked
/// separately. Wrong password ⇒ `Err(Error::unauthorized(_))`, and nothing is
/// generated or persisted.
///
/// This function answers "was that the password?" on every call, so it needs
/// the same rate-limit wiring as the challenge functions — see the module
/// docs' "Rate limiting" section.
///
/// The password check is this function's own floor, **not the whole gate**:
/// when the account already has a confirmed factor, the route calling this —
/// and the one calling [`confirm_enrollment`], which checks nothing itself —
/// must also require an **elevated** session, or a password-only session can
/// enroll and confirm its own authenticator over the victim's factor. See the
/// module docs' "What this does not do" for the rule, the first-enrollment
/// exemption, and the takeover that skipping it rebuilds; the guard of
/// the library routes (`mfa_routes_with`, `passkey_routes_with`) is that gate.
///
/// On success: generates a fresh secret — `SECRET_BYTES` bytes straight
/// from the CSPRNG, minted here and nowhere else, never re-used or accepted
/// from a caller; § 5's promotion-time replay argument rests on that
/// freshness — encrypts it under the **current** `secret_key_base` (§ 7), and
/// writes it to
/// [`TotpUser::totp_pending_secret_encrypted`] — **and nothing else**. This
/// function never touches `totp_secret_encrypted`, `totp_verified_at`, or
/// `totp_last_used_step`, and never deletes a recovery code (§ 2/6 — this is
/// the module's central fix: those columns and rows belong to the *active*,
/// already-proven factor, and only [`confirm_enrollment`] ever changes them,
/// atomically, once the *new* secret is proven). Concretely: an account with
/// a confirmed factor keeps that exact factor — same secret, same replay
/// ratchet, same ten recovery codes — fully working for as long as a
/// re-enrollment sits unconfirmed, however long that is. Re-running this
/// simply overwrites the pending secret (there is only ever one live pending
/// secret at a time), discarding a previous *unconfirmed* enrollment; it
/// never demotes a confirmed one. The pending secret cannot satisfy a
/// challenge — [`verify_and_consume_totp_code`] never reads this column — and
/// cannot promote itself; only [`confirm_enrollment`] proves it.
pub async fn begin_enrollment<U: TotpUser>(
    repo: &Repo,
    secret_key_base: &str,
    user_id: U::Id,
    current_password: &str,
    issuer: &str,
    account_name: &str,
) -> Result<Enrollment> {
    let user = repo.fetch_or_404::<U>(user_id).await?;
    if !crate::verify_password_async(current_password, user.password_hash()).await? {
        return Err(Error::unauthorized(
            "re-enter your current password to set up two-factor authentication",
        ));
    }

    let mut secret = [0u8; SECRET_BYTES];
    rand::rng().fill_bytes(&mut secret);
    let secret_base32 = data_encoding::BASE32_NOPAD.encode(&secret);
    let uri = provisioning_uri(issuer, account_name, &secret_base32);
    let secret_encrypted = encrypt_secret(secret_key_base, &secret)?;

    repo.update_with::<U>(
        user_id,
        Changeset::new().put(U::TOTP_PENDING_SECRET_FIELD, secret_encrypted),
    )
    .await?;

    Ok(Enrollment {
        secret_base32,
        provisioning_uri: uri,
    })
}

/// Atomically claim `step` as this account's newest proven TOTP step against
/// whichever secret currently sits in `secret_field` (§ 5). It is one of the two
/// writers of `totp_last_used_step`. The other is [`claim_promotion`], which
/// [`confirm_enrollment`] calls under the user-row lock. [`begin_enrollment`]
/// never touches this column.
///
/// One conditional `UPDATE … WHERE totp_last_used_step IS NULL OR
/// totp_last_used_step < step`, the same shape [`crate::revoke_sessions`]
/// uses, so two concurrent requests racing the same valid code can't both
/// win. The `UPDATE` also requires the row to still hold `secret_encrypted` in
/// `secret_field` — the exact column and ciphertext the submitted code was
/// validated against. That guard closes a microsecond TOCTOU between the
/// caller's read-and-validate and this write: without it, a concurrent write
/// to that same column (a re-enrolment promoting a new secret) could let this
/// call's stale read count as proof of whatever the row holds *now*, not what
/// it held when the code was checked. With it, the claim simply misses — a
/// code stops counting the instant the secret it proved is gone from that
/// column.
///
/// [`verify_and_consume_totp_code`] calls this with `secret_field =
/// U::TOTP_SECRET_FIELD` (the **active** column): an ordinary challenge.
/// Returns whether this call's `UPDATE` matched a row.
async fn claim_step<U: TotpUser>(
    repo: &Repo,
    user_id: U::Id,
    step: i64,
    secret_field: FieldRef<U, Option<String>>,
    secret_encrypted: &str,
) -> Result<bool> {
    let last_field = U::TOTP_LAST_USED_STEP_FIELD;
    let query = repo
        .query::<U>()
        .filter(U::ID_FIELD.eq(user_id))
        .filter(secret_field.eq(secret_encrypted));
    // The ratchet: only a step newer than the last one that this secret proved. A promotion
    // does not come here (see `claim_promotion`).
    let query = query.filter(last_field.is_null().or(last_field.lt(step)));
    let changes = Changeset::new().put(U::TOTP_LAST_USED_STEP_FIELD, step);
    // A server-side write on an app-owned model: skip its `#[rush(validate)]` hook
    // (`update_all` refuses a hooked resource), per-field rules still apply.
    let affected = query.update_all_skipping_hook(changes).await?;
    Ok(affected > 0)
}

/// What [`confirm_enrollment`] did.
#[derive(Debug)]
#[non_exhaustive]
pub enum ConfirmOutcome {
    /// A wrong code, nothing pending, a decrypt failure, or a lost race. Nothing changed.
    Invalid,
    /// The account holds a confirmed factor and the session is not elevated. Nothing changed.
    /// Send the user to the challenge.
    NeedsElevation,
    /// TOTP is active.
    Confirmed {
        /// The new recovery codes, in the clear. Show them once.
        codes: Vec<String>,
        /// Whether this was the first confirmed factor of the account. Only then may a
        /// session that was not elevated become elevated.
        first_factor: bool,
    },
}

/// What [`claim_promotion`] did.
enum Promotion {
    Won { first_factor: bool },
    Lost,
    NeedsElevation,
}

/// Promote the pending secret to active, under the user-row lock.
///
/// The transaction locks the user row first. Then it reads the stored row and makes three
/// checks. The pending column must still hold `pending`, the ciphertext that the code proved.
/// A newer `begin_enrollment`, or a confirm that won first, leaves a different value. Next, it
/// counts the factors on the stored row: the TOTP state and `other_factor`. If a factor exists
/// and `elevated` is false, it writes nothing. Last, one write copies the pending ciphertext to
/// the active column, sets `totp_verified_at`, sets the ratchet to `step` and clears the
/// pending column.
///
/// The promotion does not compare `step` with the old ratchet (see the module docs, § 5). The
/// equality check on the pending column gives one winner for each pending secret.
async fn claim_promotion<U, F>(
    repo: &Repo,
    user_id: U::Id,
    pending: &str,
    step: i64,
    now: i64,
    elevated: bool,
    other_factor: F,
) -> Result<Promotion>
where
    U: TotpUser,
    F: AsyncFnOnce(&mut onrush_orm::TxRepo<'_>) -> Result<bool>,
{
    repo.transaction(async |tx| {
        // The lock first: the order of every factor write is the user row, then the others.
        tx.lock_row::<U>(user_id).await?;
        let Some(stored) = tx.fetch::<U>(user_id).await? else {
            return Ok(Promotion::Lost);
        };
        if stored.totp_pending_secret_encrypted() != Some(pending) {
            return Ok(Promotion::Lost);
        }
        let has_factor = stored.totp_verified_at().is_some() || other_factor(tx).await?;
        if has_factor && !elevated {
            return Ok(Promotion::NeedsElevation);
        }
        tx.update_with_skipping_hook::<U>(
            user_id,
            Changeset::new()
                .put(U::TOTP_LAST_USED_STEP_FIELD, step)
                .put(U::TOTP_SECRET_FIELD, pending)
                .put(U::TOTP_VERIFIED_AT_FIELD, now)
                .put(U::TOTP_PENDING_SECRET_FIELD, None::<String>),
        )
        .await?;
        Ok(Promotion::Won {
            first_factor: !has_factor,
        })
    })
    .await
}

/// Confirm a **pending** enrollment with a first valid code (§ 2/6).
///
/// [`ConfirmOutcome::Invalid`] means a wrong code, no pending enrollment to
/// confirm (never started with [`begin_enrollment`], or the most recent one
/// already settled — confirmed or superseded by a later `begin_enrollment`),
/// or a decrypt failure (§ 7 — see the note below). The caller can't tell
/// these apart, matching this crate's usual "don't distinguish invalid-shaped
/// outcomes" posture. In particular, calling this again after a successful
/// confirm is a no-op: `Invalid`, no new codes, nothing about the account
/// changes — because the pending secret that code proved was already cleared
/// by that first success (see below), so there is nothing left here for a
/// repeat call to find.
///
/// **The factor gate.** The function performs no password or session check.
/// The route in front of it must check the elevation, as for
/// [`begin_enrollment`] (see the module docs' "What this does not do"), and
/// pass the result as `elevated`. A route may skip that check when the account
/// has no confirmed factor: a first enrolment needs no elevation. A snapshot
/// of the user decides that, and a parallel request can confirm a factor after
/// the snapshot. So this function decides again on the locked row. It locks
/// the user row, then counts the factors of the stored row: the TOTP state and
/// `other_factor`. `other_factor` reads the other factors on the open
/// transaction, such as `passkey::has_passkey_in_tx`. An app with no
/// other factor passes `async |_| Ok(false)`. If a factor exists and `elevated`
/// is false, the function writes nothing and returns
/// [`ConfirmOutcome::NeedsElevation`]. Send the user to the challenge.
/// [`ConfirmOutcome::Confirmed`] carries `first_factor`. Elevate a session that
/// was not elevated only when it is true. The passkey side is
/// `passkey::finish_registration`, which takes the same lock first.
///
/// On a valid code: **atomically promotes** the pending secret to active via
/// `claim_promotion` — under the user-row lock, one write copies the pending
/// ciphertext into `totp_secret_encrypted`, sets `totp_verified_at` to now,
/// sets `totp_last_used_step` to the confirming code's step (so that exact
/// code can't immediately be replayed either), and clears
/// `totp_pending_secret_encrypted` back to `None` — and only the *first*
/// confirm for this pending secret can win (see the module docs' § 5 for why
/// this can't replay a step already spent against whatever was active
/// before). Losing that race (a second confirm, concurrent or sequential)
/// returns `Invalid` without touching anything else.
///
/// **Only the winner** then — and only then — deletes every recovery code the
/// *previous* enrollment minted and mints [`RECOVERY_CODE_COUNT`] fresh ones,
/// returning the **plaintext** codes for the caller to show the user now; this
/// is the only time they're ever recoverable. This ordering is the other half
/// of this module's central fix (§ 2/6): the old factor and its old recovery
/// codes stay fully live for the *entire* time an enrollment sits pending —
/// they are retired in the same breath the replacement is proven, never
/// before, so a user who never confirms (or fumbles the code) never loses
/// anything, and a user re-enrolling because their codes leaked is protected
/// by the old codes right up until the new factor is confirmed, not merely
/// until they start typing. The ten inserts run inside one database
/// transaction, so a failure partway through never leaves the account
/// confirmed with a partial batch; their Argon2 hashes are computed *before*
/// the transaction opens, because ten Argon2id hashes are on the order of a
/// second of CPU and SQLite serializes writers — hashing while holding the
/// write lock would stall every other writer in the app behind one user's
/// enrollment.
///
/// The delete also runs just *before* that transaction, not inside it:
/// [`onrush_orm::tx`]'s `TxRepo` (unlike [`Repo`]) has no scoped
/// `query`/`destroy_all` builder, only whole-table `list`, and looping every
/// row of the recovery-codes table — across *every* user, not just this one
/// — to find this user's the hard way, on every confirm, would turn a rare
/// per-user action into a full-table scan that gets slower as the app grows.
/// A scoped `destroy_all` outside the transaction is the honest trade, and
/// honesty means enumerating both crash windows it leaves, in order:
///
/// - **Between the promotion commit and the delete**: the *new* factor is
///   active while the *old* enrollment's ten codes are still live. This is
///   the window § 2/6's reordering **moved**, not removed — retiring the
///   codes after promotion instead of at `begin_enrollment` is what keeps a
///   never-confirmed re-enrollment from costing the user anything, and the
///   price is that a crash landing here fails **open** for exactly those ten
///   codes: each one still clears a challenge until a later successful
///   confirm (or an app-level regenerate/disable) retires it. For the
///   "re-enrolling because my codes leaked" user these docs reason about
///   elsewhere, that means the leaked codes can outlive the secret rotation
///   until the flow is re-run to completion — a crash-only residue, but a
///   real one, and the one place this function's ordering trades away
///   fail-closed.
/// - **Between the delete and the insert**: the account is confirmed with
///   zero recovery codes until the user re-enrolls or regenerates them —
///   inconvenient, not insecure; this half fails closed.
///
/// One caller-facing consequence either way: once the promotion
/// has committed, the factor is **active** — so if the delete or an insert
/// after it fails, the caller sees `Err` while the account is in fact
/// confirmed, and the plaintext codes are never returned (the codes screen
/// never renders). Treat an `Err` here as "confirmed, but recovery codes in
/// an unknown state" — offer a regenerate-codes path, don't assume the
/// confirm didn't happen.
///
/// A decrypt failure (a corrupt row, or — far more likely — a
/// `SECRET_KEY_BASE` that has rotated fully out of the ring, § 7) is treated
/// as `Invalid`, the same as a wrong code, rather than propagated as an
/// error: surfacing it as a 500 would turn a key-rotation mistake into an
/// outage page instead of a clean "that code didn't work," and would hand an
/// attacker tampering with a stored ciphertext a status-code side channel
/// this module doesn't grant anywhere else. It's still logged loudly, the
/// same trade-off [`crate::api_token::ApiTokenVerifier`] makes for a failed
/// token lookup — an operator watching for a botched rotation needs to see
/// it, even though the caller doesn't.
///
/// **Does a pending enrollment expire?** Deliberately no — no TTL column, no
/// background sweep. Two things would have to *both* be true for a stale
/// pending secret to matter, and neither is: (1) it would need to put the
/// *active* factor or its recovery codes at risk, which it structurally
/// cannot — [`begin_enrollment`] never touches them, so an abandoned pending
/// secret leaves the confirmed factor exactly as protected a year later as it
/// was the day it was started; or (2) confirming it blind would need to be a
/// realistic attack, and this function is already the module docs' "Rate
/// limiting" section's `confirm_enrollment` case — the exact 10⁶-guess oracle
/// callers are *required* to rate-limit the same as a real challenge. A stale
/// pending secret sitting unconfirmed forever costs one unused row; it does
/// not widen the guessing window beyond whatever the mandatory rate limit
/// already bounds it to. Adding an expiry would only add a second thing for a
/// caller to get wrong (a sweep job, or a lazy check that still leaves the row
/// behind) for a property the rate limit already guarantees.
pub async fn confirm_enrollment<U, R, F>(
    repo: &Repo,
    secrets: &[&str],
    user_id: U::Id,
    code: &str,
    elevated: bool,
    other_factor: F,
) -> Result<ConfirmOutcome>
where
    U: TotpUser,
    R: RecoveryCodeRecord + Resource<Id = U::Id>,
    F: AsyncFnOnce(&mut onrush_orm::TxRepo<'_>) -> Result<bool>,
{
    let normalized = normalize_totp_code(code);
    let log = crate::IdLog::new(user_id);
    let user = repo.fetch_or_404::<U>(user_id).await?;
    let Some(pending_encrypted) = user.totp_pending_secret_encrypted() else {
        return Ok(ConfirmOutcome::Invalid);
    };
    let secret = match decrypt_secret_any(secrets, pending_encrypted) {
        Ok(secret) => secret,
        Err(e) => {
            tracing::warn!(
                error = %e,
                user_id = log.int(),
                user_uuid = log.uuid(),
                "TOTP pending secret failed to decrypt during confirm_enrollment (treating code as invalid)"
            );
            return Ok(ConfirmOutcome::Invalid);
        }
    };
    let now = tokens::now_secs();
    let Some(step) = matching_step(&secret, now, &normalized) else {
        return Ok(ConfirmOutcome::Invalid);
    };

    let first_factor = match claim_promotion::<U, F>(
        repo,
        user_id,
        pending_encrypted,
        step,
        now,
        elevated,
        other_factor,
    )
    .await?
    {
        Promotion::Won { first_factor } => first_factor,
        // Lost the race: another confirm (concurrent, or simply earlier) already won this exact
        // pending secret, or a concurrent `begin_enrollment` overwrote it with a newer one. Mint
        // nothing: either the winner already did, or this code proved nothing here.
        Promotion::Lost => return Ok(ConfirmOutcome::Invalid),
        Promotion::NeedsElevation => return Ok(ConfirmOutcome::NeedsElevation),
    };

    // We won the promotion, so we're the only caller that will ever mint
    // recovery codes for this confirmation. Retire the OLD factor's codes —
    // safe only now, with the replacement proven and active — before
    // inserting the new ten (see the doc above for why this delete isn't
    // inside the transaction below).
    repo.query::<R>()
        .filter(R::USER_ID_FIELD.eq(user_id))
        .destroy_all()
        .await?;

    // Hash before opening the transaction — see the doc above: ~1s of Argon2
    // must not run while holding SQLite's write lock.
    let plain_codes = generate_recovery_codes();
    let mut hashes = Vec::with_capacity(plain_codes.len());
    for plain in &plain_codes {
        hashes.push(crate::hash_password_async(&normalize_recovery_code(plain)).await?);
    }

    repo.transaction(async |tx| {
        for hash in hashes {
            tx.create_with::<R>(
                Changeset::new()
                    .put(R::USER_ID_FIELD, user_id)
                    .put(R::CODE_HASH_FIELD, hash),
            )
            .await?;
        }
        Ok(())
    })
    .await?;

    Ok(ConfirmOutcome::Confirmed {
        codes: plain_codes,
        first_factor,
    })
}

// --- Challenge verification (§ 5, § 8) ------------------------------------------

/// Verify a submitted TOTP code for `user_id` and, if valid, atomically claim
/// its step (§ 5) so it — and every code from an earlier step — can never be
/// accepted again. `Ok(true)` only for a code that is both cryptographically
/// correct for a **confirmed** secret (§ 2: an unconfirmed/pending secret
/// always returns `Ok(false)`, never an error, so a caller can't distinguish
/// "wrong code" from "not enrolled yet" — same non-enumeration posture as
/// [`crate::authenticate`]) and newer than the last step this account
/// consumed.
///
/// Does not touch the session — call [`elevate_session`] yourself on `Ok(true)`
/// (see the module docs' § 4). Does not rate-limit — see the module docs' "Rate
/// limiting" section for how to wire [`crate::RateLimiter`] around this.
///
/// A decrypt failure (§ 7's rotation gap, or a corrupt row) is treated as
/// `Ok(false)` rather than propagated as an error — see [`confirm_enrollment`]'s
/// doc for why a clean, logged failure beats a 500 here.
pub async fn verify_and_consume_totp_code<U: TotpUser>(
    repo: &Repo,
    secrets: &[&str],
    user_id: U::Id,
    code: &str,
) -> Result<bool> {
    let log = crate::IdLog::new(user_id);
    let Some(user) = repo.fetch::<U>(user_id).await? else {
        return Ok(false);
    };
    // Defense in depth against rows this module didn't write — NOT the § 2
    // enforcement. Within this module's own writes this check can never fire
    // on its own: `claim_promotion` sets `totp_secret_encrypted` and
    // `totp_verified_at` in one UPDATE, so the active secret below is `Some`
    // exactly when this is, and a pending secret structurally never reaches
    // the column this function reads (that's § 2's actual mechanism). But
    // these columns belong to the app's model, and a row that grew an active
    // secret some other way — say, data hand-migrated from the old
    // single-column schema, where an in-flight enrollment's unconfirmed
    // secret sat in `totp_secret_encrypted` with `totp_verified_at` NULL —
    // must still fail every challenge until something confirms it.
    if user.totp_verified_at().is_none() {
        return Ok(false);
    }
    let Some(encrypted) = user.totp_secret_encrypted() else {
        return Ok(false);
    };
    let secret = match decrypt_secret_any(secrets, encrypted) {
        Ok(secret) => secret,
        Err(e) => {
            tracing::warn!(
                error = %e,
                user_id = log.int(),
                user_uuid = log.uuid(),
                "TOTP secret failed to decrypt (treating code as invalid)"
            );
            return Ok(false);
        }
    };
    let now = tokens::now_secs();
    let normalized = normalize_totp_code(code);
    let Some(step) = matching_step(&secret, now, &normalized) else {
        return Ok(false);
    };
    // Fast-path optimization only, not the enforcement: skip the write
    // entirely when this (possibly slightly stale) read already shows the
    // step can't win. `claim_step` re-checks against the live row, so this
    // check being wrong or absent would only cost an extra `UPDATE`, never
    // correctness.
    if let Some(last) = user.totp_last_used_step()
        && step <= last
    {
        return Ok(false); // replay: this step (or an earlier one) already spent
    }

    claim_step::<U>(repo, user_id, step, U::TOTP_SECRET_FIELD, encrypted).await
}

/// Verify a submitted recovery code for `user_id` and, if it matches an unused
/// one, atomically consume it (§ 3). `Ok(true)` for a first, correct
/// presentation of a live code; `Ok(false)` for a wrong code, an already-used
/// one, or a code belonging to someone else.
///
/// Does not touch the session — call [`elevate_session`] yourself on `Ok(true)`.
/// Does not rate-limit — see the module docs.
pub async fn consume_recovery_code<T: RecoveryCodeRecord>(
    repo: &Repo,
    user_id: T::Id,
    code: &str,
) -> Result<bool> {
    let normalized = normalize_recovery_code(code);
    let candidates = repo
        .query::<T>()
        .filter(T::USER_ID_FIELD.eq(user_id))
        .filter(T::USED_AT_FIELD.is_null())
        .all()
        .await?;
    for candidate in candidates {
        if crate::verify_password_async(&normalized, candidate.code_hash()).await? {
            // Atomically claim it: a retry racing this same request (or a
            // second, concurrent attempt at the same code) must not also win.
            let affected = repo
                .query::<T>()
                .filter(T::ID_FIELD.eq(candidate.code_id()))
                .filter(T::USED_AT_FIELD.is_null())
                // A server-side write on an app-owned model: skip its `#[rush(validate)]` hook
                // (`update_all` refuses a hooked resource), per-field rules still apply.
                .update_all_skipping_hook(
                    Changeset::new().put(T::USED_AT_FIELD, tokens::now_secs()),
                )
                .await?;
            return Ok(affected > 0);
        }
    }
    Ok(false)
}

// --- Disabling TOTP ------------------------------------------------------------------

/// Turn TOTP off for `user` and sign the account out on every other device. Returns the new
/// `auth_version`, or `None` when nothing changed.
///
/// This function checks **no credential**. The route in front of it must require an elevated
/// session and the current password (the `POST /mfa/disable` route of
/// [`mfa_routes_with`](crate::mfa_routes_with) does both, with a rate limit).
///
/// `user` is the row that the route loaded. The write is one conditional `UPDATE`. It clears the
/// active secret, the pending secret, `totp_verified_at` and the replay ratchet, and it adds one
/// to `auth_version`. It matches only while the row still holds the active secret that `user`
/// holds. So a concurrent re-enrolment that promoted a new secret first makes this call miss
/// (`None`), and the new factor stays. After the `UPDATE`, every recovery code of the account is
/// deleted.
///
/// A passkey removal that runs at the same time cannot undo this call's decision. This call and
#[cfg_attr(
    feature = "passkeys",
    doc = " [`remove_unless_last_factor`](crate::passkey::remove_unless_last_factor) lock the"
)]
#[cfg_attr(
    not(feature = "passkeys"),
    doc = " `remove_unless_last_factor` lock the"
)]
/// user row first and read the other factor under that lock. This call alone may still leave the
/// account with no factor. For a call that refuses to do so, use [`disable_totp_keeping_factor`].
///
/// The caller re-issues its own session at the returned version
/// ([`SessionAuth::log_in_revocable`]) and calls
/// [`notify_credential_revoked`](onrush_web::authz::notify_credential_revoked).
pub async fn disable_totp<U: TotpUser, R: RecoveryCodeRecord + Resource<Id = U::Id>>(
    repo: &Repo,
    user: &U,
) -> Result<Option<i64>> {
    match disable_totp_inner::<U, R, NoOtherFactor>(repo, user, None).await? {
        DisableOutcome::Disabled(version) => Ok(Some(version)),
        DisableOutcome::Changed | DisableOutcome::LastFactor => Ok(None),
    }
}

/// How [`disable_totp_keeping_factor`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisableOutcome {
    /// TOTP is off. The value is the new `auth_version`.
    Disabled(i64),
    /// The factor changed in another request (a new enrolment, or another disable). Nothing
    /// changed.
    Changed,
    /// TOTP is the last confirmed factor, so it stays. Nothing changed.
    LastFactor,
}

/// The placeholder type of "no guard".
type NoOtherFactor = fn(&mut onrush_orm::TxRepo<'_>) -> std::future::Ready<Result<bool>>;

/// [`disable_totp`] that refuses when no other confirmed factor is left.
///
/// The call locks the user row, then reads the other factors under that lock through
/// `other_factor`. That closure receives the open transaction. It answers whether the account
/// holds a confirmed factor that is not TOTP. Then the call decides and writes, in one
/// transaction. A passkey removal that holds the same lock cannot run between the check and the
/// write, so the account cannot end with no factor. Both sides must lock the user row. The
#[cfg_attr(
    feature = "passkeys",
    doc = " passkey side is [`remove_unless_last_factor`](crate::passkey::remove_unless_last_factor)."
)]
#[cfg_attr(
    not(feature = "passkeys"),
    doc = " passkey side is `remove_unless_last_factor`."
)]
/// This function checks no credential, as [`disable_totp`] does not.
pub async fn disable_totp_keeping_factor<U, R, F>(
    repo: &Repo,
    user: &U,
    other_factor: F,
) -> Result<DisableOutcome>
where
    U: TotpUser,
    R: RecoveryCodeRecord + Resource<Id = U::Id>,
    F: AsyncFnOnce(&mut onrush_orm::TxRepo<'_>) -> Result<bool>,
{
    disable_totp_inner::<U, R, F>(repo, user, Some(other_factor)).await
}

async fn disable_totp_inner<U, R, F>(
    repo: &Repo,
    user: &U,
    other_factor: Option<F>,
) -> Result<DisableOutcome>
where
    U: TotpUser,
    R: RecoveryCodeRecord + Resource<Id = U::Id>,
    F: AsyncFnOnce(&mut onrush_orm::TxRepo<'_>) -> Result<bool>,
{
    let Some(secret) = user.totp_secret_encrypted() else {
        return Ok(DisableOutcome::Changed);
    };
    let user_id = user
        .rush_key()
        .ok_or_else(|| Error::internal("the user row has no key"))?;
    let outcome = repo
        .transaction(async |tx| {
            // The lock first. Every read below sees the state that no other writer can change.
            tx.lock_row::<U>(user_id).await?;
            let Some(stored) = tx.fetch::<U>(user_id).await? else {
                return Ok(DisableOutcome::Changed);
            };
            // Only while the row still holds the active secret that `user` holds. A concurrent
            // re-enrolment that promoted a new secret first leaves the new factor in place.
            if stored.totp_secret_encrypted() != Some(secret) {
                return Ok(DisableOutcome::Changed);
            }
            if let Some(other_factor) = other_factor
                && !other_factor(tx).await?
            {
                return Ok(DisableOutcome::LastFactor);
            }
            let target = stored.auth_version() + 1;
            // A server-side write on an app-owned model: skip its `#[rush(validate)]` hook.
            tx.update_with_skipping_hook::<U>(
                user_id,
                Changeset::new()
                    .put(U::TOTP_SECRET_FIELD, None::<String>)
                    .put(U::TOTP_PENDING_SECRET_FIELD, None::<String>)
                    .put(U::TOTP_VERIFIED_AT_FIELD, None::<i64>)
                    .put(U::TOTP_LAST_USED_STEP_FIELD, None::<i64>)
                    .put(FieldRef::<U, Option<i64>>::new("auth_version"), target),
            )
            .await?;
            Ok(DisableOutcome::Disabled(target))
        })
        .await?;
    if matches!(outcome, DisableOutcome::Disabled(_)) {
        repo.query::<R>()
            .filter(R::USER_ID_FIELD.eq(user_id))
            .destroy_all()
            .await?;
    }
    Ok(outcome)
}

// --- Session elevation (§ 4) -----------------------------------------------------

/// Mark `session` as having passed `user`'s second-factor challenge, for
/// `U::MFA_ELEVATION_TTL` — call this only from a challenge success path
/// ([`verify_and_consume_totp_code`]/[`consume_recovery_code`] returning
/// `true`; a future WebAuthn assertion), never from a plain login. `user` must
/// be **freshly loaded** (as it already is, coming out of either verification
/// call above), so its `auth_version` is current — see the module docs' § 4 for
/// why that's what ties elevation to revocation.
pub fn elevate_session<U: MfaUser>(session: &Session, user: &U) {
    session.mfa_elevate(user.auth_version(), U::MFA_ELEVATION_TTL);
}

/// Extractor for routes that require an **elevated** session — a login that has
/// also cleared a second-factor challenge, not just the first (§ 4). Rejects
/// with a `303` to [`MfaUser::MFA_CHALLENGE_PATH`] if the session isn't logged
/// in at all (same as [`crate::CurrentUser`]), or is logged in but not
/// elevated, or was elevated but the elevation expired, or — the revocation
/// case § 4 is built around — the user's `auth_version` has moved since either
/// login or elevation happened.
pub struct RequireMfa<U>(pub U);

impl<U: MfaUser> FromRequestParts<AppState> for RequireMfa<U> {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Response> {
        let session = Session::from_request_parts(parts, state).await?;
        let user = load_current_user::<U>(&session, state).await?;
        if session.mfa_elevated(user.auth_version()) {
            Ok(RequireMfa(user))
        } else {
            Err(mfa_challenge_redirect::<U>(&session))
        }
    }
}

/// The rejection [`RequireMfa`] sends a logged-in-but-not-elevated browser: a
/// `303` to [`MfaUser::MFA_CHALLENGE_PATH`] with an explanatory flash. Public
/// for the same reason [`crate::login_redirect`] is: a fixed-signature
/// `Controller` action can't grow a `RequireMfa` extractor parameter, so it
/// needs to produce the same rejection by hand.
pub fn mfa_challenge_redirect<U: MfaUser>(session: &Session) -> Response {
    onrush_web::redirect_with_flash(
        session,
        U::MFA_CHALLENGE_PATH,
        onrush_web::Flash::Warning,
        "Please complete two-factor authentication to continue.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`confirm_enrollment`] from an elevated session, in the shape the tests read: the
    /// codes, or `None` when nothing changed.
    async fn confirm_elevated<U, R>(
        repo: &Repo,
        secrets: &[&str],
        user_id: U::Id,
        code: &str,
    ) -> Result<Option<Vec<String>>>
    where
        U: TotpUser,
        R: RecoveryCodeRecord + Resource<Id = U::Id>,
    {
        Ok(
            match confirm_enrollment::<U, R, _>(repo, secrets, user_id, code, true, async |_| {
                Ok(false)
            })
            .await?
            {
                ConfirmOutcome::Confirmed { codes, .. } => Some(codes),
                ConfirmOutcome::Invalid | ConfirmOutcome::NeedsElevation => None,
            },
        )
    }

    // --- RFC 6238 Appendix B test vectors (SHA1 mode) --------------------------
    //
    // The RFC's own vectors use 8-digit truncation; this crate always emits 6.
    // Truncating decimal digits is exactly "mod a smaller power of ten," and
    // 10^6 divides 10^8, so the last 6 digits of the RFC's 8-digit values are
    // *also* what a correct 6-digit implementation must produce for the same
    // (secret, counter). Checking against `expected_8_digit % 1_000_000` is
    // therefore a faithful check against the official vectors, not an
    // approximation.
    #[test]
    fn rfc6238_sha1_test_vectors() {
        let secret = b"12345678901234567890"; // RFC 6238 Appendix B's SHA1 secret
        let cases: &[(i64, u32)] = &[
            (59, 94_287_082),
            (1_111_111_109, 7_081_804),
            (1_111_111_111, 14_050_471),
            (1_234_567_890, 89_005_924),
            (2_000_000_000, 69_279_037),
            (20_000_000_000, 65_353_130),
        ];
        for &(time, expected_8_digit) in cases {
            let counter = step_for(time) as u64;
            let expected_6_digit = format!("{:06}", expected_8_digit % 1_000_000);
            assert_eq!(
                hotp_code(secret, counter),
                expected_6_digit,
                "mismatch at time={time}"
            );
        }
    }

    #[test]
    fn six_digit_codes_are_zero_padded() {
        // A code below 100000 must still render as 6 digits, not fewer.
        assert_eq!(hotp_code(b"12345678901234567890", 1).len(), 6);
    }

    // --- Encryption round-trip and rotation (§ 7) -------------------------------

    #[test]
    fn secret_round_trips_through_encryption() {
        let plaintext = b"a totally real totp secret!";
        let encrypted = encrypt_secret("current-secret-key-base", plaintext).unwrap();
        let decrypted = decrypt_secret_any(&["current-secret-key-base"], &encrypted).unwrap();
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn encrypted_secret_does_not_reveal_the_plaintext() {
        let plaintext = b"a totally real totp secret!";
        let encrypted = encrypt_secret("current-secret-key-base", plaintext).unwrap();
        assert!(!encrypted.contains("totp"));
        // Two encryptions of the same plaintext must differ (random nonce).
        let encrypted_again = encrypt_secret("current-secret-key-base", plaintext).unwrap();
        assert_ne!(encrypted, encrypted_again);
    }

    #[test]
    fn wrong_secret_key_base_fails_to_decrypt() {
        let encrypted = encrypt_secret("current-secret-key-base", b"secret bytes").unwrap();
        assert!(decrypt_secret_any(&["a-different-secret-key-base"], &encrypted).is_err());
    }

    #[test]
    fn rotation_ring_keeps_a_secret_encrypted_under_the_old_key_readable() {
        // Encrypted under the OLD key (before a `SECRET_KEY_BASE` rotation)…
        let encrypted = encrypt_secret("old-secret-key-base", b"secret bytes").unwrap();
        // …still decrypts once the app is configured with [new, old] — the
        // exact ring shape `AppState::secrets()` returns during a rotation.
        let decrypted =
            decrypt_secret_any(&["new-secret-key-base", "old-secret-key-base"], &encrypted)
                .unwrap();
        assert_eq!(decrypted, b"secret bytes");
        // Without the old secret in the ring, it's unreadable.
        assert!(decrypt_secret_any(&["new-secret-key-base"], &encrypted).is_err());
    }

    #[test]
    fn tampered_ciphertext_does_not_decrypt() {
        let encrypted = encrypt_secret("k", b"secret bytes").unwrap();
        let mut bytes = URL_SAFE_NO_PAD.decode(&encrypted).unwrap();
        *bytes.last_mut().unwrap() ^= 0xff;
        let tampered = URL_SAFE_NO_PAD.encode(bytes);
        assert!(decrypt_secret_any(&["k"], &tampered).is_err());
    }

    // --- Recovery code formatting ------------------------------------------------

    #[test]
    fn recovery_codes_are_unique_and_normalize_consistently() {
        let codes = generate_recovery_codes();
        assert_eq!(codes.len(), RECOVERY_CODE_COUNT);
        let normalized: std::collections::HashSet<_> =
            codes.iter().map(|c| normalize_recovery_code(c)).collect();
        assert_eq!(
            normalized.len(),
            RECOVERY_CODE_COUNT,
            "codes must be unique"
        );
        for code in &codes {
            let bare = normalize_recovery_code(code);
            assert_eq!(bare.len(), RECOVERY_CODE_LEN);
            // Re-normalizing a lowercase, whitespace-padded, hyphen-free
            // version must land on the same canonical string.
            let messy = format!(" {} ", bare.to_ascii_lowercase());
            assert_eq!(normalize_recovery_code(&messy), bare);
        }
    }

    #[test]
    fn provisioning_uri_escapes_and_carries_fixed_parameters() {
        let uri = provisioning_uri("My App: Prod", "a b@example.com", "JBSWY3DPEHPK3PXP");
        assert!(uri.starts_with("otpauth://totp/My%20App%3A%20Prod:a%20b%40example.com?"));
        assert!(uri.contains("secret=JBSWY3DPEHPK3PXP"));
        assert!(uri.contains("algorithm=SHA1"));
        assert!(uri.contains("digits=6"));
        assert!(uri.contains("period=30"));
    }

    // --- End-to-end: enrollment → confirm → challenge, against real models -----

    mod flow {
        use super::*;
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
            totp_secret_encrypted: Option<String>,
            #[rush(private)]
            totp_pending_secret_encrypted: Option<String>,
            #[rush(private)]
            totp_verified_at: Option<i64>,
            #[rush(private)]
            totp_last_used_step: Option<i64>,
        }
        impl AuthUser for User {
            fn password_hash(&self) -> &str {
                &self.password_hash
            }
            fn auth_version(&self) -> i64 {
                self.auth_version.unwrap_or(0)
            }
        }
        impl MfaUser for User {}
        impl TotpUser for User {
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

        #[derive(Clone, toasty::Model, Resource)]
        struct RecoveryCode {
            #[key]
            #[auto]
            id: i64,
            #[rush(private)]
            user_id: i64,
            #[rush(private)]
            code_hash: String,
            #[rush(private)]
            used_at: Option<i64>,
        }
        impl RecoveryCodeRecord for RecoveryCode {
            fn code_id(&self) -> i64 {
                self.id
            }
            fn user_id(&self) -> i64 {
                self.user_id
            }
            fn code_hash(&self) -> &str {
                &self.code_hash
            }
            fn used_at(&self) -> Option<i64> {
                self.used_at
            }
        }

        const SECRET_KEY_BASE: &str = "test-secret-key-base-0000000000000000000000";

        async fn repo() -> Option<Repo> {
            let repo = crate::test_support::connect_i64(|| {
                Repo::builder()
                    .register::<User>()
                    .register::<RecoveryCode>()
            })
            .await?;
            crate::test_support::reset(&repo, &["recovery_codes", "users"]).await;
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

        /// Decrypt the **pending** secret straight from the DB row (the column
        /// [`begin_enrollment`] writes, and the only one [`confirm_enrollment`]
        /// reads) and compute a currently-valid code — standing in for "the
        /// user's authenticator app," since this crate deliberately never
        /// re-exports its own HOTP internals for a test/app to call directly
        /// (that would be a second, parallel way to produce a "valid" code,
        /// exactly the kind of surface this module's docs argue against
        /// growing).
        async fn pending_code(repo: &Repo, user_id: i64) -> String {
            let user = repo.fetch::<User>(user_id).await.unwrap().unwrap();
            let secret = decrypt_secret_any(
                &[SECRET_KEY_BASE],
                user.totp_pending_secret_encrypted.as_deref().unwrap(),
            )
            .unwrap();
            hotp_code(&secret, step_for(tokens::now_secs()) as u64)
        }

        /// A code for the step *after* whatever this account's **active**
        /// secret last consumed — i.e. a code guaranteed to still be fresh
        /// under the replay ratchet (§ 5), unlike [`pending_code`] immediately
        /// after a confirm/verify call in the same wall-clock step (a real
        /// risk in a fast-running unit test, not just theoretical: confirming
        /// enrollment and then asking for "the current code" a moment later
        /// can land on the very same 30-second step already spent on
        /// confirmation).
        async fn next_code(repo: &Repo, user_id: i64) -> String {
            let user = repo.fetch::<User>(user_id).await.unwrap().unwrap();
            let secret = decrypt_secret_any(
                &[SECRET_KEY_BASE],
                user.totp_secret_encrypted.as_deref().unwrap(),
            )
            .unwrap();
            let next_step = user.totp_last_used_step.unwrap() + 1;
            hotp_code(&secret, next_step as u64)
        }

        #[tokio::test]
        async fn wrong_password_refuses_enrollment() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            let err = begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "not the password",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap_err();
            assert_eq!(err.status_code(), 401);
            // Nothing was generated or persisted — neither the active column
            // nor the pending one.
            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            assert!(user.totp_secret_encrypted.is_none());
            assert!(user.totp_pending_secret_encrypted.is_none());
        }

        #[tokio::test]
        async fn an_unverified_enrollment_does_not_satisfy_a_challenge() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();

            // The secret is real and the code for it is mathematically correct —
            // but confirm_enrollment was never called, so it must still fail.
            // (How it fails: the unconfirmed secret lives only in the pending
            // column, and the challenge only ever reads the active one — the
            // active secret here is still None, § 2.)
            let code = pending_code(&repo, uid).await;
            assert!(
                !verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &code)
                    .await
                    .unwrap()
            );
        }

        #[tokio::test]
        async fn enroll_confirm_and_challenge_round_trip() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();

            let confirm_code = pending_code(&repo, uid).await;
            let recovery_codes = confirm_elevated::<User, RecoveryCode>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &confirm_code,
            )
            .await
            .unwrap()
            .expect("valid confirmation code");
            assert_eq!(recovery_codes.len(), RECOVERY_CODE_COUNT);

            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            assert!(user.totp_verified_at.is_some());

            // A *different* code from the current window now satisfies a real
            // challenge (the confirmation code itself was already consumed —
            // see the replay test below for that half).
            //
            // We can't easily mint a "different but still valid" code without
            // waiting out a 30s step in a unit test, so this round-trip test
            // instead confirms the now-active factor accepts a matching code
            // when the ratchet hasn't advanced past it — exercised precisely
            // by the wrong-vs-right code test below.
            assert!(
                !verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, "000000")
                    .await
                    .unwrap()
            );
        }

        #[tokio::test]
        async fn a_stale_code_from_a_previous_window_is_rejected() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let confirm_code = pending_code(&repo, uid).await;
            confirm_elevated::<User, RecoveryCode>(&repo, &[SECRET_KEY_BASE], uid, &confirm_code)
                .await
                .unwrap();

            // A code computed for a step well outside the accepted window (10
            // steps = 5 minutes away) must not verify.
            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            let secret = decrypt_secret_any(
                &[SECRET_KEY_BASE],
                user.totp_secret_encrypted.as_deref().unwrap(),
            )
            .unwrap();
            let far_step = step_for(tokens::now_secs()) + 10;
            let stale_code = hotp_code(&secret, far_step as u64);
            assert!(
                !verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &stale_code)
                    .await
                    .unwrap()
            );
        }

        #[tokio::test]
        async fn a_valid_code_verifies_and_a_replay_of_it_does_not() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let confirm_code = pending_code(&repo, uid).await;
            confirm_elevated::<User, RecoveryCode>(&repo, &[SECRET_KEY_BASE], uid, &confirm_code)
                .await
                .unwrap();

            // Compute the step just after confirmation's, so it's a genuinely
            // *different*, still-in-window code to present as "the next login".
            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            let secret = decrypt_secret_any(
                &[SECRET_KEY_BASE],
                user.totp_secret_encrypted.as_deref().unwrap(),
            )
            .unwrap();
            let next_step = user.totp_last_used_step.unwrap() + 1;
            let code = hotp_code(&secret, next_step as u64);

            assert!(
                verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &code)
                    .await
                    .unwrap()
            );
            // Replaying the exact same code again must fail.
            assert!(
                !verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &code)
                    .await
                    .unwrap()
            );
        }

        #[tokio::test]
        async fn a_recovery_code_works_once_and_not_twice() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let confirm_code = pending_code(&repo, uid).await;
            let codes = confirm_elevated::<User, RecoveryCode>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &confirm_code,
            )
            .await
            .unwrap()
            .unwrap();
            let one = &codes[0];

            assert!(
                consume_recovery_code::<RecoveryCode>(&repo, uid, one)
                    .await
                    .unwrap()
            );
            // Same code again: already used.
            assert!(
                !consume_recovery_code::<RecoveryCode>(&repo, uid, one)
                    .await
                    .unwrap()
            );
            // A never-issued code: no match.
            assert!(
                !consume_recovery_code::<RecoveryCode>(&repo, uid, "ZZZZ-ZZZZ-ZZZZ")
                    .await
                    .unwrap()
            );
            // The other nine codes are untouched.
            let live = repo
                .query::<RecoveryCode>()
                .filter(FieldRef::<RecoveryCode, i64>::new("user_id").eq(uid))
                .filter(FieldRef::<RecoveryCode, Option<i64>>::new("used_at").is_null())
                .count()
                .await
                .unwrap();
            assert_eq!(live, (RECOVERY_CODE_COUNT - 1) as u64);
        }

        #[tokio::test]
        async fn recovery_code_ignores_hyphens_case_and_whitespace() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let confirm_code = pending_code(&repo, uid).await;
            let codes = confirm_elevated::<User, RecoveryCode>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &confirm_code,
            )
            .await
            .unwrap()
            .unwrap();
            let messy = format!(" {} ", codes[0].to_ascii_lowercase());
            assert!(
                consume_recovery_code::<RecoveryCode>(&repo, uid, &messy)
                    .await
                    .unwrap()
            );
        }

        // --- Regression tests for the adversarial-review findings ---------------
        //
        // Root cause of the first two: `confirm_enrollment` used to activate the
        // factor and write the replay ratchet unconditionally, with no check that
        // the enrollment was still *pending*. Every test above passes on the old
        // code because none of them call `confirm_enrollment` a second time.

        #[tokio::test]
        async fn confirm_enrollment_twice_does_not_mint_a_second_set_of_recovery_codes() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let confirm_code = pending_code(&repo, uid).await;
            let first_codes = confirm_elevated::<User, RecoveryCode>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &confirm_code,
            )
            .await
            .unwrap()
            .expect("first confirm mints codes");
            assert_eq!(first_codes.len(), RECOVERY_CODE_COUNT);

            // Feed the exact same (already-spent) confirmation code back in — the
            // reported repro: a stolen session plus one already-used TOTP code.
            let second = confirm_elevated::<User, RecoveryCode>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &confirm_code,
            )
            .await
            .unwrap();
            assert!(
                second.is_none(),
                "a second confirm on an already-verified account must mint nothing"
            );

            // Exactly ten live codes exist — not twenty.
            let live = repo
                .query::<RecoveryCode>()
                .filter(FieldRef::<RecoveryCode, i64>::new("user_id").eq(uid))
                .count()
                .await
                .unwrap();
            assert_eq!(live, RECOVERY_CODE_COUNT as u64);

            // The original ten still work — they were never retired by mistake.
            assert!(
                consume_recovery_code::<RecoveryCode>(&repo, uid, &first_codes[0])
                    .await
                    .unwrap()
            );
        }

        #[tokio::test]
        async fn confirming_again_after_a_later_verify_does_not_ratchet_backwards() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let confirm_code = pending_code(&repo, uid).await;
            confirm_elevated::<User, RecoveryCode>(&repo, &[SECRET_KEY_BASE], uid, &confirm_code)
                .await
                .unwrap();

            // A later, genuinely fresh code — a real "next login" — advances the
            // ratchet past the confirming code's step.
            let later_code = next_code(&repo, uid).await;
            assert!(
                verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &later_code)
                    .await
                    .unwrap()
            );
            let ratchet_after_verify = repo
                .fetch::<User>(uid)
                .await
                .unwrap()
                .unwrap()
                .totp_last_used_step
                .unwrap();

            // Feed the *original*, now-older confirmation code back into
            // `confirm_enrollment`. Reproduced on the old code: this both
            // "verified" again (finding 1) and dragged `totp_last_used_step`
            // back down to the earlier step (finding 2), un-spending the code
            // consumed by the later, legitimate verify above.
            let result = confirm_elevated::<User, RecoveryCode>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &confirm_code,
            )
            .await
            .unwrap();
            assert!(
                result.is_none(),
                "an already-confirmed account minted more codes"
            );

            let ratchet_after_replay = repo
                .fetch::<User>(uid)
                .await
                .unwrap()
                .unwrap()
                .totp_last_used_step
                .unwrap();
            assert_eq!(
                ratchet_after_replay, ratchet_after_verify,
                "confirm_enrollment moved the replay ratchet backwards"
            );

            // And the already-spent confirmation code truly stays spent.
            assert!(
                !verify_and_consume_totp_code::<User>(
                    &repo,
                    &[SECRET_KEY_BASE],
                    uid,
                    &confirm_code
                )
                .await
                .unwrap()
            );
        }

        #[tokio::test]
        async fn re_enrolling_retires_the_previous_enrollments_recovery_codes() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let first_confirm_code = pending_code(&repo, uid).await;
            let first_codes = confirm_elevated::<User, RecoveryCode>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &first_confirm_code,
            )
            .await
            .unwrap()
            .unwrap();

            // "I think my codes leaked, I'll re-enrol."
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let second_confirm_code = pending_code(&repo, uid).await;
            let second_codes = confirm_elevated::<User, RecoveryCode>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &second_confirm_code,
            )
            .await
            .unwrap()
            .unwrap();

            // A code from the FIRST enrollment must no longer work — re-enrolling
            // is supposed to be the remediation, not a no-op.
            assert!(
                !consume_recovery_code::<RecoveryCode>(&repo, uid, &first_codes[0])
                    .await
                    .unwrap(),
                "a recovery code from a prior enrollment survived re-enrollment"
            );
            // A code from the new batch does work.
            assert!(
                consume_recovery_code::<RecoveryCode>(&repo, uid, &second_codes[0])
                    .await
                    .unwrap()
            );

            // Exactly nine live codes remain (ten minted, one just consumed above)
            // — not nineteen from the old batch surviving alongside the new one.
            let live = repo
                .query::<RecoveryCode>()
                .filter(FieldRef::<RecoveryCode, i64>::new("user_id").eq(uid))
                .filter(FieldRef::<RecoveryCode, Option<i64>>::new("used_at").is_null())
                .count()
                .await
                .unwrap();
            assert_eq!(live, (RECOVERY_CODE_COUNT - 1) as u64);
        }

        // --- F1: begin_enrollment must never demote a confirmed factor -----------
        //
        // The core regression test for the shipped bug this module's docs (§ 2/6)
        // now describe at length: an earlier version stored the pending secret in
        // the SAME column as the active one, so merely *starting* a re-enrollment
        // — needing nothing but the account password — instantly NULLed
        // `totp_verified_at`, rotated away the working secret, and deleted every
        // recovery code, all before the replacement was ever proven. A generated
        // app's "does this account already have 2FA" gate reads
        // `totp_verified_at.is_some()` (it must gate on *something*, or first-time
        // enrollment deadlocks against its own challenge redirect), so the moment
        // ANYONE called `begin_enrollment` — attacker or the legitimate user,
        // interrupted or simply slow — the account fell into the same bucket as
        // "never enrolled," and a password-only session could walk in and finish
        // enrolling its own authenticator, permanently.

        #[tokio::test]
        async fn beginning_re_enrollment_does_not_touch_the_active_factor_or_its_codes() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let first_confirm_code = pending_code(&repo, uid).await;
            let first_codes = confirm_elevated::<User, RecoveryCode>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &first_confirm_code,
            )
            .await
            .unwrap()
            .unwrap();
            let confirmed = repo.fetch::<User>(uid).await.unwrap().unwrap();
            let active_secret_before = confirmed.totp_secret_encrypted.clone().unwrap();
            let verified_at_before = confirmed.totp_verified_at.unwrap();
            let ratchet_before = confirmed.totp_last_used_step.unwrap();

            // "I want to switch authenticators" — start a re-enrollment, but never
            // confirm it: a user who walks away, or simply hasn't reached the QR
            // code yet. This alone must not change anything about the confirmed
            // factor.
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();

            let mid_window = repo.fetch::<User>(uid).await.unwrap().unwrap();
            // The active factor is byte-for-byte, second-for-second unchanged…
            assert_eq!(
                mid_window.totp_secret_encrypted.as_deref(),
                Some(active_secret_before.as_str()),
                "begin_enrollment rotated the ACTIVE secret before the replacement was confirmed"
            );
            assert_eq!(mid_window.totp_verified_at, Some(verified_at_before));
            assert_eq!(mid_window.totp_last_used_step, Some(ratchet_before));
            // …and a NEW, different secret is waiting in the PENDING column
            // alongside it, not instead of it.
            let pending = mid_window.totp_pending_secret_encrypted.clone().unwrap();
            assert_ne!(pending, active_secret_before);

            // Every one of the ORIGINAL ten recovery codes is still live…
            let live = repo
                .query::<RecoveryCode>()
                .filter(FieldRef::<RecoveryCode, i64>::new("user_id").eq(uid))
                .filter(FieldRef::<RecoveryCode, Option<i64>>::new("used_at").is_null())
                .count()
                .await
                .unwrap();
            assert_eq!(
                live, RECOVERY_CODE_COUNT as u64,
                "a pending (unconfirmed) re-enrollment deleted the old recovery codes"
            );
            // …and actually still works, not merely present in the table.
            assert!(
                consume_recovery_code::<RecoveryCode>(&repo, uid, &first_codes[0])
                    .await
                    .unwrap(),
                "an original recovery code stopped working while re-enrollment was only pending"
            );

            // The OLD secret still answers a real challenge, mid-window.
            let old_secret_code = next_code(&repo, uid).await;
            assert!(
                verify_and_consume_totp_code::<User>(
                    &repo,
                    &[SECRET_KEY_BASE],
                    uid,
                    &old_secret_code
                )
                .await
                .unwrap(),
                "the confirmed factor stopped answering challenges while re-enrollment was pending"
            );

            // The NEW pending secret's own code, by contrast, can never satisfy a
            // challenge — `verify_and_consume_totp_code` only ever decrypts and
            // checks the ACTIVE column, structurally, not by convention.
            let pending_secret_code = pending_code(&repo, uid).await;
            assert!(
                !verify_and_consume_totp_code::<User>(
                    &repo,
                    &[SECRET_KEY_BASE],
                    uid,
                    &pending_secret_code
                )
                .await
                .unwrap()
            );
        }

        /// The factor gate is decided on the stored row, not by the caller. A factor that
        /// `other_factor` reports refuses a caller that is not elevated, and nothing changes.
        /// With no factor, the same call confirms and reports a first factor.
        #[tokio::test]
        async fn confirm_enrollment_decides_the_factor_gate_on_the_stored_row() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let code = pending_code(&repo, uid).await;

            let refused = confirm_enrollment::<User, RecoveryCode, _>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &code,
                false,
                async |_| Ok(true),
            )
            .await
            .unwrap();
            assert!(matches!(refused, ConfirmOutcome::NeedsElevation));
            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            assert!(user.totp_verified_at.is_none());
            assert!(user.totp_pending_secret_encrypted.is_some());
            assert_eq!(repo.count::<RecoveryCode>().await.unwrap(), 0);

            // The same code, with no other factor: a true first factor.
            let confirmed = confirm_enrollment::<User, RecoveryCode, _>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &code,
                false,
                async |_| Ok(false),
            )
            .await
            .unwrap();
            assert!(matches!(
                confirmed,
                ConfirmOutcome::Confirmed {
                    first_factor: true,
                    ..
                }
            ));

            // A re-enrolment over the confirmed TOTP: not a first factor, so it needs elevation.
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let code = pending_code(&repo, uid).await;
            let refused = confirm_enrollment::<User, RecoveryCode, _>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &code,
                false,
                async |_| Ok(false),
            )
            .await
            .unwrap();
            assert!(matches!(refused, ConfirmOutcome::NeedsElevation));
            let elevated = confirm_enrollment::<User, RecoveryCode, _>(
                &repo,
                &[SECRET_KEY_BASE],
                uid,
                &code,
                true,
                async |_| Ok(false),
            )
            .await
            .unwrap();
            assert!(matches!(
                elevated,
                ConfirmOutcome::Confirmed {
                    first_factor: false,
                    ..
                }
            ));
        }

        #[tokio::test]
        async fn claim_promotion_refuses_to_promote_a_secret_the_code_did_not_prove() {
            // Regression for the confirm-time TOCTOU: `confirm_enrollment`
            // validates the code against the PENDING secret it *read*, but the
            // promoting UPDATE runs later — if a fresh `begin_enrollment` lands
            // in between, the row's pending column holds a different (newer)
            // secret by the time the UPDATE fires. The pending-secret-equality
            // check inside `claim_promotion` is what makes that write miss; this
            // test drives `claim_promotion` directly with a mismatched ciphertext to
            // pin the guard down deterministically (the race window itself is
            // microseconds and can't be scheduled from a test).
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            let stored_pending = user.totp_pending_secret_encrypted.clone().unwrap();
            let step = step_for(tokens::now_secs());
            let now = tokens::now_secs();

            // A ciphertext the row's PENDING column does NOT hold (what it would
            // look like after a concurrent begin_enrollment overwrote it): the
            // promotion claim must miss, leaving the account fully unconfirmed.
            assert!(
                matches!(
                    claim_promotion::<User, _>(
                        &repo,
                        uid,
                        "not-the-stored-pending-ciphertext",
                        step,
                        now,
                        true,
                        async |_| Ok(false),
                    )
                    .await
                    .unwrap(),
                    Promotion::Lost
                ),
                "claim_promotion promoted a secret the validated code never proved"
            );
            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            assert!(user.totp_secret_encrypted.is_none());
            assert!(user.totp_verified_at.is_none());
            assert!(user.totp_last_used_step.is_none());
            assert_eq!(
                user.totp_pending_secret_encrypted.as_deref(),
                Some(stored_pending.as_str())
            );

            // The ciphertext the PENDING column *does* hold: the claim lands,
            // and promotes it to active in that same statement.
            assert!(matches!(
                claim_promotion::<User, _>(
                    &repo,
                    uid,
                    &stored_pending,
                    step,
                    now,
                    true,
                    async |_| Ok(false),
                )
                .await
                .unwrap(),
                Promotion::Won { first_factor: true }
            ));
            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            assert_eq!(
                user.totp_secret_encrypted.as_deref(),
                Some(stored_pending.as_str())
            );
            assert_eq!(user.totp_verified_at, Some(now));
            assert_eq!(user.totp_last_used_step, Some(step));
            assert!(user.totp_pending_secret_encrypted.is_none());
        }

        // --- Decrypt failure: a clean, logged `false`/`None`, not a 500 ---------

        #[tokio::test]
        async fn a_decrypt_failure_fails_cleanly_instead_of_erroring() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let confirm_code = pending_code(&repo, uid).await;
            confirm_elevated::<User, RecoveryCode>(&repo, &[SECRET_KEY_BASE], uid, &confirm_code)
                .await
                .unwrap();

            // Simulate `SECRET_KEY_BASE` having rotated fully out of the ring: no
            // secret in the given ring can decrypt this account's stored TOTP
            // secret anymore. `.unwrap()` on the outer `Result` here is the
            // assertion: this must come back `Ok(false)`, not `Err`.
            let ok = verify_and_consume_totp_code::<User>(
                &repo,
                &["a-totally-different-key-ring"],
                uid,
                "000000",
            )
            .await
            .unwrap();
            assert!(
                !ok,
                "decrypt failure must read as a clean false, not an error"
            );
        }

        #[tokio::test]
        async fn confirm_enrollment_also_fails_cleanly_on_a_decrypt_failure() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();

            let result = confirm_elevated::<User, RecoveryCode>(
                &repo,
                &["a-totally-different-key-ring"],
                uid,
                "000000",
            )
            .await
            .unwrap();
            assert!(result.is_none());
        }

        // --- The concurrent races (the atomic claim, both of its shapes) --------
        //
        // In-memory SQLite hides these races entirely: Toasty pools
        // `sqlite::memory:` connections, and each *new* pooled connection is a
        // separate empty database, so two `Repo`s never actually contend on the
        // same row. A file-backed database is what makes them real competitors —
        // same shape `onrush-jobs`' own concurrency tests use.

        struct FileDb {
            path: std::path::PathBuf,
            /// The first `repo()` call resets the shared tables on a server database.
            first: std::sync::atomic::AtomicBool,
        }
        impl FileDb {
            fn new(tag: &str) -> Self {
                let dir = onrush_test::unique_temp_dir(&format!("auth-mfa-{tag}"));
                std::fs::create_dir_all(&dir).unwrap();
                FileDb {
                    path: dir.join("mfa.sqlite"),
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
                    || {
                        Repo::builder()
                            .register::<User>()
                            .register::<RecoveryCode>()
                    },
                    &self.url(),
                    first,
                    &["recovery_codes", "users"],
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
        async fn concurrent_confirms_of_the_same_pending_enrollment_only_one_wins() {
            let file = FileDb::new("double-confirm");
            let Some(repo_a) = file.repo().await else {
                return;
            };
            let Some(repo_b) = file.repo().await else {
                return;
            }; // a second pool, like a second process

            let uid = make_user(&repo_a).await;
            begin_enrollment::<User>(
                &repo_a,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let confirm_code = pending_code(&repo_a, uid).await;

            let (repo_a2, repo_b2) = (repo_a.clone(), repo_b.clone());
            let (code_a, code_b) = (confirm_code.clone(), confirm_code.clone());
            let task_a = tokio::spawn(async move {
                confirm_elevated::<User, RecoveryCode>(&repo_a2, &[SECRET_KEY_BASE], uid, &code_a)
                    .await
            });
            let task_b = tokio::spawn(async move {
                confirm_elevated::<User, RecoveryCode>(&repo_b2, &[SECRET_KEY_BASE], uid, &code_b)
                    .await
            });
            let result_a = task_a.await.unwrap().unwrap();
            let result_b = task_b.await.unwrap().unwrap();

            let winners = [result_a, result_b]
                .into_iter()
                .filter(|r| r.is_some())
                .count();
            assert_eq!(winners, 1, "exactly one concurrent confirm must win");

            // Whichever pool won, the live-code count settles at exactly ten —
            // not twenty from both racers minting a batch.
            let live = repo_a
                .query::<RecoveryCode>()
                .filter(FieldRef::<RecoveryCode, i64>::new("user_id").eq(uid))
                .count()
                .await
                .unwrap();
            assert_eq!(live, RECOVERY_CODE_COUNT as u64);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn concurrent_challenges_racing_one_valid_code_admit_exactly_one() {
            // The challenge-path twin of the double-confirm race above, and
            // the only test that exercises `claim_step`'s SQL ratchet guard
            // (`totp_last_used_step IS NULL OR < step`) as the actual
            // enforcement rather than trusting the in-Rust pre-check in
            // `verify_and_consume_totp_code` — which its own comment says is
            // a fast path, not the enforcement. Sequential-replay tests never
            // reach the guard (the pre-check reads a settled row and returns
            // first), so without this test the guard could be deleted — or
            // its `if promote.is_none()` scoping inverted — with every other
            // test still green.
            let file = FileDb::new("double-challenge");
            let Some(repo) = file.repo().await else {
                return;
            };

            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let confirm_code = pending_code(&repo, uid).await;
            confirm_elevated::<User, RecoveryCode>(&repo, &[SECRET_KEY_BASE], uid, &confirm_code)
                .await
                .unwrap()
                .unwrap();

            // One code, still fresh under the ratchet, raced by four callers,
            // each on its own pool (its own connections to the same file). A
            // barrier lines them up so every racer's read of the row lands
            // before the winner's write commits in nearly every run: each
            // task's fast-path pre-check then sees a still-unspent step, and
            // only `claim_step`'s conditional UPDATE is left to pick the
            // winner.
            let code = next_code(&repo, uid).await;
            let racers = 4;
            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(racers));
            let mut tasks = Vec::new();
            for _ in 0..racers {
                let Some(repo) = file.repo().await else {
                    return;
                };
                let code = code.clone();
                let barrier = barrier.clone();
                tasks.push(tokio::spawn(async move {
                    barrier.wait().await;
                    verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &code)
                        .await
                }));
            }
            let mut admitted = 0;
            for task in tasks {
                if task.await.unwrap().unwrap() {
                    admitted += 1;
                }
            }
            assert_eq!(
                admitted, 1,
                "exactly one of the concurrent challenges racing the same valid code may pass"
            );
        }

        // --- Rate limiting composition (module docs' "Rate limiting" section) ---

        #[tokio::test]
        async fn rate_limiter_locks_out_a_totp_challenge_after_repeated_failures() {
            use crate::RateLimiter;

            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo).await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let confirm_code = pending_code(&repo, uid).await;
            confirm_elevated::<User, RecoveryCode>(&repo, &[SECRET_KEY_BASE], uid, &confirm_code)
                .await
                .unwrap();

            // The recommended wiring: `try_attempt` before verifying,
            // refuse when it returns `false`, `clear` on success.
            let limiter = RateLimiter::new(3, std::time::Duration::from_secs(60));
            let key = uid.to_string();

            for _ in 0..3 {
                assert!(limiter.try_attempt(&key));
                let ok = verify_and_consume_totp_code::<User>(
                    &repo,
                    &[SECRET_KEY_BASE],
                    uid,
                    "000000", // always wrong
                )
                .await
                .unwrap();
                assert!(!ok);
            }

            // Locked out now — even though a genuinely correct code exists,
            // the caller must refuse to even attempt verification once locked.
            assert!(!limiter.try_attempt(&key));
        }

        #[tokio::test]
        async fn rate_limiter_success_resets_the_totp_budget() {
            use crate::RateLimiter;

            let limiter = RateLimiter::new(3, std::time::Duration::from_secs(60));
            let key = "mfa-user";
            // Two admitted attempts, then a success clears the bucket.
            assert!(limiter.try_attempt(key));
            assert!(limiter.try_attempt(key));
            limiter.clear(key);
            // The full budget is back: exactly three more attempts pass.
            for _ in 0..3 {
                assert!(limiter.try_attempt(key));
            }
            assert!(!limiter.try_attempt(key));
            // Other users keep their own budget.
            assert!(limiter.try_attempt("other-user"));
        }

        // --- Session elevation (§ 4): RequireMfa + auth_version revocation ------

        mod elevation {
            use super::*;
            use axum::Router;
            use axum::middleware::from_fn_with_state;
            use axum::response::IntoResponse;
            use axum::routing::get;
            use onrush_core::Config;
            use onrush_pubsub::PubSub;
            use onrush_test::TestClient;
            use onrush_web::middleware::browser_pipeline;

            async fn login(
                axum::extract::State(state): axum::extract::State<AppState>,
                session: Session,
            ) -> impl IntoResponse {
                let user = state.repo().fetch::<User>(1).await.unwrap().unwrap();
                session.log_in_revocable(1, user.auth_version());
                axum::http::StatusCode::OK
            }

            // Simulates a challenge success handler: verify + elevate.
            async fn challenge(
                axum::extract::State(state): axum::extract::State<AppState>,
                session: Session,
                axum::extract::Query(q): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >,
            ) -> impl IntoResponse {
                let Some(uid) = session.current_user_id_as::<i64>() else {
                    return (axum::http::StatusCode::UNAUTHORIZED, "no login").into_response();
                };
                let code = q.get("code").cloned().unwrap_or_default();
                let ok = verify_and_consume_totp_code::<User>(
                    state.repo(),
                    &[SECRET_KEY_BASE],
                    uid,
                    &code,
                )
                .await
                .unwrap();
                if ok {
                    let user = state.repo().fetch::<User>(uid).await.unwrap().unwrap();
                    elevate_session(&session, &user);
                    (axum::http::StatusCode::OK, "elevated").into_response()
                } else {
                    (axum::http::StatusCode::FORBIDDEN, "bad code").into_response()
                }
            }

            async fn sensitive(RequireMfa(user): RequireMfa<User>) -> impl IntoResponse {
                (axum::http::StatusCode::OK, user.email.clone())
            }

            async fn client() -> Option<(TestClient, Repo)> {
                let repo = repo().await?;
                let uid = make_user(&repo).await;
                begin_enrollment::<User>(
                    &repo,
                    SECRET_KEY_BASE,
                    uid,
                    "hunter2!!!!",
                    "TestApp",
                    "ada@example.com",
                )
                .await
                .unwrap();
                let confirm_code = pending_code(&repo, uid).await;
                confirm_elevated::<User, RecoveryCode>(
                    &repo,
                    &[SECRET_KEY_BASE],
                    uid,
                    &confirm_code,
                )
                .await
                .unwrap();

                let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
                let router = Router::new()
                    .route("/login", get(login))
                    .route("/challenge", get(challenge))
                    .route("/sensitive", get(sensitive))
                    .layer(from_fn_with_state(state.clone(), browser_pipeline));
                Some((TestClient::new(router, state), repo))
            }

            #[tokio::test]
            async fn a_login_alone_does_not_satisfy_require_mfa() {
                let Some((client, _repo)) = client().await else {
                    return;
                };
                client.get("/login").await.assert_ok();
                // Logged in, but never elevated — RequireMfa must redirect.
                client.get("/sensitive").await.assert_status(303);
            }

            #[tokio::test]
            async fn a_verified_challenge_elevates_and_unlocks_the_route() {
                let Some((client, repo)) = client().await else {
                    return;
                };
                client.get("/login").await.assert_ok();

                let code = next_code(&repo, 1).await;
                client
                    .get(&format!("/challenge?code={code}"))
                    .await
                    .assert_ok();

                let resp = client.get("/sensitive").await;
                resp.assert_ok();
                assert_eq!(resp.text(), "ada@example.com");
            }

            #[tokio::test]
            async fn an_auth_version_bump_ends_the_elevated_session_too() {
                let Some((client, repo)) = client().await else {
                    return;
                };
                client.get("/login").await.assert_ok();
                let code = next_code(&repo, 1).await;
                client
                    .get(&format!("/challenge?code={code}"))
                    .await
                    .assert_ok();
                client.get("/sensitive").await.assert_ok();

                // A password change / forced logout bumps auth_version.
                crate::revoke_sessions::<User>(&repo, 1).await.unwrap();

                // The elevated session is unusable now — not just for the
                // plain-login check RequireMfa also performs, but the
                // elevation itself is gone (the whole session was cleared).
                client.get("/sensitive").await.assert_status(303);

                // Logging back in (fresh session, fresh auth_version) still
                // requires a fresh challenge — elevation didn't survive.
                client.get("/login").await.assert_ok();
                client.get("/sensitive").await.assert_status(303);
            }
        }
    }

    // --- Overridden column consts: every library read, write and filter goes through them ---

    mod renamed_columns {
        use super::*;
        use onrush_orm::toasty;

        #[derive(Clone, toasty::Model, Resource)]
        #[table = "rn_totp_users"]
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
            otp_secret: Option<String>,
            #[rush(private)]
            otp_pending: Option<String>,
            #[rush(private)]
            otp_verified: Option<i64>,
            #[rush(private)]
            otp_step: Option<i64>,
        }
        impl AuthUser for User {
            fn password_hash(&self) -> &str {
                &self.password_hash
            }
            fn auth_version(&self) -> i64 {
                self.auth_version.unwrap_or(0)
            }
        }
        impl MfaUser for User {}
        impl TotpUser for User {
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

        #[derive(Clone, toasty::Model, Resource)]
        #[table = "rn_recovery_codes"]
        struct RecoveryCode {
            #[key]
            #[auto]
            id: i64,
            #[rush(private)]
            owner: i64,
            #[rush(private)]
            digest: String,
            #[rush(private)]
            spent_at: Option<i64>,
        }
        impl RecoveryCodeRecord for RecoveryCode {
            const USER_ID_FIELD: FieldRef<Self, i64> = FieldRef::new("owner");
            const CODE_HASH_FIELD: FieldRef<Self, String> = FieldRef::new("digest");
            const USED_AT_FIELD: FieldRef<Self, Option<i64>> = FieldRef::new("spent_at");
            fn code_id(&self) -> i64 {
                self.id
            }
            fn user_id(&self) -> i64 {
                self.owner
            }
            fn code_hash(&self) -> &str {
                &self.digest
            }
            fn used_at(&self) -> Option<i64> {
                self.spent_at
            }
        }

        const SECRET_KEY_BASE: &str = "test-secret-key-base-0000000000000000000000";

        #[tokio::test]
        async fn enroll_challenge_recover_and_disable_through_renamed_columns() {
            let Some(repo) = crate::test_support::connect_i64(|| {
                Repo::builder()
                    .register::<User>()
                    .register::<RecoveryCode>()
            })
            .await
            else {
                return;
            };
            crate::test_support::reset(&repo, &["rn_recovery_codes", "rn_totp_users"]).await;
            let user: User = repo
                .create_with::<User>(Changeset::new().put(User::EMAIL, "ada@example.com").put(
                    User::PASSWORD_HASH,
                    crate::hash_password("hunter2!!!!").unwrap(),
                ))
                .await
                .unwrap();
            let uid = user.id;
            begin_enrollment::<User>(&repo, SECRET_KEY_BASE, uid, "hunter2!!!!", "T", "ada@x")
                .await
                .unwrap();
            let row = repo.fetch::<User>(uid).await.unwrap().unwrap();
            let pending =
                decrypt_secret_any(&[SECRET_KEY_BASE], row.otp_pending.as_deref().unwrap())
                    .unwrap();
            let code = hotp_code(&pending, step_for(tokens::now_secs()) as u64);
            let codes =
                confirm_elevated::<User, RecoveryCode>(&repo, &[SECRET_KEY_BASE], uid, &code)
                    .await
                    .unwrap()
                    .expect("a valid confirmation code");
            let row = repo.fetch::<User>(uid).await.unwrap().unwrap();
            assert!(row.otp_secret.is_some() && row.otp_pending.is_none());
            assert!(row.otp_verified.is_some());

            // A fresh code verifies once (the step ratchet is the renamed `otp_step`).
            let next = hotp_code(&pending, (row.otp_step.unwrap() + 1) as u64);
            assert!(
                verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &next)
                    .await
                    .unwrap()
            );
            assert!(
                !verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &next)
                    .await
                    .unwrap()
            );

            // The codes live in the renamed columns, and one works once.
            let live = || {
                repo.query::<RecoveryCode>()
                    .filter(RecoveryCode::OWNER.eq(uid))
                    .filter(RecoveryCode::SPENT_AT.is_null())
                    .count()
            };
            assert_eq!(live().await.unwrap(), RECOVERY_CODE_COUNT as u64);
            assert!(
                consume_recovery_code::<RecoveryCode>(&repo, uid, &codes[0])
                    .await
                    .unwrap()
            );
            assert!(
                !consume_recovery_code::<RecoveryCode>(&repo, uid, &codes[0])
                    .await
                    .unwrap()
            );
            assert_eq!(live().await.unwrap(), (RECOVERY_CODE_COUNT - 1) as u64);

            // Disable clears every renamed column and the codes.
            let row = repo.fetch::<User>(uid).await.unwrap().unwrap();
            assert!(
                disable_totp::<User, RecoveryCode>(&repo, &row)
                    .await
                    .unwrap()
                    .is_some()
            );
            let row = repo.fetch::<User>(uid).await.unwrap().unwrap();
            assert_eq!(
                (
                    row.otp_secret,
                    row.otp_pending,
                    row.otp_verified,
                    row.otp_step
                ),
                (None, None, None, None)
            );
            let left = repo
                .query::<RecoveryCode>()
                .filter(RecoveryCode::OWNER.eq(uid))
                .count()
                .await
                .unwrap();
            assert_eq!(left, 0);
        }
    }

    // --- K8: the same flows over a `Uuid`-keyed user and recovery-code table --------------------

    mod uuid_flow {
        use super::*;
        use axum::Router;
        use axum::middleware::from_fn_with_state;
        use axum::response::IntoResponse;
        use axum::routing::get;
        use onrush_core::Config;
        use onrush_orm::toasty;
        use onrush_orm::uuid::Uuid;
        use onrush_pubsub::PubSub;
        use onrush_test::TestClient;
        use onrush_web::middleware::browser_pipeline;

        #[derive(Clone, toasty::Model, Resource)]
        #[table = "k8_mfa_users"]
        struct User {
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
            totp_secret_encrypted: Option<String>,
            #[rush(private)]
            totp_pending_secret_encrypted: Option<String>,
            #[rush(private)]
            totp_verified_at: Option<i64>,
            #[rush(private)]
            totp_last_used_step: Option<i64>,
        }
        impl AuthUser for User {
            fn password_hash(&self) -> &str {
                &self.password_hash
            }
            fn auth_version(&self) -> i64 {
                self.auth_version.unwrap_or(0)
            }
        }
        impl MfaUser for User {}
        impl TotpUser for User {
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

        #[derive(Clone, toasty::Model, Resource)]
        #[table = "k8_mfa_recovery_codes"]
        struct RecoveryCode {
            #[key]
            #[auto]
            id: Uuid,
            #[rush(private)]
            user_id: Uuid,
            #[rush(private)]
            code_hash: String,
            #[rush(private)]
            used_at: Option<i64>,
        }
        impl RecoveryCodeRecord for RecoveryCode {
            fn code_id(&self) -> Uuid {
                self.id
            }
            fn user_id(&self) -> Uuid {
                self.user_id
            }
            fn code_hash(&self) -> &str {
                &self.code_hash
            }
            fn used_at(&self) -> Option<i64> {
                self.used_at
            }
        }

        const SECRET_KEY_BASE: &str = "test-secret-key-base-0000000000000000000000";

        async fn repo() -> Option<Repo> {
            let repo = crate::test_support::connect_uuid(|| {
                Repo::builder()
                    .register::<User>()
                    .register::<RecoveryCode>()
            })
            .await?;
            crate::test_support::reset(&repo, &["k8_mfa_recovery_codes", "k8_mfa_users"]).await;
            Some(repo)
        }

        async fn make_user(repo: &Repo, email: &str) -> Uuid {
            let user: User = repo
                .create_with::<User>(Changeset::new().put(User::EMAIL, email).put(
                    User::PASSWORD_HASH,
                    crate::hash_password("hunter2!!!!").unwrap(),
                ))
                .await
                .unwrap();
            user.id
        }

        async fn enroll(repo: &Repo, uid: Uuid) -> Vec<String> {
            begin_enrollment::<User>(
                repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            let secret = decrypt_secret_any(
                &[SECRET_KEY_BASE],
                user.totp_pending_secret_encrypted.as_deref().unwrap(),
            )
            .unwrap();
            let code = hotp_code(&secret, step_for(tokens::now_secs()) as u64);
            confirm_elevated::<User, RecoveryCode>(repo, &[SECRET_KEY_BASE], uid, &code)
                .await
                .unwrap()
                .expect("valid confirmation code")
        }

        /// A code for the step after the last one consumed: fresh under the replay ratchet.
        async fn next_code(repo: &Repo, uid: Uuid) -> String {
            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            let secret = decrypt_secret_any(
                &[SECRET_KEY_BASE],
                user.totp_secret_encrypted.as_deref().unwrap(),
            )
            .unwrap();
            hotp_code(&secret, (user.totp_last_used_step.unwrap() + 1) as u64)
        }

        #[tokio::test]
        async fn wrong_password_refuses_enrollment_and_an_unknown_user_is_not_found() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo, "ada@example.com").await;
            let err = begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "not the password",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap_err();
            assert_eq!(err.status_code(), 401);
            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            assert!(user.totp_pending_secret_encrypted.is_none());

            let err = begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                Uuid::now_v7(),
                "hunter2!!!!",
                "TestApp",
                "ghost@example.com",
            )
            .await
            .unwrap_err();
            assert_eq!(err.status_code(), 404);
        }

        #[tokio::test]
        async fn enroll_confirm_challenge_and_replay_over_a_uuid_user() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo, "ada@example.com").await;
            let recovery = enroll(&repo, uid).await;
            assert_eq!(recovery.len(), RECOVERY_CODE_COUNT);

            // The codes belong to this uuid user, and only this one.
            let rows = repo
                .query::<RecoveryCode>()
                .filter(FieldRef::<RecoveryCode, Uuid>::new("user_id").eq(uid))
                .count()
                .await
                .unwrap();
            assert_eq!(rows, RECOVERY_CODE_COUNT as u64);

            // A wrong code fails; the next-step code passes once; its replay does not.
            assert!(
                !verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, "000000")
                    .await
                    .unwrap()
            );
            let code = next_code(&repo, uid).await;
            assert!(
                verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &code)
                    .await
                    .unwrap()
            );
            assert!(
                !verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &code)
                    .await
                    .unwrap(),
                "a spent step cannot be replayed"
            );

            // Another uuid user (or a missing one) cannot ride this user's factor.
            let other = make_user(&repo, "bob@example.com").await;
            let fresh = next_code(&repo, uid).await;
            assert!(
                !verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], other, &fresh)
                    .await
                    .unwrap()
            );
            assert!(
                !verify_and_consume_totp_code::<User>(
                    &repo,
                    &[SECRET_KEY_BASE],
                    Uuid::now_v7(),
                    &fresh
                )
                .await
                .unwrap()
            );
        }

        #[tokio::test]
        async fn an_unconfirmed_uuid_enrollment_does_not_satisfy_a_challenge() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo, "ada@example.com").await;
            begin_enrollment::<User>(
                &repo,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let user = repo.fetch::<User>(uid).await.unwrap().unwrap();
            let secret = decrypt_secret_any(
                &[SECRET_KEY_BASE],
                user.totp_pending_secret_encrypted.as_deref().unwrap(),
            )
            .unwrap();
            let code = hotp_code(&secret, step_for(tokens::now_secs()) as u64);
            assert!(
                !verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &code)
                    .await
                    .unwrap()
            );
            // And a different uuid user cannot confirm this user's pending secret.
            let other = make_user(&repo, "bob@example.com").await;
            assert!(
                confirm_elevated::<User, RecoveryCode>(&repo, &[SECRET_KEY_BASE], other, &code)
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        #[tokio::test]
        async fn a_recovery_code_works_once_for_its_own_uuid_user_only() {
            let Some(repo) = repo().await else { return };
            let ada = make_user(&repo, "ada@example.com").await;
            let bob = make_user(&repo, "bob@example.com").await;
            let ada_codes = enroll(&repo, ada).await;

            // Bob cannot spend Ada's code (nor a missing user), and the failed try burns nothing.
            assert!(
                !consume_recovery_code::<RecoveryCode>(&repo, bob, &ada_codes[0])
                    .await
                    .unwrap()
            );
            assert!(
                !consume_recovery_code::<RecoveryCode>(&repo, Uuid::now_v7(), &ada_codes[0])
                    .await
                    .unwrap()
            );
            assert!(
                consume_recovery_code::<RecoveryCode>(&repo, ada, &ada_codes[0])
                    .await
                    .unwrap()
            );
            assert!(
                !consume_recovery_code::<RecoveryCode>(&repo, ada, &ada_codes[0])
                    .await
                    .unwrap(),
                "a recovery code is single use"
            );
            // The others are still live.
            assert!(
                consume_recovery_code::<RecoveryCode>(&repo, ada, &ada_codes[1])
                    .await
                    .unwrap()
            );
        }

        #[tokio::test]
        async fn re_enrolling_retires_the_previous_uuid_users_codes_only() {
            let Some(repo) = repo().await else { return };
            let ada = make_user(&repo, "ada@example.com").await;
            let bob = make_user(&repo, "bob@example.com").await;
            let bob_codes = enroll(&repo, bob).await;
            let first = enroll(&repo, ada).await;
            // A second enrollment for Ada (new pending secret, confirmed) retires Ada's first
            // set, and never Bob's.
            let second = enroll(&repo, ada).await;
            assert!(
                !consume_recovery_code::<RecoveryCode>(&repo, ada, &first[0])
                    .await
                    .unwrap()
            );
            assert!(
                consume_recovery_code::<RecoveryCode>(&repo, ada, &second[0])
                    .await
                    .unwrap()
            );
            assert!(
                consume_recovery_code::<RecoveryCode>(&repo, bob, &bob_codes[0])
                    .await
                    .unwrap()
            );
        }

        // RequireMfa over a uuid session: the login gate and the elevation gate both carry the id.
        async fn login(
            axum::extract::State(state): axum::extract::State<AppState>,
            session: Session,
        ) -> impl IntoResponse {
            let user = state
                .repo()
                .find_by_column::<User>("email", "ada@example.com")
                .await
                .unwrap()
                .unwrap();
            session.log_in_revocable(user.id, user.auth_version());
            axum::http::StatusCode::OK
        }

        async fn challenge(
            axum::extract::State(state): axum::extract::State<AppState>,
            session: Session,
            axum::extract::Query(q): axum::extract::Query<
                std::collections::HashMap<String, String>,
            >,
        ) -> impl IntoResponse {
            let Some(uid) = session.current_user_id_as::<Uuid>() else {
                return (axum::http::StatusCode::UNAUTHORIZED, "no login").into_response();
            };
            let code = q.get("code").cloned().unwrap_or_default();
            if verify_and_consume_totp_code::<User>(state.repo(), &[SECRET_KEY_BASE], uid, &code)
                .await
                .unwrap()
            {
                let user = state.repo().fetch::<User>(uid).await.unwrap().unwrap();
                elevate_session(&session, &user);
                (axum::http::StatusCode::OK, "elevated").into_response()
            } else {
                (axum::http::StatusCode::FORBIDDEN, "bad code").into_response()
            }
        }

        async fn sensitive(RequireMfa(user): RequireMfa<User>) -> impl IntoResponse {
            (axum::http::StatusCode::OK, user.email.clone())
        }

        #[tokio::test]
        async fn require_mfa_gates_a_uuid_session_on_login_then_elevation() {
            let Some(repo) = repo().await else { return };
            let uid = make_user(&repo, "ada@example.com").await;
            enroll(&repo, uid).await;
            let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
            let router = Router::new()
                .route("/login", get(login))
                .route("/challenge", get(challenge))
                .route("/sensitive", get(sensitive))
                .layer(from_fn_with_state(state.clone(), browser_pipeline));
            let client = TestClient::new(router, state);

            // Anonymous: redirected (to the login page).
            client.get("/sensitive").await.assert_status(303);
            // A stale integer login in a uuid app is no login at all: the challenge route sees
            // nobody, and the sensitive route redirects.
            client.prime_session(|s| s.log_in(42));
            client
                .get("/challenge?code=000000")
                .await
                .assert_status(401);
            client.get("/sensitive").await.assert_status(303);

            // Logged in as the uuid user but not elevated: redirected to the challenge.
            client.get("/login").await.assert_ok();
            let resp = client.get("/sensitive").await;
            resp.assert_status(303);
            assert_eq!(resp.header("location"), Some(User::MFA_CHALLENGE_PATH));
            // A wrong code does not elevate; the right one does.
            client
                .get("/challenge?code=000000")
                .await
                .assert_status(403);
            let code = next_code(&repo, uid).await;
            client
                .get(&format!("/challenge?code={code}"))
                .await
                .assert_ok();
            client
                .get("/sensitive")
                .await
                .assert_ok()
                .assert_text_contains("ada@example.com");
        }

        // --- Concurrency over uuid keys: file-backed SQLite (or PostgreSQL) -------------
        //
        // The twins of the i64 races in `flow`. Those return early on SQLite (an i64-keyed
        // model set is refused there), so these are what runs the races in the normal
        // SQLite test job. In-memory SQLite hides races: each pooled connection is its own
        // empty database.

        struct UuidFileDb {
            path: std::path::PathBuf,
            first: std::sync::atomic::AtomicBool,
        }
        impl UuidFileDb {
            fn new(tag: &str) -> Self {
                let dir = onrush_test::unique_temp_dir(&format!("auth-mfa-uuid-{tag}"));
                std::fs::create_dir_all(&dir).unwrap();
                UuidFileDb {
                    path: dir.join("mfa.sqlite"),
                    first: std::sync::atomic::AtomicBool::new(true),
                }
            }
            async fn repo(&self) -> Repo {
                let first = self.first.swap(false, std::sync::atomic::Ordering::SeqCst);
                crate::test_support::connect_shared_uuid(
                    || {
                        Repo::builder()
                            .register::<User>()
                            .register::<RecoveryCode>()
                    },
                    &format!("sqlite:{}", self.path.display()),
                    first,
                    &["k8_mfa_recovery_codes", "k8_mfa_users"],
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
        async fn concurrent_confirms_of_the_same_pending_enrollment_only_one_wins() {
            let file = UuidFileDb::new("double-confirm");
            let repo_a = file.repo().await;
            let repo_b = file.repo().await; // a second pool, like a second process

            let uid = make_user(&repo_a, "ada@example.com").await;
            begin_enrollment::<User>(
                &repo_a,
                SECRET_KEY_BASE,
                uid,
                "hunter2!!!!",
                "TestApp",
                "ada@example.com",
            )
            .await
            .unwrap();
            let user = repo_a.fetch::<User>(uid).await.unwrap().unwrap();
            let secret = decrypt_secret_any(
                &[SECRET_KEY_BASE],
                user.totp_pending_secret_encrypted.as_deref().unwrap(),
            )
            .unwrap();
            let confirm_code = hotp_code(&secret, step_for(tokens::now_secs()) as u64);

            // The barrier lines both reads up before either write commits, so the SQL
            // claim (not the scheduler) decides the winner.
            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
            let (repo_a2, repo_b2) = (repo_a.clone(), repo_b.clone());
            let (code_a, code_b) = (confirm_code.clone(), confirm_code.clone());
            let (barrier_a, barrier_b) = (barrier.clone(), barrier.clone());
            let task_a = tokio::spawn(async move {
                barrier_a.wait().await;
                confirm_elevated::<User, RecoveryCode>(&repo_a2, &[SECRET_KEY_BASE], uid, &code_a)
                    .await
            });
            let task_b = tokio::spawn(async move {
                barrier_b.wait().await;
                confirm_elevated::<User, RecoveryCode>(&repo_b2, &[SECRET_KEY_BASE], uid, &code_b)
                    .await
            });
            let result_a = task_a.await.unwrap().unwrap();
            let result_b = task_b.await.unwrap().unwrap();

            let winners = [result_a, result_b]
                .into_iter()
                .filter(|r| r.is_some())
                .count();
            assert_eq!(winners, 1, "exactly one concurrent confirm must win");

            // The live-code count settles at exactly ten, not twenty from two minted batches.
            let live = repo_a
                .query::<RecoveryCode>()
                .filter(FieldRef::<RecoveryCode, Uuid>::new("user_id").eq(uid))
                .count()
                .await
                .unwrap();
            assert_eq!(live, RECOVERY_CODE_COUNT as u64);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn concurrent_challenges_racing_one_valid_code_admit_exactly_one() {
            // The only test that exercises `claim_step`'s SQL ratchet guard
            // (`totp_last_used_step IS NULL OR < step`) as the enforcement rather than
            // the in-Rust pre-check, which is a fast path (see the i64 twin in `flow`).
            let file = UuidFileDb::new("double-challenge");
            let repo = file.repo().await;

            let uid = make_user(&repo, "ada@example.com").await;
            enroll(&repo, uid).await;

            // One code, still fresh under the ratchet, raced by four callers on their own
            // pools; the barrier lines their reads up before the winner's write commits.
            let code = next_code(&repo, uid).await;
            let racers = 4;
            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(racers));
            let mut tasks = Vec::new();
            for _ in 0..racers {
                let repo = file.repo().await;
                let code = code.clone();
                let barrier = barrier.clone();
                tasks.push(tokio::spawn(async move {
                    barrier.wait().await;
                    verify_and_consume_totp_code::<User>(&repo, &[SECRET_KEY_BASE], uid, &code)
                        .await
                }));
            }
            let mut admitted = 0;
            for task in tasks {
                if task.await.unwrap().unwrap() {
                    admitted += 1;
                }
            }
            assert_eq!(
                admitted, 1,
                "exactly one of the concurrent challenges racing the same valid code may pass"
            );
        }
    }
}
