# Testing

The suite is built around observable behavior, not line coverage. Backend tests
drive the HTTP API and then read MySQL back. Frontend tests drive the real SPA
in a browser and then read the same database through the API or the grid.

## What runs

| Command | Tests | What it proves |
| --- | ---: | --- |
| `cargo test` | 204 | Pure logic: SQL splitting, token analysis, AST fallback behavior, value formatting, Fernet/PBKDF2 compatibility, key sharing, config parsing. |
| `cargo test --test integration -- --ignored` | 48 | Real server process plus MariaDB: API effects are read back from the database. |
| `make e2e` | 64 | Real browser journeys against the release binary and a private MariaDB. |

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
- Scoped connections: AST-only schema references, aliases that look like a
  schema, malformed SQL fallback, and executable comments.
- Script validation rejects malformed request shapes, oversized statements,
  unsupported SQL, missing WHERE clauses, non-transactional tables, and
  out-of-scope targets. Export validation rejects bad formats, CSV options,
  raw SQL, and multipart requests.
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

## Coverage

Frontend unit coverage:

```bash
cd frontend
npm run test:coverage
```

The script enforces 100% line and branch coverage across every runtime source
file. The current run is 100% lines, 100% branches, 99.92% statements, and
99.45% functions.

Rust coverage, including live integration and Playwright backend paths:

```bash
./scripts/rust-coverage.sh
```

The script runs nightly branch instrumentation for unit and integration tests,
then starts an instrumented release server for the Playwright suite. It writes
three files. `coverage/rust-summary.txt` is the raw `llvm-cov report` table.
Its line total includes source lines with no execution counter, such as closing
braces and multi-line macro arguments, so it is not the coverage gate.
`coverage/rust-lcov.info` is the raw lcov export. `coverage/rust-executable-summary.txt`
counts only instrumented `DA` lines and `BRDA` branches and is the number to
watch. It needs the nightly toolchain, `cargo-llvm-cov`, MariaDB, and installed
frontend/e2e dependencies.

The current combined run is 100.00% executable lines (10,249 / 10,249), 100.00%
executable branches (1,868 / 1,868), and 98.12% functions. The raw `llvm-cov`
totals are 99.46% lines and 98.46% branches because of the uncounted lines.
Coverage builds exclude test modules and a small set of boundary adapters that
only fail on OS or protocol errors the tests cannot force.

## Running the full check

```bash
./scripts/dev-mysql.sh start
cargo test
cargo test --test integration -- --ignored --test-threads=1
make e2e
```
