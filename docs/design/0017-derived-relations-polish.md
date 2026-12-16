# ADR 0017 — Derived pages for related data

- Status: **accepted** (2026-12-09). The maintainer approved the direction. "Implementation
  deviations" (the last section) records where the code differs.
- Snapshot: file and line references are for `main` at `3edfe8c7` (release 0.29.0).
- Evidence: a dogfooding run built a point-of-sale app on 0.29.0. Findings 3.2, 3.5, 3.8, 4.9 and
  N12 of its comparison file. Related: ADR 0011 (derived pages: `extend_context`, the
  `#[rush(label)]` select, `references = T`) and ADR 0015 (reference scope on write).

## 1. What exists

1. **Labels.** The derived pages humanize the column name. `customer_id` is "Customer id" in the
   form (`form_for.rs`, `Field::label` default), in the index header and in the show page
   (`crud.rs` `columns_of`, `humanize(f.name)`).
2. **Values.** The show page and the index print the stored value. A `belongs_to` key is a raw
   uuid (`crud.rs` `table_html_with`, `details_html`). The select of a form already reads the
   label (`choices.rs`).
3. **The vanishing key.** `form_fields` (`form_for.rs`) drops a `belongs_to` key unless
   `choices` has its options. For a trusted target with no edge `Policy`, `choices::options`
   gives no options to an anonymous viewer. A `required` key then leaves the form, and the write
   fails with an error on a field that the page does not show.
4. **Anonymous browser.** An actor-aware resource answers `Error::Unauthorized` to an anonymous
   viewer. The derived page shows the `401` page. `CurrentUser` of `onrush-auth` answers a `303`
   to `AuthUser::LOGIN_PATH` instead.
5. **Buttons.** `show_page` sets `ActionView::allowed` from `may_run` (the edge `Policy`, then
   the data layer). Nothing reads the state of the row, so "Open" shows on a closed order.
6. **Flash.** `crud.rs` flashes `"{Resource}: {action} done."` (`Order: open done.`).

## 2. Options and decisions

### D1. One label rule

`column_label(schema, name)` is the one rule for the form, the index header, the show page and
the action inputs:

- a `belongs_to` key is named by its **relation**: `customer_id` of
  `customer: BelongsTo<Customer>` is "Customer". The relation name is the name that the author
  chose (`buyer: BelongsTo<Customer>` is "Buyer"). For the usual case it equals the target name;
- an action input with `#[rush(references = Product)]` is named by the target ("Product");
- any other column is its humanized name.

There is no per-column label override today, so no override can be "already there". A
`///` comment is the **hint** under the input and stays so. We add no override attribute: a
template can rename a column, and `ResourcePages` can replace the form. Recorded as a possible
follow-up.

### D2. A reference prints its label, and a link

A `belongs_to` key whose target has `#[rush(label)]` prints the label on the show page and the
index. When the target has exactly one flat derived mount, the label links to its show page.

- **Scope.** The labels are read as the viewer: an actor-aware target through
  `ActorRepo::query`; any other target trusted, unless an edge `Policy` is installed (it is
  asked `Action::Show` for each key). With no edge `Policy`, an anonymous viewer reads no
  label, as for the select (ADR 0011).
- **Hidden keys.** A key that the viewer cannot read, and a key that names no row, both print
  **`(hidden)`**. We chose a neutral marker over the raw key. The raw key is not a secret, but
  the page would then show an identifier of a row that the viewer cannot open, and "hidden" and
  "missing" would differ on the page. The marker keeps the two the same. A label of a row
  that the viewer cannot read never appears in the HTML (test).
- **No N+1.** One query for each reference column of a page: `key IN (..)` (new
  `RegisteredChoices::labels` loader). A page has at most 25 rows.
- **Opt-in.** A target without `#[rush(label)]` is not resolved. Its column prints the raw key,
  as before. (Wave 7 changed this: an admin mount resolves too, as its acting actor, ADR 0050.)
- **Template context.** `fields[].value` holds the label (or `(hidden)`). `fields[].url` is the
  link. `record` keeps the raw serialized row, so a template can still read the key. A custom
  template that prints `fields[].value` of a key column changes from the key to the label.
- **Links.** `references::register_flat` records each flat derived mount. Two different bases
  for one resource give no link (a guess). A label of a nested-only or unmounted target is
  plain text.

### D3. A required key never vanishes

