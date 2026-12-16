# ADR 0027 — Sign-in required, refusal reasons and `Error::invalid`

- Status: **proposed** (2026-12-10).
- Evidence: `scratch-pos3/COMPARISON.md` rows 4.9, R3-7, R3-8 and missing item 8; `NOTES.md` S4 and S5.

## 1. Context

### 1.1 An anonymous caller gets an empty list (4.9)

A `#[policy(read)]` returns a filter. `Filter::never()` for an anonymous actor is a valid answer: it is an empty list with a `200`.
So the derived index and `GET /api/...` showed an empty page, not a login prompt.
An owner resource with no read policy already gave `401`, because the owner rule needs a user. The two cases differed.

### 1.2 A refusal has no reason (R3-7)

A write policy can return `Access::deny()`. That is a bare `403`. A POS app needs "A closed order cannot change." on screen.

### 1.3 No constructor for a base-level `422` (R3-8)

Each app wrote `fn refuse(msg) -> Error` with `ValidationErrors::add_base`.

## 2. Options and decision

**Sign-in required.**

- A. A policy return that means "needs sign-in" (a `Filter::sign_in()` or an `Access` variant). Rejected: a read policy returns a `Filter`, and a filter has no "refuse the call" value. Each policy would also have to remember it, as it must remember `owned_by`.
- B. A struct flag, `#[rush(sign_in_required)]`. Chosen. It is declarative and one place holds it. It sits next to `operations(..)`, the other struct flag that every edge reads. The data layer applies it before any policy, so no edge and no policy can forget it.

The gate is one function, `sign_in_gate`, in the actor-scope entry points (`admit`, `admit_read`, the read scope, `precheck_create`, the parent guard of every `ActorRepo` and `ScopedTx` path, and the parent loader of `under`). So it covers list, count, show, query, create, writes, actions and collection actions, also for a child that is not actor-aware under its parent, and for a parent that `under` reads. `may` and `may_create` read `false`.
`Actor::System` and users pass. The result is `Error::Unauthorized`, so each edge answers as it already does for an unauthenticated owner resource: the derived page redirects to the managed login page (or `401`), JSON gives `401`, MCP gives its tool error.
The owner default needs no change: it already gave `401`. The flag is for a resource with a read policy.

**Refusal reasons.**

- A. `Access::deny_with(reason)`. Chosen. `Access::deny()` stays the bare refusal.
- B. A new `Error` variant for a reasoned refusal. Rejected: it breaks every exhaustive `match` on `Error` for a message that `Forbidden` can carry.
- C. A reason on a filter policy. Rejected: a filter says "the row matches or not", so it has no place for a text. The docs say so.

`Access` owns a `String`, so it loses `Copy` (a Breaking entry). The reason is the `Error::Forbidden` message, so JSON (`error`), MCP (the tool error) and Rust get it with no edge change.
The derived HTML pages flash it: `Error::refusal_reason()` returns `Some` for a `Forbidden` whose message is not the bare `not permitted`, and the update, edit, destroy, action and collection-action steps turn it into an error flash on a `303` back to the record (the index for a create). A bare refusal keeps the `403` page, so no existing page changes.
`ActorRepo::may` stays a `bool`. A reason on it would need a second, richer API for a cosmetic hint. A page that wants to say why a button is off can show the text itself. We do not add one now.

**`Error::invalid(msg)`.** It matches `bad_request`, `not_found`, `forbidden` and the other one-argument constructors. It builds `Error::Validation` with one `_base` message. Every edge already renders that variant.

## 3. Consequences

- One struct flag and three small functions. No change to the wire format.
- A resource with a read policy that wants a login prompt adds one flag.
- The derived pages, JSON, MCP and the admin serve a resource that is not actor-aware (and has no `#[rush(parent)]`) through the trusted repo. There the flag would refuse nobody. So `assert_sign_in_enforced` makes that mount a startup panic, not a silently open page.
- Every `Forbidden` message other than `not permitted` is flashed on a derived page, not shown as a `403` page. That includes the data layer's own texts, such as "the owner of a record cannot be reassigned", and an app's `Error::forbidden("..")`. Each `403` text was public already (the error page showed it), so no text leaks. A marked variant would avoid the string compare, but it is option B, which we rejected.
