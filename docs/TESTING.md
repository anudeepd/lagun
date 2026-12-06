# Testing

The suite is built around observable behavior, not line coverage. Backend tests
drive the HTTP API and then read MySQL back. Frontend tests drive the real SPA
in a browser and then read the same database through the API or the grid.

## What runs

| Command | Tests | What it proves |
| --- | ---: | --- |
| `cargo test` | 31 | Pure logic: SQL splitting, token analysis, AST fallback behavior, value formatting, Fernet/PBKDF2 compatibility, key sharing, config parsing. |
| `cargo test --test integration -- --ignored` | 15 | Real server process plus MariaDB: API effects are read back from the database. |
| `make e2e` | 64 | Real browser journeys against the release binary and a private MariaDB. |
| `python3 tools/differential.py` | 32 | The same HTTP requests return the same normalized result as the Python server. |

`make e2e` starts its own MariaDB on port 3308 from `scripts/e2e-mysql.sh` so
the sidebar only sees schemas the tests create. Integration tests use
`scripts/dev-mysql.sh` on port 3307.

## Frontend journeys

- Session create, connection probe, edit, rename, delete.
- Query execution, SELECT and scalar results, error rendering and recovery,
  query log replay into the editor.
- Bulk write commit and rollback, plus mixed sequential scripts.
- Schema table creation from the context menu, column metadata in the API.
- CSV import through the data toolbar, preview, apply, and grid refresh.
- Cell edit staging, review, apply, persistence, reload, date editing, stress
  edits, row deletion and count refresh.
- Export CSV, INSERT SQL, selected and filtered rows, download headers, large
  copy paths.
- Schema browser, bookmarks, search, filters, focus, grid context menus and
  reduced motion.

## Backend API behavior

- Session CRUD, probe with good and bad credentials, test, delete, 404.
- Schema listing, create table, column metadata, row key, index creation,
  modify column, ANALYZE, TRUNCATE, CREATE TABLE text, drop table.
- Query results with exact MySQL value serialization, errors, transaction reset
  on a raw BEGIN, concurrent requests on different databases.
- Cancellation of a running `SLEEP` query and pool recovery afterward.
- Cell update, row update, insert, delete, and their database effects.
- CSV preview and apply, SQL dump preview and apply, delete+insert export.
- Bulk script validation, commit, rollback on failure, missing WHERE rejection,
  sequential result sets.
- Config backup export and import between two independent server processes.
- LDAP mode: missing identity, non-admin denial, allowlist add/remove, managed
  connection ceiling, out-of-scope query denial, audit rows, presence, admin
  inventory, retention purge.
- Static shell, hashed asset caching, API 404, health and readiness.

## Running the full check

```bash
./scripts/dev-mysql.sh start
cargo test
cargo test --test integration -- --ignored --test-threads=1
make e2e
```

For the differential run, start the Python server from `main` on port 8081 and
the Rust server on port 8080, both pointing at MariaDB on port 3307:

```bash
python3 tools/differential.py --python http://127.0.0.1:8081 \
  --rust http://127.0.0.1:8080
```

The differential harness ignores ids and timings but compares status codes and
every other field. It is a compatibility check, not a coverage tool.
