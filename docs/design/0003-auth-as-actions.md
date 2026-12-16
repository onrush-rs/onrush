# ADR 0003 — Auth operations as library actions on `User`

- Status: **accepted; slices 0 to 5 are done: auth as actions is complete** (slice 4, the removals, shipped with slice 3).
  See "Slice 1 deviations", "Slice 2 deviations", "Slice 3 deviations" and "Slice 5 deviations" in section 6. The maintainer accepted the recommendation of every
  decision F1 to F15 (section 9) on 2026-12-07.
- Amended 2026-12-07: F13 changed under the pre-1.0 policy of the same day (no deprecation
  periods; see `RELEASING.md`). The release that ships the replacement removes the old path. The
  deprecation and removal schedule in section 5.3 and slice 4 is replaced. The other decisions
  do not change.
- Amended 2026-12-07 (ADR 0004, decision G1, "way A"): there is no `secrets(..)` attribute.
  Secrets are `Secret` fields of `#[derive(ActionInput)]` structs that the auth library ships.
  Sections 3.1, 4.2, 4.9 and 8, slice 0 and F10 below say so. F3 keeps its original text for the
  record.
- Start gate (F14): the maintainer lifted it on 2026-12-07. Slice 0 without secrets
  (`edges(none)`, `Filter::is_actor`, `prepare`) shipped in 0.24. The secret engine pieces
  (`Secret`, `#[derive(ActionInput)]`, `ctx.secret`) shipped in 0.25 with ADR 0004. See "Slice 0
  deviations" at the end of section 6.
- Stop points (F15): slice 3 was the stop point. The maintainer then asked for slice 5 (MFA and
  passkeys into the router). It is done, and the item is complete.
- Roadmap item: "Auth as library actions on User (L, high risk). Do it only after B1/B2 settle,
  and keep an ejectable scaffold."
- Snapshot: the file and line references are for `main` at `e55637c` (v0.23.0).

## 0. Recommendation in one paragraph

Do a narrow version of the item. Do not do the full version.

- Make the **row writes** of auth into typed actions on `User`: `register`, `confirm_email`,
  `reset_password`, `change_password` and `revoke_sessions`.
- Put the bodies of these actions in `onrush-auth`. The app keeps a short `#[onrush::actions]`
  block with one-line calls into the library.
- Run the actions from a **library auth router** (`onrush::auth::routes::<User>()`). Do not run
  them from the generic JSON, MCP or derived HTML edges. The router owns the parts that are not
  row writes: the session, the flash, rate limits, mail and token checks.
- Keep `login`, `logout`, "forgot password", MFA, passkeys and OAuth out of the action model.
- Do not project auth to MCP. Do not project it to JSON by default.

The real gains are these:

1. One locked, transactional write path for each auth change. This path replaces the 16-try
   retry loop of `consume_password_reset` (`crates/onrush-auth/src/lib.rs:240-298`).
2. Security fixes ship with `cargo update`. Today a fix needs a new scaffold in every app.
3. The admin and Rust code (console, seed, jobs) run the same operations.
4. The scaffold gets smaller.

The roadmap's main pitch, "one declaration projects auth to HTML, JSON and MCP", is a bad trade
for auth. Section 7 explains why.

## 1. What exists today

### 1.1 The scaffold (`rush gen auth`)

`rush gen auth` writes three files:

- `crates/onrush-cli/templates/auth_resource.rs.in`: 325 lines, the `User` model and the
  MFA and passkey tables.
- `crates/onrush-cli/templates/auth_controller.rs.in`: 1860 lines.
- `crates/onrush-cli/templates/auth_tests.rs.in`: 2000 lines.

The generator is `crates/onrush-cli/src/gen_auth.rs` (2520 lines). A re-run refuses to overwrite
(`gen_auth.rs:184-189`).

The controller has these handlers:

| Handler | Lines | What it writes | Session effect |
|---|---|---|---|
| `register` | `auth_controller.rs.in:600-671` | creates `User` (`create_with`, hash `put`) | `log_in_revocable` |
| `login` | `:682-718` | nothing | `log_in_revocable` |
| `logout` | `:721-724` | nothing | `log_out` (cycles the session) |
| `forgot` | `:741-791` | `password_reset_token_digest`, `password_reset_sent_at` | none, a uniform reply |
| `reset` | `:847-893` | hash, clears the digest, bumps `auth_version` | re-issues this device |
| `confirm` (a `GET`) | `:899-940` | `confirmed_at` | none |
| MFA, 8 passkey routes | `:945-1860` | TOTP and passkey columns, recovery codes | elevation |

There is **no change-password flow** and no change-email flow today.

### 1.2 The library (`onrush-auth`)

- `AuthUser` (`crates/onrush-auth/src/lib.rs:414-438`): `password_hash()`, `IDENTITY_FIELD`,
  `LOGIN_PATH`, `auth_version()`.
- `authenticate` (`lib.rs:493-516`): dummy Argon2 work for a missing user, and a 200 ms timing
  floor (`lib.rs:485`).
- `consume_password_reset` (`lib.rs:240-298`): one conditional `update_all_skipping_hook`, with a
  version guard and up to 16 retries.
- `revoke_sessions` (`lib.rs:671-689`) and `revoke_sessions_and_notify` (`lib.rs:708-715`).
- `SessionAuth::log_in_revocable` and `log_out` cycle the session (`lib.rs:355-373`).
- `PasswordWork` (`password_work.rs:9-63`): two Argon2 slots, a queue of 128, and a 503 when full.
- `ResetWork` (`reset_work.rs:11-58`): detaches the whole "forgot" lookup and mail, so the
  response is the same for every input.
- `tokens` (`tokens.rs:95-222`): HMAC tokens with a purpose, and `digest` for single use.

The library writes columns by name, for example `"auth_version"` (`lib.rs:680`) and
`"password_reset_token_digest"` (`lib.rs:263`). So the library already depends on the scaffold
schema.

### 1.3 The action engine, as it applies to auth

- A member action locks the row, authorizes it and writes through the update finisher, in one
  transaction (`crates/onrush-orm/src/action.rs:858-899`, lock at `:869`).
- A collection action creates through the create path, in one transaction (`action.rs:991-1044`).
- Arguments are **writable columns only** (`action.rs:1080-1088`). A private column cannot be an
  argument. A value that is not a column, such as a plain password, cannot be an argument.
  B1b v2 (typed input structs) did not ship. Also, the name `ActionInput` is taken by the
  dispatch input (`action.rs:32`).
- `ActionContext` (`action.rs:442-500`) has `actor()`, `args()`, `tx()` and `unscoped_tx()`.
  It has **no `AppState`**: no secret key, no mailer, no host and no session.
- The args are layered into the written changeset (`action.rs:884`, `action.rs:1034`).
- A non-`System` actor needs an actor-aware resource (`repo.rs:2733-2741`). The scaffold `User`
  is not actor-aware.
