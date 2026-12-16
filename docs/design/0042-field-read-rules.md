# ADR 0042: Field read rules: who may read a column

Status: accepted (0.33).

## Context

The fifth dogfood run built a point of sale. The public catalogue JSON showed `supplier_note` and `stock` to everybody. The app wanted the note for managers only and the stock for signed-in staff.

Three controls existed, and none fit.

- `hide(..)` leaves a column out of the derived HTML pages. JSON, MCP and CSV still carry it.
- `private` removes the column from every edge, so a manager cannot read it either.
- A second resource over the same table, or a hand-written endpoint, repeats the model.

The audit trail had a related gap (R5-20): it printed a column that has `hide(show)`.

## Decisions

1. **One data rule: `#[rush(read_if = path::fn)]`.** The function is `fn(&Actor) -> bool`. `true` means that the viewer reads the column. It reads roles with `actor.has_role(..)`, and sign-in with `actor.is_authenticated()`. The schema keeps the rules in `ResourceSchema::read_rules`, next to the other column metadata.
2. **No edge knob, such as `JsonApi::resource(..).omit(..)`.** A public API and a back office are two viewers of one resource. An anonymous visitor is a viewer, so one rule per column serves both. An edge knob would be a second place to forget, and it would let the JSON edge and the MCP edge disagree. We can add a shaping knob later, if a real app needs one that a viewer rule cannot say.
3. **The rule applies where onrush serializes a row for a viewer.** A typed model cannot hold a different set of fields for each viewer, and `Serialize` of the model has no viewer. So the enforcement is one projection, `onrush_orm::project(schema, value, &actor)`. It is `redact` plus the read rules. Every edge calls it on each row: the JSON edge (list, show, create, update, actions, the rows of a bulk run), MCP, the derived pages, the admin, the CSV file and the digest of a live page. A hand-written endpoint calls it too. `System` reads every column, and so does the trusted `Repo` (it returns the model).
4. **A hidden column is absent, never `null`.** A `null` would tell the viewer that the column exists, and it would look like an empty value.
5. **`filter[..]` and `sort` on a hidden column are an unknown field.** The answer is the `400` of a column that does not exist, and the list of known fields leaves the column out. A refusal that said "forbidden" would confirm that the column exists, and a `200` with fewer rows would be an oracle for the value. `ListQuery::parse_as::<R>(params, &actor, ..)` does it. `ListQuery::parse` stays as the trusted form.
6. **A viewer who cannot read a column cannot write it.** If the column stayed writable, a viewer could overwrite a value that it cannot see. `ActorRepo` and `TrustedAs` (the repos that the edges use) drop the key from the params before they cast it, as a key outside `cast` is dropped. `create_with` and `update_with` drop a `cast` value of the column, and so does a bulk `update_all` through an actor's handle. The action engine does not read an argument (`args(..)`) on the column from that caller, so a required argument is missing (`422`). The write is not an error: an error would also confirm that the column exists. A form leaves the input out. A `required` column that a viewer cannot read has no value from that viewer: give it a `default`, or set it on the server. The server-side `put` is not affected.
7. **The schema documents are the same for every viewer.** `/schema`, OpenAPI and the MCP `tools/list` are static documents that clients cache. They mark the column: `x-read-restricted: true` on the field lists, on the output and input schemas and on the filter parameters. An MCP tool schema has a sentence in the description instead of a keyword, because a model API can refuse a keyword that it does not know. A per-viewer schema would need a session on a public discovery route, so we did not build one.
8. **The audit trail is trusted unless a viewer is named.** `AuditQuery::readable_by(actor)` (with `.resource::<R>()`) and `AuditEntry::readable_by::<R>(&actor)` mark each change to a column that the viewer may not read as `redacted`, with no values: the form that a `private` column already has. The admin history uses the acting actor. The plain queries stay trusted, because a job or a back-office page needs every value.
9. **`hide(..)` stays presentation, and the trail still ignores it (R5-20).** A column with `hide(show)` is in the history with its values. The trail is a record of writes, and `hide` is a layout choice for pages. To keep a value from a viewer, use `read_if`. To keep it from everybody, use `private`. We documented this in the three-way table of the authorization chapter.
10. **Compile errors for the cases that cannot work.** `read_if` on the key (every edge needs it to name the row), on a `private` column (nobody reads it), on a relation (it has no column), on the soft-delete marker and on a `#[rush(label)]` column (the label names the row in every reference and picker, for every viewer). A function with another signature fails with the type error at the path.
11. **A rule that cannot decide hides the column.** A rule that asks for a role of an actor whose claims are unresolved (an `Actor::user(id)` built by hand, or an app with no claims source) gets `false`, and onrush logs an error. A `#[policy]` gives a `500` in this case. A read rule runs inside the serialization of a row, which has no error path, so it fails closed instead. Otherwise a rule such as `!actor.has_role("guest")` would show the column.
12. **A hand-built form has no actor, so it reads as `Anonymous`.** `conn.form_for` and `conn.form_for_record` are sync, and the actor needs a session read. They leave out a column with a read rule. `form_for_as` and `form_for_record_as` take the viewer.

## Consequences

- An app that wants "manager only" or "signed in only" for a column writes one function and one attribute. It needs no second resource.
- A hand-written controller that serializes a model must call `project`, or the HTML helpers `record_table_for` and `record_details_for`. The older `record_table_in` and `record_details_in` read as `Anonymous` (fail closed).
- A hidden column still exists for the database, the hook (`validate`), the policies and the actions. The rule is about what a viewer reads and writes through the edges. An action body can `put` the column: that is server code.
- A viewer who cannot read a unique column cannot write it either, so the index cannot answer "taken" to that viewer.
- A `label_with` function and a validation hook are app code that can read a hidden column. They must not print it.
- Live views render models in app templates. The derived `live;` pages project the row. An app view that renders a model must call `project` itself.
- An `#[mcp_tool]` function and a value added in `extend_context` return what the app gives them. They must call `project` too.
- The change adds `ReadRule` (with `allows`), `ResourceSchema::{read_rules, read_restricted, can_read, hidden_for}`, `onrush_orm::project`, `ListQuery::parse_as`, `AuditQuery::readable_by`, `AuditEntry::readable_by`, `FieldSpec::read_restricted`, `record_table_for`, `record_details_for`, `Conn::form_for_as` and `Conn::form_for_record_as`. Nothing is removed.
