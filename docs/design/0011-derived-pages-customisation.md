# ADR 0011 — Incremental customisation of derived pages

- Status: **accepted** (2026-12-09). The maintainer approved the direction. "Implementation
  deviations" (the last section) records where the code differs.
- Snapshot: file and line references are for `main` at `cc074348` (0.29.0 plus unreleased fixes).
- Source: the POS dogfooding run (`scratch-pos/NOTES.md`, steps 3.2, 3.6, 6.3, 6.4).

## 1. Context

A derived mount (`resources "/orders" => derived Order;`) gives seven pages and the typed-action
forms. An app that needs one change to those pages must today replace a whole page, and each
replacement drops something the engine did for it.

1. **An invalid action re-renders the built-in page, not the app's page.** `crud::action` calls the
   private `show_page` on a `422` (`crates/onrush-web/src/crud.rs`, `action`, the
   `Err(Error::Validation(..))` arm). An app that overrides `ResourcePages::show` gets its own
   page on `GET` and the built-in context on every refused action. `create` and `update` do the
   same through `form_page`, and `collection_action` and `many_action` through `index_page`.
2. **The context is closed.** `show_page` builds `ShowCtx` and renders. There is no public way to
   add one value (a product list for a `<select>`) except to rewrite the page method.
3. **`children` is empty on a derived mount.** `show_page` fills `children` from
   `mount.admin_children`, set only by `onrush-admin`. A derived parent never links to its
   derived nested children.
4. **A foreign key is a raw uuid text box.** `form_for` removes the `belongs_to` foreign key
   (`form_for.rs`, `form_fields`) and renders every `Uuid` input, an action input too, as `text`.
5. **An override can drop authorization.** `ResourcePages::action` replaces `crud::action`, which
   asks the edge `Policy` for `Custom(name)` first. A override that forgets it opens the action.
   The POS let a cashier refund this way. `collection_action` and `many_action` are the same.

## 2. Options

- **O1. Hooks only.** Keep `action` overridable and document the policy check. Rejected: item 5
  stays a trap. A doc line is not a guarantee.
- **O2. Make the policy check structural, keep `action` overridable.** The mount runs the gate,
  then calls the override. It works for a member action. For `many_action` the gate needs the
  parsed `ids`, so the parse moves out of the engine too. The override then still decides what
  runs. Rejected: more moving parts, and no use case needs it.
- **O3. Remove `action`, `collection_action` and `many_action` from `ResourcePages`.** The engine
  alone runs and gates actions. An app customises what the user *sees* (template, context, the
  page methods) and cannot change *whether* the action runs. This is the decision.

For the re-render, the options were: (a) the engine renders its own page with the context hook
applied, or (b) the engine calls the app's page method again. Decision: **both**. The hook
(section 3.2) covers the usual case with no page method. A failed write calls the page method
of the app (section 3.1), so an app that replaced `show` is also used for the refused action.

## 3. Decision

### 3.1 Every render goes through the page methods

`create`, `update`, `action`, `collection_action` and `many_action` split into a **step** and a
**render**. The step does the gate and the write. On a refusal it returns a `PageFailure` and
does not render. The mount stores the failure in the `Conn` and calls the app's page method of the
page it re-renders: `new` after `create`, `edit` after `update`, `show` after `action`, `index`
after `collection_action` and `many_action`. The built-in page methods read the failure. A custom
page method reads it with `Conn::page_failure()`. If the page method returns a `200`, the mount
sets the failure's status (for example `422`). A redirect is left alone.

The public engine functions (`crud::create` and the rest) keep their signature. They run the same
step and then the **engine's** page, so a hand-wired call still works.

### 3.2 `ResourcePages::extend_context`

```rust
fn extend_context<'a>(
    conn: &'a Conn,
    page: PageCtx<'a>,
    extras: &'a mut Extras,
) -> impl Future<Output = Result<()>> + Send + 'a { async { Ok(()) } }
```