- `#[rush(actor)]` cannot go on the key (`crates/onrush-macros/src/lib.rs:1313`).
  `Filter::owned_by` gives `never()` on a resource without an owner column
  (`crates/onrush-orm/src/query.rs:376-386`). So there is no "the row is the actor" rule.
- A collection action's policy **adds to** the create rule (`policy.rs:394-409`). So an anonymous
  `register` needs a create rule that also lets an anonymous plain `create` through.
- `edges()` with no edge is a compile error (`crates/onrush-macros/src/actions.rs:120-124`).
  There is no "Rust only" action.
- A resource has one actions block, because the block emits `impl __OnrushActions for Self`
  (`actions.rs:658`). A library cannot add a second block next to the app's block.
- `JsonApi::resource::<R>` mounts all of CRUD and every JSON action (`onrush-json/src/lib.rs:136-213`).
  There is no "actions only" mount.
- The derived collection action re-renders the **index page** on a 422
  (`crates/onrush-web/src/crud.rs:2284-2296`). For `User`, that page is a list of users.
- Change notices carry column names, not values, and drop private columns
  (`crates/onrush-orm/src/changes.rs:135`).
- `jobs::enqueue` takes a `&Repo`, not a transaction (`crates/onrush-jobs/src/enqueue.rs:35`).
  There is no after-commit hook for app code.

## 2. Which operations become actions

Rule: an operation becomes an action only if it is a write to **one `User` row** that a known
caller makes. A session change, a credential check or an answer that must look the same for every
input is not an action.

| Operation | Shape | Who runs it | Arguments | Writes |
|---|---|---|---|---|
| `register` | collection | the auth router, as `System`, after its own gate | `email` (column), `password` (secret) | new row, hash |
| `confirm_email` | member | the auth router, as `System`, after the token check | `token` (secret) | `confirmed_at` |
| `reset_password` | member | the auth router, as `System`, after the token check | `token`, `password` (secrets) | hash, clears the digest, `auth_version + 1` |
| `change_password` | member | the signed-in user | `current_password`, `password` (secrets) | hash, `auth_version + 1` |
| `revoke_sessions` | member | the signed-in user, or an admin | none | `auth_version + 1` |
| `change_email` | member (later slice) | the signed-in user | `email`, `current_password` | `email`, clears `confirmed_at` |

These stay outside the action model:

| Operation | Why not an action |
|---|---|
| `login` | It reads a row and writes the session. It writes no row. Its value is the timing floor and the generic failure (`lib.rs:493-516`). |
| `logout` | It writes only the session. |
| "forgot password" (`request_reset`) | It must give the same reply for every email. It must not show whether the row exists, and it runs detached (`ResetWork`). A collection action returns the created row. A member action needs an id that the caller does not know. Both shapes leak. |
| MFA enrollment, challenge, recovery codes | These are multi-step ceremonies with elevation in the session. The write is a side effect of a credential check. |
| Passkey ceremonies | The same, plus JSON ceremony state and WebAuthn configuration. |
| OAuth callback | An external identity links to a row. The flow is a protocol, not a row write. |

`revoke_sessions` is the action with the best fit. It is a plain row write. The admin can show it
as a button. A support person can then run "log this user out everywhere" through the policy.

## 3. How an action looks

### 3.1 In the app (the scaffold writes this)

```rust
// The input structs ship in the library (`onrush::auth::input`), so a fix to a bound ships with
// `cargo update`. Each is a `#[derive(ActionInput)]` struct whose fields are `Secret`.
use onrush::auth::{actions as auth, input};

#[onrush::actions]
impl User {
    /// Create an account.
    #[action(edges(none), args(User::EMAIL), prepare = auth::hash_new_password)]
    async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset> {
        auth::register::<User>(ctx).await
    }

    /// Set a new password with a reset link.
    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn reset_password(&self, input: &input::ResetPassword, ctx: &ActionContext) -> Result<Changeset> {
        auth::reset_password(self, ctx, RESET_TOKEN_TTL).await
    }

    /// Change the password of the signed-in user.
    #[action(edges(html), prepare = auth::hash_new_password)]
    async fn change_password(&self, input: &input::ChangePassword, ctx: &ActionContext) -> Result<Changeset> {
        auth::change_password(self, ctx).await
    }

    /// Sign this account out on every device.
    #[action(edges(html))]
    fn revoke_sessions(&self) -> Result<Changeset> {
        onrush::auth::actions::revoke_sessions(self)
    }
    // … confirm_email, and the app's own actions in the same block.
}
```

The app owns the declaration, so the app can eject one action: it replaces one body. The app's
own actions (for example `ban`) go in the same block.

### 3.2 In the library

Each body returns a `Changeset`. The engine writes it. For example, `reset_password` does this
on the **locked** row:

1. Compare `tokens::digest(token)` with the stored digest.
2. Check that `password_reset_sent_at` is still fresh by the server clock.
3. Read the hash that the prepare step made (section 4.3).
4. Return `put(hash)`, clear the digest and `sent_at`, and `put(auth_version, current + 1)`.

The row lock makes the token single-use. It also makes the version bump race-free. The retry loop
of `consume_password_reset` is then not necessary.

### 3.3 In the auth router

`onrush::auth::routes::<User>(AuthConfig)` is a library router. It has the same paths as today. It
does these steps for each write:

1. Apply the peer limit and the identity limit (as `auth_controller.rs.in:425-472` does today).
2. Check the caller. `register` needs an anonymous session. `change_password` needs `CurrentUser`.
3. Verify the signed token and get the id (`tokens::verify_any_as`).
4. Run the action (`repo.run_with_args`, `run_collection_with_args` or `as_actor(..).run_with_args`).
5. On success: cycle the session at the new `auth_version`, send mail, set the flash and redirect.
6. On a 422: render the form again with the errors. Never echo a secret.

The router renders its pages from templates `auth/{register,login,forgot,reset,confirm,
change_password}.html`. An app template with the same name wins, as for derived pages.

## 4. The hard parts: risks and mitigations

### 4.1 An action with no actor (anonymous `register`, a reset token)

**Risk.** Today a non-`System` actor needs an actor-aware resource. An anonymous `register` would
need a create policy that lets `Anonymous` in. That policy also opens the plain `create` on every
edge that mounts `User`. A reset token is a **capability**, not a user. If the router turns it into
`Actor::User(id)`, then every policy treats the token holder as a signed-in user.

**Mitigation.**

- The router runs `register`, `confirm_email` and `reset_password` as `System`, after its own gate.
  The action body checks the token on the locked row. So the token check is in the data layer,
  under the lock.
- The `User` create rule stays closed. Only trusted code creates users.
- `edges(none)` (new, section 4.11) makes sure that no generic edge projects these three actions.
- Say this in the docs: for these three actions, the gate is the router, not a `#[policy]`. That
  is correct, because nothing about the caller is known yet.

**Rejected.**

- A new `Actor::Token` variant. `Actor` is `#[non_exhaustive]` (`crates/onrush-core/src/actor.rs:23`),
  so the variant is possible. But every policy and every edge then needs a rule for it. That is
  wide work for three actions.
