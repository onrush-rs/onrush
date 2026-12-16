# ADR 0059: Run-8 polish (hide trap, index sort, test helpers, action order, catch-up log)

Status: accepted (0.36).

## Context

The eighth dogfood run (a point-of-sale app) found five small gaps. A `hide(index, show, form)` column leaked in JSON (R8-4). `?sort=-stock` did nothing on the derived HTML index (R8-6). Three test helpers needed hand work (R8-10). A wrong parameter order of an action gave a misleading error (R8-11). A cron job ran at the first `rush dev` boot (R8-13).

## Decisions

1. **`hide` keeps its name and gets loud warnings.** A rename (for example `layout(hide(..))`) breaks every app that uses `hide` and every generated resource. The trap is the word, but a warning at the right moment fixes it as well, and it breaks nothing.
   - A JSON or MCP mount logs a `warn` at build time for each column that `hide(index, show)` leaves off both read pages and that has no `read_if` (`private` cannot take `hide`). `ResourceSchema::hidden_but_served()` lists them. A column that no read page shows looks like a secret: that is the R8-4 leak. A column that one read page still shows (`hide(index)` on a long text) is a layout choice, and `hide(form)` alone shows nothing new. They get no warning: a warning at every boot for a deliberate layout, with no way to silence it, teaches users to ignore it. The level is `warn` for that reason: the narrow rule keeps it rare.
   - `rush gen resource` prints the same warning for `hide=index/show`.
   - The compile errors of `hide` say "layout only" and name `read_if` and `private`.
   - Every doc mention of `hide` carries the same warning.
   Revisit a rename with a later breaking release, if the warnings do not stop the mistake.
2. **The derived index supports `sort`, and nothing else of `ListQuery`.** It had no sort at all. `?sort=field` and `?sort=-field` use `ListQuery::parse_as` with a map that holds only `sort`, so the allow-list is the one of the JSON list: a queryable column that the viewer may read (`read_if`). Any other name is a 400, as on JSON. A blank value is no sort. The pager, the live stream URL and the CSV link keep the value. Without `sort` the order is the old one (newest first with `created_at`, else by key); with it, the key is the tie-break. The inline child tables of a show page do not read `sort`. `filter[..]` stays unsupported on the HTML index: it needs a filter UI and the links to carry it.
   This is a small behaviour change: a bad `?sort=` on the index was ignored, and is a 400 now.
3. **No catch-up change, a log line instead.** Skipping the catch-up on a first boot needs a "first ever" signal. The ledger of the job is the only one, and the first tick after a restart on an empty ledger would look the same as a fresh install. Many documented tests and apps use "a new schedule fires once at first boot" to test a job. The runner now logs the catch-up as such (`periodic job enqueued as catch-up: its tick was due before this runner started`). The jobs chapter says that this is expected.
4. **Test helpers.** `TestClient::post_json_with_headers(path, &body, &headers)` is `post_json` plus headers; it keeps the content type and the CSRF token, and a given header replaces one of the same name. `McpOAuth::scopes` takes any `IntoIterator` of `AsRef<str>`, so `&[..]` (the old form), arrays and `Vec<String>` all work. The docs sample of `manage_override_with` uses `move` and a clone, and the jobs chapter shows `onrush::jiff::Timestamp` for `next_occurrence`.
5. **The action order is a macro error.** `async fn x(&self, ctx, input)` now fails with "takes the context last: the order is `(&self, input: &MyInput, ctx: &ActionContext)`", where it gave "`ActionContext` is not an action input" and E0726.

## Not done

- No rename of `hide`.
- No `filter[..]` on the derived index.
- No change of the catch-up policy.
