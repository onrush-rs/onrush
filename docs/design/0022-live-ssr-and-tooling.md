# ADR 0022 — Live first paint and generator tooling

- Status: **accepted** (2026-12-10). The maintainer approved the direction: fix each finding of
  the POS dogfooding runs "airtight". "Implementation deviations" (the last section) records
  where the code differs.
- Source: `scratch-pos/NOTES.md` and `scratch-pos2/COMPARISON.md`, findings
  5.8, 5.12, 4.6, 5.4 and the follow-up "rush eject css".

## 0. Decisions in one paragraph

1. **Live first paint (5.8).** `conn.live(name, &params).await?` (trait `LiveConn`, in the
   prelude) renders a live view with its first paint inside. `live_container` stays sync, for a
   view that needs no first paint. The scaffold and the generator recipe use `conn.live`.
2. **`gen live` test (5.12).** The generated test boots the app through `tests/common` and gives
   the view the repo.
3. **`gen auth` (4.6).** One line for each `Cargo.toml` change with its reason. Shorter generated
   comments. No column and no behaviour changes.
4. **`rush eject css`.** Writes the built-in stylesheet to `static/app.css` and switches the layout.
5. **One error (5.4).** The `Resource` derive emits its items from a copy of the struct without
   field attributes when it reports an error.

## 1. Live first paint

Context: `live_container` (`crates/onrush-live/src/lib.rs`) is sync and takes no registry, so it
cannot run `mount`. `live_render*` runs it, but needs the registry, which the app had to carry
by hand.

Options: (a) make `live_container` async and take the registry; (b) a template function that
awaits (minijinja functions are sync, so no); (c) a `Conn` method that reads the registry from
the app state.

Decision: (c). The registry is a managed `Arc<LiveRegistry>` (the scaffold manages it, and
`server::routes` takes the same `Arc`). `conn.live` is `live_render_with_repo` with the registry
and the repo read from `Conn`. An unregistered name is a 404 (from `live_render`), an unmanaged
registry is a 500 that names the fix. Not breaking: `live_container` and `live_render*` keep
their signatures.

## 2. `gen live` test

The test calls `common::app()` and `LiveSession::with_repo(state.repo().clone())`. `gen live`
runs `ensure_test_helper`, so an app without `tests/common/mod.rs` gets it.

## 3. `gen auth`

The dependency lines come from the same results as before (`AuthDep::Added`). The trim keeps
the security notes (private columns, the replay guard, the hashed recovery codes). A `--no-mfa`
flag is not added: the router reads the two-factor columns even for a user who never enrols, so
the flag would not be small.

## 4. `rush eject css`

`static/app.css` holds `onrush_view::layout::DEFAULT_CSS`. The edit is `wiring::tailwind_edits`
(`stylesheet_href` at `// rush:manage`), so the two commands cannot both wire the layout. The
command refuses to overwrite and supports `--dry-run`.

## 5. One error

`derive_resource` calls `expand(input.clone())`. On an error it emits the error, then tries
`expand` on a copy with every field-level `#[rush(..)]` removed and appends the result. If the
copy fails too, only the first error shows. The struct-level attributes stay.

Limit: a bad `#[belongs_to(..)]` fails in the Toasty derive, which we do not control. That case
still cascades.

## 6. Test plan

- `crates/onrush/tests/live_ssr.rs`: the page carries the first paint; a typo is 404; an
  unmanaged registry is 500.
- CLI unit tests: the live test template, `eject css` (dry run, write, refuse), snapshots, pins.
- `crates/onrush-macros/tests/ui/cascade_unknown_attr_with_use.rs`: one error.
- The CI scaffold smoke, run locally on SQLite: `gen auth`, `gen live Ticker`, `eject css`, `cargo test`.

## Implementation deviations

- No `--no-mfa` flag (see section 3).
- No UI case for a bad `#[belongs_to]` (see section 5).
- `conn.live` does not share a `MemoCache` with the controller: `Conn` holds none. Use
  `live_render_with_cache` for that.
- Validation added a revocation check to `conn.live`. The socket upgrade strips the identity of
  a session that the installed `SessionAuthVerifier` rejects; the HTTP pipeline does not. So
  `conn.live` asks `session_revoked` and, for a revoked session, runs the server-side `mount` on
  an empty, anonymous session. The page session still carries the CSRF token and the params
  grant. (`live_render_with_repo` takes no `AppState`, so it cannot check; the docs steer to
  `conn.live`.)
- `rush eject css` also refuses a Tailwind app (`assets/tailwind.css`: the build would overwrite
  the copy) and a layout that already links another stylesheet (the copy would not load).
- `rush gen live` prints how to manage the registry when the app does not (an app scaffolded
  before 0.30 builds it after `startup()`), since `conn.live` would answer 500 there.
- Tests: `live_ssr.rs` also joins the socket after the first paint (with the CSRF token and the
  signed params from the page; edited params are refused) and checks the revoked case.