- A collection-action policy that **replaces** the create rule. This changes the meaning of a
  feature that shipped in 0.22.

### 4.2 Secrets in arguments

**Risk.** A password or a token in an argument can leak in these places:

- the `Debug` output of `ctx.args()`, because `Changeset` redacts private columns only
  (`changeset.rs:59-90`);
- the written changeset, because the args are layered into it (`action.rs:884`);
- a 422 page that re-renders the old input;
- the OpenAPI document (a schema or an example);
- an MCP tool call, which goes through the model's context and the client logs;
- a `tracing` field.

Change notices are already safe: they carry no values (`changes.rs:135`).

**Mitigation: `Secret` fields of an input struct (ADR 0004, way A).** The original text named
an attribute `secrets(name, ..)`. ADR 0004 (G1) replaced it with the `Secret` field type in a
`#[derive(ActionInput)]` struct, so there is one spelling. Read "secrets(name, ..)" below as "the
`Secret` fields of the input struct".

- A secret is a `String` that is **not a column**. The engine reads it from the params and keeps it
  apart from `args()`. It never layers it into the changeset.
- `ctx.secret("password") -> Option<&Secret>`. `Secret` has no `Serialize` and no `Display`. Its
  `Debug` prints `[secret]`. It zeroes its memory on drop. Only `expose()` gives the `&str`.
- Optional bounds on the field: `#[rush(min_length = 12, max_length = 128)] password: Secret`. An
  error is keyed on the name, with a message only and no value.
- The JSON schema is `{"type": "string", "format": "password", "writeOnly": true}`, with no example.
- An action with a secret and the `mcp` edge is a **compile error** (section 4.9).
- Derived and router forms render a secret as `Field::password`, which never takes a value
  (`auth_controller.rs.in:563`).
- A test in the CI checks that no secret value appears in the `Debug` output of a changeset, a
  change notice, a 422 body, the OpenAPI document or a captured `tracing` log.

This is a narrow part of B1b v2. It must use the same names that B1b v2 will use. Decide the
B1b v2 shape first (F3).

### 4.3 Hashing inside an action

**Risk.** Argon2 costs tens of milliseconds, and `PasswordWork` can queue the caller
(`password_work.rs:34-54`). If the body hashes, the transaction holds a pooled connection and the
row lock for that time. On SQLite there is one writer. So every write in the app waits for the
hash. Under load, `PasswordWork` gives a 503 while the transaction is open.

**Mitigation: a prepare step before the transaction.**

- `#[action(prepare = path)]` names an async function. The engine runs it **before** it opens the
  transaction. It gets the actor, the id, the cast args and the secrets. It gets a scoped read-only
  `ActorRepo`. It returns a `Prepared` value that the body reads with `ctx.prepared::<T>()`.
- `onrush::auth::actions` gives the prepare functions:
  - `hash_new_password` hashes `password` with `hash_password_async`;
  - `verify_current_password` reads the hash, verifies `current_password` and hashes `password`.
- The body runs under the lock. It compares the stored hash with the hash that prepare read. If
  they differ, it gives a 409 ("the password changed, try again"). This is an optimistic check, so
  no Argon2 work runs under the lock.
- `register` hashes in prepare only when the args are valid. This keeps the current rule
  (`auth_controller.rs.in:606-628`).

### 4.4 Rate limiting for each action

**Risk.** Today the limits are an `Extension` on the auth routes (`auth_controller.rs.in:468-472`).
The data layer does not know the peer. The generic JSON and MCP edges have no identity limiter. A
`change_password` call verifies Argon2, so without a limit it is a brute-force oracle.

**Mitigation.**

- Rate limits stay at the edge. The library router applies them as the controller does today: the
  peer `RateLimit` and an identity `RateLimiter` for each action. The key is the email for
  `register` and the user id for `change_password`.
- No generic edge projects a secret action with no limit. The `html` edge of `change_password`
  (a derived `User` show page) needs a limiter on the mount. `routes!` refuses the mount without
  `with_limiter(..)`. If F9 keeps JSON off, then JSON needs no rule.
- Do not add `#[action(rate_limit = ..)]`. A limit in the data layer has no peer key, and it would
  also limit jobs and the console.

### 4.5 A timing-safe "user not found"

**Risk.** An action that looks up a user by email can show whether the account exists, by its
status or by its timing.

**Mitigation.**

- No action looks up by email. `login` and "forgot password" stay where they are, with their timing
  floor and their detached work.
- `register` gives `taken` for a used email (`find_by` and `#[unique]`). This shows that the
  account exists. The 0.23 scaffold and `phx.gen.auth` do the same. A "check your email" sign-up
  that hides this is a separate feature (F12).
- `confirm_email` and `reset_password` start from a **signed** token. A bad signature never reaches
  the database. A valid signature for a deleted user, a used token and an expired token all give
  the same "invalid or expired link" reply.

### 4.6 Session cycling after login or a password change

**Risk.** An action knows nothing about the session. After `reset_password` or `change_password`,
the version goes up, so `CurrentUser` logs **this** device out too (`lib.rs:531-545`). A generic
edge cannot fix that.

**Mitigation.**

- The router cycles the session. The action returns the updated `User`, with the new
  `auth_version`. The router then calls `session.log_in_revocable(user.id, user.auth_version())`.
  `register` does the same, as today.
- A derived `html` mount of `change_password` would log the user out. So `change_password` on a
  derived page needs a page hook (`ResourcePages::action`, `crud.rs:371-374`) that the library
  gives as `onrush::auth::pages::AuthPages`. Or the app uses the router page only. F8 decides.

### 4.7 Revocation (`revoke_sessions`)

**Risk.** A version bump that is not monotonic lets an old cookie work again. A bump that does not
notify keeps live sockets open for up to 30 s.

**Mitigation.**

- The body reads `auth_version` from the locked row and writes `current + 1`. The lock makes a
  conditional `WHERE` unnecessary.
- `reset_password`, `change_password` and `revoke_sessions` bump the version in the same changeset
  as their other writes. A password never changes without a bump.
- The router calls `notify_credential_revoked` after the commit, as `reset` does today
  (`auth_controller.rs.in:883`).
- `onrush::auth::revoke_sessions` stays as a library function for code with only a `Repo`. Later it
  calls the action as `System`.

### 4.8 The email side effect after the commit

**Risk.** The action body has no mailer. If the body sends mail, a rollback after the send leaves a
mail for a row that does not exist. If the body calls `jobs::enqueue(repo)`, the job goes in on a
second connection, outside the transaction. On SQLite that connection can wait for the write lock
that the action holds.

**Mitigation.**

- The body sends no mail and enqueues nothing.
- The router sends the mail after `run_*` returns `Ok`. At that time the commit is done. This is the
  same best-effort delivery as today (`auth_controller.rs.in:538-551`).
- Durable mail needs a transactional enqueue (a job row in the same transaction). That is a separate
  roadmap item. Do not block this work on it.

