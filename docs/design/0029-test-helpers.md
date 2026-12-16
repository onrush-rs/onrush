# ADR 0029 — Test helpers: MCP tokens, logins with roles, owned text, schedules, a database per test

- Status: **accepted** (2026-12-10), as part of the third dogfood run fixes.
- Evidence: `scratch-pos3/COMPARISON.md`, findings R3-14, R3-15 and R3-18, and the
  missing feature 11; `tests/mcp_oauth.rs` and `tests/common/staff.rs` of the POS app.

## 1. Context

- **R3-14.** A test of an MCP endpoint behind `OAuth::builtin()` needs a bearer token. The POS app
  wrote 40 lines for it: a PKCE verifier and challenge, `/authorize`, the code from the redirect,
  `/token`, and a URL encoder.
- **Roles.** The POS tests made a user with `staff(router, state, email, role)`: a sign-up through
  the real page, then a `put` of the role as the system. Two people in one test needed two clients
  built by hand. Repo-level tests had to remember `resolve_actor`, or a role rule gave a 500.
- **R3-15.** `TestResponse::text()` borrowed from the response. `let t = client.get(x).await.text();`
  is error E0716.
- **R3-18.** `periodic_schedules()` lists the runners that run. A test that builds a runner for
  `drain` cannot list its schedules, so it cannot assert that the app schedules a job.
- **Feature 11.** The scaffold of a PostgreSQL app had 90 lines of helper in `tests/common/mod.rs`
  that made a database for each test. It could not drop the database: a test only held a `Config`.

## 2. Options

**Token helper.**

- A. Mint a token with the signing key, behind the server. Rejected: the test would not run the
  scope check, the audience, the redirect check or PKCE.
- B. Run the real flow over HTTP against the in-memory router. Chosen. A second browser (a fork of
  the client) signs in as the user, so the session of the caller stays as it is.
- The client: dynamic registration when the server offers it (no setup, and the consent page is
  part of the test). An app that enrolls its clients names the client in the builder.
- The helper panics, as every helper of the crate does, and the message holds the failed response.

**Roles.**

- A. A helper that runs the sign-up page. Rejected: a role test does not test sign-up, and the
  page differs for each app.
- B. `log_in_new(changeset)`: create the row as the system, and prime the login. The app resolves
  the roles from the row on every request (`claims_from`), so no role argument is needed.
  `fork()` gives a second browser. `actor_of(id)` resolves the roles for repo-level code. Chosen.

**`text()`.** Return `String` (a clone of a test body is cheap). Rejected: `into_text(self)` next to
a borrowing `text()`: two names for one thing, and the common `let` stays broken.

**Schedules.** `JobRunner::periodic_schedules(&self)` reports what the builder registered. The
free function stays for introspection of running runners.

**Database for each test.** Move the helper into `onrush-test` (`test_config`,
`postgres_test_config`, `TestDatabase`). The config carries a `TestDatabase` as a managed override,
and the app owns it, so the database drops with the app. A killed run still leaves databases: the
first test of the next run drops the old ones.

## 3. Decision

- `TestClient::mcp_token(user, scopes)`, `mcp_oauth(user).client(id, redirect).scopes(..).token()`,
  `mcp_call(token, tool, args)`, `mcp_rpc(path, token, method, params)` and
  `TestResponse::mcp_content()`. They live behind the default feature `mcp` of `onrush-test`.
- `TestClient::fork()`, `log_in_new(changeset)` (the resource must serialize its `id`, which every
  derived resource does) and `actor_of(id)`.
- Breaking: `TestResponse::text()` returns `String`.
- `JobRunner::periodic_schedules()`.
- `onrush_test::{test_config, postgres_test_config, TestDatabase}`. The scaffold helper is one call.
  An old `tests/common/mod.rs` keeps working: `rush gen` never rewrites it.

## 4. Consequences

- `onrush-test` depends on `onrush-mcp` by default. The crate is small, and an app can use
  `default-features = false`. A scaffolded app builds `onrush-mcp` already (the `introspect`
  feature of `onrush` turns on `mcp`), so the default costs it nothing.
- The sweep drops every `onrush_test_<32 hex>` database that is more than ten minutes old. A
  test that runs longer than that can lose its database when another test process starts on the
  same server. Other names are never touched.
- A test that holds the app for the whole process (a leaked `AppState`) does not drop its database
  at once. The sweep of the next run does.
