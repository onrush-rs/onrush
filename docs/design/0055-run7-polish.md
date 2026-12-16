# ADR 0055: Run-7 polish (sample errors, generator coverage, test helpers)

Status: accepted (0.35).

## Context

The seventh dogfood run (a point-of-sale app) found small gaps. `create_sample::<Order>` blamed `Order` when the sample `Customer` of its foreign key was refused (R7-2). `rush gen resource` had no optional reference and no `sequence`, and two of its hints were wrong (R7-3, R5-12). `find_by` on a column that is not unique compiled and failed at run time (R7-8). The test helpers had no way to read the words of a page, the id of a created record, or to share one browser between tasks (R7-11).

## Decisions

1. **A sample failure carries its chain.** `create_sample` builds a `Failure` (model, chain, reason). A refused reference target names itself and each hop: `while creating the sample Customer for Order.customer_id`. `try_create_sample` turns a target failure into an internal error with the same text. A failure of the requested resource keeps its typed error.
2. **`customer:references?` is a nullable key on derived pages only.** The FK is `Option<Key>`, the relation `BelongsTo<Option<T>>`. The generated tests do not send it. The controller, nested, JSON and `--id i64` outputs refuse it (their tests and templates assume a required parent). `{actor}` refuses `?`: an owner always has a value.
3. **`sequence` and `sequence(scope=col)` are inline constraints.** The generator adds the unique index the derive demands (`#[unique]`, or the struct-level pair). A scoped sequence needs a scope column that the server sets on every create: `{actor}` or the parent of `--nested`. The generator checks it, because a writable scope, or a `readonly` scope that no generated create `put`s, fails every create with a 500.
4. **`find_by` stays run-time checked.** A compile-time check needs a marker on `FieldRef` for unique columns. That adds a fourth type parameter to a type that appears in most generic signatures of the ORM: too large a break for this gain. The error text now names the unique columns and the `query` that works. Revisit with the next `FieldRef` change.
5. **`TestClient: Clone` shares the jar.** The jar is an `Arc<Mutex<..>>`. A clone is the same browser (same session, same CSRF token). `new_browser` is the second person, with an empty jar. Requests already took `&self`; the clone only makes `tokio::spawn` easy. The fetch of a CSRF token is serialized across clones (an async mutex that the clones share), so parallel clones of a fresh client make one session. Without it, each task made its own session, and a task could send the token of one session with the cookie of another.
6. **`visible_text()` and `created_id::<K>()`.** `visible_text` strips tags (inline tags join words, block tags separate them), drops `<script>`, `<style>` and comments, decodes entities and collapses white space. `created_id` reads a JSON `id` or the last path segment of a redirect `Location` (or `HX-Redirect`). `visible_text` finds the end of a tag outside quoted attribute values, and a `<` that does not start a tag is text.
7. **A relation-named `ActionInput` field stays an error.** The rule (ADR 0004, G11) keeps one flat parameter map. A relation name would be sound at the wire, but the derived show page pre-fills an input from the record of the same name. The error now suggests `at_`, `for_` and `new_` names.

## Not done

- No compile-time uniqueness check for `find_by` (decision 4).
- `references?` for the controller and `--nested` outputs.