### 4.9 MCP

**Risk.** An MCP tool call goes through the model's context and the client's logs. With an OAuth
token, an agent acts as the user. `change_password` or `change_email` over MCP gives an agent (or a
prompt injection) a way to take over the account. `register` over MCP makes sign-up spam easy.

**Mitigation.**

- Auth actions never declare the `mcp` edge. A **compile error** refuses a `Secret` input together
  with `mcp`.
- `revoke_sessions` has no secret. It is safe, but there is no use case. Leave it off MCP.
- If `Mcp::resource::<User>()` is mounted, it shows only the reads that the read policy allows.

### 4.10 CSRF and origin checks on the HTML edge

**Risk.** The router handles `POST`s that change credentials. A cross-site `POST` must not reach them.

**Mitigation.**

- Mount the router inside `browser_pipeline`, as today. CSRF and origin verification then apply.
- In dev, a `debug_assert` in the router checks that the pipeline ran. Under
  `RUSH_STRICT_PIPELINE=1`, the router is part of the certified browser group.
- `confirm` changes from `GET /confirm/{token}` (a `GET` that writes) to
  a `GET` page with a button that `POST`s the action. This stops mail scanners from confirming an
  address by a prefetch. It is a behaviour change (F11). **Shipped in 0.24** in the scaffold,
  before the action engine: the page and `POST /confirm` (token in the body) are hand-written.
  The action engine later replaces the body of the `POST` only.

### 4.11 Edges that are wrong for auth

**Risk.**

- `JsonApi::resource::<User>` mounts `create`, `update` and `list` next to the actions.
- The derived collection form re-renders a list of users on a 422 (`crud.rs:2284-2296`).
- With the default `Edges::ALL`, every edge that mounts `User` projects every auth action.

**Mitigation.**

- A new `edges(none)`: Rust code (`run_*`) can run the action, and no edge projects it. Today
  `edges()` is a compile error, which stays. `none` is an explicit word.
- The scaffold declares `edges(none)` for `register`, `confirm_email` and `reset_password`.
- `change_password` and `revoke_sessions` declare `edges(html)`, so the admin and a derived show
  page can offer them.

### 4.12 "Self" authorization

**Risk.** `change_password` and `revoke_sessions` must run only on the actor's own row. The derive
cannot express that today: `#[rush(actor)]` is refused on the key, and `Filter::owned_by` gives
`never()`.

**Mitigation.**

- Add `Filter::is_actor(actor)`: the key equals the actor's id. `System` gets `always()` and
  anonymous gets `never()`.
- The scaffold declares `#[policy(read)] fn own(actor) -> Filter<User> { Filter::is_actor(actor) }`.
  This makes `User` actor-aware.
- This is a **behaviour change** for an app that adopts it. `conn.record::<User>()` becomes scoped,
  and the admin shows only the acting user's row. So it comes only with the new scaffold (F6).

## 5. Ejectability and migration

### 5.1 The new `rush gen auth`

It writes these files:

- `src/resources/user.rs`: the model as today, plus the actions block (about 60 lines).
- One line in `build_app`: `.merge(onrush::auth::routes::<User>(AuthConfig::default()))`. The
  generator inserts it at the `// rush:routes` anchor. The `declare` lines go in the same place.
- `tests/user_auth.rs`: a short test file. The library has the full flow tests.
- The MFA and passkey controller as today, until a later item moves it (section 6, slice 5).

Estimated size: the controller drops from 1860 to about 1000 lines (the MFA and passkey part). The
generated tests drop from 2000 to about 900 lines. This is a real reduction, but not a large one.
Most of the size is MFA.

### 5.2 Ejecting

- `rush eject auth` writes the router's handlers into the app as `src/controllers/user_auth.rs`.
  These handlers call the same actions. This is the 0.23 shape, but shorter.
- `rush eject auth --pages` writes only the `auth/*.html` templates. (As shipped, the bare `rush eject auth` writes the pages, and `--controller` writes the handlers. See "Eject of the handlers" in section 6.)
- To eject one action, the app replaces its one-line body. The declaration stays.
- `rush gen auth --controller` is removed in the release that ships the router. An app that wants
  its own handlers runs `rush eject auth`.

### 5.3 An app with the 0.23 scaffold

The 0.23 controller is app code. It calls `authenticate`, `hash_password_async`,
`consume_password_reset`, `tokens`, `ResetWork` and `SessionAuth`. The release that ships the
router removes `consume_password_reset`, so the app has one guided step to do. The other items
stay.

- **The schema does not change.** The same columns. So no migration is necessary.
- **The token purposes do not change** (`"{singular}.password_reset"`, `auth_controller.rs.in:166-169`).
  `AuthConfig` takes them from the app. So reset links that are already in an inbox keep working
  after an app moves.
- **The session keys do not change.** So nobody is logged out by the move.

So the move is safe. Under the pre-1.0 policy the release that ships the replacement also removes
the old path, with a Breaking entry and an upgrade-guide section:

| Item | 0.25 (slice 3 ships) |
|---|---|
| `consume_password_reset` | removed. The app declares `reset_password`. The action engine runs the reset as `System`. |
| `revoke_sessions` (function) | stays, a thin call (it is useful without `AppState`) |
| `rush gen auth --controller` | removed. `rush eject auth` writes the handlers. |
| 0.23 `GET /confirm/{token}` that writes | shipped in 0.24 in the scaffold (`GET` page, `POST /confirm`); the router serves it |

`rush gen auth --upgrade --dry-run` prints the recipe for a 0.23 app: add the actions block, swap
the `.merge(UserAuthController::routes())` line, and delete the handlers that the router replaces.
It edits nothing. The `upgrading-0.25.md` chapter has the same recipe.

## 6. Phasing

Each slice ships alone and has its own tests. Start only when B1/B2 have "settled". Proposed
meaning of "settled": two releases in a row with no breaking change to action or policy semantics,
and a decided B1b v2 shape (F3). 0.22 and 0.23 both changed the semantics of actions (reserved
names, `live`). So the gate is not met yet.

**Slice 0: engine pieces, no auth (M).** No auth code changes.

- `Secret` fields of `#[derive(ActionInput)]` structs (not a `secrets(..)` attribute), `ctx.secret`,
  bounds, the JSON schema and the compile error with `mcp`. The auth input structs
  (`NewPassword`, `ResetPassword`, `ChangePassword`, `ConfirmEmail`) are part of slice 1.
- `#[action(prepare = ..)]` and `ctx.prepared::<T>()`.
- `edges(none)`.
- `Filter::is_actor`.
- Tests: trybuild for every refusal, and the secret-leak test of section 4.2 over
  `Debug`, a notice, a 422, OpenAPI and `tracing`.

**Slice 0 deviations** (what shipped, and why it differs from this text):

- `prepare` takes a `&PrepareContext` with `actor()`, `id()`, `args()` and `repo()`. In 0.24 it
  did not take the secrets. The context wraps a `CastArgs` bundle, so ADR 0004 (P1) added
  `input::<T>()` and `secret(name)` with no signature change.
