# Architecture

Lagun is one Tokio process. It serves the embedded React app, the JSON API, and
streaming import and export. The only external dependencies are the SQLite
metadata file and the MySQL servers users connect to.

## Modules

| Path | Responsibility |
| --- | --- |
| `src/main.rs` | CLI, logging, listener, graceful shutdown |
| `src/config.rs` | Environment parsing and validation at the process boundary |
| `src/state.rs` | Shared state, per-session scope rules |
| `src/api/` | One module per HTTP feature |
| `src/db/pool.rs` | Per-session MySQL pools, global backpressure, reaper |
| `src/db/exec.rs` | Statement execution, timeouts, error formatting |
| `src/db/value.rs` | MySQL value to JSON and SQL literal formatting |
| `src/db/row_key.rs` | Choosing the columns that identify one row |
| `src/sql/` | Statement splitting, token analysis, and opportunistic AST schema checks |
| `src/store.rs` | SQLite schema, migrations, sessions, audit, admin queries |
| `src/crypto.rs` | Fernet compatibility and PBKDF2 for backups |
| `src/auth.rs` | Trusted-proxy identity and LDAP policy mutation |
| `src/middleware.rs` | Auth, audit, security headers, cross-site checks |
| `src/query_registry.rs` | Live query registry for cancellation and admin |
| `src/presence.rs` | 45-second in-memory workspace presence |

## Request lifecycle

1. The listener accepts a connection and Hyper parses the request.
2. Middleware resolves identity. In LDAP mode the peer must be in
   `LAGUN_TRUSTED_PROXIES`; the username comes from the configured header.
3. The audit middleware checks session ownership, rejects config import/export
   in LDAP mode, captures a redacted JSON body, and queues an audit row.
4. The handler loads the saved connection from SQLite, checks database scope,
   and takes a lease from that session's pool.
5. The global semaphore caps leased MySQL connections at
   `LAGUN_DB_GLOBAL_CONNECTION_LIMIT`. Each pool caps itself at
   `LAGUN_DB_POOL_MAX_SIZE`. A reused connection is pinged once per
   health-check interval and replaced once if the ping fails.
6. The statement runs under a deadline. Results are serialized to JSON or
   streamed to the client.
7. The lease returns to the pool. mysql_async resets the connection, which
   rolls back an open transaction and restores autocommit. The query handler
   reads the server's final OK status packet to detect an open transaction or
   autocommit off, rather than guessing from the SQL prefix. A timed-out
   connection is killed with `KILL QUERY` and closed instead of returned.

## Concurrency invariants

- A request never holds two leases at once.
- The only global async lock on the connection path is the per-session pool
  creation lock. Pool lookup uses `DashMap`.
- A query registry entry is inserted before the lease is acquired and removed
  by a drop guard. Duplicate execution ids are rejected with HTTP 409. A
  cancellation wakes a request that is still queued for a connection, so the
  user does not wait for the checkout timeout.
- The export semaphore is held for the entire response body, including a slow
  client. A full queue returns 503 with `Retry-After`.
- Import uploads are staged in a temporary file. CSV batches are bounded by
  `LAGUN_IMPORT_MAX_BATCH_BYTES`; a dump is split before execution.
- Audit writes go to a bounded channel. A full queue drops records and logs,
  so auditing never blocks or fails a data request.

## SQL scope analysis

Statement splitting and classification stay on the token scanner, which accepts
MySQL executable comments, dump directives, and `DELIMITER` procedure bodies.
When a connection has an allowed-database scope, `referenced_schemas` also
tries a MySQL-dialect `sqlparser` pass for table relations the token scanner can
miss, such as `DELETE ... USING` sources, `DESCRIBE` targets, and CTE bodies.
The AST result is unioned with the token result, never substituted for it.

Parsing is bounded to statements of 16 KiB or less. A syntax error, a size
overflow, or a parser panic returns the token result, so a grammar gap cannot
reject a valid dump or bypass the fallback scanner. The token scanner also has
its own rules for `USING` and `DESCRIBE`, so known constructs stay covered when
the grammar cannot parse the statement.

## Multiple result sets

The sequential script endpoint executes every statement through
`run_query_sets`, which drains intermediate OK packets and returns every result
set with its own index. A statement that returns no rows keeps its affected-row
and last-insert metadata. The regular query endpoint keeps its historical
single-result response.

## Cancellation and deadlines

`KILL QUERY` needs a connection that is not busy. The registry stores the MySQL
thread id of each running query. A cancellation opens a control connection from
the same credentials and kills that id. The same path is used when a deadline
expires. The stuck lease is then closed, not recycled, so the next request
cannot inherit a connection with pending results.

## SQLite compatibility

The store uses the Python server's schema:

- `sessions`, `shared_session_access`, `hidden_shared_sessions`,
  `session_user_scope`, `audit_events`, and `settings`
- `PRAGMA user_version = 2` with the same two migrations
- WAL mode, `synchronous=NORMAL`, and a busy timeout

The Rust server opens the file in place, so an existing deployment keeps its
saved connections and audit history. Credential tokens are Fernet tokens with
the same keyring service and account or the same fallback key file.

## LDAP deployment

Lagun does not bind to LDAP itself. LDAPGate terminates the login, validates the
session cookie, and injects `X-Forwarded-User`. Lagun trusts that header only
from an address in `LAGUN_TRUSTED_PROXIES`. This keeps a direct request to
Lagun from forging an identity. The admin console edits the `allowed_users`
list in the LDAPGate YAML with a file lock, an atomic rename, a backup, and a
fingerprint check.

## Deliberate differences from the Python server

- A multi-statement body sent to `POST /query` is rejected. The Python driver
  silently ran only the first statement. The SPA splits scripts and uses the
  sequential endpoint, so the UI never sends that shape.
- `--reload` is accepted but ignored. Use a supervisor or `cargo watch`.
- The in-process LDAPGate middleware is replaced by LDAPGate's standalone
  reverse-proxy mode.
- The Rust server uses `CLIENT_FOUND_ROWS` and mysql_async's connection reset,
  so a raw `BEGIN` or `SET autocommit=0` returns the same actionable error as
  Python and leaves no transaction for the next request.
