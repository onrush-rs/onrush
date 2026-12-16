# ADR 0041: Localized messages: field errors, refusal reasons and message keys

Status: accepted (0.33).

## Context

Run 5 found that a derived form under a Polish locale printed Polish labels and English field errors (R5-B1). It also found that a policy and an action run without a request, so `Access::deny_with("..")` and `Error::invalid("..")` cannot be translated (R5-9). The key of a column used the column name, not the printed relation name, and each resource needed its own key for `created_at`.

## Decisions

1. **The derived pages and the admin localize `ValidationErrors` once, where the page failure is made.** They use the locale of the request (`conn.locale()`), the resolver of the error pages. The built-in messages already carried a key and arguments. The change is only that the pages call `localize_errors`. A page method sees the translated errors in `PageFailure::errors()`.
2. **A message key is a value, `MessageKey { key, default, args }`.** The key is the full catalogue id of the app, with no `onrush-` prefix, so an app keeps its own namespace. The English default is required: every machine edge and every log needs a text. The args are strings for `{ $name }`. A `MessageKey` is not a format string. The default is already written.
3. **`Access` and `Error` carry the key.** `Access::deny_with_key` makes a `DenyKey` that the data layer turns into `Error::ForbiddenKey`. We added a variant to `Error` and did not change `Forbidden(String)`, because a changed tuple shape breaks every `match` and every constructor call, and a hidden marker inside the string would leak to every reader that does not decode it. The variant breaks only an exhaustive `match`. `refusal_reason()` returns the English default, so a reader that only wants a text needs no change.
4. **`ValidationErrors` keeps its wire form.** An app key is stored beside the English message with an `app` flag. `localized_messages(builtin, app)` resolves both kinds. A message that comes through `absorb_new` keeps its key.
5. **`ErrorLocale` gets a second lookup, `with_messages(Fn(id, args))`.** It takes a full id with named arguments (Fluent). The old `new(tag, Fn(key))` stays for a hand-written locale. Without `with_messages`, a built-in message falls back to the `{name}` text of `t`, and an app key keeps its English default.
6. **JSON and MCP stay English.** They are machine edges. The `code` and the field names are the stable part. A client that needs a translation maps the code. We do not send the key on the wire: a key is an app secret of naming, not a protocol, and a field of the JSON error would be a new contract.
7. **The name of a column is looked up as relation, column, shared, default.** The relation key matches what the page prints. The column key stays so no catalogue breaks. The shared key `onrush-field-<column>` names a lifecycle column once.

## Consequences

- A catalogue translates every text of the page, the error list and the flash.
- A development run warns once for each missing message. A column gives at most one warning, for the first key of its lookup, and only when no key names it: the other keys are probes (`ErrorLocale::with_probe`).
- `Error` has one more variant. An exhaustive `match` must handle it.