- `repo()` is a `PrepareRepo`: `fetch`, `fetch_or_404`, `list` and `count`, scoped to the actor.
  It has no `query()`, because a query ends in a bulk write. `find_by` is not offered yet.
- The engine authorizes the call before `prepare` runs. A member action asks the rule of the run
  in a short read transaction (a hidden row is a `404`, a refused row is a `403`). A collection
  action asks its create pre-check. So a caller that may not run the action cannot make `prepare`
  hash. Section 4.3 did not say this, and without it each refused call costs one Argon2 hash.
- `prepare` runs before the engine locks the row. The write transaction authorizes again on the
  locked row and never trusts the first answer. The body must treat the prepared value as a hint.
- For a `#[rush(parent)]` child that runs through `under`, `repo()` reads under that parent.
- `ctx.prepared::<T>()` is checked at run time, not at compile time. A static check needs a type
  parameter on `ActionContext`, which would change the signature of every action. A missing or
  mistyped value is a `500` that names the action and both types.
- `run_many` authorizes every id first, then runs `prepare` once for each distinct id, in
  ascending id order, before the transaction opens. The value depends on the row (`verify_current_password` reads it), so one call
  for all ids is wrong. A collection action runs it once.
- `prepare` needs an `async` action. A sync action cannot read the value, so it is a compile error.
- `edges(none)` is the one spelling. `edges()` stays a compile error with a hint to use it. `none`
  beside another edge, or beside `many`, is a compile error. `/schema` leaves such an action out,
  because the schema lists what an edge serves and a public listing of `register` helps nobody.
  `ActionSpec::projected()` says it. OpenAPI and MCP already filtered by edge.
- `Filter::is_actor` reads the key column `id` and gives `never()` for a user id of the other kind.
- `ActionInput` has a hand-written `Debug` that prints the keys of the params only.

**Slice 1: token flows (M, high risk).**

- `onrush::auth::actions::{reset_password, confirm_email}` and their prepare functions.
- `consume_password_reset` calls the action when it is declared. This is an internal step. The
  function is removed in the release that ships slice 3.
- The 0.23 scaffold is not changed. A test app declares the two actions and keeps its controller.
- Tests: two concurrent resets with one token give exactly one success. A used token, a replaced
  token and an expired token give the same reply. The version goes up by one. The notice has no
  private column. The SQLite run and the PostgreSQL run both pass.

**Slice 1 deviations** (what shipped, and why it differs from this text):

- The input structs are `NewPassword`, `ResetPassword` and `ConfirmEmail` in `onrush::auth::input`.
  `ChangePassword` ships with slice 2, with its `verify_current_password` prepare function.
- `confirm_email` has a `token` secret, but the body cannot check it: the confirmation token has
  no digest on the row. The router's signature check is the whole token check. The body is a
  latch (it keeps the first `confirmed_at`). `confirm_email` must be an `async fn` action, because
  the body reads `ctx` and a sync action cannot take it.
- Both bodies refuse any actor but `System` (403), as a second line behind `edges(none)`.
- The body reads the row state with a scoped count query on the locked row (`ctx.tx().query`), by
  column name, as the library did before. `AuthUser` did not grow accessors for the digest and the
  sent-at, because a private column is not readable from a `&U`.
- A used, a replaced and an expired token give one `422` keyed `token` (`is_invalid_token`).
  `run_reset_password` and `run_confirm_email` map it, and a missing user (404), to `Ok(None)`.
- `consume_password_reset` receives a finished hash, but the action's `prepare` hashes a plain
  password. So the engine got a doc-hidden `Repo::run_with_prepared`: it skips `prepare` and
  hands the body the hash. The input still needs a `password`, so the call sends a placeholder.
  The placeholder has the minimum length that the input struct allows, so any length bounds
  accept it. The hash goes only into the prepared value: nothing judges it as a password. The
  body uses the **shorter** of the `ttl` argument and its own window, so a caller that passed a
  shorter `ttl` keeps it. This path ends with `consume_password_reset` in slice 3, where the
  router passes the plain password.
- `Repo::run_with_prepared` is public because `onrush-auth` is another crate. It runs as
  `System`, so it grants nothing that a trusted `Repo` cannot already do. Only `onrush-auth` can
  make a `NewPasswordHash`, so no other code can give the library body a hash of its choice.
- The app's `#[rush(validate)]` hook does not judge the writes of the two actions, as it did not
  judge the old conditional update. The bodies mark their changeset with the doc-hidden
  `Changeset::skipping_validate_hook`. The engine honours the mark only for a `System` run, and
  then applies the field rules and the guards as `update_all_skipping_hook` does. Every other
  write path ignores the mark. An app rule thus cannot lock a user out of a reset.
- `PasswordWork::closed()` (doc-hidden) is a pool that refuses every job, for the test that
  hashing runs before the transaction.
- The PostgreSQL race runs in `crates/onrush-auth/tests/reset_action.rs` (`-- --ignored`, CI's
  `postgres` job).

**Slice 2: `register`, `change_password`, `revoke_sessions` (M).**

- `change_password` is a new feature with its own page.
- `revoke_sessions` shows in the admin as an action button.
- Tests: an anonymous `register` through `run_collection` as `System`, a duplicate email gives
  `taken`, a wrong current password gives a uniform 422, and two parallel password changes give one
  409.

**Slice 2 deviations** (what shipped, and why it differs from this text):

- `change_password` is `edges(none)`, with no page and no derived form. The page belongs to the
  router (slice 3), and a derived show page would log the user out (section 4.6). The ADR text
  said `edges(html)`. `revoke_sessions` is `edges(html)`, as written, and the admin shows it.
- `change_password` runs as `System`, after the entry `run_change_password` checks that the
  actor is the row (`404` for another user, an anonymous caller or a missing row). The ADR text
  ran it as the user through `as_actor` with a self policy (`Filter::is_actor`). That cannot
  keep the invariant of slice 1: the engine honours `skipping_validate_hook` for `System` only,
  and an app rule must not lock a user out of a password change. So the body refuses every
  other actor (`403`), the self rule is in the entry and not in a `#[policy]`, and the mark is
  not widened. A direct run through `as_actor` is refused. `revoke_sessions` has no entry check,
  because the admin runs it as the acting user under the app's `#[policy(action = ..)]`.
  `run_revoke_sessions` runs it as `System`.