The engine calls it for every derived page (`index`, `show`, `new`, `edit`, and every re-render of
them, a `422` included) after it built the context, and before it renders. The context of the page
is the contract in the `crud` rustdoc. The hook adds keys with `extras.insert("products", &rows)?`.

- `PageCtx` has `kind()` (`PageKind::{Index, Show, New, Edit}`) and `record()` (the public JSON of the
  record on `Show` and `Edit`, never a `#[rush(private)]` column). The refusal is
  `Conn::page_failure()`.
- A key that the page already has is an error (`500`, "`extend_context` may not replace the
  built-in key `actions`"). The hook adds, it never edits. So it cannot drop a control, an action
  form or the `can` value that the engine decided.
- `Extras::insert` takes any `Serialize` value, a `SafeHtml` too (it keeps its mark).
- An `Err` from the hook is the response. The hook is not run on an admin mount (the admin pages
  are not the app's).
- The hook cannot reach the write path: it receives `&Conn`, and an action runs only in the engine.

### 3.3 Authorization is not overridable

`ResourcePages` loses `action`, `collection_action` and `many_action`. The mount calls the engine
for them (`crud::action`, `crud::collection_action`, `crud::many_action`), which ask the edge
`Policy` and the data layer. The other seven methods stay overridable: they are *pages*, they
read through `Conn::record`, `as_actor` and the rest, and the doc table lists the path of each.
A page that you replace owns its reads. An action has no page of its own, so there is nothing to
replace.

### 3.4 Children links on derived mounts

A nested derived mount registers `(parent model, parent base, child base)` when it is mounted. The
parent's show page reads the list for its own mount and fills `children`
(`[{label, url}]`) for every derived child, as it did for admin children. The link is cosmetic: the
child route checks the parent under the actor's scope, so a hidden parent is a `404`. The registry is a
process-wide list that dedupes equal entries. Two apps in one process that mount the same parent
at the same base with *different* children would list the union. `routes!` emits one fixed
shape, so this does not happen with `routes!`.

### 3.5 References: a `<select>` instead of a uuid box

- `#[rush(label)]` on a text column of a resource. At most one. The column must be a non-private
  text column. It names the row in a list. `Resource::label_field()` returns it.
- A **writable** `belongs_to` foreign key (not `readonly`, `parent` or `actor`) of the resource in a
  derived form, **and** a `Uuid` or `i64` input of an action that declares
  `#[rush(references = Product)]` (`ActionInput`), or an action argument that is such a foreign key
  column, render as a `<select>` of the referenced rows when all of these hold:
  1. The target has a `#[rush(label)]`. Without a label the key is the only name, and a select of
     keys is no help. The label is the opt-in: the author says this column may identify the row.
  2. The target is not `#[rush(parent)]`-scoped (it needs `under`; no select).
  3. The rows are read **as the actor**. An actor-aware target reads through `ActorRepo::query`
     (owner rule and `#[policy(read)]`): a row the actor cannot read is not an option. An
     anonymous actor on an actor-aware target gets no select. A target that is not actor-aware is
     trusted, as its own derived pages are; if an edge `Policy` is installed it is asked
     `Action::List` for the target (with no id) and a refusal hides the select. With no edge
     `Policy`, an **anonymous** viewer gets no select of a trusted target. The target need not be
     mounted at all, so its derived pages are no measure of what a public form may list. A signed-in
     viewer is the actor that the app let in; the label is the opt-in for that viewer.
  4. There are at most `CHOICES_MAX` (200) rows. A longer list is not truncated (a silent
     truncation hides valid rows). The input stays what it was: a text box for an action input,
     and no field for a foreign key column.
  5. The label is read from the **serialized** row, so a `private` column never appears.
- The first option is always blank. A required field also gets the `required` attribute, so the
  browser makes the user pick: no row is submitted by default.
- An edit form whose stored key names a row that the viewer cannot read (or a deleted row) keeps
  that key as an option, labelled by the key. Without it the browser submits the blank option,
  and saving the form unchanged clears a nullable key or fails a required one. The key is already
  in the record that the page shows, so the option reveals nothing new.
- The `<select>` is presentation. The write path checks the submitted id as well: ADR 0015 (0.30)
  refuses a key that names a row the actor cannot read.
- The data is a registry: `#[derive(Resource)]` submits a `RegisteredChoices` entry beside
  `Registered`, with a monomorphized loader. A target is found by its model name. Two models with
  one name are ambiguous and get no select.
- API: `Conn::choices_for::<R>()` (the column choices) and `Conn::form_for_with::<R>(url, &choices)`,
  `Conn::form_for_record_with(..)`. `Conn::form_for` is unchanged and still has no foreign key
  (it is synchronous). The derived pages use the `_with` forms.

### 3.6 `rush eject`

The ejected `show.html` and the `ResourcePages` skeleton show `extend_context` and the failure.
The skeleton no longer lists `action`, `collection_action` and `many_action`.

## 4. Exact API

- `onrush::web::crud::{PageCtx, PageKind, Extras, PageFailure}`; `ResourcePages::extend_context`;
  `Conn::page_failure()`; `Conn::choices_for`, `Conn::form_for_with`, `Conn::form_for_record_with`;
  `onrush::web::Choices`.
- `#[rush(label)]`, `#[rush(references = Type)]` (inputs only), `Constraint::References(&'static str)`,
  `Resource::label_field`, `RegisteredChoices`, `ChoiceLoader`.
- Removed: `ResourcePages::{action, collection_action, many_action}`.

Error messages:

- `extend_context may not replace the built-in key `{key}`: pick another name`
- `#[rush(label)] is for one text column; `{field}` is not text` and `a resource has one #[rush(label)] column`
- `#[rush(references = ..)] needs a `Uuid` or `i64` input`

## 5. Breaking changes and migration

- An app that implements `ResourcePages::action`, `collection_action` or `many_action` does not
  compile. Move the extra data to `extend_context` and the markup to a template. For a custom
  action behaviour, add your own route that calls `conn.as_actor().await.run_with_args(..)`.
- A derived form of a resource with a writable `belongs_to` key and a labelled target now shows the
  key as a select (before: no field).
- `children` is non-empty on a derived parent that has derived nested children.

## 6. Test plan

- `onrush-web`: a refused action, a refused create and a refused update call the app's page
  method; `extend_context` runs on each page and the `422` re-render; a replaced key is a `500`;
  children links; choices (actor-aware scope, anonymous, label opt-in, the 200 cap, private
  column, blank option); `rush eject` output compiles.
- `onrush-orm` / `onrush-macros`: the loader on SQLite and PostgreSQL (`choices_cases.rs`);
  trybuild for `label` and `references`.
- Removal checks: restore the old step (no policy ask in the mount) and the tests fail.

## 7. Implementation deviations

- The blank option is always first, and a required field gets the `required` attribute (3.5).
- A foreign key over the 200 cap is absent from the form (as before this change). An action
  input stays a text box.
- Admin mounts get no choices and do not run `extend_context`.
- The children registry is a process-wide global (3.4).
- The `ResourcePages::create` and `update` defaults route to `Self::new` and `Self::edit` on a
  refusal, so a replaced page method is used (3.1).
- `Page` is named `PageCtx`, to keep it apart from `onrush::orm::Page` (pagination).
- `label` is a derive-only key for `rush gen resource` (`DERIVE_ONLY_KEYS`).
- Validation (2026-12-09): an anonymous viewer gets no select of a trusted target when no edge
  `Policy` is installed (3.5, item 3). 0.32 opens it when the app mounts the derived pages of the
  target (ADR 0040, decision 6). An edit form keeps a stored key that the viewer cannot read
  (3.5). `extend_context` also may not add a key of the layout (`csrf`, `flash_message`, ...):
  the layout wins over the page, so the key would be dropped without a word.
