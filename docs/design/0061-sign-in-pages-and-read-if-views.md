# ADR 0061: Sign-in on every derived page, and a viewer-aware view for templates

Status: accepted (0.37).

## Context

The ninth dogfood run (a point-of-sale app) found two traps.

- R9-10. `GET /orders/new` gave an anonymous browser a `200` and the form, although `Order` is `#[rush(sign_in_required)]` and `GET /orders` gave a `303` to the login page. The data layer refused the POST, so nothing leaked. The form was a false promise.
- R9-5. The `Serialize` of a model ignores `#[rush(read_if)]`. A hand-written page with `context! { order => order }` printed a hidden column to every viewer. The docs did not say it next to `read_if`.

## Decisions

1. **The `new` page asks `can_create` before it shows a form.** `can_create` is the check that sets `can.create` on the index. It asks the admin rule and the data layer's pre-insert rule (`may_create`), which includes `sign_in_required` and the owner stamp. If it is false, `new` refuses with the error that the create route gives: `401` for an anonymous viewer (the login page redirect applies, htmx keeps `401`), `403` for a signed-in one. The re-render of a refused create (`422`) is not checked again. The other pages already refused: `index`, `show`, `edit` and the nested pages read through the actor-scoped repo, and the nested parent read comes first. The admin uses the same functions, as the acting actor. JSON and MCP are unchanged: they have no form page.
   - The check has the cosmetic limit of `can.create`. A create policy that needs the new row (`fn(&Actor, &Row) -> Access`) is not asked. The form shows, and the create decides.
   - A resource that is not actor-aware has no pre-insert rule, so `can_create` is true and its form shows. It is trusted: guard it with an edge `Policy`.
2. **R9-5: a viewer-aware projection, no detection, no change of `Serialize`.** We weighed three options.
   - (a) `conn.view(&row)`, `conn.view_all(&rows)` and `onrush::orm::project_for(&row, &actor)`. They return the row as JSON, through the same `project` that every edge calls. Added.
   - (b) `Serialize` skips every `read_if` column. Rejected. Every edge serializes the full row first and projects it for the viewer. A `Serialize` that drops the column would leave a manager nothing to show. A per-viewer `Serialize` needs the viewer, and a derive has none. It would also be Breaking for every `System` use.
   - (c) Docs only. Not enough alone, but added next to every `read_if` mention.
   - **Detection in `conn.render` was rejected.** The renderer sees JSON-like values, not types. A manager may print the column on purpose, and a value that `conn.view` made has the same keys as a raw model for that manager. A warning cannot tell a leak from a correct page, so it would warn on correct code. A warning that is wrong teaches users to ignore it. The safe path is the easy path (one call, in the context), and the docs name the trap where `read_if` appears.
3. **No new trait, no new attribute.** A `read_if` resource still derives `Serialize` as before. `project_for` needs `R: Resource + Serialize`.

## Consequences

- A `new` page that was a `200` for a viewer who cannot create is now `401` or `403`. An app that relied on the form of such a page, for a user who could not submit it, sees the refusal first.
- `conn.view` reads the actor with the revocation check, once for each call. Call `view_all` for a list.
