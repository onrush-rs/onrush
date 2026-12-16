# ADR 0028 — Display names, hidden columns and richer pickers on the derived pages

- Status: **accepted** (2026-12-10), as part of the third dogfood run fixes.
- Evidence: `scratch-pos3/COMPARISON.md`, finding R3-17 (missing items 7 and 9); `NOTES.md` S3 and S6.

## 1. Context

The derived pages (ADR 0011, ADR 0017) name a column by its humanized field name. A point-of-sale
app needed more control, and it had to eject the three pages to get it:

- `sku` printed as "Sku", and a field could not carry a name such as "SKU" or "Unit price (EUR)".
- A column that clutters the index (an internal note, a long description) could not be left out.
- The `<select>` of a foreign key listed up to 200 rows named by one text column. The till needed
  "SKU — name (12 in stock)", and it needed to offer active products only.

## 2. Decisions

### 2.1 `title`: one name, one rule

`#[rush(title = "SKU")]` on a field and `#[rush(title = "Order line")]` on the struct.

- **Name.** `title` is the JSON Schema keyword for a human name. The same word on the attribute and
  in `/schema`, OpenAPI and the MCP input schemas means one concept has one name. `label` is
  taken: it marks the column that names a row in a `<select>`.
- **One rule.** `onrush_web::form_for::column_label` was already the single rule of every derived
  surface (index header, show label, form label, action form label). A title now wins there, then
  the name of the relation for a `belongs_to` key, then the humanized column. The admin runs the
  same engine, so it follows.
- **Where the data lives.** `FieldSpec::title` carries the title to the JSON Schema builders
  (`json_property`, `component_schema`, the output schema). `ResourceSchema::display`
  (`FieldDisplay`) carries it to the pages, because a `skip` or `attachment` column has no
  `FieldSpec` but a page can show it. The derive writes both from one parsed value.
- **Messages.** The list of errors above a form names the fields that the form has no input for.
  `Form::field_title` gives it the title. A bulk action that fails validation names the column
  with the same rule.
- **Struct title.** `ResourceSchema::title` replaces the singular name that the pages derived from
  the struct name. It reaches headings, the page title and flash text ("Order line created."). The
  plural still comes from the mount, because the mount is the name that the app chose for the URL.
- **ActionInput.** An input field takes `title` too, so the action form and the schema agree.

### 2.2 `hide(index, show, form)`: a list of pages, presentation only

- **Name and shape.** The struct-level `operations(list, show, ..)` already takes a list of names
  in parentheses. `hide(index, show, form)` follows it. `index = false` was rejected: `#[index]` is
  the Toasty attribute for a database index, and `index = false` would read as "no database index".
  `hidden_in(index)` was rejected as longer, with no gain.
- **Scope.** The three pages are one knob because each is a list of columns that the derived
  engine builds. The page names are the names of the routes (`index`, `show`) and `form` is the
  new and edit page.
- **Never a serialization change.** The column stays in `Serialize`, `/schema`, JSON and MCP. The
  docs say so next to the attribute, and they name `private` as the security knob. The derive
  refuses `hide` on a `private` column (it is never shown) and on a relation.
- **A form that cannot send the value.** `hide(form)` on a `required` column with no `default` is
  a compile error: every create from the form would fail with no visible field. The same holds
  for a writable `Uuid` that is not an `Option`: a create with no `Uuid` is a `400`.
- **Not a write guard.** A column that the form hides stays in the writable set. A client that
  sends it writes it. `readonly` is the knob for a server-set column.
- The index keeps its row link. When the first column is hidden, the next one carries the link.

### 2.3 `label_with`: a function for the text of a row

`#[rush(label_with = path::fn)]` on the target struct, with `fn(&Target) -> String`.

- It replaces `#[rush(label)]`. Both on one struct is a compile error: two rules for one text
  would need a precedence that nobody could guess.
- One function feeds both readers of a label: the `<select>` option and the text of the link that
  the index and show pages print for a key (the by-key loader of ADR 0017).
- A blank result falls back to the key, as a blank label column did.
- The function reads the whole row. The old rule read the serialized row, so a `private` column
  never reached a label. A function can read a `private` field, so the docs warn against it.
- `Resource::label_fn` is the new hook, and `RegisteredChoices::has_label` says whether a target
  names its rows by a column or by a function.

### 2.4 `choices`: a filter for the picker, UX only

`#[rush(choices = path::fn)]` on the key column of a `belongs_to`, and on an action input with
`references = Target`. The function is `fn(&Actor) -> Filter<Target>`. The derive checks the
filter type against the target.

- **Shape.** The signature matches a read policy (`fn(&Actor) -> Filter<T>`), so the till can offer
  "my branch" rows. The filter is added to the read of the picker, so the owner rule and
  `#[policy(read)]` of the target still apply first.
- **Not enforced.** The write path checks that a key names a row the actor can read (ADR 0015). It
  does not apply the picker filter. Reasons:
  - The picker filter says what is worth offering today. A rule that a row must stay valid is a
    data rule, and it belongs where every edge sees it: `#[policy(read)]` on the target, or the
    `validate` hook of the referencing resource.
  - An enforced filter would break an update of an old row whose product was retired after the row
    was written. The user would have to change the key to save an unrelated edit.
  - Enforcing it on every edge (JSON, MCP, actions, jobs, seeds) needs the filter in the data
    layer, with the same `System` exemption and the same 404/403 rules as a policy. That is a
    second policy system. The docs point at the first one.
- **Where it is stored.** `FieldSpec::choices` holds an erased `fn(&Actor) -> FilterNode`. The
  target loader takes it through `RegisteredChoices::load_where`. The limit of 200 rows applies
  after the filter.

## 3. Consequences

- No behaviour changes for an app that uses none of the attributes. The output of JSON, OpenAPI
  and MCP changes only for a field or struct that declares a `title`.
- `FieldSpec`, `ResourceSchema` and `RegisteredChoices` gain fields. The first two are
  `#[non_exhaustive]` and built through `new`. `RegisteredChoices` is generated by the derive.
- `rush gen resource` accepts `title=Name` in the `{..}` suffix. `hide` and `choices` need a
  list or a path, so they are by-hand attributes (`DERIVE_ONLY_KEYS`).