On a derived page, a `required` writable `belongs_to` key that has no options stays in the form
as a **plain input** (a text input for a uuid, a number input for an `i64`). Its hint reads "The
key of an existing customer." An optional key without options stays out, as before: leaving it
out loses nothing, because the write keeps the stored value. `form_for_with` and
`form_for_record_with` (hand-written controllers) are unchanged: their callers set the key from
the URL with `put`, and the generated controllers rely on that.

We rejected "show a select with an explanation": an anonymous viewer cannot read the rows, so an
empty select would help no one. We rejected "show the plain input for every key": a key without
a list is noise for a viewer who can type nothing useful.

### D4. A login redirect for an anonymous browser

The login page is **app state**: `onrush::crud::LoginPage`, a managed value
(`.manage(LoginPage::at("/login"))`). `onrush::auth::login_page::<U>()` builds it from
`AuthUser::LOGIN_PATH`, and `rush gen auth` installs `.manage(onrush::auth::login_page::<User>())`
at `// rush:manage`. When the app manages one, a derived page answers an anonymous **browser
navigation** with `303` to that path and the flash "You must log in to access this page." (the
text of `CurrentUser`):

- the refusals it replaces: `Error::Unauthorized` (an actor-aware list, a create), and, on an
  actor-aware resource for a session with no user, `Error::NotFound` (the member pages hide a
  row from an anonymous viewer as `404`). Every key, readable, hidden or missing, gets the same
  redirect, so the redirect tells nothing apart. A trusted resource keeps its `404`;
- a browser navigation is a request that is not an htmx fragment request (a boosted request and
  a history restore count as navigation; htmx then gets `HX-Redirect`) and whose `Accept` does
  not prefer JSON. Any method: a form post with an expired session goes to the login page, as
  `CurrentUser` does;
- a request for the login path itself keeps its status, so a misconfigured app cannot loop;
- `LoginPage::at` panics at boot unless the path is local (`/x`, not `//host`, no backslash), so
  the redirect never leaves the origin. There is no return-to parameter;
- an admin mount keeps its own `401` page.

Without a managed `LoginPage`, every status stays. Mounting the auth router alone changes
nothing. Two apps in one process (or two test apps in one test binary) never share the value.
We rejected a process-wide record set by `onrush_auth::routes_with` (the first implementation):
one test that mounts the auth router changed the `401`s of every other app in the binary. We
rejected recording it from the auth router into the state: the router is built after the state is
shared, and `AppState` is read-only after boot.

### D5. `#[action(available = path)]`

```rust
#[action(available = Self::is_open)]
fn checkout(&self, input: &Checkout) -> Result<Changeset<Self>> { .. }

impl Order { fn is_open(&self) -> bool { self.status == "open" } }
```

`available` names a `fn(&Self) -> bool`. The derived show page asks it for each action button:
`actions[].allowed` is `available && may_run(..)`. It is **cosmetic and HTML only**: the engine,
the policies, JSON, MCP and Rust callers do not read it. A closed order still runs `checkout`
when something calls it, and the action body must check the state itself.

- A collection action has no row: `available` on it is a compile error.
- A wrong signature is a compile error at the path.
- It is not in `/schema`, OpenAPI or MCP. The bulk buttons of the index do not ask it
  (they have no single row).
- `ActionSpec::available` holds a `fn(&dyn Any) -> bool`. The macro writes a hidden associated fn
  that downcasts the row. `ActionSpec::available_for(&row)` is the helper.

We rejected a `when = ..` guard that the engine enforces: the pre-image check belongs in a
policy (`#[policy(action = x)]`), which the edges already honour.

### D6. The flash text

(ADR 0036 changed the default to `Done: {action}.` and made it translatable.)

The default is `"{Label} done."` with the humanized action name (`Open done.`, `Add item
done.`). The bulk form says `"Void done for 3 records."`. The resource name is gone: the page
that follows already names it. `#[action(done = "Order opened.")]` sets the text of one action
(member and collection; a bulk run keeps its count text). The text is a string literal, not a
format string.

## 3. Exact API

- `#[action(available = path)]`, `#[action(done = "text")]` (onrush-macros).
- `ActionSpec::{available, done}`, `with_available`, `with_done`, `available_for`
  (onrush-orm, `#[non_exhaustive]`: no break).
- `RegisteredChoices::labels` (a `#[doc(hidden)]` struct, submitted by the derive),
  `LabelLoader`, `LABELS_MAX`.
- `onrush::crud::LoginPage` (`at`, `path`), `onrush::auth::login_page::<U>()`, the `login-page`
  wiring edit of `rush gen auth`.
