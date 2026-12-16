# ADR 0033 - The audit trail (`#[rush(audited)]`)

- Status: **proposed** (2026-12-10).
- Evidence: `scratch-wave4/briefs/audit.md`.

## 1. Context

An app must answer "who changed this, and when". onrush had change notices (live views) and the `onrush::admin::audit` log event for impersonated admin writes. Neither is a record that an app can query, and the log event covers the admin only.

## 2. Decision

### 2.1 One flag, one table

`#[rush(audited)]` (struct level) makes every write of the resource append a row to `onrush_audit`, in the same transaction as the write. A rollback removes the row. A failed audit insert fails the write.
The table is an onrush model (`audit::AuditRow`), registered by `register_all()` or `RepoBuilder::audit_trail()`. A write to an audited resource on a repo without the table is an error that names the fix. It works on SQLite and PostgreSQL.

### 2.2 The hook point

The rows are written by the write funnel (`write.rs`), the place that already sends the change notices. The funnel is the only place that writes a row of a resource, so a new path cannot skip it.
An audited single-row write on a pool is rerouted into `repo.transaction`. A bulk write on a pool opens its own transaction. `before` values come from the locked stored row (`rush_current_values`, which the macro now emits for an audited resource).

### 2.3 Who

The actor comes from `as_actor`, `trusted_as` and the typed actions. A plain repo write is `System`. The impersonator is a tokio task-local (`audit::impersonating`), set by the admin around each write. Row columns: user id or `system`/`anonymous`, and the impersonator.

### 2.4 What

A row holds resource, row id, operation, time, row count and the changed fields as a JSON array of `{field, before, after, redacted}`. A stored `null` reads back as `Some(Null)`, never as "no value". A `private` or attachment field is recorded as `redacted`: changed, with no value. Bulk writes record one row for each id (up to 1000 ids from `RETURNING`), else one summary row with id `*`. A bulk write has no before values. Cascades record `cascade_destroy` or `cascade_detach` for audited children, even under an unaudited parent.
Once any resource is audited, every plain hard delete runs in a transaction and reads its cascade, because onrush does not know in advance which deletes reach an audited child.
Rejected for bulk: reading every row first. It costs a read and a lock for a feature that most bulk writes do not need.

### 2.5 Reading

`repo.audit_log::<R>(id)` and `repo.audit_entries()` (filters: resource, row, operation, actor, time range, order, limit). The query is trusted and applies no actor scope: the app gates its own page. The admin show page of an audited resource lists the latest 100 rows.

### 2.6 The `admin::audit` log target

It stays. It is a log line for every resource and also covers refused writes. The table covers committed writes of audited resources. An impersonated admin write on an audited resource produces both. The names do not clash: the log target is `onrush::admin::audit`, the code is `onrush::orm::audit`.

## 3. Limits

Append-only is a property of the API, not of the database. A deployment can revoke `UPDATE` and `DELETE` on the table. There is no pruning. Raw SQL is not recorded. History starts when the flag is added.
