# 6. Going further

You built a working blog. The real goal is that you understand how the pieces connect:

- A **resource** is a model with `#[derive(Resource)]` (validation, schema, query handles).
- A **controller** turns the seven actions into routes. You use
  `resources "/x" => C;` in the `onrush::routes! { ... }` block.
- **`build_app` in `src/lib.rs`** is the one place where you wire resources and routes.
- **Views** are `.html` templates that handlers render with `conn.render(...)`. They use the
  `Form`/`Field` builder and the validation re-render pattern.
- **Relationships** are `#[belongs_to]` on the child and `#[has_many]` on the parent. Children render
  on the page of the parent through a foreign-key query.

This foundation supports the rest of the framework. These sections show where to go next.

## Try another domain

Start in a directory outside your blog and the Onrush checkout.

Create a lending desk with equipment that belongs to a user. Each loan belongs
to one piece of equipment. Generate authentication first so the owner reference
can point at the user model.

```sh
rush new lending
cd lending
rush gen auth
rush gen resource Equipment 'name:string{required}' 'user:references{actor}'
rush gen resource Loan 'borrower:string{required}' equipment:references --nested
rush gen i18n en pl
rush gen deployment
cargo test
rush assets digest
rush assets check
rush doctor
```

Check `src/lib.rs` for the derived equipment route. The signed-in owner
comes from the session. No equipment controller or page templates are needed.
Run `cargo run` and open <http://localhost:4321> to try the language switcher.
Register at `/register` and create a record at `/equipment/new`. Click **New loan**,
enter a borrower and save. Copy the loan URL. Register a second account in a
private window and open that URL there. You should get a 404. See
`tests/loans_crud.rs` for the test of the same rule. The [CI example](https://github.com/onrush-rs/onrush/blob/main/scripts/smoke-lending.py)
also starts this app in production mode on loopback and checks a backup.

## Try two different datasets

Run these examples from the Onrush checkout. They use synthetic inputs.

```sh
cargo run --locked -p blog --example monitor
cargo run --locked -p blog --example publishing
```

In [monitor](https://github.com/onrush-rs/onrush/blob/main/examples/blog/examples/monitor.rs),
look for `api-2,false,,west`. A failed probe has no latency. Change the
missing reading to `Some(0.0)` and predict which assertion will fail.
The [publishing example](https://github.com/onrush-rs/onrush/blob/main/examples/blog/examples/publishing.rs)
selects two fields for the signed-in author. Look for `First edition,false`
and check that the scheduled inbox gets the same CSV. Follow the denied
`note` and `token` selections before the first draft exists.

Open `drafts()` in the publishing example. It defines the selected fields,
filter and order. The inbox job and the foreground reader each supply their
own viewer. Try [paging the same selection](../reports.md#share-a-filtered-query)
from a browser route.

Both examples use [datasets](../reports.md). Add `--features duckdb` to
each command to run SQL on those same columns. The monitor finds one offline
host. The author sees one pending title.

## Check a buyer's monthly spend

From the Onrush checkout, run `cargo run --locked -p blog --example purchasing`.
Look for North with two purchases totaling 1,000 cents and South with one
purchase totaling 750. The [example](https://github.com/onrush-rs/onrush/blob/main/examples/blog/examples/purchasing.rs)
signs in two buyers and asks the same question through a page and an MCP tool.
Follow `by_supplier` to see where the buyer's permissions and the month filter
apply. Run the same command with `--features duckdb`. The [embedded
query](../reports.md#query-a-dataset-with-duckdb) ranks the suppliers
and prints a running total of 1,000 then 1,750 cents. You can also
[query the CSV](../reports.md#analyze-the-export-with-duckdb) outside the app.
If you have the [precompiled library](../reports.md#query-a-dataset-with-duckdb),
run the command with `--features duckdb-linked` to skip the C++ build.

Open the `operations` handler in that example. Alice has the operator
role. Bob gets 403, even though he can see his own report. Follow the
role change at the end and check that Alice gets 403 too. To send
the report every morning, [register a periodic report](../reports.md#schedule-a-delivery)
and try the delivery with a loopback webhook.

For a running app, add [a notification rule](../introspection-observability.md#notify-people-and-agents)
before `startup()`. Try a low-stock gauge with synthetic counts of 7, 6 and 5,
one per interval, against a minimum of 10. Ask the development MCP for
`get_metrics`. Expect one active alert. Record 12 for three intervals and
look for a single recovery with the same `started_at`.

Now run `cargo run --locked -p blog --example alert_history --features alert-history`.
The [example](https://github.com/onrush-rs/onrush/blob/main/examples/blog/examples/alert_history.rs)
starts the monitor twice with a temporary [history file](../introspection-observability.md#keep-history-across-restarts).
The first run reports five units and opens an incident. The second reports
15 and recovers. Both samples have an event ID and only the first has
an active incident. The example removes its file when it finishes.

## The complete example

The repository includes a full-featured version of this blog at
[`examples/blog/src/lib.rs`](https://github.com/onrush-rs/onrush/blob/main/examples/blog/src/lib.rs).
The app is one file (`src/lib.rs`) with many comments. `src/main.rs` only serves it. Run it:

```sh
cargo run -p blog
```

It demonstrates the features below, in addition to what you built. Each feature is additive. You
can adopt them one at a time in your own app.

## A private review before publication

Try the [editor review exercise](editor-review.md) to add a fee and a deadline to a private review. You will generate a form, reject a negative fee and correct the saved review. The example also shows how an editor can count reviews across the publications they own.

## Add features, one chapter at a time

- **Pagination, timestamps, soft delete**: page a long index with
  `query().paginate(page, per_page)`. Stamp `#[rush(created_at)]` and `#[rush(updated_at)]`
  automatically. Make `destroy` recoverable with `#[rush(soft_delete)]` (plus restore,
  purge and trash). The trash renames a hidden post with `as_actor(..).with_trashed()` before
  the restore. → [Resources & the ORM](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md)
- **File uploads**: accept a cover image with `Field::file` and the `FormData` extractor.
  Store it through the pluggable `Storage` trait. → [File Uploads](../uploads.md)
- **Live views**: a reactions counter that updates every viewer over a WebSocket. You write no
  JavaScript by hand. → [Live Views & Pub/Sub](../live-views-pubsub.md). Then make that
  counter span *multiple servers* in [Going distributed →](going-distributed.md).
- **A JSON API**: generate CRUD and an OpenAPI document from the same resource. CORS and a rate limit
  front the API. A client that sends an `Idempotency-Key` can retry a write: the blog creates the
  post once. → [JSON API](../json-api.md)
- **Typed actions, on every edge**: you declare `#[action] fn publish(&self)` (a member action) and
  `#[action] fn draft()` (a collection action that creates a row) one time. onrush serves them as
  derived buttons, as `POST /api/posts/{id}/publish` and `POST /api/posts/draft`, and as MCP tools. All of them use the
  same data-layer rules. An action can also take a struct input: the blog's `archive` takes an `ArchiveInput`
  (`#[derive(ActionInput)]`) with a `reason`, and logs it. → [Resources & the ORM](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#typed-actions)
- **Nested resources**: `#[rush(parent)]` puts comments under their post on derived pages, JSON
  and MCP. The data layer does the parent check. An `#[invariant(create)]` on `Comment` reads the
  locked post and refuses a comment on a trashed post, also from `System`. An
  `#[invariant(aggregate, touched_by(Comment))]` on `Post` counts the comments before the commit:
  a post holds at most a set number, whoever writes them. →
  [Relationships](../relationships.md#parent-scoped-resources-rushparent)
- **Authentication & ownership**: `rush gen auth` mounts the library auth router (register, login, logout, password reset and more) and its two-factor routes (TOTP, recovery codes, passkeys). Then
  `#[rush(actor)] author_id` makes reads and edits owner-only by default. The blog’s
  read policy also lets visitors see published posts. The data layer enforces the rule. A rule that must bind a job too (`System`) is an
  `#[invariant]`. →
  [Authentication](../authentication.md) · [Authorization & Actors](../authorization-actors.md)
- **Background jobs & email**: use `onrush-jobs` for queued and scheduled work. Use `onrush-mailer`
  for email (with a dev mailbox). `Schedule::cron("0 2 * * *")` fires at 02:00 in the time zone of
  the app. → [Background Jobs](../jobs.md) · [Mailers](../mailers.md)
- **Internationalization**: translate your app (and the built-in validation
  messages of onrush) with Fluent catalogs. onrush negotiates the locale for each request. → [Internationalization (i18n)](../i18n.md)

## Do not skip these

- **Testing**: `tests/web.rs` drives your real router in memory with a browser-like
  client (it handles cookies and CSRF). Each `rush gen resource` also adds a full
  `tests/<table>_crud.rs` suite. Model your own tests on those. Read the words of a page with
  `resp.visible_text()`, and the id of a new record with `resp.created_id::<Uuid>()`.
  → [Testing](../testing.md)
- **Migrations**: `sync_schema()` is good in dev. For a database with data that you care
  about, adopt reviewed migrations that onrush derives from your models: `rush db baseline` once,
  then `rush db diff <name>` and `rush db migrate`. `migrate` holds a lock, so several replicas can
  run it at boot. The `db` commands connect like your app (same models, same pool limits) and need no
  `SECRET_KEY_BASE`. → [Migrations](../migrations.md)
- **Deployment & config**: environment variables, secrets, and the change from SQLite to Postgres
  (the `postgres` feature and `DATABASE_URL`). → [Deployment & Configuration](../deployment-configuration.md)

## Try a second app

From the Onrush checkout, run `just try-apps`. It generates and tests three
small apps. [Follow the walkthrough](https://github.com/onrush-rs/onrush/tree/main/examples/starter-apps)
to keep the source. Start with `press` and compare the ordinary article pages
with `GET /drafts`. That route uses a single query for HTML, CSV and JSON.
The `probes` app adds a private dashboard and an event after a successful write.

Try the booking rule in a fresh app outside the repository.

```sh
rush new bookingdemo
cd bookingdemo
rush gen auth
rush gen resource Reservation room:string 'slot:int{required,min=1,unique(scope=room)}' 'user:references{actor}'
cargo test --test reservations_crud
```

Open `src/resources/reservation.rs`. The generator writes `#[unique(room, slot)]`
above the struct. Two people can book slot 10 in different rooms. A second
booking for the same room and slot returns 409. The
[booking test](https://github.com/onrush-rs/onrush/blob/main/examples/starter-apps/bookings_test.rs)
also checks that a guest cannot cancel someone else's booking.

## Working with agents

A scaffolded app includes an `AGENTS.md` and a `.mcp.json`. They point coding agents at a dev
introspection server. The agents can list your resources and routes, read recent logs, and run
read-only SQL against the running app. → [Introspection & Observability](../introspection-observability.md)

## One more thing: run it distributed

Everything so far runs in one process. The last chapter takes the live reactions counter and
makes it span **two nodes**. It shows that the same `socket.broadcast` updates viewers across
a whole cluster. You change no code. Clustering is experimental (see
[Experimental extensions](../experimental.md)). The chapter is a hands-on demo of five minutes on your own machine:
**[Going distributed →](going-distributed.md)**

---

This is onrush: scaffold, generate, wire, repeat. The building blocks that you learned here
scale from this blog to a real application.
