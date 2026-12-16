# ADR 0048: Child tables and History on the derived show page

Status: accepted (0.34).

## Context

The sixth dogfood run (R5-8, 3.6, R6-20, R5-20) found two gaps in the derived show page.

- The show page of a parent listed its derived children as links. To print the order lines on the order page, an app ejected the template and wrote `extend_context`.
- Only the admin showed the audit trail. "Who changed this price" needed the admin or a custom page, and the actor was a raw id.

## Decisions

1. **The `children` context grows, it is not replaced.** Each entry keeps `label` and `url`. A derived child that the viewer can list adds `inline`, `table`, `records`, `total`, `more`, `can_create`, `new_url`, `new_label`, `view_all` and `empty`. A custom `{table}_show.html` reads the same entries. The built-in template prints the table in a section for each inline child, and keeps the link list for the others.
2. **The child reads like its own index.** The nested mount registers a typed reader (`inline_table::<C>`) next to its name, because the parent page knows the child by name only. The reader uses `under_parent_of::<C>(parent_id)`, the same call as the child pages. So it has the same scope, order, columns, `read_if` projection, `hide(index)`, labels and links. A parent that the viewer cannot read, a child without `list` on the HTML edge, or a child that the viewer may not list (`401`, `403`: an anonymous viewer of an owned child) gives no table. The parent page stays readable: the entry is a link.
3. **A cap, and a knob on the child.** `ResourcePages::INLINE_ROWS` (default 10) of the child's pages. `0` turns the table off. We chose an associated const on the pages trait over a new `#[rush(..)]` attribute: no macro, no new `Resource` constant, and the pages type is where the app already customises derived pages.
4. **History is for the viewer who may update the row.** The trail names users and shows old values. A public record (a published post) must not publish its editors. The page asks the same `update` rule as the Edit link. A trusted resource (not actor-aware) is open to update for every viewer of its derived pages, which ask no edge `Policy` for CRUD, so its History is open to them too. `ResourcePages::HISTORY_ROWS` (default 20) sets the cap, `0` turns it off. The admin keeps its 100 rows and its own gate.
5. **The trail reads through `readable_by(viewer)`.** A `read_if` column is left out for a viewer who may not read it. A `private` column prints "changed (value not recorded)". A key with a labelled target prints as the page prints it: the label of a row that the viewer reads, `(hidden)` for any other row, never the key.
6. **`hide(show)` keeps a column out of the History (R5-20).** The hide knob is layout. The page prints no value for the column, so its trail prints none. A column that the page does not print is left out. A redacted column (`private`) still shows that it changed, unless `hide(show)` or a read rule hides it. Use `private` for a secret.
7. **Users have a label, not an id (R6-20).** `Repo::builder().actor_model::<User>()` names the user model. `claims_from::<User>` names it too. The page resolves the ids of the entries in one `labels` query through the label source of the model, with the same readable-keys rule as a foreign key label: a user whom the viewer may not read prints `(hidden)`. Without a user model, or a model without a label, the page prints `user {id}`. The texts `system`, `anonymous` and `user {id}` are `onrush-history-*` keys.
8. **Admin unchanged.** An admin mount keeps its template and its context. It prints the same texts, now through the keys.

## Consequences

- The built-in show page of an app with derived nested children changes: a table replaces the link. An app that does not want it sets `INLINE_ROWS = 0` on the child pages, or ejects the template.
- One more query for each inline child and, for an audited resource, two for the History (the trail, the user labels). Both run only on the show page.
- The parent page does not refresh when a child changes (the live digest covers the record only). This is unchanged.
