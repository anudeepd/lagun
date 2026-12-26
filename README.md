<p align="center">
  <img src="assets/logo.svg" alt="Lagun" width="120"/>
</p>

<h1 align="center">Lagun</h1>

<p align="center">A fast, single-binary web GUI for MySQL and MariaDB.</p>

Lagun is a web-based SQL editor, schema browser, and data grid. This branch is
the Rust server: one process serves the API and the pre-built React app, with
bounded MySQL pools, streaming import and export, and no Python runtime.

## Features

- **SQL editor** with syntax highlighting, completion, and multiple tabs
- **Schema browser** for databases, tables, columns, indexes, and functions
- **Data grid** with in-place cell edits, row inserts, and row deletes
- **Import and export** for CSV and SQL, streamed with bounded memory
- **Large write scripts** with validation, one transaction, and rollback
- **Query history, bookmarks, and workspace presence**
- **LDAP/AD authentication** through [LDAPGate](https://github.com/anudeepd/ldapgate), embedded with the `ldap` feature or in reverse-proxy mode
- **One binary** with the SPA embedded, a 15 MB file on macOS and Linux

## Install

Build from source. You need Rust 1.88 or newer and Node 20.19 or newer.

```bash
cd frontend && npm ci && npm run build && cd ..
cargo build --release --features ldap
./target/release/lagun serve
```

The frontend build writes to `static/`, which `rust-embed` compiles into the
binary. A release build is self-contained. Copy `target/release/lagun` to the
target host and run it.

### Install the wheel

Every release also publishes one platform-specific wheel per target. The wheel
carries the same binary and has no Python runtime dependencies:

```bash
pip install lagun
lagun serve
```

Build it locally with `make wheel`, then install `dist/lagun-*.whl`.
`make install-smoke` checks the CLI, the health endpoint, the embedded SPA, and
the LDAP login redirect.

### Requirements

- MySQL 8.0 or MariaDB 10.5 or newer for the databases you connect to
- macOS, Linux, or Windows for the server
- No Python, no Docker, no JVM

## Usage

```bash
lagun serve
```

Opens `http://127.0.0.1:8080` in your browser. The default bind is loopback.

> [!WARNING]
> Without `--ldap-config` there is no authentication. Anyone who can reach the
> port can read every saved connection, including its database password, run
> queries, and change data. Keep the default loopback bind, or put LDAPGate in
> front before exposing Lagun to a network.

### CLI

| Command | Option | Default | Purpose |
| --- | --- | --- | --- |
| `lagun serve` | `--host TEXT` | `127.0.0.1` | Bind host |
| `lagun serve` | `--port INTEGER` | `8080` | Bind port |
| `lagun serve` | `--open` / `--no-open` | open | Open the browser after startup |
| `lagun serve` | `--reload` | off | Accepted for compatibility; restart the process after code changes |
| `lagun serve` | `--ldap-config PATH` | unset | LDAPGate YAML; enables authenticated mode |
| `lagun serve` | `--admin-user TEXT` | unset | LDAP username allowed to use the admin console; repeat for several |
| `lagun serve` | `--connections-config PATH` | unset | Server-managed connection profiles; requires LDAP mode |
| `lagun serve` | `--log-file PATH` | unset | Append logs to this file as well as stdout |
| `lagun audit` | `--user TEXT` | all users | Filter audit events by username |
| `lagun audit` | `--since DATE/TIME` | no lower bound | ISO date or timestamp |
| `lagun audit` | `--limit INTEGER` | `100` | Rows to print, 1 to 10000 |
| `lagun audit purge` | `--older-than INTEGER` | `90` | Delete events older than this many days |
| any command | `--help`, `--version` | | Usage and version |

### Environment

All settings are read at startup. Pool, query, import, and export limits are
resolved once and never change while the process runs.

| Variable | Default | Purpose |
| --- | --- | --- |
| `LAGUN_DB` | `~/.lagun/lagun.db` | SQLite metadata store |
| `LAGUN_SQLITE_BUSY_SECONDS` | `10` | SQLite lock wait |
| `LAGUN_SQLITE_POOL_SIZE` | `8` | SQLite metadata connections |
| `LAGUN_DISABLE_KEYRING` | unset | Skip the OS keyring and use the fallback master-key file (`LAGUN_MASTER_KEY_FILE`, default `~/.lagun/master.key`) |
| `LAGUN_MASTER_KEY_FILE` | `~/.lagun/master.key` | Fallback master-key file when the OS keyring is unavailable or disabled. Bare `~` and `~/...` expand to the home directory; `~user/...` is not expanded |
| `LAGUN_DB_POOL_MAX_SIZE` | `10` | MySQL connections per saved connection |
| `LAGUN_DB_GLOBAL_CONNECTION_LIMIT` | `100` | MySQL connections leased across all sessions |
| `LAGUN_DB_ACQUIRE_TIMEOUT_SECONDS` | `10` | Queue wait before HTTP 503 |
| `LAGUN_DB_POOL_IDLE_SECONDS` | `900` | Close an unused pool after this long |
| `LAGUN_DB_POOL_REAP_INTERVAL_SECONDS` | `60` | Idle-pool scan interval |
| `LAGUN_DB_POOL_CLOSE_GRACE_SECONDS` | `5` | Grace before a pool is force-terminated |
| `LAGUN_DB_HEALTHCHECK_SECONDS` | `30` | Ping a reused connection at most this often; `0` disables |
| `LAGUN_QUERY_MAX_RUNTIME_SECONDS` | `30` | Deadline for one query |
| `LAGUN_QUERY_MAX_RESULT_ROWS` | `1000000` | Hard result-set ceiling |
| `LAGUN_EXPORT_MAX_RUNTIME_SECONDS` | `300` | Deadline for one streaming export |
| `LAGUN_EXPORT_MAX_CONCURRENCY` | `3` | Concurrent exports allowed |
| `LAGUN_EXPORT_QUEUE_TIMEOUT_SECONDS` | `10` | Wait before an export returns 503 |
| `LAGUN_BULK_MAX_STATEMENTS` | `3000` | Statements in one large write script |
| `LAGUN_BULK_MAX_BODY_BYTES` | `2097152` | Request body ceiling for a script |
| `LAGUN_BULK_MAX_STATEMENT_BYTES` | `65536` | Per-statement ceiling |
| `LAGUN_BULK_LOCK_WAIT_TIMEOUT_SECONDS` | `5` | InnoDB lock wait for a script |
| `LAGUN_BULK_MAX_RUNTIME_SECONDS` | `120` | Script deadline |
| `LAGUN_IMPORT_MAX_FILE_BYTES` | `1073741824` | Uploaded import ceiling |
| `LAGUN_IMPORT_MAX_RUNTIME_SECONDS` | `900` | Import deadline |
| `LAGUN_IMPORT_MAX_BATCH_BYTES` | `524288` | One CSV batch |
| `LAGUN_IMPORT_MAX_STATEMENT_BYTES` | `67108864` | One statement from a SQL dump |
| `LAGUN_ALLOWED_DB_HOSTS` | empty | Egress allowlist. Exact hosts, `*.suffix`, IPs, or CIDRs |
| `LAGUN_LDAP_CONFIG` | unset | Same as `--ldap-config` |
| `LAGUN_ADMIN_USERS` | unset | Same as repeated `--admin-user` |
| `LAGUN_CONNECTIONS_CONFIG` | unset | Same as `--connections-config` |
| `LAGUN_LDAP_PROXY_MODE` | unset | Keep the standalone-proxy header mode instead of embedding LDAPGate |
| `LAGUN_TRUSTED_PROXIES` | `127.0.0.0/8,::1/128` | Peers allowed to inject the LDAP user header |
| `LAGUN_AUTH_USER_HEADER` | `X-Forwarded-User` | Header LDAPGate injects |
| `LAGUN_LDAP_IDLE_TIMEOUT` | from LDAP YAML | Reported to the SPA; normally set by LDAPGate's config |
| `LAGUN_LOG_FILE` | unset | Same as `--log-file` |
| `LAGUN_STATIC_DIR` | unset | Serve the SPA from disk instead of the embedded copy |
| `LAGUN_DEV` | unset | Allow the Vite dev origin and enable development CORS |
| `VITE_LAGUN_BULK_WRITE_THRESHOLD` | `25` | Frontend build-time large-write threshold |

## Performance

Measured on an Apple silicon Mac mini with local MariaDB 13.0.2, macOS, and
`oha` 1.17. The baseline is the pre-rewrite Python server running the same
MariaDB and SQLite data. Full method and raw JSON are in
[docs/BENCHMARKS.md](docs/BENCHMARKS.md).

| Workload | Rust | Python | Ratio |
| --- | ---: | ---: | ---: |
| `/healthz`, 50 connections | 215,483 req/s | 4,417 req/s | 49x |
| `GET /sessions`, 50 connections | 66,307 req/s, p50 0.75 ms | 2,270 req/s, p50 21.3 ms | 29x |
| `SELECT 1`, 32 connections | 51,338 req/s, p50 0.61 ms | 1,538 req/s, p50 19.9 ms | 33x |
| 200,000-row, 22 MB INSERT export | 0.08 s | 0.50 s | 6x |
| Idle resident memory | 14.5 MB | 68 MB | 4.7x less |
| Resident memory under query load | 51 MB | 110 MB | 2x less |
| Startup to ready | 13 to 29 ms | 181 to 186 ms | about 10x |
| Release artifact | one 15 MB binary | wheel plus Python runtime | |

The health endpoint is the HTTP ceiling. The metadata endpoint is limited by the
eight-connection SQLite pool, not by HTTP. The `SELECT 1` result is limited by
the local MariaDB server and the ten-connection per-session pool. Raising
`LAGUN_DB_POOL_MAX_SIZE` and the MariaDB connection limit raises the query
ceiling until the server CPU is saturated.

### Scaling to many users

A node handles tens of thousands of metadata reads and trivial queries per
second. Millions of concurrent users require a fleet, not a bigger process.
The server has no per-request global lock, no Python GIL, and no unbounded
queue. Each request takes a bounded lease from a per-session MySQL pool.

For a multi-node deployment, route a user to a stable node with a load
balancer. The saved-connection store is a local SQLite file, so user affinity
keeps a user's connections and audit trail together. Session-scoped state is
the MySQL pool and the in-memory presence map, both per node. A shared metadata
store is the next step for fleet-wide admin and audit, and is not part of this
branch.

## LDAP authentication

Release binaries and wheels compile the shared LDAPGate middleware in. The
same `ldapgate.yaml` works in embedded and standalone-proxy deployments.

```bash
lagun serve --host 127.0.0.1 --port 8080 \
  --ldap-config /etc/lagun/ldapgate.yaml \
  --admin-user alice
```

LDAPGate owns `/_auth/login` and `/_auth/logout`, issues the signed
`lagun_session` cookie, and injects the authenticated user before Lagun
handlers run. `/healthz`, `/readyz`, the favicon, and the third-party license
file stay public. Use `LAGUN_LDAP_PROXY_MODE=1` to keep the older
standalone-reverse-proxy mode:

```bash
ldapgate serve --config /etc/lagun/ldapgate.yaml
LAGUN_LDAP_PROXY_MODE=1 LAGUN_TRUSTED_PROXIES=10.0.0.0/8 \
  lagun serve --ldap-config /etc/lagun/ldapgate.yaml --admin-user alice
```

Proxy mode accepts `X-Forwarded-User` only from `LAGUN_TRUSTED_PROXIES`; the
embedded build uses LDAPGate sessions instead.

The admin console edits `ldap.allowed_users` in the LDAPGate YAML atomically.
It writes a `.bak-*` file next to the config, replaces the file with `rename`,
and rejects a mutation whose expected fingerprint is stale. Administrator names
come from `--admin-user`/`LAGUN_ADMIN_USERS` and cannot be removed through the
console. In embedded mode the new allowlist applies to the running directory
without a restart, `restart_required` is false, and removing a user revokes the
sessions LDAPGate tracks for that identity. Proxy mode still needs a proxy
reload and reports `revoked_sessions: 0`.

Connection backup export and import are refused in LDAP mode.

### Shared connections

`--connections-config` upserts profiles from YAML and maps each profile to
LDAP users. Passwords come from environment variables named by `password_env`.
A user's `selected_databases` narrowing is stored per user and cannot exceed the
administrator's allowlist.

```yaml
connections:
  - id: billing
    name: Billing
    host: db.internal
    port: 3306
    username: lagun
    password_env: BILLING_DB_PASSWORD
    default_db: billing
    query_limit: 500
    selected_databases: [billing, reporting]
    allowed_users: [alice, bob]
```

## Migration from the Python server

- The SQLite file is compatible. It keeps `PRAGMA user_version = 2`, the same
  tables, and the same rows.
- Saved passwords are Fernet tokens. The Rust server reads the same master key
  from the OS keyring (`lagun` / `master_key`) or from `~/.lagun/master.key`.
  If the keyring is unavailable, the fallback file is used.
- On headless hosts where keyring access would block, set
  `LAGUN_DISABLE_KEYRING=1` and point `LAGUN_MASTER_KEY_FILE` at a persistent
  file, for example
  `LAGUN_DISABLE_KEYRING=1 LAGUN_MASTER_KEY_FILE=/etc/lagun/master.key`, or
  mount the key from a secret store. Keep the file mode 0600, owned by the
  service account, and keep its parent directory owned by the service account or
  root without group or world write permission. Keep the key stable: it must
  contain the same Fernet key the Python server used, or saved passwords cannot
  be decrypted and must be re-entered.
- In-process LDAPGate is compiled into release builds and wheels. Set
  `LAGUN_LDAP_PROXY_MODE=1` to
  keep the standalone proxy mode above.
- Multi-statement input on `POST /query` is rejected instead of silently running
  only the first statement. The SPA already splits scripts before sending them.
- `--reload` is accepted but ignored. Use `cargo watch` or restart the process.

## Development

```bash
./scripts/dev-mysql.sh start        # private MariaDB on 127.0.0.1:3307, dev/dev
cargo run -- serve --no-open        # API and embedded SPA on :8080
cd frontend && npm run dev          # Vite on :5173, proxying /api to :8000
```

`frontend/vite.config.ts` proxies to port 8000 in dev. Run the Rust server with
`--port 8000` when using the Vite server.

### Tests

```bash
cargo test                                  # 74 unit tests, no database needed
cargo test --test integration -- --ignored  # 21 live API tests on real MariaDB
make e2e                                    # 64 Playwright user journeys
```

The behavior matrix is in [docs/TESTING.md](docs/TESTING.md).

## Architecture

- `src/api/` HTTP handlers, one module per feature
- `src/db/` MySQL pools, execution, value formatting, row-key discovery
- `src/sql/` statement splitting, token-based analysis, and opportunistic AST schema checks
- `src/store.rs` SQLite schema, migrations, sessions, audit, admin queries
- `src/state.rs` process state and per-session scope rules
- `src/middleware.rs` auth, audit, security headers, cross-site checks
- `frontend/` the unchanged React SPA, built into `static/`

Each request takes a `Lease` from a per-session pool. A global semaphore caps
all leased connections. The lease returns to the pool when the request ends.
Query cancellation uses a control connection and `KILL QUERY`; a timed-out
connection is closed, not returned to the pool. Exports stream from the driver
to an HTTP channel with backpressure; imports stage the upload in a temporary
file and insert in bounded batches.

## License

MIT. Third-party notices for the bundled frontend are in
[static/THIRD_PARTY_LICENSES.txt](static/THIRD_PARTY_LICENSES.txt).
