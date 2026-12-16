# ADR 0056: The `db` commands use the repo of the app

Status: accepted (0.36).

## Context

The eighth dogfood run found two faults in the `db` commands. `DATABASE_POOL_SIZE=1 rush db migrate` was not refused on PostgreSQL, although the migration chapter said so (R8-1). The pool variables were read nowhere: `PoolOptions::from_env_map` had no caller, and `maybe_run_cli` built its own repo with `Repo::builder().register_all().connect(..)`, not the `connect_repo` of the app. A built binary also refused `db migrate` in production without `SECRET_KEY_BASE`, because `main` called `Config::from_env()` before the hook (R8-9). The refusal was `Internal(..)` text.

## Decisions

1. **`PoolOptions::from_env()`** parses the process environment. The scaffold's `connect_repo` passes it to `.pool(..)`, so the server, the seed, the console and the `db` commands share the limits. The standalone `rush db migrate|rollback|status|mark-applied` and the old `maybe_run_cli` read it too.
2. **`migrations::maybe_run_cli_with(connect)`** takes the repo builder of the app: `FnOnce(String) -> Future<Output = Result<Repo>>`, called with the database URL. `main` calls it first. We pass a closure, not a `Config`, because the app already has one function (`connect_repo`) that owns every repo choice (claims, `foreign_keys`, pool). A second registration point would drift.
3. **`Config::database_url_from_env()`** reads `RUSH_ENV` and `DATABASE_URL` and nothing else: no secret, bind address, host, body limit or zone. It checks the URL as `require_persistent_database` does and returns the `String`, not a `Config`. The hook uses it, so a migration needs no cookie secret. Serving keeps `Config::from_env()` and every check. A `Config` with a placeholder secret and `local_dev_run: true` would be one call away from `Onrush::new`, a token signer or a job runner; a bare URL cannot serve or sign.
4. **Plain refusals.** The hook prints a config, pool-variable or connect error as `error: <advice>` (the root text, no `Internal(..)` wrapper) and returns exit code `1`. The refusals of the commands already did (`Error::refusal`, 0.35). A bad pool variable is an `Error::refusal` too (it was `Error::BadRequest`), so `main` prints the advice when `connect_repo` refuses it at boot.
5. **`maybe_run_cli(&config)` stays.** Pre-1.0 policy allows a removal, but the old form is a complete hook for an app that has no `connect_repo`. It now reads the pool variables and prints plain errors. The upgrade is optional and one edit.
6. **Breaking.** A pool variable that 0.35 ignored now stops a `db` command when it is bad, or when it is `1` on PostgreSQL. `upgrading-0.36.md` names the fix.

## Not done

- `db copy` builds its own repos and ignores `connect_repo` and the pool variables: it moves data between two URLs, so one app repo (and one pool limit) does not fit.
- `RepoBuilder::connect` does not read the pool variables on its own. A hand-written repo builder stays what its author wrote.