- Maintainer decision D2 (2026-12-07): the app's hook must not judge the library's own writes,
  the admin-run `revoke_sessions` too. A user whose stored row breaks an app rule must stay
  revocable from the admin. The engine must not honour the mark for every non-`System` run,
  because then any app action could skip its hook. What shipped:
  - `revoke_sessions` takes the input `input::RevokeSessions` (no fields; app code cannot build
    one). The library flags its schema with the doc-hidden `InputSchema::library_owned`.
  - The engine honours the mark for a non-`System` run **only** when the action takes a flagged
    input. The action policy has then already passed on the locked row. Every other user-run
    action runs the hook, mark or not.
  - The rejected way: the admin authorizes, then a library entry writes as `System`. The admin
    is generic and does not know the library's actions, and a check outside the transaction
    of the write would race. The flag needs no admin change and keeps the policy check on the
    locked row.
  - Limit: Rust has no crate-private items, so an app could flag its own input by hand. The
    constructor is doc-hidden and says "not public API", as the mark does.
  - Tests: `crates/onrush-admin/tests/revoke_sessions_button.rs` revokes a row that breaks the
    hook through the button, and shows that an app action with the mark is still a `422`.
- `verify_current_password` is generic (`verify_current_password::<User>`). So the `prepare`
  path of `#[action]` now accepts a turbofish (it parsed in module style, with no generics).
- The prepared value is `ChangedPassword` (the new hash and the stored hash that the current
  password matched). The body compares the stored hash with the locked row and gives `409`
  (`Error::conflict`) when they differ, as section 4.3 says. Nothing is written then.
  `verify_current_password_using` takes a `PasswordWork` for tests.
- A wrong current password is a `422` keyed `current_password` with the fixed message "is
  incorrect". It comes from `prepare`, so it ends the call before any transaction. `prepare`
  hashes the new password only after the current one matched.
- Rate limiting stays at the edge (section 4.4). Slice 2 has no router, so `run_change_password`
  applies no limit, and its docs say that the caller must (key: the user id). The session cycle
  and `notify_credential_revoked` also belong to the caller until slice 3.
- `register` uses `args(User::EMAIL)` and `NewPassword`. `run_register` maps the `Conflict` of
  the unique constraint to the `422` keyed on `IDENTITY_FIELD` ("has already been taken").
  F12 stays: a used email still shows. The create path runs the app's hook, so the hook judges a
  new account. The hash is made in `prepare`, after the engine checked the email and the
  password bounds.
- `revoke_sessions` (the existing function) does not call the action yet. It would need
  `U: Actions` on `revoke_sessions`, `revoke_sessions_and_notify` and the `api_token` helpers.
  Slice 3 does it with the other changes to the function signatures. The new
  `run_revoke_sessions` is the action entry. Parallel runs through the action each add one
  (the row is locked), so the version is exactly the number of calls.
- `ChangePassword` joins `onrush::auth::input` (`current_password` up to 128 characters,
  `password` 12 to 128).
- Maintainer decision D1 (2026-12-07): `change_password` also clears
  `password_reset_token_digest` and `password_reset_sent_at` in the same write, when the model
  has these columns. A password change ends every open reset link.
- `run_change_password` lets `System` through its self check. The call still needs the current
  password, so `System` gets no way around it. The 404 for another user costs no hash. This
  leaks nothing: the only id that passes is the own id of the session.
- `run_register` maps a `409` to the `422` on the identity field only when a row with that
  identity exists. On a model with more than one unique column, a conflict on another column
  stays a `409`. (A model with one unique column gets the keyed `422` from the engine.)
- `prepare = verify<User>` (generic arguments with no turbofish) is a compile error that names
  the fix.
- The PostgreSQL race runs in `crates/onrush-auth/tests/account_actions.rs` (`-- --ignored`, CI's
  `postgres` job). The admin button test is `crates/onrush-admin/tests/revoke_sessions_button.rs`.

**Slice 3 deviations** (what shipped, and why it differs from this text):

- **`rush eject auth` copies the pages, not the handlers.** It writes the six built-in pages to
  `templates/auth/<page>.html` (`--missing`, `--dry-run`, and a refusal to overwrite, as
  `rush eject <Name>`). For a resource, the bare `rush eject` writes the templates and `--pages`
  writes Rust code, so the auth form follows that meaning: `rush eject auth --pages` is an error.
  The handlers came later as `rush eject auth --controller` (see "Eject of the handlers" below).
- **`rush gen auth --upgrade [Name]` prints the recipe and writes nothing.** It reads the app and
  names only the steps that the app still needs: the actions block, the router mount, the
  `declare` list, the old handlers and `consume_password_reset`. `--dry-run` is accepted and
  changes nothing. `upgrading-0.25.md` has the same recipe.
- **`AuthConfig::require_confirmed`.** The 0.24 controller had a commented-out
  `require_confirmed` call in `login`. The router has the setter (default `false`).
- **Dev links are printed only on a loopback origin.** See the item "Dev links" below.
- **`--controller` never existed for `gen auth`**, so nothing is removed from the CLI. The
  controller of 0.24 is gone from the scaffold. It now holds two-factor authentication and the two
  sample pages only (slice 5 moves those).
- **Tests.** The 0.23 flow tests moved to the router with the same assertions, except the
  password message: the engine says "should be at least 12 character(s)", and the old controller
  said "must be at least 12 characters". The router tests are in
  `crates/onrush-auth/tests/router.rs` and `router_templates.rs`. The generated app tests cover the
  same flows, change password and "log out everywhere".
- **Password bounds are 12 to 128.** The old controller allowed 12 to 72. The input structs of
  slice 1 own the bounds.
- **The router needs `U: ConfirmableUser + Actions`.** It runs the five actions by name, so the
  model must declare them.
- **Paths.** Change password is `GET|POST /password/change` and "log out everywhere" is
  `POST /sessions/revoke`. The change-password page also has a "Log out everywhere" form.
- **A register limiter.** `/register` has a limiter keyed by peer and identity (the old controller
  had none). Its budget is the login budget unless `register_limiter` sets another.
- **No anonymous-only check on `/register` and `/login`.** As in 0.24, a signed-in user who opens
  them gets the form again. The router does not redirect.
- **Dev links.** With no mailer, the router prints the reset and confirm links with `println!` in
  development, as the 0.24 controller did. It also needs an external origin (`RUSH_HOST`) of
  `localhost` or a loopback address. So a deploy that forgot `RUSH_ENV=production` but sets its
  host prints no link. Outside development it only logs an error.
- **`run_with_prepared` is removed from `onrush-orm`**, and with it `run_reset_password_hashed`
  and the `ttl_cap` field of `NewPasswordHash`. They served `consume_password_reset` only.
  `revoke_sessions` now delegates to the action when the app declares it, and keeps the
  conditional update when it does not.
- **`tests/reset_review.rs` is deleted.** It tested `consume_password_reset`. The other reset
  tests moved to the action path, and the CI line of the PostgreSQL job no longer names it.
- **The scaffold-smoke lane.** The generated tests use `AuthConfig` and the limiters through a
  helper `auth_routes(login, mfa)`. The `passkeys` lane stays green.

**Slice 3: the library router and the new `rush gen auth` (L).**

- `onrush::auth::routes::<User>()`, `AuthConfig`, the `auth/*.html` templates, `rush eject auth`,
  `--controller` and `--upgrade --dry-run`.
- Tests: the 0.23 flow tests run against the router without changes to their assertions. This is
  the proof that the behaviour is the same.
