# ADR 0043: Run 5 polish of the derived pages and policies

Status: accepted (0.33).

## Context

The fifth dogfood run (a point-of-sale app) found small gaps in the derived pages, the template `path()` and the policies.

- **R5-B2.** `#[action(many, done = "Voided.")]` set the flash of the member route only. The bulk route printed `Done: void (2 records).`
- **R5-B3.** The template `path()` took positional arguments only. `path('/orders/{order_id}/lines/{id}/remove', order_id=o, id=l)` was a render error, and the linter did not check the arguments of a call.
- **R5-15.** `Access::allow_if` cannot carry a reason, so each refusal with a reason was an `if` and an `else`.
- **R5-11.** The compile error for an `ActionInput` field named like a relation did not name the field and said "column".

## Decisions

1. **A bulk run honours `done`.** For one row the flash is the `done` text. For more rows it is the message `flash-action-done-count`: `{done} ({count} records)`, so `Voided. (2 records)`. We chose to keep the text of the app and add the count, so the count is never lost and a catalogue can reorder the parts. An action with no `done` text keeps `flash-action-done-one` and `flash-action-done-many`. The catalogue key `resource-<name>-action-<action>-done` counts as a `done` text, as for the member route, and wins over the declared text. The lookup asks the catalogue for the key and gets `None` when it has none (no sentinel default).
2. **Template `path()` binds a placeholder by position or by its name.** Positional values fill the first placeholders. A keyword that has the name of a free placeholder binds it. Any other keyword stays a query parameter, as before. We did not refuse an unknown keyword, because a keyword is the query syntax (`page=2`). A misspelled placeholder keyword then leaves its placeholder with no value, and the call fails with a message that names the placeholder. A placeholder with two values is an error.
3. **The linter reads the arguments of a `path('literal', ...)` call** that ends on one line, with the same rule as the runtime. It reports too many values, a placeholder with no value and a placeholder with two values. A call that spans lines is not checked, and neither is a call whose pattern is not one string literal (`'/a/{id}' ~ x`).
4. **The boot preflight does not check `path()` arguments.** It parses each template and renders none, so it sees no argument values. We considered running the linter at boot in development. We did not: the linter reads the template files on disk (not the embedded or `onrush:` templates), its one-line scan can miss a call, and a lint finding must not stop a boot. The render (every environment) and the linter (`rush routes --check-templates`, `assert_templates_link_to_known_paths`) are the checks. The docs say so.
5. **`Access::require(allowed, reason)`** is `allow()` or `deny_with(reason)`. `allow_if` stays.
6. **The input clash error names the field and the kind.** A `const` assert cannot format a name, so the check builds the message in a fixed buffer (`ClashMessage`).
7. **Small additions.** `LocalDay` is `Display` (its date). `McpCtx` has `today()` and `time_zone()`.

## Not changed

- A `Decimal` aggregate over a column with `scale = N` already pads to `N` places, on both backends (tests in `agg_decimal_cases.rs`). The `0` and `28.5` of the run came from `Decimal::ZERO` and from `Iterator::sum` in Rust. The chapter now says so.
- onrush adds no index for the scope column of `sequence(scope = ..)`. The redundant `(shop_id)` index came from an `#[index]` that the app wrote. The chapter now says that the unique index already serves it.

## Consequences

- A test that asserts the generic bulk flash of an action that has a `done` text changes.
- `path('/a/{id}', 1, id=2)` is a render error, in every environment. Before, it rendered `/a/1?id=2`: a keyword was always a query parameter. This is a breaking change. We chose the error over a silent query parameter, because a keyword with the name of a placeholder most likely means the placeholder. The linter reports the call.
- `path('/a/{id}', id=2)` renders `/a/2`. Before, it was a render error (no positional value).