- `FieldView::url` (the reference link).

## 4. Migration and breaking impact

None needs code changes. Visible changes, all in output:

- Key columns have a new label, and print the target label on derived pages whose target has
  `#[rush(label)]`. A template that prints `fields[].value` of a key column prints the label.
- An app that manages a `LoginPage` sends an anonymous browser on a derived page of an
  actor-aware resource to the login page (`303`), where it answered `401` (or `404` for a row).
  New apps get it from `rush gen auth`; an existing app adds one line (optional).
- The flash text changes.

These are in the `### Changed` changelog fragment and in the derived-pages section of `upgrading-0.30.md`.

## 5. Test plan

`crates/onrush-web/tests/derived_relations.rs` (SQLite; no new data-layer behaviour needs
PostgreSQL, the loader uses the same `IN` filter as `is_in`):

1. The label of a key is the relation name on the form, the index and the show page.
2. A show page and an index print the label as a link, and the raw key is not in the table.
3. A hidden target prints `(hidden)`, and its label is not in the page. A dangling key too.
4. One query for a page of many rows (a counting check on the loader is replaced by a
   many-row page with distinct targets that renders every label).
5. An anonymous viewer of a trusted target prints `(hidden)` and the form keeps a required key
   as a plain input.
6. An anonymous browser gets `303` to the login path. An htmx request and a JSON `Accept` keep
   `401`. Without a registered path, `401`.
7. `available` hides the button of a closed row. The action route still runs.
8. The flash text: default and `done = ".."`.
9. Compile-fail: `available` on a collection action, a wrong signature, a repeated option.

Verify by removal: each fix is reverted in turn, and its tests fail.

## Implementation deviations

1. **D4, the login path.** The first implementation stored the path in a process-wide static that
   `onrush_auth::routes_with` set. Review rejected it: one test binary that mounts the auth router
   changed the `401` of every other app in the process. The path is now app state
   (`LoginPage`, managed), as D4 describes. So the redirect is opt-in: mounting the auth router
   alone does not turn it on, and `rush gen auth` writes the `manage` line. The test
   `an_anonymous_browser_is_sent_to_the_login_page_of_its_own_app` runs two apps in one process.
2. **D4, the hidden row.** The ADR named only `401`. The member pages of an actor-aware resource
   answer an anonymous viewer `404`, so a shared link still showed a `404` page. The redirect now
   also answers that `404`, for a session with no user, on an actor-aware resource only. Every
   key gets the same answer, so nothing is told apart. A request for the login path itself keeps
   its status (no loop), and `LoginPage::at` refuses a path off the origin.
3. **D2, what resolves.** A parent-scoped target (`#[rush(parent)]`) is not resolved: its read
   needs `under`, which a reference does not carry. Its column prints the raw key, as before. The
   first implementation printed `(hidden)` for every such key. A link is emitted only when the
   target keeps `show` on its HTML edge (`#[rush(operations(..))]`). A target that the actor
   cannot read at all (an id kind mismatch) prints `(hidden)`.
4. **D2, the mount record.** The flat derived mounts that the links use are still a process-wide
   record, like the route registry and `path()` of the templates. Two apps in one process that
   mount one resource at two bases print no link (a link would be a guess). An app that does not
   mount a target that another app in the process mounts can print a link to a missing page. We
   accepted this: it is cosmetic, it shows no data, and the route registry has the same scope.
5. **Test plan, N+1.** `tests/derived_relations_queries.rs` counts the statements of the SQLite
   driver (its `driver exec` trace event). An index of 20 rows with 20 distinct targets runs as
   many statements as an index of one row.
6. **Test plan, PostgreSQL.** The label loader builds the same `InList` filter node as `is_in`,
   through the scoped query builder. The PostgreSQL lane of `onrush-orm` covers that filter. The
   web tests run on SQLite, as the other derived-page tests do.
7. **The viewer is read once.** The first implementation resolved the actor (a
   revocation-checked session read) on every index and show page, also with no labelled key. Two
   existing tests that count those reads failed. The loader now reuses the actor of the page
   controls, and resolves it only for a column with a labelled target.
8. **D3 changed one older test.** `derived_pages_custom.rs` asserted that a required key over the
   200-row cap leaves the form. It now asserts the plain input, as D3 decides.
9. **Flash text and i18n.** No flash of the derived pages goes through `onrush-i18n` (before or
   after this change), so the new text has no catalog entry to keep.
