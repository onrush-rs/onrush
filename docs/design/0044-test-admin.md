# ADR 0044: The admin and the dev tools in tests

Status: accepted (0.33).

## Context

The fifth dogfood run tried to test the admin with `TestClient`. The admin answered `404` under `Config::for_test()`. A request with no `Host` got an empty `403`. A `request()` or a redirect dropped the cached CSRF token. `post_form` took only `&[(&str, &str)]`. The test needed a Host layer, a token shim and a `refs()` helper.

## Decisions

1. **An in-process test opens the admin like development. The env var does not.** The admin gate, the impersonation gate and the "no edge policy needed" rule use `is_dev() || is_test_harness()`. `is_test_harness()` is true only for the test environment with `Config::test_harness`, and only `Config::for_test()` sets that field. `Config::from_env()` never sets it. So `RUSH_ENV=test` on a deployed server (a staging or CI preview host) answers `404`, and with `allow_in_production()` it follows the production rules. Production still answers `404` unless the app opts in. Other dev tools (introspect, the mailbox, the jobs dashboard) stay development-only: no test needed them.

   Why not the env var: in the test environment the admin lets any visitor act as any user. The only other gate is the Host rule, and the Host header is client input. It checks no peer address and no bind address. A remote client that sends `Host: localhost` passes it, and a reverse proxy that forwards to `127.0.0.1` can send a loopback Host for every client. `RUSH_ENV=test` with a strong `SECRET_KEY_BASE` boots on a public bind. A gate that a deployment can turn on by an env var would open impersonation to the internet. A field that only test code sets fails closed.
2. **The loopback Host rule stays in an in-process test.** `enforce_host` applies the rule in any environment; the admin guard calls it in development and in an in-process test. A test of the refusal sets a foreign host. The rule is a guard against DNS rebinding in a browser. It is not an access control.
3. **`TestClient` sends `Host: localhost`** unless the request sets a `host` header. `with_host` changes the default. The alternative, no rule in test, would let a test pass that a developer machine refuses.
4. **A refusal has a body.** The `403` names the rule and the fix. It holds no secret: no header value is echoed.
5. **The client keeps the CSRF token.** When a response rewrites the session cookie and renders no token, the client reads the token from the signed cookie (`Session::csrf_token_if_set`). A cycle of the session that issues no token still clears it.
6. **`post_fields` is the generic form.** `post_form` keeps `&[(&str, &str)]`. A generic `post_form` breaks every `post_form(path, &[])` call (the pair type cannot be inferred), more than 100 calls in the repo and in generated tests. `FormPair` covers `(K, V)` and `&(K, V)` with `AsRef<str>` parts.
7. **No `client.admin(base)` helper.** The recipe in `testing.md` is five lines on top of the generic client. A helper would couple `onrush-test` to `onrush-admin`.

## Consequences

- A test that expected `404` from the admin under `Config::for_test()` changes (upgrade guide, section 6). It sets `config.test_harness = false` to test the closed gate.
- `Config` has one more public field. A struct literal of `Config` must name it.
- The rejection type of `AllowedDevHost` and `AllowedDevRequest` is `Response`.
