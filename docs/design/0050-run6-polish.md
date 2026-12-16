# ADR 0050: Run-6 polish (admin keys, action clock, message arguments)

Status: accepted (0.34).

## Context

The sixth dogfood run found four small gaps. The admin printed a `belongs_to` key as a raw uuid, and its forms had no `<select>`, while the derived pages of the same resource did both (R6-9). An action had no clock (R6-7). `MessageKey::arg` did not fill the English text, so a value was written twice (R6-6). `TestClient::fork` suggested a copy of the session (R6-16).

## Decisions

1. **The admin shares the derived reference engine.** `references::load` and the `<select>` rows (`choices_for`, `for_action`) no longer skip an admin mount. The viewer is `conn.actor()`, which is the **acting** actor on an admin route, so an impersonated cashier sees what a cashier sees and `(hidden)` for the rest. The link goes to the one flat admin mount of the target, recorded by `mount_admin` in a second process-wide list. It never goes to a derived page, because the admin keeps its own base. A target with no admin mount prints the label with no link. This replaces "an admin mount is not resolved" of ADR 0017.
2. **`ActionContext` copies the clock and the zone** of the repo when the run starts (`TxRepo::clock()`, new `TxRepo::time_zone()`). `now()` is Unix seconds, the unit of the lifecycle columns. One clock stays the rule (ADR 0038).
3. **`MessageKey` keeps the template and re-fills the default on each `arg`.** The syntax is the Fluent `{ $name }`, with spaces optional. An unknown placeholder and any other brace text stay. Values are never scanned again. `default_text()` still returns `&str`. `Access::require_key` is the keyed `require`.
4. **`fork` becomes `new_browser`.** No shim (pre-1.0 policy).

## Not done

- `mcp_token` does not work with the default `OAuth::builtin()`: no client exists and the helper cannot see the clients that the app enrolls. The docs name `mcp_oauth(..).client(..)` first.
- The "Cashier id" label of R6-9 is the humanized name of an `actor` column with no `belongs_to`. The derived pages print it too. `#[rush(title = "..")]` renames it.
- Fluent isolation marks stay on by default. `plain_text()` and `assert_text_contains` handle them in tests.
