# Three apps from a clean directory

Run `just try-apps` from the repository root. It builds `rush` and runs the
generated CRUD tests and one workflow test per app on in-memory SQLite.
The runner creates fresh directories, uses synthetic accounts and removes
the apps when it exits. To keep the source for inspection, choose a new directory
outside the checkout.

```sh
cargo build --locked -p onrush-cli
python3 scripts/try-apps.py --output /tmp/onrush-examples
cd /tmp/onrush-examples/press
cargo run
```

Open `http://localhost:4321/register`. Create an account and visit
`/articles/new`. Leave **Published** unchecked. Save the article and open
`/drafts`. Publish it from the edit page and reload the queue.

## What the runner adds

[The runner](../../scripts/try-apps.py) calls `rush new`, `rush gen auth` and
one `rush gen resource` in each app. It points Cargo at this checkout and copies
the workspace lockfile so the examples exercise the code under review.
It adds the routes below in `src/lib.rs` and copies the corresponding file to
`src/workflow.rs`. The booking app needs only the generator commands.
Each test uses the [same second browser](second_browser.rs) to check isolation.

| App | Routes added by hand | What the workflow checks |
| --- | --- | --- |
| [Press](press.rs) | `GET /drafts` | [Search and page drafts](press_test.rs) with one author-scoped query. Only titles reach HTML, CSV and JSON. Publishing removes the article from all three. |
| [Probes](probes.rs) | `POST /probe`, `GET /status` | [Record a failure](probes_test.rs) and see one event. The same account cannot reuse a sample ID. Another account can. The panels show failed checks and readings above 500 ms. |
| Bookings | None | [Reserve and cancel](bookings_test.rs) through `/reservations`. A second account can reserve the same slot elsewhere, but cannot take the occupied room until the first account cancels. |

Press uses `--index user_id,published` for each author's draft queue.
Probes uses `'host:string{required,index}'` for exact host lookups.
See [Choosing indexes](../../docs/src/indexes.md) to check a query plan.

The probe threshold is a choice in this app. The example uses a local event
after a successful insert on `/probe`. Ordinary CRUD writes through `/readings`
do not emit it. Use a job when delivery must survive a restart.
A booking slot is a positive integer in a fixed schedule. The database enforces
equality of two columns. Checking overlapping time ranges would require a
different rule.

## What we measured

The first run with the 0.61 generator counted physical lines, including comments
and blanks. The first three columns cover `src/**/*.rs`, `templates/**/*.html`
and `tests/**/*.rs` after all three generator commands. Most generated code
belongs to the common app and authentication. The last two columns include
the route and module declarations and the shared test helper. No app needed
a handwritten template.

| App | Generated Rust | Generated HTML | Generated tests | Added Rust | Added tests |
| --- | ---: | ---: | ---: | ---: | ---: |
| Press | 993 | 56 | 2,745 | 14 | 64 |
| Probes | 994 | 56 | 2,753 | 36 | 80 |
| Bookings | 992 | 56 | 2,749 | 0 | 51 |

An earlier comparison used identical resource declarations on 0.59 and 0.60,
before adding the probe sample ID and the booking pair. Switching to derived
pages removed 520 lines of controllers and 95 lines of templates across the
three apps. The generated owner checks still ran.

The 0.60 compilation check
measured 19.22 seconds of median CPU time on the base and 18.83 on the change.
It used three interleaved clean builds per revision of `bench-resources` with
dependencies already built. It measures the cost of compiling resource and
route declarations. A first build of any of these apps includes dependencies too.

## What changed in the generator

The first booking model made `slot` globally unique. That wrongly blocked a
second room. Probe IDs also need a scope. Both cases now use the same generator
syntax for a database constraint.

```sh
# Run each command in its own app after rush gen auth.
rush gen resource Reservation room:string 'slot:int{required,min=1,unique(scope=room)}' 'user:references{actor}'
rush gen resource Reading host:string 'latency:int{required,min=0}' healthy:bool 'sample:string{required,unique(scope=user_id)}' 'user:references{actor}'
```

This produces `#[unique(room, slot)]` and `#[unique(user_id, sample)]`.
The database checks the pair on both insert and update. A duplicate returns
HTTP 409. No separate availability check or application lock is needed.