- Docs: the authentication chapter, AGENTS.md, the site page and `upgrading-0.25.md`.

**Slice 4: removals (S).** As in the table of section 5.3. They ship in the same release as slice 3,
with a Breaking entry and a section in `upgrading-0.25.md`.

**Slice 5: MFA and passkeys into the router (done).** This gives the largest reduction of the
scaffold. It does not use actions (section 2).

**Slice 5 deviations** (what shipped, and why it differs from this text):

- **No actions.** The slice text and sections 2 and 7 say that a second factor is a ceremony, not
  a row write, and the routes call the existing primitives of `onrush::auth::{mfa, passkey}`
  directly. So the `Secret`-field rule (way A) had no new use: the TOTP secret and the recovery
  codes are returned by those primitives and shown once. Crypto (Argon2, AES, WebAuthn
  verification) runs before any transaction opens, as in the primitives.
- **Two mounts, one gate.** `mfa_routes_with::<U, R>` serves TOTP and recovery codes.
  `passkey_routes_with::<U, R, P>` serves those and passkeys. The mounts are exclusive. A private
  `FactorGate` trait makes the "has a confirmed factor" check count passkeys only in the second
  mount, so a passkey-only account is never mistaken for one with no factor (the hijack that the
  old controller guarded against by hand).
- **The first-factor exemption is decided under the lock.** The request snapshot of the user
  decides only the early reply. `mfa::confirm_enrollment` and
  `passkey::finish_registration` lock the user row in the write transaction, count the
  factors there, and refuse without a write when a factor exists and the session is not
  elevated. Only a true first factor elevates the session. The lock order is the user row, then
  the passkey rows. A parallel request that confirms a factor first cannot let a password-only
  session add another.
- **The session now cycles after a second factor.** The 0.24 controller only elevated the session.
  The router calls `log_in_revocable` and then `mfa::elevate_session` after a passed challenge and
  after a first enrolment. This is a behaviour change. It is in the changelog and the upgrade
  guide.
- **`MfaUser::account_label`** (defaulted, `None`) is new. The router needs the account name for
  the `otpauth://` link, and `rush_current_values` exists only on a model with a validate hook.
- **`AuthConfig` grew `mfa_limiter` and `mfa_issuer`.** The budget constants moved to
  `onrush::auth::router`, and the generated controller re-exports them for its tests.
- **Eight new built-in pages**, `onrush:auth/{mfa_enroll,mfa_confirm,mfa_challenge,
  mfa_enroll_confirm,mfa_recovery_codes,mfa_disable,passkeys,passkey_register}.html`, so
  `AUTH_TEMPLATES` has fourteen entries and `rush eject auth` copies all of them. The passkey
  JavaScript is a library asset (`include_str!`), as the old controller held it in a string
  constant.
- **The scaffold controller keeps** `MFA_ISSUER`, the mount, `dashboard` and
  `security_settings`. The tests of the scaffold use `routes_with_limiter`, which now builds
  `AuthConfig::mfa_limiter`.
- **A TOTP "disable" route was added in review.** Neither the old controller nor the first cut
  of the router had one. `GET|POST /mfa/disable` needs an elevated session and the current
  password, and it has its own budget. `mfa::disable_totp` clears the columns in one conditional
  update, deletes the recovery codes and adds one to `auth_version`. The route then re-issues the
  session without the elevation. Nothing in `AuthConfig` or `MfaUser` requires a second factor,
  so the route may leave zero factors. A recovery code counts only while TOTP is confirmed.
  A later change adds `AuthConfig::keep_last_factor` (default `false`), which makes the route
  refuse (`403`) when no passkey would remain. The route and the passkey removal each lock the
  user row, read the other factor under that lock and then write, so a parallel pair cannot leave
  zero factors. A right second factor now clears the challenge
  budget, and the first passkey of an account with no factor elevates its session.
- **The passkey scripts carry the CSP nonce.** With a managed `CspPolicy`, an inline script
  without the nonce is blocked. The router stamps the nonce of the request on the tag. The script
  stays inline, so an ejected page keeps `{{ script }}`.
- **Leak fix found by the tests.** `sanitize_url_or` logged the first 80 characters of a refused
  URL at DEBUG. The `otpauth://` link of the enrol page is such a URL, so the TOTP secret reached
  the log. It logs the scheme only now, and the enrol page prints the link without `sanitize_url`.
  The recovery page, the enrol page, the disable page and the passkey list send
  `Cache-Control: no-store`.
- **PostgreSQL.** The router, two-factor and passkey tests run on `TEST_DATABASE_URL` and have a
  line in the `postgres` job of CI.
- **`rush gen auth --upgrade`** reports the slice 5 steps for an app on the slice 3 controller and
  for an app of 0.24 (one report, steps in the order of the file).

**Eject of the handlers** (the follow-up of section 5.2; shipped in 0.26):

- **`rush eject auth --controller` writes the handlers.** It writes `src/controllers/<name>_auth.rs`
  (`UserAuth`, next to the two-factor `UserAuthController`) and swaps the mount
  `onrush::auth::routes::<Model>()` in `src/lib.rs` for `UserAuth::routes()`. The file is a copy of
  `router.rs`, made concrete for the model (no generics). It calls only public API. No item of
  `onrush-auth` became public for it: the router's private helpers (`page`, `no_referrer`, the
  mail fallback, `may_print_link`) are inlined in the file.
- **The knobs are an `AuthSettings` struct in the file**, not `AuthConfig`. `AuthConfig` keeps its
  fields private, and a public getter for each would grow the library API for one consumer.
  `AuthSettings` has the same setters for the router's flows (limiters, redirects,
  `require_confirmed`, the fallback sender). The MFA knobs stay on `AuthConfig`, because the
  two-factor routes stay in the library.
- **Refusals.** With no router mount in `src/lib.rs`, or with two, nothing is written and the
  message says why.
  With `routes_with::<Model>(config)`, the file is written, the mount is left, and the line to use
  is printed. The command never overwrites the file.
- **Drift is the main risk, so three tests guard it.**
  - `crates/onrush-auth/tests/ejected_router.rs` runs the flow tests of the library router
    (`tests/router_flows/`) against the template, rendered for the test model. A snapshot test of
    the CLI keeps that fixture equal to the template. A fix in `router.rs` that the template lacks
    fails a named flow in `cargo test`.
  - The scaffold-smoke lane ejects the handlers in a full app and runs the generated auth tests
    against them (`scripts/smoke-eject-auth.py` aims the two hand-built routers of that file at the
    ejected code).
  - `crates/onrush-auth/tests/ejected_handlers_drift.rs` counts the security-relevant calls in
    `router.rs` and in the template. It names a call that is in one file only, also when no flow
    test covers it (the dev-link rule, for example).
- **`rush eject auth --pages` stays an error**, and the message points to `--controller`.

## 7. Where the roadmap idea is a bad trade

1. **Auth over MCP.** There is no good use case, and the risk is account takeover. Recommend: never
   by default, and a compile error for secrets (section 4.9).
