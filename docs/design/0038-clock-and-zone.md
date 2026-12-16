# ADR 0038 - One clock and the app zone everywhere

- Status: **accepted** (2026-12-11), as part of the fourth dogfood run fixes.
- Evidence: `scratch-pos4/COMPARISON.md`, section F (R4-26, R4-10, R4-24, R4-19, R4-7).

## 1. Context

Managed timestamps, audit rows, `state.today()` and the job schedule read the system clock. A test
could not back-date a sale, so a report over "yesterday" was untestable. The zone was not reachable
from a job or a live view, and `Config::with_time_zone` silently overrode `RUSH_TIME_ZONE`.

## 2. Decision: a `Clock` that the repo and the state share

`onrush_core::Clock` is a cheap handle (an `Arc`). It is the system clock, or a test clock that can
be set and advanced. `Config` holds it. `AppState::new` gives it to the `Repo`
(`repo.use_clock`), together with the zone (`repo.use_time_zone`). The repo keeps both in the shared
hub of its clones, so a repo cloned before boot also sees them. Jobs and live views already hold a
repo, so `ctx.today()` and `socket.today()` need no new state.

The write funnel (`create`, `update`, `delete`, `purge`, `restore` and the bulk writes) runs inside
a task-local scope of the clock of its repo. The generated bridges call `current_timestamp()`, which
reads that scope, and falls back to the system clock outside a write. This avoids a clock parameter
in every generated bridge. Bulk writes in `query.rs` read the clock of their target directly.

### 2.1 Rejected: a process-wide clock

A global would be simpler, but tests of one process run in parallel. One test that moved the clock
would change the others. A clock for each app keeps tests isolated.

### 2.2 What keeps the system clock

Sessions, signed tokens (reset, confirmation, API and MCP tokens), upload grants, rate limits and
idempotency keys. A test clock that moves back must not make an expired credential valid. A test
signs a token with a past `exp` instead.

### 2.3 Production

`Clock::system()` cannot be set (`set` and `advance` panic). `Clock::for_test()` can. `Config::validate`
refuses a settable clock in production, as it refuses `manage_override`. `Config::from_env` always
uses the system clock.

## 3. The zone

`Config::with_default_time_zone` applies only when `RUSH_TIME_ZONE` is unset. `with_time_zone` still
overrides it. `TimeZone::format_time` prints `15:05 CET`.

## 4. Jobs

Enqueue, retry back-off, promotion, claims, the visibility timeout and periodic ticks read the clock
of the repo. With a frozen test clock, a delayed job becomes due when the test advances the clock.
