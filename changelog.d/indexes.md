### Added

- `rush gen resource` accepts `'status:string{index}'` and repeatable `--index venue_id,day`. It checks column names and avoids duplicate indexes on reference keys.
- `Repo::index_advice` reports slow equality lookups and overlapping indexes. The development agent and MCP expose `index_advice` and `explain_query` for SQLite and PostgreSQL.
