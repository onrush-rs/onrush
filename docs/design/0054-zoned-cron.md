# 0054: cron in the app zone, one time surface, invitations on the app clock

Status: accepted (0.35). Builds on ADR 0030 (one zone) and ADR 0038 (one clock).

## Context

Run 7 found three loose ends. A cron schedule was UTC only, so "nightly at 02:00 in Warsaw" needed a hand-computed UTC hour that was wrong for half the year (R5-14). The invitation expiry read the system clock, so a test could not move it (R7-13). The time calls had different shapes on each edge (R7-14).

## Decisions

**Cron follows the app zone by default.** `Schedule::cron(expr)` reads the fields on the wall clock of the app zone. `Schedule::cron_utc(expr)` reads UTC. We chose the default that matches ADR 0030: the app has one zone, and a user who writes `0 2 * * *` means local time. An app on the default zone `UTC` sees no change. Another name for the zoned form (`cron_local`) would leave the surprising form as the short one.

**Clock changes.** The map from a wall-clock reading to an instant never goes back:

- A reading that exists once maps to its instant.
- A repeated reading maps to its first instant. It fires once.
- A skipped reading maps to the first instant after the gap. Readings in one gap, and a reading at the end of the gap, give one instant, so one tick.

We rejected "jiff compatible" (a skipped `02:30` goes to `03:30`): the job would run later than the first valid instant, and the gap length would leak into the schedule. We rejected "fire in both passes of a repeated hour": a nightly job would run twice. The cost is that a wall-clock hourly job misses the second pass of a repeated hour. `Schedule::every` is the tool for real-time rates.

**Search.** The search runs on wall-clock readings and checks each candidate instant against `after` (next) or `now` (tick). In a repeated hour the wall clock of `now` can be behind readings that already fired, so the tick search starts ahead by the shift of the offset in the last six hours.

**Exactly once.** The tick key stays `periodic:<name>:<instant in UTC>`. The key is an instant, so two runners, and a restart, agree in any zone. A change of `RUSH_TIME_ZONE` changes the next instants only. The insert of a tick is also skipped when the ledger holds a later tick of the same job (ticks only move forward). Without it, the upgrade of an app in a zone other than UTC fired the latest past local occurrence on boot, although the old UTC tick of that day had already run: a second nightly run.

**One time surface.** `now()`, `clock()`, `time_zone()` and `today()` return values (`i64`, `Clock`, `TimeZone`, `LocalDay`) on `AppState`, `Conn`, `ActionContext`, `JobContext`, `Socket` and `McpCtx`. A `Repo` keeps its clock and zone behind a lock, so it cannot lend a reference. A `Clock` and a `TimeZone` are `Arc` clones, so a value costs one atomic add. One shape is easier to learn than a reference on some edges and a value on others.

**Invitations.** An invitation is data, like `created_at`. Its three times read the clock of the app. The signed link stays on the system clock, as ADR 0038 says for every signed token: a test clock that moves back must not make an expired credential valid. The link is issued with the time that is left on the row, and the row decides first. `invite` and `revoke_invite` take the `ActionContext` to read the clock. `invite_at(now, ttl)` serves code with no context.

## Consequences

- Breaking: `next_occurrence(after, &zone)`, `&` at some call sites, and two invitation actions that become `async`. Section 1 to 3 of `upgrading-0.35.md`.
- `periodic_schedules()` shows the zone of each schedule.