2. **Auth over the generic JSON edge.** `JsonApi::resource::<User>` brings CRUD with it. It has no
   identity limiter. It has no session or token result: a JSON `register` cannot log the client in.
   An SPA or a mobile client needs a token flow (`api_token`) designed for it. Recommend: no JSON
   projection in this item. Design "auth for API clients" as its own item.
3. **Auth on derived HTML pages.** A derived page cannot cycle the session, cannot send mail and
   re-renders a list of users on a 422. Only `change_password` and `revoke_sessions` fit a derived
   show page, and only with a page hook. Recommend: the library router owns the auth pages.
4. **"Policies apply" for anonymous flows.** For `register` and the token flows, the caller is not
   known yet. A policy has nothing to decide. Recommend: say so, run them as `System` after the
   router's gate, and keep the token check in the body under the lock.
5. **MFA as actions.** These are ceremonies, not row writes. Recommend against.

What stays valuable is smaller than the roadmap line suggests:

- the locked write path;
- the library-owned bodies, so fixes ship without a re-scaffold;
- the admin and Rust callers;
- a smaller scaffold.

That is worth an L only if slice 5 follows. Without slice 5 the scaffold still carries about 1000
lines of MFA. The maintainer can also stop after slice 2. Slices 0 to 2 give most of the safety
gain and need no new scaffold.

## 8. Test plan (summary)

- The token race: N concurrent `reset_password` calls with one token give exactly one `Ok`, on SQLite
  and PostgreSQL.
- The version is monotonic under parallel `revoke_sessions` and `change_password`.
- No leak: a secret value is in no `Debug` output, change notice, 422 body, OpenAPI document, MCP
  schema or captured `tracing` event.
- Edges: an `edges(none)` action has no JSON route, no MCP tool and no derived form. An action with
  a `Secret` input and the `mcp` edge does not compile.
- Hashing runs outside the transaction: a test `PasswordWork` with zero slots gives a 503 while no
  transaction is open (check with a pool of one connection).
- Behaviour parity: the 0.23 flow assertions run against the router.
- Migration: a fixture app with the 0.23 scaffold builds and passes its own tests against the new
  library with no source change.

## 9. Decisions (accepted 2026-12-07)

The maintainer accepted the recommendation of each decision.

- **F1. Scope: only the row writes of auth become actions; login, logout, "forgot password", MFA,
  passkeys and OAuth stay outside.** Options: (a) every auth operation, (b) row writes only,
  (c) none. Recommend: (b). The other operations write the session or must answer the same for every
  input, and an action cannot do either.
- **F2. The list of actions: `register`, `confirm_email`, `reset_password`, `change_password`,
  `revoke_sessions`; `change_email` later.** Options: this list; also `request_reset`; also
  `delete_account`. Recommend: this list. `request_reset` leaks existence in both action shapes.
  `delete_account` waits for a demand.
- **F3 (amended 2026-12-07 by ADR 0004, decision G1).** Secrets are `Secret` fields of
  `#[derive(ActionInput)]` structs that the auth library ships. There is no `secrets(..)` attribute.
  The text below is the original decision.
- **F3. Secrets: a narrow `secrets(..)` argument kind now, which B1b v2 later absorbs.** Options:
  (a) `secrets(..)` now, (b) wait for B1b v2 structs with `#[secret]` fields, (c) put passwords in a
  virtual column. Recommend: (a), but fix the B1b v2 names first, so `secrets` is a subset and not a
  second design. (c) needs model support that Toasty does not give.
- **F4. Hashing: a `#[action(prepare = ..)]` step before the transaction.** Options: (a) prepare,
  (b) hash in the body, (c) the edge hashes and passes the hash as an argument. Recommend: (a).
  (b) holds the SQLite write lock during Argon2. (c) lets any edge choose the hash, which breaks
  the "one write path".
- **F5. Anonymous and token actions run as `System` after the router's gate.** Options: (a)
  `System`, (b) a new `Actor::Token`, (c) `Actor::User(id)` from the token, (d) a collection policy
  that replaces the create rule. Recommend: (a). A capability is not a user. (b) is wide work, (c)
  gives a token holder full user rights, and (d) changes a shipped feature.
- **F6. "Self" rule: add `Filter::is_actor`, and the new scaffold makes `User` actor-aware with a
  self read policy.** Options: add it; keep `User` trusted and gate only in the router. Recommend:
  add it. Without it, `change_password` and `revoke_sessions` cannot go to the admin under a policy.
- **F7. `edges(none)` for actions that only Rust code runs.** Options: add `edges(none)`; reuse
  `edges(html)` and rely on not listing the action. Recommend: add it. A JSON or MCP mount of
  `User` must not pick up `register`.
- **F8. Auth pages: a library router (`onrush::auth::routes::<User>()`) with overridable
  `auth/*.html` templates, not derived pages.** Options: library router; derived pages with an
  `AuthPages` hook; keep the scaffolded controller. Recommend: library router. Only it can do the
  session, mail and limits in one place, and the fixes ship in the library.
- **F9. JSON: no projection of auth actions in this item.** Options: none; opt-in
  `edges(json)` with a required limiter; on by default. Recommend: none. A JSON client needs a token
  result, and that is its own design.
- **F10. MCP: never, and a compile error for a `Secret` input with `mcp`.** Options: compile error;
  allowed with a warning; allowed. Recommend: compile error. A secret in a tool call goes through
  the model's context.
- **F11. Email confirmation moves from a `GET` that writes to a `GET` page and a `POST` action.**
  Options: move; keep the `GET` write. Recommend: move. Mail scanners prefetch links, and a `GET`
  must not write. Old links still work: they open the page. **Shipped in 0.24**, in the scaffold only (`POST /confirm`).
- **F12. A used email on `register` still gives `taken`.** Options: keep (as 0.23 and
  `phx.gen.auth`); a uniform "check your email" sign-up. Recommend: keep now. The uniform flow
  needs a mail on every sign-up and is a separate feature.
- **F13. Migration: the release that ships the router removes `consume_password_reset` and the
  `--controller` flag, with a Breaking entry and an upgrade-guide section.** Amended 2026-12-07 by
  the pre-1.0 policy (no deprecation periods). The first text was: deprecate in 0.26, remove in
  0.28 at the earliest, keep `--controller` for two releases. Options: this plan; a deprecation
  period. Recommend: this plan. The schema, the token purposes and the session keys do not
  change, so the move is safe.
- **F14. The start gate: "settled" means two releases with no breaking change to action or policy
  semantics, and a decided B1b v2 shape.** Options: this rule; start now. Recommend: this rule.
  The roadmap marks the item high risk, and 0.22 and 0.23 both changed action semantics.
- **F15. Stop point: decide after slice 2 whether to do slice 3, and after slice 3 whether to do
  slice 5 (MFA into the router).** Options: commit to all slices now; decide at each point.
  Recommend: decide at each point. Slices 0 to 2 give most of the safety gain. The scaffold gets
  much smaller only with slice 5.
