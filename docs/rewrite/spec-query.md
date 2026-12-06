# Query execution and row editing — behavioral specification

Reference implementation: Lagun 0.3.3, commit `4e7aced` (the Python checkout at
`/Users/puppyseal/Documents/code_repos/lagun`). All `file:line` citations below
point into that checkout.

This document specifies the observable behavior of every endpoint implemented in
`lagun/api/query.py`, together with the pure SQL helpers it depends on
(`lagun/api/sql_analysis.py`, `lagun/api/sql_script.py`), the row-identity rule
(`lagun/db/row_key.py`), connection-state handling (`lagun/db/pool.py`), and the
request/response models (`lagun/models/query.py`). The React SPA and its HTTP
contract must remain byte-compatible at the JSON level. Internal implementation
is free to differ, but every status code, field, default, error string and
ordering rule described here is part of the contract unless explicitly marked
"trap" as a Python defect the rewrite may choose to fix.

The endpoints are mounted under `/api/v1` (`lagun/main.py:442-451`).

---

## 1. Endpoint catalogue

| # | Method | Path after `/api/v1` | Request body | Success response |
|---|--------|----------------------|--------------|------------------|
| 1 | POST | `/sessions/{session_id}/query` | `QueryRequest` | 200 `QueryResult` |
| 2 | DELETE | `/sessions/{session_id}/query` | none | 200 `QueryKillResult` |
| 3 | DELETE | `/sessions/{session_id}/query/{execution_id}` | none | 200 `QueryKillResult` |
| 4 | POST | `/sessions/{session_id}/query/script/validate` | `ScriptQueryRequest` | 200 `ScriptQueryValidationResult` |
| 5 | POST | `/sessions/{session_id}/query/script` | `ScriptQueryRequest` | 200 `ScriptQueryResult` |
| 6 | POST | `/sessions/{session_id}/query/script/sequential` | `SequentialScriptRequest` | 200 `SequentialScriptResult` |
| 7 | DELETE | `/sessions/{session_id}/query/script/{execution_id}` | none | 200 `QueryKillResult` |
| 8 | POST | `/sessions/{session_id}/cell-update` | `CellUpdateRequest` | 200 `CellUpdateResult` |
| 9 | POST | `/sessions/{session_id}/row-update` | `RowUpdateRequest` | 200 `RowUpdateResult` |
| 10 | POST | `/sessions/{session_id}/row-insert` | `RowInsertRequest` | 200 `RowInsertResult` |
| 11 | DELETE | `/sessions/{session_id}/rows` | `RowDeleteRequest` | 200 `RowDeleteResult` |

All request and response bodies are JSON. Field names are snake_case. JSON
objects unknown to a Pydantic model are ignored, not rejected, for every model
here (Pydantic's default `extra="ignore"`).

### 1.1 Common HTTP errors

These are *HTTP* errors, not in-band result errors. FastAPI renders them as
`{"detail": ...}`.

| Status | When | Exact `detail` |
|--------|------|----------------|
| 401 | LDAP mode is on and the request has no identity; raised by `request_username` | `LDAP user identity is missing` (`lagun/auth.py:15-22`) |
| 404 | Session does not exist (`_get_pool_or_404`) | `Session not found` (`lagun/api/query.py:133-137`) |
| 403 | A database is outside the session's effective scope (`require_db_scope`) | `Database '{db}' is not in this connection's allowed databases.` (`lagun/api/scope.py:36,77-83`) |
| 403 | Raw statement target cannot be verified | `Statement target cannot be verified against this connection's allowed databases.` (`lagun/api/query.py:537-543`) |
| 403 | Unqualified write with no current DB | `Unqualified write needs a selected database in scope.` (`lagun/api/query.py:545-550`) |
| 403 | Sequential `USE` target cannot be parsed | `USE target cannot be verified against this connection's allowed databases.` (`lagun/api/query.py:1289-1294`) |
| 409 | Same `(session_id, execution_id)` is already active | `Query execution ID is already active` (`lagun/api/query.py:571-575`) |
| 422 | Request body fails Pydantic validation / malformed JSON | Structured array, see §1.2 |
| 502 | Cannot open/acquire a database connection | `Could not connect to {host}:{port} as {username} for '{session_name}': {cause}` (`lagun/db/pool.py:34-47`, handler `lagun/main.py:282-286`) |
| 503 | Bounded connection capacity timed out or pool is recycling | `Database is busy. Try again after active queries finish.` or `Database connection pool is recycling. Try again.` plus header `Retry-After: 1` (`lagun/db/pool.py:101-108,167-172`; handler `lagun/main.py:289-295`) |
| 500 | Unhandled exception (notably inside script validation) | Starlette default plain-text `Internal Server Error` |

The `DatabaseCapacityError` message raised by the real lease path is
`Database is busy. Try again after active queries finish.`
(`lagun/db/pool.py:106-108`). The query integration test only asserts a mocked
shorter string (`tests/api/test_query.py:554-570`).

### 1.2 422 validation body

FastAPI emits `{"detail": [{"type": ..., "loc": [...], "msg": ..., "input":
..., "ctx": ...}, ...]}`. `loc` starts with `"body"` followed by the field name,
or the list index for array elements. This is FastAPI's `HTTPValidationError`
shape, not a domain model. The SPA formats this by joining
`loc` (excluding `body`) with dots and appending `msg`
(`frontend/src/api/client.ts:20-47`).

Concrete messages that matter:

- `limit` outside `1..QUERY_MAX_RESULT_ROWS`: `Input should be greater than or equal to 1` / `Input should be less than or equal to 1000000` (type `greater_than_equal` / `less_than_equal`).
- `execution_id` pattern failure: `String should match pattern '^[A-Za-z0-9._:-]+$'`; empty string on a `min_length=1` field: `String should have at least 1 character`.
- `primary_keys` longer than 10,000: `Value error, primary_keys cannot contain more than 10,000 rows` (`lagun/models/query.py:168-175`).
- Missing required field: `Field required`.
- `mode` other than `"transaction"`: `Input should be 'transaction'`.

Pydantic is in lax mode: an integer field accepts a JSON number and a numeric
string (`"5"`), but not a fractional number; a `str` field does not accept a
number; `Any` accepts every JSON value. A required `Any` field is satisfied by
JSON `null` (the key must be present).

### 1.3 Response serialization rules

Except where noted, FastAPI/Pydantic serializes **all** model fields, including
`null` optionals and defaulted fields. Field order is model order; clients must
not depend on it.

- Floats are JSON numbers. A `float` field holding `0` serializes as `0.0`.
- Integers are JSON numbers; row *cell values* above JavaScript's safe-integer
  limit are the only values converted to strings (§2.5). `insert_id` and
  `affected_rows` are never converted.
- `NaN`/`Infinity` in a float cell value makes Starlette's JSON encoder raise
  (`allow_nan=False`, FastAPI 0.115/Starlette 0.46), so such a result becomes
  an HTTP 500. MySQL normally cannot store these.
- The only endpoints using `response_model_exclude_unset=True` are the three
  kill endpoints (`lagun/api/query.py:912-916,944-948,1504-1508`). Their
  response contains only the keys explicitly returned: `{"ok": true}` or
  `{"ok": false, "error": "..."}`; never `"error": null`.
- GZip is applied by middleware for responses over 1 KiB when the client
  accepts it (`lagun/main.py:119`); this does not change the JSON contract.

### 1.4 Status and precedence by endpoint

"Handler order" is the order in which the checks can produce an HTTP error.
Everything after the handler starts that is not listed as an HTTP error is an
in-band 200 result.

| Endpoint | HTTP error precedence | In-band 200 errors |
|----------|-----------------------|--------------------|
| `POST /query` | 422 (body) → 401 (LDAP identity) → 409 (duplicate active id) → 404/502/503 (session/pool) → 403 (scope) → 502/503 (connection lease) | SQL error, cancel, deadline, dirty-connection reset; `QueryResult.error` |
| `DELETE /query` | 401 → 200 always; session/pool/KILL failures are caught into `{"ok": false, "error": ...}` | `{"ok": false, "error": "No active query"}` etc. |
| `DELETE /query/{id}` | 401 → 200 always; KILL lookup failures caught | `{"ok": true}` for unknown/foreign ids; `{"ok": false, ...}` for KILL errors |
| `POST /query/script/validate` | 422 → 404/502/503 (session/pool) → 403 (current DB scope) → 502/503 on lease; unhandled DB errors 500 | `INVALID_REQUEST`, `BODY_TOO_LARGE`, `PARSE_ERROR`, validation/scope/target errors |
| `POST /query/script` | 422 → 404/502/503 (session/pool) → 403 (current DB scope) → 401 at details registration; lease capacity/connection errors are caught as 200 `SCRIPT_EXECUTION_FAILED` | request/parse/validation/scope/target/BULK_ALREADY/execution errors |
| `POST /query/script/sequential` | 422 → 404/502/503 (session/pool) → 403 (request or statement scope) → 401 at details registration → 502/503 on lease | parse/empty/count/active/execution/cancel/deadline/dirty errors |
| `DELETE /query/script/{id}` | 401 → 200 always; pool lookup/KILL failures caught | unknown/foreign/queued-start errors |
| `POST /cell-update`, `POST /row-update`, `POST /row-insert`, `DELETE /rows` | 422 → 404/502/503 (session/pool creation) → 403 (scope); lease acquisition failures inside the handler become 200 `ok:false` | every database/identifier/key/timeout error as `ok:false, error` |

A middleware-level identity failure can preempt the 422 in LDAP mode; absent
that, body validation happens before the handler in all cases. `/query`
deliberately checks the duplicate execution id before the session exists, so a
duplicate id plus a missing session is 409, not 404.

---

## 2. `POST /sessions/{session_id}/query` — single statement

Handler: `lagun/api/query.py:725-909`.

### 2.1 Request

`QueryRequest` (`lagun/models/query.py:14-26`):

| Field | Type | Required/default | Constraints |
|-------|------|------------------|-------------|
| `sql` | string | required | none; empty allowed by the model |
| `database` | string or null | optional, default `null` | none; empty string is falsey later |
| `limit` | integer or null | optional, default `null` | `1 <= limit <= QUERY_MAX_RESULT_ROWS` (default cap 1,000,000); null means use `session.query_limit` |
| `execution_id` | string or null | optional, default `null` | length 1..128, pattern `^[A-Za-z0-9._:-]+$` |
| `tab_id` | string or null | optional, default `null` | length 1..128 |

### 2.2 Ordered flow

1. `owner_username = request_username(request)` (`query.py:728`). In non-LDAP
   mode this is `None`; in LDAP mode a missing identity is a 401.
2. Register the execution (`query.py:729-736`, `562-586`). The tracking id is
   `execution_id` if supplied, otherwise `auto-` plus a 32-hex UUID. A duplicate
   `(session_id, tracking_id)` returns HTTP 409. Registration happens **before**
   session lookup or pool acquisition; the entry starts with `thread_id = None`
   ("queued" in the admin view).
3. Enter a `try/finally` that always calls `_finish_query_execution`
   (`query.py:746,890-891`).
4. If the execution is already marked cancelled, raise `_QueryCancelled`
   (`query.py:747-748`).
5. `_get_pool_or_404` → 404 / 502 / 503 (`query.py:749`).
6. `effective_db = req.database or session.default_db` (`query.py:750`). The
   empty string behaves as absent.
7. Scope checks in this exact order (`query.py:763-767`):
   - If `req.database` is truthy **or** the statement does not name its own
     schema (`_statement_names_its_own_schema(req.sql)` is false), call
     `require_db_scope(session, effective_db)`.
   - Always call `_require_statement_scope(session, req.sql, effective_db)`
     (rules in §9).
8. Normalize SQL: `sql = req.sql.strip().rstrip(";").strip()`
   (`query.py:768`). This strips whitespace, then all *contiguous* trailing
   semicolons, then whitespace again. It does **not** split multiple statements
   and does not remove a semicolon separated from the end by whitespace. A
   second pass is not performed, so `SELECT 1 ; ;` leaves one `;` in place and
   the server rejects it as a multi-statement request.
9. Resolve the row limit: `limit = min(req.limit or session.query_limit,
   _QUERY_MAX_RESULT_ROWS)` (`query.py:769`). Because the model requires
   `limit >= 1`, `or` only matters for `null`.
10. Inject `LIMIT` with `add_row_limit(sql, limit)`; replace the SQL only when
    it returns non-null (`query.py:776-778`, rules §4.3).
11. Acquire a pooled connection and `restore_connection_state` (`query.py:780-783`).
    Pool acquisition is **outside** the query deadline. A capacity timeout here
    is an HTTP 503; a connection failure is 502.
12. Open `asyncio.timeout(max(0.1, LAGUN_QUERY_MAX_RUNTIME_SECONDS))`, which
    covers connection-id lookup, thread registration, `USE`, execute, fetch,
    serialization and the post-fetch reset check (`query.py:785-849`).
13. Inside the deadline:
    - `SELECT CONNECTION_ID()`, take row 0 as the MySQL thread id
      (`query.py:787-790`).
    - Register the thread in the session registry, which also reports whether a
      cancellation arrived meanwhile (`query.py:791-798`, `589-603`).
    - If `effective_db` is truthy, execute ``USE `effective_db` `` with
      backtick quoting (`query.py:799-800`; quoting `lagun/db/utils.py:10-21`).
    - Check cancellation again (`query.py:801-802`).
    - Execute the SQL (`query.py:805-807`). `CLIENT_MULTI_STATEMENTS` is
      disabled on the pool (`lagun/db/pool.py:260-262`), so a compound paste is
      a server syntax error.
    - Check cancellation again (`query.py:808-809`).

### 2.3 Result branch (`cur.description` is truthy)

`query.py:810-849`:

- `columns = [description[0] for description in cur.description]`. Only the
  **name** is exposed. MySQL type code, display size, internal size, precision,
  scale and nullability flags are never returned by this API.
- Column names are returned in select-list order, verbatim, including duplicate
  names and the empty string. Do not de-duplicate or alias them.
- `raw_rows = await cur.fetchall()` — all rows are fetched. `LIMIT` injection is
  the only server-side bound; there is no client-side trimming and no
  `truncated` computation for this endpoint.
- `rows = [[_serialize(value) for value in row] for row in raw_rows]`
  (`query.py:819-821`; serialization §2.5).
- `row_count = len(rows)`. `affected_rows` and `insert_id` remain `null`.
- `truncated` stays `false` (model default; never set here).
- After serialization, call `restore_connection_state(conn)` (`query.py:823`).
  If it reports that the connection was dirty (open transaction or autocommit
  off), discard the data and return the reset error with empty columns/rows and
  `row_count = 0` (`query.py:832-841`, text `query.py:112-116`). This means a
  raw `SET autocommit=0`, `BEGIN` or `START TRANSACTION` reports an error for
  the request even though the server accepted it, and any open transaction is
  rolled back.
- `exec_time_ms = timings.total_ms`; `timings` is a full `QueryTimings` object
  (`query.py:824-831`, `706-722`).
- `execution_id` echoes `req.execution_id` (including `null`).

### 2.4 Non-result branch (`cur.description` is falsy)

`query.py:850-878`:

- `columns = []`, `rows = []`, `row_count = cur.rowcount`,
  `affected_rows = cur.rowcount`, `insert_id = cur.lastrowid`.
- `row_count` and `affected_rows` are the driver's value, normally 0 for DDL
  and positive/zero for DML; the pool enables `CLIENT_FOUND_ROWS`, so an
  `UPDATE` reports **matched** rows, not changed rows (`lagun/db/pool.py:260-262`).
  A no-op update of an existing row reports 1.
- `insert_id` is normally 0 for non-insert statements; it is not omitted.
- The same post-execute `restore_connection_state` rule applies; if dirty, the
  response is the reset error with `row_count = 0` and no affected/insert fields
  (`query.py:850-868`).

### 2.5 Value serialization (`_serialize`)

`query.py:1574-1589`, with constants `query.py:90,1553-1571`:

| Driver value | JSON output |
|--------------|-------------|
| `NULL` | `null` |
| Python `int` (including TINYINT..BIGINT, YEAR) | JSON number, **unless** `abs(v) > 9_007_199_254_740_991`, then a decimal string. Exactly ±9007199254740991 stays a number. |
| Python `bool` | passed through as JSON boolean (PyMySQL normally returns 0/1 ints, not bools) |
| `datetime.timedelta` (TIME) | MySQL TIME text: optional `-`, hours with at least two digits (can exceed 99), `:MM:SS`, then `.ffffff` only when sub-second is nonzero. `format_mysql_time` (`lagun/db/utils.py:91-104`). `1 day, 1:00:00` becomes `25:00:00`. |
| `datetime.datetime` | `str()`: `YYYY-MM-DD HH:MM:SS`, plus `.ffffff` only when microseconds are nonzero (always six digits) |
| `datetime.date` | `YYYY-MM-DD` |
| `datetime.time` | `HH:MM:SS`, plus `.ffffff` only when nonzero |
| `decimal.Decimal` | `str()`; scale is preserved (`1.20` → `"1.20"`) |
| `bytes` | `"0x"` + lowercase hex (`b"\x00\xff"` → `"0x00ff"`; empty → `"0x"`) |
| anything else (str, float, JSON text, …) | unchanged |

`format_mysql_time` computes total microseconds as
`(days*86400 + seconds)*1_000_000 + microseconds`, takes the sign from the
total, then `hours = abs // 3_600_000_000`, `minutes`, `seconds`, `frac`;
hours use at least two digits and the fraction is emitted only when nonzero
with six digits (`lagun/db/utils.py:98-104`).

Implementation note for the Rust server: `mysql_async` commonly yields
`Value::Bytes` for text-protocol values. Decide from the column type and
character set: integer/float/decimal/date/time values are numeric or temporal
text, charset 63 or BLOB/GEOMETRY/BIT means binary bytes, JSON is UTF-8 text,
and TEXT/VARCHAR are UTF-8 text. Apply the table after that classification; do
not parse DECIMAL or JSON into richer types.

Important consequences:

- MySQL `JSON` columns are returned by PyMySQL as the JSON *text* string and
  stay strings; do not parse them into objects.
- `BIT` columns are bytes, therefore hex text, even `BIT(1)` → `"0x01"`, not 0/1.
- `BINARY`/`VARBINARY`/`BLOB`/geometry values are bytes → hex text.
- `DECIMAL` is text, not a JSON number.
- `FLOAT`/`DOUBLE` are JSON numbers (Python float, i.e. an IEEE-754 `f64`); `-0.0` stays
  `-0.0`.
- Invalid or zero dates (`0000-00-00`, `0000-00-00 00:00:00`) are not converted
  by PyMySQL; they remain the raw server string and are serialized unchanged.
- A date/time value that cannot be converted by the driver remains its raw
  MySQL text.
- `DATETIME`/`TIMESTAMP` values are naive wall-clock strings as returned by the
  session time zone; there is no UTC conversion or timezone suffix. Do not
  apply one in Rust.

### 2.6 Errors and timing

- SQL errors, cancellation observed through the flag, reset errors, and timeouts
  all return HTTP 200 with `QueryResult.error` set, `columns=[]`, `rows=[]`,
  `row_count=0`, and `timings` present (`query.py:882-909`).
- `Query cancelled` is used only when a cancellation check observes the flag
  (`query.py:886-887`). If `KILL QUERY` makes the driver raise first, the error
  is the driver's message (for example `(1317, 'Query execution was
  interrupted')`). Do not promise the literal string for every kill.
- On the query deadline, the inner handler closes the leased connection and
  raises `TimeoutError("Query exceeded the {N}-second execution limit")`
  (`query.py:743-745,879-881`). `N` is formatted with Python `:g` (30 → `30`,
  0.1 → `0.1`, 1234567 → `1.23457e+06`). The connection is closed, not returned
  to the pool, so a stuck statement cannot leak into the next request. No
  `KILL QUERY` is sent on timeout.
- `exec_time_ms` equals `timings.total_ms` exactly (same value object), including
  on errors (`query.py:824-831,851-858,893-906`). Both round to 2 decimals.
- `QueryTimings` fields:
  - `pool_wait_ms`: acquire + initial `restore_connection_state`.
  - `setup_ms`: connection-id query, registry update, `USE`, pre-execute checks.
  - `execute_ms`: the `cur.execute(sql)` await only.
  - `fetch_ms`: `fetchall()` only.
  - `value_serialize_ms`: list-comprehension serialization only.
  - `total_ms`: monotonic time from handler entry to `_query_timings` call,
    rounded 2 decimals.
  - `metadata_ms`: always `null` for this endpoint (the frontend may overwrite
    it client-side for grid loads).
- Timing measurement uses Python `round(x, 2)` (banker's rounding); match the
  two-decimal value, not the rounding mode, for normal values.

### 2.7 Multi-statement and multi-result behavior

- The query pool is created without `CLIENT.MULTI_STATEMENTS`
  (`lagun/db/pool.py:260-262`). Any semicolon that separates a second statement
  makes MySQL reject the whole submission (semicolons inside strings,
  identifiers and comments are fine). The API does not split, count, or execute
  the pieces.
- `CLIENT.MULTI_RESULTS` is enabled. A stored procedure invoked by `/query` may
  return several result sets, but this endpoint reads only the first
  `cur.description`/`fetchall()`. It never calls `nextset()`
  (`query.py:810-822`). PyMySQL 1.4.6 drains any remaining result sets before
  the next command on that connection, but they are not exposed.
- A `CALL` with no row-returning result set takes the non-result branch;
  `rowcount`/`lastrowid` are whatever the first OK packet reports.

---

## 3. Cancellation and execution registry

### 3.1 Data structures

`lagun/api/query.py:67-89`:

- `_active_query_executions: dict[(session_id, tracking_id) -> _ActiveQuery]`.
  `_ActiveQuery` stores `thread_id` (`None` until a connection is obtained),
  `owner_username`, the client `execution_id` (if any), `started_at` (UTC ISO
  8601), `started_epoch`, `database` (only `req.database`), `tab_id`, and the
  raw `sql` (`query.py:67-76`).
- `_active_queries: dict[session_id -> dict[thread_id -> owner_username|null]]`.
  A `None` owner exists in non-LDAP single-user mode.
- `_cancelled_query_executions: set[(session_id, tracking_id)]`.
- One `asyncio.Lock` guards all three.
- Script registry: `_active_script_queries: dict[session_id -> dict[execution_id
  -> thread_id|null]]`, `_active_script_details`, and its own lock
  (`query.py:87-89`). Only one script may be active per session, shared by the
  transactional and sequential endpoints.

### 3.2 Identification

- A normal query's identity is `(session_id, execution_id)` when `execution_id`
  is supplied, else `(session_id, "auto-" + uuid4().hex)`.
- The auto id is never returned; `QueryResult.execution_id` stays `null`, so
  only the session-wide kill endpoint can cancel an auto-id query.
- IDs are scoped per session: the same `execution_id` in another session is not
  a conflict. Reuse after completion is allowed; concurrent reuse is 409.
- A sequential result's per-result id is
  `"{req.execution_id}-{statement_index}-{result_set_index}"`
  (`query.py:1376,1387`), zero-based indexes. This is display-only.

### 3.3 `DELETE /sessions/{session_id}/query` (session-wide)

`query.py:912-941`:

1. `owner_username = request_username(request)` (possible 401).
2. Under the registry lock, collect:
   - all execution keys for this session whose `owner_username` matches the
     caller (or all if the caller is `None`);
   - all thread ids in `_active_queries[session_id]` whose owner matches (or
     all when caller is `None`).
   Mark every collected execution key cancelled.
3. If there are no thread ids and no execution keys, return
   `{"ok": false, "error": "No active query"}`.
4. Otherwise, for each thread id, execute `KILL QUERY {thread_id}` on a
   freshly acquired connection from the same pool, sequentially in one cursor
   (`query.py:696-703`). `KILL QUERY` interrupts the statement but keeps the
   session/connection.
5. Success → `{"ok": true}`. Any exception (including `KILL QUERY` failing for a
   vanished thread, or `_get_pool_or_404` raising 404/503/502) is swallowed into
   `{"ok": false, "error": str(exc)}`; the status remains 200. An
   `HTTPException`'s `str` is `"404: Session not found"`, etc.
6. Killing is by *owner plus session*, not by tab. In LDAP mode a user can kill
   all of that user's concurrent queries in the session.

Queued executions (registered but no thread) are marked cancelled; their own
code observes the flag after it acquires a connection and returns a 200
`QueryResult` with an error rather than executing. If a queued query is still
waiting for a pool slot when the 10-second acquire timeout fires, it returns the
503 capacity error instead (the capacity exception is re-raised before the
generic error branch, `query.py:882-885`).

### 3.4 `DELETE /sessions/{session_id}/query/{execution_id}`

`query.py:944-969`:

1. `request_username` (401 possible).
2. Look up exactly `(session_id, execution_id)`. If it does not exist, or its
   owner differs from the caller (both non-null), return `{"ok": true}`
   immediately. This deliberately makes "not yours" indistinguishable from
   "not found".
3. Otherwise mark the key cancelled, take its thread id, and if non-null send
   `KILL QUERY {thread_id}`.
4. Return `{"ok": true}` on success; any exception → `{"ok": false, "error":
   str(exc)}` with status 200.

### 3.5 Deadlines

- Normal query: `max(0.1, LAGUN_QUERY_MAX_RUNTIME_SECONDS)` seconds, starting
  **after** the connection is acquired and restored, and covering all work in
  §2.2 step 12. Pool wait is governed separately by
  `LAGUN_DB_ACQUIRE_TIMEOUT_SECONDS` (default 10 s → 503).
- Cell update, row update and row insert: the same deadline wraps only
  `execute` + `commit` (`query.py:1755-1761,1803-1809,1844-1849`).
- Row delete: one deadline wraps `conn.begin()`, every DELETE, and `commit`
  (`query.py:1897-1908`).
- Transactional script: not a single outer timeout. The elapsed time since
  `t0` is checked before each statement (`>`, not `>=`), and each statement and
  `COMMIT` get `max(0.1, max_runtime - elapsed)` (`query.py:1137-1168`). Setup
  statements (`SET SESSION`, `START TRANSACTION`) are not inside a runtime
  timeout.
- Sequential script: one outer timeout covering pool acquisition, connection
  setup, every execute and every fetch, with `check_deadline()` (`>=`) before
  each statement and before each 1000-row batch (`query.py:1339-1341,1398-1401`).

Timeout texts:

- Normal query: `Query exceeded the {N}-second execution limit` where `{N}` is
  Python `:g` formatting of the float config.
- Sequential: `Script exceeded the {N}-second execution limit` where `{N}` is
  Python `str()` of the configured value (normally an integer; `0.1` prints as
  `0.1`); the final `SequentialScriptResult.error` appends `. Earlier statement
  effects may already be committed.` (`query.py:1332-1334,1465-1471`).
- Transactional script: `MAX_RUNTIME_EXCEEDED` error object (not a raw timeout
  text), produced in §5.6.
- Row delete: `Delete exceeded the {N}-second limit and was rolled back.`
  (`query.py:1922-1927`).
- Cell/update/insert timeout: the inner handler discards the connection and
  re-raises the bare `asyncio.timeout` `TimeoutError`; the outer catch does
  `str(exc)`, which is the empty string. The result is `ok: false` with
  `error: ""`, not a descriptive deadline message (`query.py:1759-1761,1766-1769`).

### 3.6 Cancellation behavior details

- The cancellation flag is checked before pool acquisition, after thread
  registration, and after `execute` (`query.py:747,797-802,808-809`). There is
  no check during `fetchall` or after it, so a kill during fetch surfaces as a
  driver error.
- Setting the flag does not itself interrupt a running statement; `KILL QUERY`
  does. If the flag is observed between phases, the error is `Query cancelled`.
  If the statement was already interrupted/completed with a driver error or the
  kill lands during fetch, the error is the driver text.
- A cancelled write may already have committed: the pool runs with
  `autocommit=True` (`lagun/db/pool.py:271`), so a successful `INSERT`/`UPDATE`
  is committed before the post-execute cancellation check. The API reports an
  error but does not roll it back.
- `_finish_query_execution` removes the thread id and the execution key, and
  discards the cancellation marker, in a `finally` (`query.py:615-630,890-891`).
- Cancelling a queued execution only marks it; cancelling a running one sends
  `KILL QUERY`. `KILL QUERY` does not terminate the MySQL session.

### 3.7 Admin visibility

`list_active_queries()` (`query.py:640-693`) is consumed by
`GET /api/v1/admin/queries` (`lagun/api/admin.py:257-260`), which requires an
LDAP administrator. Each item has:

`session_id`, `execution_id` (the supplied id or the auto id), `username`
(`owner` or the literal `local`), `database` (`null` for normal queries when the
request omitted it), `tab_id`, `sql` (raw), `started_at` (UTC ISO), `elapsed_ms`
(rounded 2), `state` (`"queued"` when `thread_id` is null, else `"running"`),
`kind` (`"query"` or `"bulk"`). The admin response model declares only these
fields (`lagun/models/admin.py:101-118`), so any extra session name/host/port
added internally is filtered out of the HTTP response. Bulk entries store
`sql = req.sql or "; ".join(req.statements or [])` and the script's own
`database`/`tab_id`.

---

## 4. SQL text analysis (`lagun/api/sql_analysis.py`)

These helpers are pure string work. They are conservative pattern matches, not
a SQL parser. Reproduce the rules below; do not "improve" them to a grammar if
the goal is exact parity, because several endpoint decisions depend on their
quirks.

### 4.1 Lexing helpers

`strip_comments_and_literals(sql)` (`sql_analysis.py:81-150`) produces a string
with the same structure but comments and literal contents blanked:

- `--` opens a line comment only when the character after the second dash is
  absent, whitespace, or a control character (`ord < 32`) — MySQL's
  `--<whitespace>` rule (`sql_analysis.py:68-78`). The comment runs to the
  newline and is replaced by one space.
- `#` opens a line comment to end of line, replaced by one space.
- `/* ... */` is replaced by one space; the scan stops at the first `*/` or at
  end of input (`sql_analysis.py:60-65,105-113`).
- `/*! ... */` is an executable comment: the scanner skips `/*!`, then any
  digits and spaces/tabs (version number), emits one space, and then treats the
  body as ordinary SQL. The final `*/` is left as literal `*` and `/`
  characters. The body must stay visible because MySQL executes it; the
  leftover `*/` does not affect the word/keyword scans.
- A single-quoted string handles backslash-escaped `'` and doubled `''`;
  output is exactly `''`. A double-quoted string handles doubled `""` (no
  backslash logic); output is `""`. Backtick-quoted text emits an opening
  backtick, one `_` per character up to the next backtick, and that backtick; a
  doubled backtick is therefore two delimiters (it ends one masked segment and
  starts another), not an escape in this helper. Thus keywords inside
  literals/identifiers never affect the classifiers, while identifier
  *presence* leaves a token of underscores.

`unwrap_executable_comments(sql)` (`sql_analysis.py:153-177`) is a different
transform: if the text contains no `/*!`, it returns the input unchanged.
Otherwise it removes every `/*!` marker plus following digits/spaces/tabs, and
removes **every** `*/` occurrence (not only executable-comment closers),
replacing each with a space. Ordinary `/*` openers are left in place.

`_mask_strings_and_comments(sql)` (`sql_analysis.py:420-491`) is used where
offsets must be preserved: it blanks comments and string contents with spaces
of the same length, and copies the contents of a backtick identifier verbatim
up to the first closing backtick (it does not treat a doubled backtick as an
escape, unlike `strip_comments_and_literals`). It is not identical to
`strip_comments_and_literals`.

`statement_kind(statement)` (`sql_analysis.py:180-184`) returns the first
`[A-Za-z]+` word in the stripped text, uppercased, or `None`.

`top_level_keywords(statement)` (`sql_analysis.py:187-205`) scans
`[A-Za-z_]+` and parentheses in the stripped text, tracks parenthesis depth
(never below 0), and returns uppercased word tokens found at depth 0, in order.
Words inside any parentheses are excluded. Backtick contents become `_` tokens;
they can appear but never equal a real keyword.

### 4.2 Statement classes

- `RESULT_PRODUCING_KINDS = {"SELECT", "WITH", "TABLE", "VALUES"}`
  (`sql_analysis.py:31`).
- `_WRITE_KINDS = {"INSERT", "UPDATE", "DELETE", "REPLACE", "MERGE"}`
  (`sql_analysis.py:32`).
- `_WITH_TARGET_KINDS = _WRITE_KINDS ∪ {"CREATE", "DROP", "ALTER",
  "TRUNCATE", "RENAME"}` (`sql_analysis.py:37-43`).

`is_result_producing(statement)` (`sql_analysis.py:208-220`):

1. Empty top-level keyword list → false.
2. First keyword not in `RESULT_PRODUCING_KINDS` → false.
3. If first keyword is `WITH`, return false when any later top-level keyword is
   in `_WRITE_KINDS`; otherwise true.
4. Otherwise true.

So `SHOW`, `DESCRIBE`, `DESC`, `EXPLAIN` and `CALL` are **not** result-producing
for limit purposes even though they return rows (`sql_analysis.py:26-31`).

`has_top_level_limit` is true iff `"LIMIT"` is in the top-level keyword list
(`sql_analysis.py:223-225`); a LIMIT inside a subquery or a string/comment does
not count. `has_top_level_into` is the same test for `"INTO"`
(`sql_analysis.py:228-235`).

Classification summary (the labels are internal; only the effects are
contractual):

| Category | Kinds / shape | Consequence |
|----------|---------------|-------------|
| Row-returning, LIMIT-capable | `SELECT`; `WITH` whose top-level verb is not a write; `TABLE`; `VALUES` | `add_row_limit` may append/move a LIMIT if no top-level LIMIT/INTO |
| Row-returning, not LIMIT-capable | `SHOW`, `DESCRIBE`, `DESC`, `EXPLAIN`, `CALL` | No LIMIT; normal `/query` returns all rows it can fetch; sequential truncates after fetching |
| DML write | `INSERT`, `UPDATE`, `DELETE`, `REPLACE`, `MERGE` (`_WRITE_KINDS`, `sql_analysis.py:32`) | Write target lookup; bulk validator only accepts I/U/D |
| DDL / object write | `CREATE`, `DROP`, `ALTER`, `TRUNCATE`, `RENAME`, `LOAD`, `LOCK` (`_SCOPE_FAIL_CLOSED_KINDS`, `query.py:423-440`) | Scope fail-closed; target patterns cover many table forms; object DDL relies on `referenced_schemas` |
| Hidden-SQL / session / privilege | `CALL`, `PREPARE`, `EXECUTE`, `DEALLOCATE`, `GRANT`, `REVOKE` (fail-closed); `USE`, `SET`, `BEGIN`/`START`, `COMMIT`, `ROLLBACK` are not write-like | Scoped sessions reject the fail-closed group with "target cannot be verified"; `USE` is schema-checked and changes the pooled connection's current DB |
| Multi-statement text | any interior `;` on `/query`; split lists on the script endpoints | `/query` lets MySQL reject it (multi-statements off); script endpoints split or accept a statement array |
| Multi-table / CTE | `WITH <cte> <verb>`, multi-table `DELETE t1 FROM ...`, `UPDATE a JOIN b` | `target_table` slices from the WITH verb and checks the leading DELETE target list; multi-table UPDATE has no target pattern and is rejected by bulk validation |

### 4.3 `add_row_limit(statement, limit)` (`sql_analysis.py:238-251`)

Return `None` (leave the statement alone) when:

- `limit <= 0`; or
- the statement is not result-producing; or
- a top-level `LIMIT` already exists; or
- a top-level `INTO` exists (covers `INTO OUTFILE`, `INTO DUMPFILE`, `INTO
  @var`; their grammar has nowhere for a LIMIT).

Otherwise:

- If the statement ends with a locking clause matching
  `\b(FOR\s++UPDATE|FOR\s++SHARE|LOCK\s++IN\s++SHARE\s++MODE)\s*+;?\s*+$`
  (case-insensitive, `sql_analysis.py:54-57`), insert the limit **before** the
  clause: `rstrip(prefix) + " LIMIT {n} " + clause-as-written`. This moves the
  limit before `FOR UPDATE` etc., where MySQL accepts it, and drops any trailing
  semicolon/whitespace captured by the match.
- Otherwise append `"{statement} LIMIT {n}"`.

The injection is purely textual and is done after trailing-semicolon stripping
for `/query`. Consequences to preserve or consciously fix:

- If the SQL ends in an unterminated line comment (`-- text` or `# text` with
  no trailing newline), the appended ` LIMIT n` lands inside the comment and is
  not executed. The statement then runs unbounded.
- A trailing line/block comment after a locking clause prevents the regex from
  matching, so the LIMIT is appended after the comment; for `... FOR UPDATE
  /*c*/ LIMIT n` that order is a syntax error.
- A top-level word `LIMIT` or `INTO` anywhere (even as an identifier/alias)
  suppresses injection. Backticked identifiers are blanked and do not.
- `TABLE t`, `VALUES ROW(...)` and `WITH ... SELECT` are limited; `WITH ...
  UPDATE` is not result-producing and is not limited.
- Statements with their own `LIMIT` larger than the session limit are left
  untouched. This is why the server's "max result rows" is **not** a hard cap
  on fetched rows.

### 4.4 `target_table(statement)` (`sql_analysis.py:712-753`)

Returns `(schema_or_None, table)` for a recognized write target, else `None`.
`schema` is `None` for an unqualified target. `None` means "unknown", not
"safe".

Candidate texts, in order (`sql_analysis.py:724-734`):

1. the original statement;
2. `unwrap_executable_comments(statement)` if it differs;
3. if `statement_kind(unwrapped) == "WITH"`, the slice of the unwrapped text
   starting at the first top-level write verb from `_WITH_TARGET_KINDS`
   (`_with_main_verb_offset`, `sql_analysis.py:637-674`). This lets
   `WITH cte AS (...) DELETE ...` analyze from `DELETE`. Only depth-0 verbs
   count, backticked names are skipped, and comments/strings are masked for
   offset finding.

For each candidate, first try `_multi_table_delete_target` (`sql_analysis.py:677-709`):

- Strip comments/literals (preserving length); require the text to start
  (after whitespace) with `DELETE\s+`;
- find the first `\bFROM\b` after the DELETE keyword; if the text between the
  DELETE keyword and `FROM` is blank, this rule does not apply;
- take the original candidate text up to the `FROM` offset and return the first
  `identifier . identifier` pair found there (unquoted). This is the target list
  before `FROM`, e.g. `DELETE other_db.t1 FROM app_db.t1` → `("other_db","t1")`.
  Only the first dotted pair is used; unqualified entries return `None` here and
  fall through.
- Because the scan runs on the original text with comments blanked only for
  locating `FROM`, a dotted name inside a leading comment can be mistaken for a
  target (see traps).

Then try the following patterns (case-insensitive, `re.search`, each anchored
at the start through `_LEADING_COMMENT_PREFIX`: optional whitespace and any
number of `--`/`#` line comments ending in newline or `/*...*/` block comments,
followed by optional whitespace; `sql_analysis.py:279-308`). `ref` is
`identifier [ "." identifier ]`, where an identifier is either a backticked
string with doubled backticks or `[A-Za-z_][A-Za-z0-9_$]*`; whitespace around
the dot is allowed. Each pattern additionally requires whitespace or end of
string immediately after the table reference unless noted.

1. `INSERT [LOW_PRIORITY|DELAYED|HIGH_PRIORITY] [IGNORE] INTO ref`
2. `REPLACE [LOW_PRIORITY|DELAYED] [INTO] ref`
3. `UPDATE ref SET`
4. `UPDATE ref [AS] identifier SET`
5. `DELETE FROM ref`
6. `DELETE <anything except ';'> FROM ref` (non-greedy; multi-table DELETE
   fallback)
7. `TRUNCATE [TABLE] ref`
8. `CREATE [OR REPLACE] [TEMPORARY] TABLE [IF NOT EXISTS] ref`
9. `ALTER TABLE identifier RENAME [TO|AS] ref`, but only when the token after
   RENAME is not `COLUMN`, `INDEX`, or `KEY` (destination of a table rename;
   checked before the generic ALTER pattern so the destination wins)
10. `ALTER TABLE ref`
11. `DROP INDEX identifier ON ref`
12. `DROP [TEMPORARY] TABLE [IF EXISTS] ref`
13. `RENAME TABLE identifier TO ref` (destination)
14. `RENAME TABLE ref TO identifier` (source)
15. `CREATE [UNIQUE|FULLTEXT|SPATIAL] INDEX identifier ON ref`
16. `LOCK TABLES ref`
17. `LOAD DATA ... INTO TABLE ref`

For the first matching pattern, if the regex captured a second identifier, the
result is `(first, second)`; otherwise `(None, first)`. Identifiers are
unquoted by removing one pair of backticks and replacing doubled backticks.

Notable exact consequences:

- The whitespace/end requirement means `INSERT INTO t(id) VALUES ...` (no space
  before the parenthesis) does **not** resolve a target. Bulk validation rejects
  such a statement even though MySQL accepts it. `TRUNCATE TABLE t;` also fails
  to resolve if the semicolon is still present; the bulk splitter removes the
  delimiter, so this mainly affects raw `/query` scope checks.
- `ALTER TABLE t RENAME COLUMN a TO b` resolves `(None, "t")` because the
  destination pattern is excluded and the generic ALTER pattern matches.
- `target_table` returns `None` for reads, `USE`, and `CREATE VIEW` / `CREATE
  PROCEDURE` / `DROP TRIGGER` etc. (only `CREATE TABLE` and the listed forms
  have patterns). Such object DDL is handled by `referenced_schemas` instead.
- These are syntactic patterns, not a parser. A server-valid but unusual form
  whose table name is not followed by whitespace/end, or whose schema appears
  only in a position no keyword covers, can escape target/ref detection. The
  SPA does not depend on any particular gap; a rewrite may tighten this, but it
  must not reject the ordinary forms above.

### 4.5 `target_database(statement)` (`sql_analysis.py:585-602`)

Recognizes, with optional leading comments and `re.search`:

- `CREATE DATABASE|SCHEMA [IF NOT EXISTS] name` followed by whitespace/end;
- `DROP DATABASE|SCHEMA [IF EXISTS] name` followed by whitespace/end;
- `ALTER DATABASE|SCHEMA name` followed by whitespace/end or whitespace plus a
  letter (the `ALTER` pattern uses `[A-Z]` under `IGNORECASE`, so any letter
  works).

Returns the unquoted name; otherwise `None`.

### 4.6 `referenced_schemas(statement)` (`sql_analysis.py:605-630`)

Returns the set of schema names explicitly referenced. It unwraps executable
comments, then unions:

1. **Table-position schemas** from `_scan_table_reference_schemas`
   (`sql_analysis.py:531-575`). It masks strings/comments (preserving offsets),
   then finds each of these keywords as a whole word:
   `FROM, JOIN, INTO, UPDATE, TABLE, VIEW, TRIGGER, PROCEDURE, FUNCTION, EVENT,
   STRAIGHT_JOIN` (`sql_analysis.py:321-337`). After each keyword it repeatedly:
   - skips whitespace;
   - skips `IF [NOT] EXISTS`;
   - skips commas;
   - skips `(`;
   - reads `[schema.]table` with `_read_dotted_name` (`sql_analysis.py:494-515`);
     if no identifier is present, stops;
   - adds the schema if the name was qualified;
   - skips an optional `[AS] alias` where the alias is an identifier not in the
     reserved-word set (`sql_analysis.py:340-402,518-528`). That set, upper-cased
     and with duplicates removed, is: `WHERE, GROUP, ORDER, HAVING, LIMIT,
     OFFSET, FOR, LOCK, ON, USING, JOIN, INNER, LEFT, RIGHT, FULL, OUTER, CROSS,
     NATURAL, STRAIGHT_JOIN, SELECT, UPDATE, DELETE, INSERT, REPLACE, FROM,
     UNION, EXCEPT, INTERSECT, BY, ASC, DESC, AS, AND, OR, NOT, NULL, IN, IS,
     LIKE, BETWEEN, CASE, WHEN, THEN, ELSE, END, SET, VALUES, DUPLICATE, KEY,
     PARTITION, PROCEDURE, OUTFILE, DUMPFILE, SHARE, MODE, INTO, TABLE`;
   - for `FROM`/`JOIN`, if the next non-space character is a comma, loops to
     read the next table; otherwise stops.

   Column dots (`t.col`, `alias.col`) are never scanned because the keyword
   preceding them is not in the table-position set (or, for `ON a.b = c.d`,
   `ON` is not a keyword here).
2. **Routine references**: any `schema.object(` (optional whitespace around the
   dot, optional whitespace before `(`) in the masked text adds `schema`
   (`sql_analysis.py:414-417,617-618`). This catches `other_db.f(1)`.
3. **`USE`**: `_use_schema` matches leading comments + `USE` + one or more
   whitespace/comments + an identifier (`sql_analysis.py:404-412,578-582`),
   and adds the unquoted name.
4. **Database DDL target** from `target_database`.
5. **Write target schema** from `target_table` when present and qualified.

Unqualified references are excluded (they resolve through the current
database). The function is a heuristic: it can miss exotic syntax and can
false-positive on a dotted name in a place the keyword scan treats as a table
position.

### 4.7 Write-like classification and statement scope

`_SCOPE_FAIL_CLOSED_KINDS` (`query.py:423-440`) is the union of `_WRITE_KINDS`
and `CREATE, DROP, ALTER, TRUNCATE, RENAME, LOAD, LOCK, CALL, PREPARE, EXECUTE,
DEALLOCATE, GRANT, REVOKE`.

`_classify_statement_write_like(sql)` (`query.py:473-491`):

- `kind = statement_kind(unwrap_executable_comments(sql))`;
- `write_like = kind in _SCOPE_FAIL_CLOSED_KINDS`;
- if `kind == "WITH"` and any top-level keyword after the first is in the
  fail-closed set, `write_like = True`.

`_statement_names_its_own_schema(sql)` (`query.py:494-509`):

- If write-like: resolve `target_table`; if it is `None` or its schema is
  `None`/empty, return `false`.
- Otherwise return `bool(referenced_schemas(sql))`.

`_require_statement_scope(session, sql, current_database)` (`query.py:512-551`):

1. If `effective_scope(session)` is `None`, return (unrestricted).
2. For every schema in `referenced_schemas(sql)`, skip it if
   `schema.lower()` is in `SCOPE_REFERENCE_EXEMPT_SCHEMAS =
   SYSTEM_DBS - {"mysql"} = {"information_schema", "performance_schema",
   "sys"}` (`sql_analysis.py:48`, `db/utils.py:7`); otherwise
   `require_db_scope(session, schema)` (exact-case membership).
3. If not write-like, return.
4. If `target_table` is `None` **and** `target_database` is `None`:
   - if the kind is not in `_SCOPE_TARGETLESS_OK_KINDS = {CREATE, DROP, ALTER,
     TRUNCATE, RENAME, LOAD, LOCK, INSERT, UPDATE, DELETE, REPLACE}`
     (`query.py:456-470`), raise 403 "Statement target cannot be verified
     against this connection's allowed databases.";
   - otherwise return (the object DDL resolves to the current DB, which was
     already checked).
5. If a target exists:
   - `database = target.schema`;
   - if no schema and no `current_database`, raise 403 "Unqualified write needs
     a selected database in scope.";
   - `require_db_scope(session, current_database if not database else database)`.
6. If `target_table` is `None` but `target_database` is non-null, return; the
   schema was already checked by step 2.

Consequences: on a scoped session, `CALL`/`PREPARE`/`EXECUTE`/`DEALLOCATE`/
`GRANT`/`REVOKE` are always rejected with the "target cannot be verified"
message, even when schema-qualified, because they are fail-closed and not
targetless-ok. `CREATE VIEW db.v`, `DROP TRIGGER db.trg`, `CREATE PROCEDURE
db.p()` pass if the referenced schema is in scope (kind is targetless-ok and
`referenced_schemas` found the schema). `CREATE TABLE t` with no current DB is
rejected by the unqualified-write rule, while `INSERT t VALUES (...)` (MySQL's
optional INTO, which no target pattern resolves) is allowed through the
targetless-ok branch and later fails server-side with "No database selected".

---

## 5. Transactional bulk scripts

Endpoints 4 and 5 share `ScriptQueryRequest`, splitting, validation, scope and
target-engine checks. Endpoint 4 (`validate`) stops before execution; endpoint
5 runs the script in one transaction. Statements execute strictly in order on a
single connection; there is no parallel statement execution. Only one script
(transactional or sequential) may be active per session at a time.

### 5.1 Parsing the request (`_statements_from_request`, `query.py:284-314`)

- `has_sql = bool(req.sql and req.sql.strip())`.
- `has_statements = bool(req.statements)` (list truthiness, before removing
  blank entries).
- If both are true or both false → error `INVALID_REQUEST` (message §8.4).
- If `sql` is used:
  - if `len(sql.encode("utf-8")) > LAGUN_BULK_MAX_BODY_BYTES` (default 2 MiB)
    → `BODY_TOO_LARGE`. Comparison is `>`; exactly the limit passes. Only the
    `sql` string is measured; the JSON envelope is irrelevant.
  - `split_sql_script(raw)` → statement list, or `PARSE_ERROR` on
    `SqlScriptError`.
- If `statements` is used: strip each element, drop blank strings. There is no
  total-body limit, no split on semicolons, and no delimiter handling on this
  path.
- A whitespace-only `sql` with no statements is `INVALID_REQUEST`, not
  `EMPTY_SCRIPT`. `sql = ";"` splits to an empty list → `EMPTY_SCRIPT`.

The splitter is `iter_sql_statements(..., mysql_delimiter=False)` (§6.1):
`DELIMITER` is not a directive here; it becomes ordinary SQL and will normally
fail validation as an unsupported statement.

### 5.2 Validation (`_validate_script_statements`, `query.py:159-281`)

Checks run in this exact order. `idx` is zero-based; all user-facing statement
numbers are `idx + 1`.

1. Empty list → `EMPTY_SCRIPT`, `statement_count=0`, `operation_counts={}`.
2. `len(statements) > LAGUN_BULK_MAX_STATEMENTS` (default 3000) →
   `TOO_MANY_STATEMENTS`, `statement_count=len`, `operation_counts={}`.
3. Initialize `counts = {"INSERT":0,"UPDATE":0,"DELETE":0}`.
4. For each statement:
   a. UTF-8 byte length `> LAGUN_BULK_MAX_STATEMENT_BYTES` (default 64 KiB) →
      `STATEMENT_TOO_LARGE` with index/preview.
   b. `normalized = strip_comments_and_literals(statement)`;
      `upper = normalized.upper()`; `kind = statement_kind(statement)`.
   c. `kind` not `INSERT`/`UPDATE`/`DELETE` → `UNSUPPORTED_STATEMENT`
      (first variant, mentions the kind).
   d. `kind == "INSERT"` and `upper` has no `\bVALUES\b` → `UNSUPPORTED_INSERT`.
   e. If the **raw** statement contains `"/*!"`, or `upper` matches
      `\bON\s+DUPLICATE\s+KEY\b` or any of
      `\b(WITH|SELECT|CALL|USE|DROP|ALTER|CREATE|TRUNCATE|REPLACE|LOAD|LOCK|UNLOCK|START|BEGIN|COMMIT|ROLLBACK)\b`
      → `UNSUPPORTED_STATEMENT` (second variant, "write form not eligible").
      The literal `/*!` check is on the unmodified statement, so it also fires
      inside a string value.
   f. `target_table(statement) is None` → `UNSUPPORTED_STATEMENT` (third
      variant, "simple single-table writes").
   g. `kind` in `UPDATE`/`DELETE` and no `\bWHERE\b` in `upper` →
      `MISSING_WHERE`.
   h. `counts[kind] += 1`.
5. Success: `ok=true`, `statement_count=len`, `operation_counts=counts`.

Because `upper` has literals and comments blanked, a `SELECT`/`WHERE`/`VALUES`
word inside a string or comment does not satisfy or trigger these regexes. A
backticked identifier's contents become underscores, so a column named
`` `select` `` does not trigger the keyword check; an unquoted reserved word
would be invalid SQL anyway. The raw `/*!` check is the exception.

Every `rejected_statement_preview`/`failed_statement_preview` is produced by
`_preview_statement` (`query.py:105,150-151`): replace every run of whitespace
with one space, strip the ends, then take the first 160 Unicode characters.

This grammar rejects `INSERT ... SELECT`, every CTE, every subquery (`SELECT`
appears in `upper`), every `ON DUPLICATE KEY UPDATE`, multi-table UPDATE joins
(no target pattern), and anything that is not a simple single-table
`INSERT ... VALUES`, `UPDATE ... WHERE`, or `DELETE ... WHERE`. It accepts
`INSERT INTO t VALUES (...)`, optional low-priority/ignore modifiers, optional
backticked identifiers, `REPLACE` is **not** accepted by this validator even
though `target_table` recognizes it.

### 5.3 Scope checks (`_script_scope_error`, `query.py:389-420`)

- Only runs when `effective_scope(session)` is non-null.
- For each statement in order, `target_table`; statements with no target are
  skipped.
- `resolved = target.database or current_database` (the `req.database` or
  `session.default_db` value, not necessarily the live connection DB).
- If `resolved` is truthy and not an exact member of the scope set → error
  `OUT_OF_SCOPE_DATABASE` with that statement's index/preview.
- There is no system-schema exemption here (unlike `_require_statement_scope`),
  and no case folding.

For both endpoints the surrounding order is:

1. `_get_pool_or_404` (404/502/503).
2. `current_database = req.database or session.default_db`; call
   `require_db_scope(session, current_database)` **unconditionally**
   (`query.py:977-979,1023-1025`). This differs from `/query`: even a fully
   qualified script is rejected if the session's `default_db` is outside the
   scope.
3. Parse (`_statements_from_request`); parse/body errors are 200 responses.
4. Validate; validation errors are 200.
5. Script scope check; errors are 200 response errors.
6. Endpoint-specific active-script registration (execute only).
7. Acquire a connection. If `req.database` is truthy, execute
   ``USE `req.database` `` (`query.py:1003-1004,1112-1113`).
8. `_check_transactional_targets` (§5.4).

`validate` stops after step 8. It does not check the active-script registry.

### 5.4 Transactional target check (`_check_transactional_targets`, `query.py:336-386`)

- `SELECT DATABASE()`; `current_database` is that value (respects the `USE`
  above and the pool's default DB).
- For each statement with a target, in order:
  - if the target schema is null and there is no current DB →
    `NO_DATABASE_SELECTED` with the statement index/preview;
  - resolve `database = target.schema or current_database`;
  - cache by `(database, table)` (exact case);
  - on a cache miss, run
    `SELECT ENGINE FROM information_schema.TABLES WHERE TABLE_SCHEMA=%s AND
    TABLE_NAME=%s`; if no row or the engine is `NULL`, cache `""` and skip
    (a missing table/view passes validation and fails later);
  - uppercase the engine; if it is one of `MYISAM`, `MEMORY`, `CSV`, `ARCHIVE`,
    `BLACKHOLE`, `FEDERATED` → `NONTRANSACTIONAL_TABLE` with index/preview.
- Returns `None` when all targets are acceptable.

### 5.5 `POST /query/script/validate`

Request: `ScriptQueryRequest` (§8.1). Response: `ScriptQueryValidationResult`.

Flow is §5.3 steps 1–8. The success response is exactly the validation object,
with `operation_counts` containing all three keys and no error. Any request,
body, parse, validation, scope or target error returns HTTP 200 with `ok=false`
and the error object; `statement_count` is 0 only for request/parse errors and
empty scripts (for too many it is the real count; for statement-level errors it
is the full count). `rejected_statement_index`/`preview` are present only for
per-statement validation, scope, or target failures.

Unexpected database errors while acquiring the connection or querying
`information_schema` are **not** caught: they become HTTP 500 (or 502/503 for
the pool classes, which have global handlers). This endpoint never calls
`request_username`, so it never raises the LDAP 401 itself.

### 5.6 `POST /query/script` execution

After §5.3 steps 1–5, `t0` was set immediately after the session/scope lookup
and before parsing (`query.py:1026`); all `exec_time_ms` values include parsing,
validation and execution:

1. Under `_active_script_queries_lock`: if `_active_script_queries[session_id]`
   already exists and is non-empty, return HTTP 200 `ScriptQueryResult(ok=false,
   statements_executed=0, affected_rows=0, rolled_back=false,
   error=BULK_ALREADY_RUNNING)` (`query.py:1071-1085`). This is shared with the
   sequential endpoint.
2. Register `execution_id → None` and details (username, database, tab, UTC
   start, epoch, `sql = req.sql or "; ".join(req.statements or [])`). The
   structured details include no `task` for this endpoint.
3. Acquire a connection. Capacity/connection exceptions from `pool.acquire()`
   are caught by the outer `except Exception` and become HTTP 200
   `SCRIPT_EXECUTION_FAILED` (unlike `_get_pool_or_404`, which is outside the
   `try` and yields 502/503).
4. `SELECT CONNECTION_ID()`, store the thread id in the registry.
5. If `req.database` truthy, `USE` it. Then run `_check_transactional_targets`;
   an error returns the response with `rolled_back=false`, the target error's
   index/preview, and 0 statements/affected rows (`query.py:1114-1129`).
6. Read `@@innodb_lock_wait_timeout`, then
   `SET SESSION innodb_lock_wait_timeout={LAGUN_BULK_LOCK_WAIT_TIMEOUT_SECONDS}`
   (default 5) (`query.py:1130-1134`).
7. `START TRANSACTION` (`query.py:1135`).
8. For each statement in order (`query.py:1137-1158`):
   - if `elapsed > LAGUN_BULK_MAX_RUNTIME_SECONDS` (default 120), set
     `failed_idx/failed_preview` and raise `TimeoutError("Large write script
     exceeded max runtime")`;
   - `remaining = max(0.1, max_runtime - elapsed)`;
   - execute the statement under `asyncio.timeout(remaining)`; a timeout sets
     `failed_idx/failed_preview` and raises the same TimeoutError;
   - increment `statements_executed`;
   - if `cur.rowcount > 0`, add it to `affected_rows` (zero/negative ignored).
9. `COMMIT` under the remaining deadline (`query.py:1159-1168`). A commit
   timeout raises the same TimeoutError; `failed_idx` remains `None` at that
   point (the outer handler then sets it to `statements_executed`, which equals
   `len(statements)`, and leaves the preview null).
10. On any exception inside the transaction (`except BaseException`,
    `query.py:1169-1178`): attempt `ROLLBACK` with a 5-second timeout; if that
    fails, close the connection; re-raise.
11. In a `finally`, attempt to restore the original lock-wait timeout with a
    5-second timeout; errors are swallowed.

The connection is not explicitly reset for transaction state, but the pool
lease's exit calls `restore_connection_state` (`lagun/db/pool.py:122-144`).

Success response (`query.py:1190-1197`):

`ok=true`, `execution_id`, `statements_executed`, `affected_rows`,
`exec_time_ms` (total from `t0`, rounded 2), `rolled_back=false`, no failed
index/preview, `error=null`.

The transactional path returns **no per-statement result objects**; only the
aggregate counts and the failing statement's index/preview. Per-statement result
sets exist only on the sequential path.

Failure response (`query.py:1198-1230`):

- Determine `failed_idx`: use the stored one; if `None`, set to
  `statements_executed` and, if that index exists in `statements`, set the
  preview from it. (So a normal SQL error on statement `n` resolves to index
  `n` because exactly `n` statements succeeded before it. A setup/commit error
  can resolve to index 0 or `len(statements)`.)
- Code selection, in order:
  - `TimeoutError` → `MAX_RUNTIME_EXCEEDED`;
  - `_is_lock_wait_timeout(exc)` → `LOCK_WAIT_TIMEOUT`, where the test is
    `exc.args[0] == 1205` or `"lock wait timeout" in str(exc).lower()`
    (`query.py:154-156`);
  - otherwise `SCRIPT_EXECUTION_FAILED`.
- `cause` is always `f"Statement {(failed_idx or 0) + 1} failed: {exc}"`.
- `rolled_back = statements_executed > 0` (not "a rollback ran").
- `ok=false`, indexes/preview as above, `affected_rows` is the count of rows
  affected by statements that completed before the failure, `exec_time_ms`
  total.

### 5.7 Script cancellation

`DELETE /sessions/{session_id}/query/script/{execution_id}` (`query.py:1504-1539`):

1. `request_username` (401 possible).
2. Under the script lock, load details for `(session_id, execution_id)`.
   - If both the stored owner and the caller are non-null and differ → return
     `{"ok": false, "error": "No active large write script"}`. This is
     intentionally different from normal query kill (which hides "not yours" as
     `ok: true`).
   - If details contain a `task` (only the sequential endpoint stores one), set
     `cancelled = true`.
   - `thread_id` is the registry value.
3. If `thread_id` is null but the execution id is present in the session map:
   - if a task exists, call `task.cancel()` and return `{"ok": true}`;
   - otherwise return `{"ok": false, "error": "Large write script is starting"}`.
     This is the queued transactional-script case: it cannot be cancelled.
4. If no thread id → `{"ok": false, "error": "No active large write script"}`.
5. Otherwise `KILL QUERY {thread_id}` and return `{"ok": true}`; any exception
   is caught into `{"ok": false, "error": str(exc)}` (200).

For `/query/script`, the `cancelled` flag is never consulted by the execution
loop; only `KILL QUERY` matters. The interrupted statement raises a driver
error, the transaction is rolled back, and the response is normally
`SCRIPT_EXECUTION_FAILED` (or `LOCK_WAIT_TIMEOUT`) with `rolled_back=true` if at
least one statement had completed. It is not reported as "cancelled".

For the sequential endpoint, see §6.7.

---

## 6. Sequential scripts

### 6.1 SQL script splitting (`lagun/api/sql_script.py`)

`iter_sql_statements(stream, mysql_delimiter=True)` (`sql_script.py:78-258`) is
a streaming state machine. A logically equivalent implementation may read the
whole string, provided it reproduces the outputs and errors.

State: current statement characters, cumulative UTF-8 byte count, current
delimiter (initially `";"`), `statement_line` (1-based), `line`,
`line_buffer_start`, `current_has_content`, quote states
(single/double/backtick), line/block comment states, and an escape flag.

- Text is scanned character by character outside comments/quotes. The default
  delimiter is `;`; `DELIMITER <token>` can change it when
  `mysql_delimiter=True`.
- `--` starts a line comment only when a character follows the second dash and
  that character is whitespace (`sql_script.py:31-38`). At true end of input,
  `--` is **not** a comment here and becomes statement text. `#` always starts a
  line comment to newline. `/*` starts a block comment ended by the first `*/`.
- Inside a single- or double-quoted string, backslash escapes the next character
  and a doubled quote is an escaped quote; inside a backtick identifier, a
  doubled backtick is escaped, but a backslash is **not** an escape
  (`sql_script.py:169-189`). Newlines inside quotes/comments still advance line
  counters.
- When the current delimiter matches outside quotes/comments:
  - If `mysql_delimiter` is on, no SQL content has been seen in the current
    statement, and the rest of the current line plus the delimiter matches a
    `DELIMITER` directive, the delimiter text is appended as ordinary text and
    scanning continues (so the delimiter inside the directive line is not a
    terminator).
  - Otherwise the accumulated text is emitted: `"".join(current).strip()`.
    A statement is dropped when `_has_sql_content` is false; otherwise it is
    yielded with its starting line.
  - The delimiter characters themselves are not included in the statement.
- Line handling (`process_line`, `sql_script.py:103-121`): for each completed
  line, if `mysql_delimiter` is on and no SQL content has yet been seen in the
  current statement:
  - `_directive_line` recognizes `^\s*DELIMITER\b` and then requires
    `^\s*DELIMITER\s+(\S+)\s*$` (case-insensitive). A line that starts with
    `DELIMITER` but does not match raises
    `DELIMITER directive requires a non-whitespace terminator`.
  - On a valid directive, the directive line is removed from the current
    statement, the delimiter is replaced, and the next statement line is set.
  - Otherwise, if the line has any SQL or executable-comment content, mark
    `current_has_content = true`, which disables further directive recognition
    until the statement is emitted.
- `_has_sql_content` (`sql_script.py:41-65`) skips whitespace, `--` comments
  (only when followed by whitespace), `#` comments, and ordinary block
  comments. An unterminated block comment counts as content; an executable
  `/*!` comment counts as content. Comments-only text yields no statement.
- At EOF, if any characters remain they are line-processed. Then:
  - an unterminated single/double/backtick quote raises
    `unterminated quoted value starting on line {statement_line}`;
  - an unterminated block comment raises
    `unterminated block comment starting on line {statement_line}`;
  - any final statement is emitted.
- Per-statement byte limit: `LAGUN_IMPORT_MAX_STATEMENT_BYTES` (default 64 MiB).
  Exceeding it raises `SQL statement starting on line {statement_line} exceeds
  {max_bytes} bytes` (`sql_script.py:25-28,94-101`).
- `split_sql_script(sql)` (`sql_script.py:261-266`) is the same machine with
  `mysql_delimiter=False`, returning only the SQL strings. Thus it splits on
  `;` while respecting quotes/comments/backticks but does not understand
  `DELIMITER`.

### 6.2 Request and pre-execution checks

`SequentialScriptRequest` (`lagun/models/query.py:81-90`): required
`execution_id` (1..128, `^[A-Za-z0-9._:-]+$`), required `sql`, optional
`database`, optional `limit` (1..cap), optional `tab_id` (1..128).

`execute_sequential_script` (`query.py:1261-1501`):

1. `t0 = monotonic()`; `_get_pool_or_404` (404/502/503).
2. `_sequential_statements_from_sql(req.sql)`:
   - UTF-8 length `> LAGUN_BULK_MAX_BODY_BYTES` → plain error
     `The submitted SQL script exceeds the server byte limit.`;
   - parse errors → `str(SqlScriptError)`;
   - `len(statements) > LAGUN_BULK_MAX_STATEMENTS` → plain error
     `The SQL script exceeds the {max} statement limit.`;
   - empty → `No SQL statements were found.`.
   On any parse error the response has `statement_count=0`,
   `statements_executed=0`, total timing, `error=<string>`, empty
   `result_sets`.
3. `current_database = req.database or session.default_db`.
4. If `req.database` is truthy, `require_db_scope(session, req.database)` →
   HTTP 403.
5. For each statement in order, before any execution:
   - if `statement_kind(statement) == "USE"`:
     - match `_USE_STATEMENT_RE` (`query.py:126-130`): optional leading
       comments, `USE`, whitespace, then either a backticked name
       (`((?:``|[^`])+)`, doubled backticks confirmed) or an unquoted
       `[A-Za-z0-9_$]+` name. If it does not match:
       - if the session's `effective_scope` is non-null → HTTP 403 `USE target
         cannot be verified against this connection's allowed databases.`;
       - if unrestricted → `continue` (no scope check, no current-DB update);
     - otherwise set `current_database` to the captured name with doubled
       backticks collapsed, `require_db_scope`, and `continue`;
   - otherwise, if `req.database` is truthy or the statement does not name its
     own schema → `require_db_scope(session, current_database)`;
   - then `_require_statement_scope(session, statement, current_database)`.
   Scope violations here are real HTTP 403s, not 200 result errors. A `CALL` on
   a scoped session is therefore rejected by the fail-closed rule in §4.7.
6. Under the script lock: if any script entry exists for the session →
   200 `SequentialScriptResult(ok=false, statement_count=len(statements),
   statements_executed=0, error="A script is already running for this
   session.")`. This is shared with the transactional endpoint, but the text
   differs.
7. Register `execution_id → None` and details including `task =
   asyncio.current_task()`, `cancelled=false`, and the raw `req.sql`.
8. Resolve `limit = min(req.limit or session.query_limit, cap)` and set
   `result_rows_remaining = cap` (the global cap, not `limit`).

### 6.3 Execution

`query.py:1398-1455`:

- The connection starts in autocommit mode. There is no transaction wrapper:
  each statement commits as MySQL executes it, DDL may commit implicitly, and
  earlier effects survive a later failure. The connection is closed at the end,
  so session variables/temp tables do not leak.
- An outer `asyncio.timeout(max(0, max_runtime - elapsed_since_t0))` starts
  before pool acquisition, so pool wait counts against the script deadline.
- Acquire a connection, open the custom unbuffered `_ScriptCursor`
  (`query.py:1235-1258`). This cursor explicitly reads each subsequent result
  set unbuffered; standard `SSCursor.nextset` would buffer it.
- `SELECT CONNECTION_ID()`, `fetchone()`, then `fetchall()` to drain; store the
  thread id in the registry (now "running").
- If `req.database` is truthy, `USE` it. (The pool already opened on
  `session.default_db` when no `req.database`.)
- For each statement index `idx`:
  - `failed_idx = idx`; `result_set_index = 0`; record `statement_started`.
  - If details `cancelled` is true → raise `_QueryCancelled` (prevents later
    statements from starting).
  - `check_deadline()`: if `elapsed >= max_runtime`, raise
    `TimeoutError(deadline_error)`.
  - `sql = add_row_limit(statement, limit) or statement` (the original
    statement is executed if no limit can be added).
  - `await cur.execute(sql)`.
  - Repeat at least once:
    - `append_result_set(cur, idx, result_set_index, statement,
      statement_started)`;
    - `result_set_index += 1`;
    - `if not await cur.nextset(): break`.
  - `statements_executed += 1`.
- After the loop, `failed_idx = None`.
- In a `finally`:
  - `restore_connection_state(conn)`; if it reports dirty, set
    `execution_error` (only if not already set) to the dirty-transaction text
    (`query.py:1448-1453`) and then **always** close/discard the leased
    connection (`query.py:1454`). This is why session variables and temp tables
    do not leak after a sequential script. A `CancelledError` during restore
    discards the connection and re-raises; other restore errors are ignored.
- A `finally` outside clears the script registry (`query.py:1489-1490`).

### 6.4 Result-set collection (`append_result_set`, `query.py:1343-1396`)

For a result set with `cur.description` truthy:

- `columns` = names only, same rule as `/query`.
- Fetch in batches of 1000. Before each batch, `check_deadline()`.
- `total_rows` counts every row fetched, retained or not.
- `remaining_rows = min(max(0, limit - len(retained_rows)),
  result_rows_remaining)`.
- If positive, append `_serialize`d values from the first `remaining_rows`
  rows of the batch and decrement `result_rows_remaining` by
  `min(len(batch), remaining_rows)` (i.e. never below zero).
- Continue fetching/draining after retention reaches zero; this is required so
  the connection stays usable and later result sets/procedure OUT parameters
  work.
- Result: `columns`, `rows` (retained), `row_count = len(retained)`,
  `exec_time_ms = round(now - statement_started, 2)` (cumulative within the
  statement, not per result set), `truncated = total_rows > len(retained)`,
  `execution_id = "{execution_id}-{statement_index}-{result_set_index}"`,
  no `timings`, no `affected_rows`/`insert_id`.

For a result set with no description:

- `affected_rows = max(0, cur.rowcount)`;
- `columns=[]`, `rows=[]`, `row_count=affected_rows`,
  `affected_rows=affected_rows`, `insert_id=cur.lastrowid`,
  `exec_time_ms` since statement start, same composite `execution_id`,
  `truncated=false`.
- If `result_set_index > 0` and there is no description and `rowcount <= 0`,
  the result set is **skipped entirely** (`query.py:1351-1352`). This drops the
  trailing OK packet of a `CALL`. The first result set of every statement is
  always recorded, even a zero-row DML result.

Consequences:

- Every statement produces at least one `SequentialScriptResultSet`; a `CALL`
  with two SELECTs produces result-set indexes 0 and 1 and skips the final OK.
- `limit` is per result set; `result_rows_remaining` is a total cap across the
  whole script. With cap `C`, limit `L`, the retained rows across all sets are
  at most `C`, and each set retains at most `L`.
- A statement whose SQL already has a larger `LIMIT`, or whose grammar cannot
  take a LIMIT (SHOW/DESC/EXPLAIN/CALL), can fetch more than `L`; those rows are
  drained, the retained slice is truncated, and `truncated=true`.
- `exec_time_ms` is cumulative from before `execute` through all batches/sets of
  that statement.

### 6.5 Success and failure response

`query.py:1457-1501`:

- The final `SequentialScriptResult.exec_time_ms` is total from `t0`, rounded 2.
- `statement_count = len(statements)`.
- `statements_executed` counts statements whose result sets were fully drained;
  a failure during fetch of statement N leaves N out.
- `failed_statement_index` is zero-based, or null.
- `error` is a plain string, or null.
- `result_sets` contains all recorded sets in execution order, including a
  failure placeholder for the failing statement.

On exception:

- `DatabaseCapacityError`/`DatabaseConnectionError` are re-raised as HTTP
  502/503.
- `asyncio.CancelledError` without the `cancelled` details flag is re-raised
  (client disconnected).
- If the cancelled flag is set, or `_QueryCancelled` was raised, the problem
  text is `Script cancelled`.
- Else if `TimeoutError`, the problem is the deadline text
  (`Script exceeded the {N}-second execution limit`).
- Else the problem is `str(exc)`.
- `execution_error = problem + ". Earlier statement effects may already be
  committed."` (a literal period and space join).
- If `failed_idx` is still null and `statements_executed < len(statements)`, set
  it to `statements_executed`.
- If `failed_idx` is non-null, append one failure placeholder result set:
  `statement_index = failed_idx`, `result_set_index` = current index,
  `sql = statements[failed_idx]`, and a `QueryResult` with `columns=[]`,
  `rows=[]`, `row_count=0`, `exec_time_ms = total elapsed since t0`,
  `error = execution_error`; no `timings`, `affected_rows`, `insert_id`, or
  `execution_id`.
- `ok = (execution_error is None)`.

A dirty transaction at end of script sets `execution_error` but leaves
`failed_statement_index` null and does not append a failure placeholder; the
response is `ok=false` with the dirty text.

### 6.6 Dirty transaction text

Exact string (`query.py:1449-1453`):

`The script ended with a transaction open or autocommit off, so its uncommitted statements were rolled back. Add COMMIT or leave autocommit on.`

This is reported even though earlier statements may have committed (autocommit
or DDL). The connection is then closed, so session state does not leak.

### 6.7 Sequential cancellation

`DELETE /query/script/{execution_id}` is shared with §5.7. For a sequential run:

- While queued (no thread id yet), the stored `task` is cancelled; the request
  returns `{"ok": true}`; the awaiting handler's `CancelledError` is converted
  to `Script cancelled. Earlier statement effects may already be committed.`
- While running, the details `cancelled` flag is set and `KILL QUERY` is sent.
  The current statement/fetch raises; the cancellation flag makes the response
  error text start with `Script cancelled`. Later statements do not start (the
  flag is checked at the top of each loop iteration).
- If the kill request itself fails, the response is `{"ok": false,
  "error": ...}` but the flag remains set; the script typically still ends as
  cancelled when the driver error arrives.
- Effects of already executed statements are not rolled back; DDL may have
  committed implicitly. The wording says "may already be committed".

---

## 7. Row editing

Endpoints 8–11 share row-key discovery, key validation, binary coercion,
identifier quoting, display-SQL construction, and single-connection execution.
They all require `database` and `table` strings (no default DB fallback), call
`_get_pool_or_404` and `require_db_scope(session, req.database)` **before** the
`try` block, and return all database/validation failures inside the endpoint as
HTTP 200 with `ok=false`.

### 7.1 Row-key discovery (`lagun/db/row_key.py:21-69`)

SQL:

```
SELECT INDEX_NAME, COLUMN_NAME, NULLABLE
FROM information_schema.STATISTICS
WHERE TABLE_SCHEMA = %s
  AND TABLE_NAME = %s
  AND NON_UNIQUE = 0
ORDER BY INDEX_NAME, SEQ_IN_INDEX
```

Algorithm:

- Group rows by `INDEX_NAME` in the order returned; each group is an ordered
  list of `(COLUMN_NAME, NULLABLE)`.
- Skip an entire index if any `COLUMN_NAME` is `NULL` (functional index part;
  a grid cell cannot supply its value).
- Skip an entire index if any `NULLABLE.upper() == "YES"` (MySQL allows multiple
  NULLs in a nullable UNIQUE index, so it cannot identify one row).
- For each remaining index, build `RowKey(columns=tuple(names),
  kind="primary" if index_name.upper()=="PRIMARY" else "unique")`.
- Choose the lexicographically smallest candidate tuple
  `(0 if primary else 1, len(columns), index_name)`; ties on the first two are
  resolved by case-sensitive index-name ordering.
- No candidate → `None`.

Thus a primary key always wins, even if longer; otherwise the shortest
all-NOT-NULL unique index wins; then the alphabetically first index name. A
nullable unique index is ignored entirely, not used with a NULL guard.

The same function backs the schema endpoint's `RowKeyInfo` (`columns`, `kind`),
so client and server cannot disagree (`row_key.py:1-12`,
`lagun/models/schema.py:26-30`).

### 7.2 Key validation (`_check_row_key`, `query.py:1633-1659`)

Input is the discovered `RowKey | None` and the request's key object.

- If `row_key` is not `None`:
  - Build `by_name = {name.lower(): value for name, value in key.items()}`.
    Later duplicate case variants overwrite earlier values in this lookup, but
    the SQL later uses every original key entry.
  - If any `row_key.columns` (case-insensitive) is absent → `_RowKeyError`:
    `The row key must include {', '.join(row_key.columns)} to target exactly one
    row.` The message uses the canonical column names and index order.
  - If any value for a key column is `None` → `_RowKeyError`: `A NULL row-key
    value cannot identify exactly one row.`
  - Return `True` (the key is unique; a superset of the key columns is safe).
- If `row_key` is `None`:
  - Empty key object → `_RowKeyError`: `A row key is required to target a row.`
  - Otherwise return `False` (the caller will match every supplied column and
    append `LIMIT 1`).

The request may therefore contain extra columns, and they are all put in the
`WHERE` clause. A table with no usable key uses value matching plus `LIMIT 1`;
duplicate rows mean the edit can hit an arbitrary duplicate, which is the
documented warning. The server does not first `SELECT` the row: it trusts the
supplied key values, so a keyed write with a wrong/nonexistent key matches zero
rows and still returns `ok=true, affected_rows=0`.

### 7.3 Column data types and binary coercion

`_column_data_types(cur, database, table, columns)` (`query.py:1592-1605`):

- De-duplicate names preserving first occurrence; drop empty names.
- If none, return `{}` without querying.
- Otherwise:
  `SELECT COLUMN_NAME, DATA_TYPE FROM information_schema.COLUMNS WHERE
  TABLE_SCHEMA = %s AND TABLE_NAME = %s AND COLUMN_NAME IN (%s, ...)`.
- Return `{column_name_as_returned: lowercase(data_type)}`.

`_coerce_binary_value(value, data_type)` (`query.py:1608-1617`):

- If `data_type` is not one of `binary, varbinary, blob, tinyblob, mediumblob,
  longblob, bit, geometry, point, linestring, polygon, multipoint,
  multilinestring, multipolygon, geometrycollection`
  (`query.py:1553-1571`), or the value is not a `str`, return it unchanged.
- If the string's first two characters are not `0x`/`0X`, return it unchanged.
- Try `bytes.fromhex(value[2:])`; on `ValueError` return the original string.
  Python's `fromhex` ignores ASCII whitespace and accepts upper/lowercase.
- `_coerce_binary_map` applies this per key, preserving object order
  (`query.py:1620-1626`).

The lookup is **case-sensitive**: a request key `ID` will not find data type
`id` in the map even though the info-schema query may have matched
case-insensitively. That only affects binary coercion; the column name is still
quoted as sent.

### 7.4 Quoting and display SQL

`quote_ident(name)` (`lagun/db/utils.py:10-21`):

- Reject empty string or any NUL with
  `ValueError("Invalid identifier: {name!r}")` (Python `repr`, e.g.
  `Invalid identifier: ''`).
- Return `` ` `` + name with every backtick doubled + `` ` ``.

`_build_pk_where(pk)` (`query.py:1683-1692`): for each `(column, value)` in
insertion order, emit `` `column` IS NULL `` when value is `None`, else
`` `column` = %s `` with the value in the parameter list; join with ` AND `.

`_display_sql(sql, params)` (`query.py:1695-1702`) splits the SQL on the literal
`%s` and interleaves `_display_value` for each parameter. It does not re-scan
inserted values, so a string value containing `%s` is safe and appears
literally. (A `%s` inside an identifier would misalign the display log, because
the split is purely textual.) `_display_value` (`query.py:1705-1715`):

- `None` → `NULL`
- `bool` → `1`/`0`
- `bytes`/`bytearray` → `0x` + lowercase hex
- `int`/`float`/`Decimal` (not bool) → `str(value)` with no quotes
- everything else → `escape_value(str(value))`

`escape_value` (`lagun/db/utils.py:107-130`):

- `None` → `NULL`, bool → `1`/`0`, non-finite float raises
  `MySQL cannot represent non-finite float ...`, int → decimal, timedelta →
  quoted MySQL TIME, bytes → `0x...`.
- Otherwise `s = str(value)`. If `s` contains a backslash, NUL, or `\x1a`,
  return `CONVERT(0x{utf8-encoded hex} USING utf8mb4)`; else return
  `'{s with ' doubled}'`.

Display SQL is for logs only; execution uses bound parameters. It is assigned
as soon as it is built, so failures before that point return `sql_executed=""`;
failures after it return the attempted SQL.

### 7.5 `POST /sessions/{session_id}/cell-update`

Request `CellUpdateRequest` (`models/query.py:120-125`): required `database`,
`table`, `primary_key` (object), `column`, `new_value` (any; `null` allowed if
the key is present).

Flow (`query.py:1718-1769`):

1. `_get_pool_or_404`; `require_db_scope(session, req.database)` (403).
2. `display_sql = ""`.
3. In a `try`:
   - Quote db/table/column (`ValueError` on invalid identifiers, caught by the
     outer handler).
   - Acquire a connection and `restore_connection_state`.
   - `row_key = select_row_key(...)`; `unique = _check_row_key(row_key,
     req.primary_key)` (may raise `_RowKeyError`).
   - Data types for `[req.column, *req.primary_key]` (deduplicated).
   - `pk_clauses, pk_values = _build_pk_where(coerce_binary_map(primary_key,
     data_types))`.
   - `new_value = _coerce_binary_value(req.new_value,
     data_types.get(req.column))` (case-sensitive lookup).
   - SQL: ``UPDATE `db`.`table` SET `column` = %s WHERE <pk_clauses>``; append
     ` LIMIT 1` iff `unique` is false. Parameters: `[new_value, *pk_values]`.
   - Build display SQL.
   - Under the query deadline: execute, read `affected = cur.rowcount`, commit.
     On timeout, discard the leased connection and re-raise.
4. Success → `CellUpdateResult(ok=true, affected_rows=affected,
   sql_executed=display_sql, error=null)`.
5. Any exception → `ok=false`, `affected_rows=0`, `sql_executed` as built (or
   `""`), `error=str(exc)`.

Because the pool is autocommit, the single UPDATE commits as soon as it
completes; the explicit `commit()` is effectively a no-op. A server-side
no-op update still reports 1 matched row (`CLIENT_FOUND_ROWS`).

### 7.6 `POST /sessions/{session_id}/row-update`

Request `RowUpdateRequest` (`models/query.py:149-153`): required `database`,
`table`, `primary_key`, `updates` (both objects).

Flow (`query.py:1772-1817`) is cell-update generalized:

1. Pool/scope/quote as above.
2. Discover row key; `unique = _check_row_key(row_key, primary_key)`.
3. Data types for `[ *req.updates, *req.primary_key ]`.
4. Coerce both maps.
5. If `updates` is empty → raise `ValueError("No changes were supplied.")`
   (after key validation and type lookup; so a missing key error wins over
   "no changes").
6. `SET` clauses in update-object insertion order: `` `col` = %s ``, joined
   `", "`.
7. Where clauses from the coerced primary key in its insertion order.
8. SQL ``UPDATE `db`.`table` SET ... WHERE ...``; append ` LIMIT 1` iff not
   unique. Parameters: update values in order, then pk values in order.
9. Build display SQL, execute under deadline, read rowcount, commit.
10. Success → `RowUpdateResult(ok=true, affected_rows=rowcount,
    sql_executed, error=null)`; failure → `ok=false, affected_rows=0,
    sql_executed=<built or "">, error=str(exc)`.

Updating a key column is allowed: the WHERE uses old values, SET uses new
values. Zero matched rows is success with `affected_rows=0` and no error.

### 7.7 `POST /sessions/{session_id}/row-insert`

Request `RowInsertRequest` (`models/query.py:135-139`): required `database`,
`table`, `values` object.

Flow (`query.py:1820-1857`):

1. Pool/scope/quote.
2. Data types for the value keys; coerce values.
3. If values non-empty:
   ``INSERT INTO `db`.`table` (`c1`, `c2`, ...) VALUES (%s, %s, ...)`` with
   columns and values in insertion order.
   If empty: ``INSERT INTO `db`.`table` () VALUES ()``.
4. Build display SQL (including the empty-values form).
5. Execute under the query deadline; commit.
6. Success → `RowInsertResult(ok=true, insert_id=cur.lastrowid,
   affected_rows=cur.rowcount, sql_executed=display_sql, error=null)`.
7. Failure → `ok=false`, `affected_rows` default 0, `sql_executed` built or
   `""`, `error=str(exc)`, `insert_id=null` (not returned by the failure
   branch).

`insert_id` is a JSON number even when it exceeds 2^53; it is not stringified.
For a table without AUTO_INCREMENT it is normally 0, not null.

### 7.8 `DELETE /sessions/{session_id}/rows`

Request `RowDeleteRequest` (`models/query.py:163-175`): required `database`,
`table`, `primary_keys` array of objects. More than 10,000 entries is a 422
before the handler.

Flow (`query.py:1860-1928`):

1. Pool/scope/quote.
2. `display_sqls = []`, `total_affected = 0`.
3. Acquire a connection and `restore_connection_state`.
4. Discover the row key once.
5. Data types for every key name across all key objects (deduplicated).
6. For each key object, in list order:
   - `unique = _check_row_key(row_key, key)` (may raise; aborts the request
     before any DELETE has run, because the whole list is built first);
   - `pk_clauses, pk_values = _build_pk_where(coerce_binary_map(key,
     data_types))`;
   - SQL ``DELETE FROM `db`.`table` WHERE <clauses>``; append ` LIMIT 1` iff not
     unique;
   - if fewer than 50 display statements have been collected, append
     `_display_sql(sql, pk_values)`;
   - append `(sql, values)` to the execution list.
7. Inside one deadline (`max(0.1, query_max_runtime)`): `conn.begin()`; execute
   every DELETE in order, adding `cur.rowcount` to `total_affected`; `commit()`.
   - On timeout: rollback quietly, discard the connection, raise; the outer
     handler returns the special timeout text.
   - On any other exception: rollback quietly and re-raise.
8. Success → `RowDeleteResult(ok=true, affected_rows=total_affected,
   sql_executed=_echo_statements(display_sqls, len(primary_keys)),
   error=null)`.
9. Failure → `ok=false`, `affected_rows=0`, same echo, error either
   `Delete exceeded the {N}-second limit and was rolled back.` for
   `TimeoutError` or `str(exc)`.

`_echo_statements` (`query.py:1542-1548`) joins the collected statements with
`";\n"`, and if `total > len(collected)` appends
`\n-- … {omitted} more statement(s) omitted` (Unicode U+2026). The echo is
capped at 50; `total` is the request's key count, so an early validation failure
can leave fewer than 50 echoed plus an "omitted" count.

An empty `primary_keys` array is allowed: it executes `begin()`/`commit()`,
affects zero rows, and returns `sql_executed=""`—even if the table does not
exist, because no DELETE and no key check ran (the row-key lookup silently
returns `None`).

### 7.9 Row-write transaction and timeout semantics

- `restore_connection_state` at the start of every row write rolls back any
  prior open transaction and re-enables autocommit. This is why a preceding raw
  `SET autocommit=0` cannot hide a grid write (`tests/api/test_row_identity.py:378-412`).
- Cell-update, row-update and row-insert do a single statement on an
  autocommit connection. The statement commits when it completes; the later
  `conn.commit()` does not change that. A timeout closes the connection but
  cannot undo a statement that already committed.
- Row delete explicitly `begin()`s, so its whole key batch is atomic.
- On timeout, cell/update/insert discard the leased connection (close it) so a
  stuck statement cannot be reused; they do not send `KILL QUERY`. The error
  string for those three is the empty string, as described in §3.5.
- Row delete rolls back on timeout and on any other exception, then discards
  the connection only for timeout; for other exceptions the lease exit restores
  state.

---

## 8. Models

The authoritative definitions are `lagun/models/query.py`; the OpenAPI shapes
match them. JSON type names below are the wire types.

### 8.1 Requests

**`QueryRequest`** (`models/query.py:14-26`)

| Field | JSON type | Required/default | Constraints |
|-------|-----------|------------------|-------------|
| `sql` | string | required | none (empty accepted) |
| `database` | string \| null | optional, `null` | none |
| `limit` | integer \| null | optional, `null` | 1 ≤ limit ≤ `QUERY_MAX_RESULT_ROWS` |
| `execution_id` | string \| null | optional, `null` | 1..128 chars, `^[A-Za-z0-9._:-]+$` |
| `tab_id` | string \| null | optional, `null` | 1..128 chars |

**`ScriptQueryRequest`** (`models/query.py:52-58`)

| Field | JSON type | Required/default | Constraints |
|-------|-----------|------------------|-------------|
| `execution_id` | string | required | none: no min/max/pattern; empty string allowed |
| `database` | string \| null | optional, `null` | none |
| `sql` | string \| null | optional, `null` | none |
| `statements` | array[string] \| null | optional, `null` | each element string |
| `mode` | string | optional, `"transaction"` | literal `"transaction"` only |
| `tab_id` | string \| null | optional, `null` | 1..128 chars |

**`SequentialScriptRequest`** (`models/query.py:81-90`)

| Field | JSON type | Required/default | Constraints |
|-------|-----------|------------------|-------------|
| `execution_id` | string | required | 1..128 chars, `^[A-Za-z0-9._:-]+$` |
| `sql` | string | required | none |
| `database` | string \| null | optional, `null` | none |
| `limit` | integer \| null | optional, `null` | 1 ≤ limit ≤ `QUERY_MAX_RESULT_ROWS` |
| `tab_id` | string \| null | optional, `null` | 1..128 chars |

**`CellUpdateRequest`** (`models/query.py:120-125`)

| Field | JSON type | Required/default | Constraints |
|-------|-----------|------------------|-------------|
| `database` | string | required | none (empty → identifier error later) |
| `table` | string | required | none |
| `primary_key` | object (`string → any`) | required | JSON object, not null |
| `column` | string | required | none |
| `new_value` | any | required | may be JSON null; object/array/string/number/bool all accepted |

**`RowUpdateRequest`** (`models/query.py:149-153`)

| Field | JSON type | Required/default | Constraints |
|-------|-----------|------------------|-------------|
| `database` | string | required | none |
| `table` | string | required | none |
| `primary_key` | object | required | JSON object |
| `updates` | object | required | JSON object; may be empty at validation |

**`RowInsertRequest`** (`models/query.py:135-139`)

| Field | JSON type | Required/default | Constraints |
|-------|-----------|------------------|-------------|
| `database` | string | required | none |
| `table` | string | required | none |
| `values` | object | required | JSON object; may be empty |

**`RowDeleteRequest`** (`models/query.py:163-175`)

| Field | JSON type | Required/default | Constraints |
|-------|-----------|------------------|-------------|
| `database` | string | required | none |
| `table` | string | required | none |
| `primary_keys` | array[object] | required | max 10,000; each element object |

### 8.2 Responses

**`QueryTimings`** (`models/query.py:29-36`)

| Field | JSON type | Required/default | Notes |
|-------|-----------|------------------|-------|
| `pool_wait_ms` | number | default 0 | serialized `0.0` |
| `setup_ms` | number | default 0 | |
| `execute_ms` | number | default 0 | |
| `fetch_ms` | number | default 0 | |
| `value_serialize_ms` | number | default 0 | |
| `total_ms` | number | default 0 | |
| `metadata_ms` | number \| null | default `null` | server never sets it |

**`QueryResult`** (`models/query.py:39-49`)

| Field | JSON type | Required/default | Notes |
|-------|-----------|------------------|-------|
| `columns` | array[string] | required | names only; duplicates preserved |
| `rows` | array[array[any]] | required | serialized values |
| `row_count` | integer | required | retained rows for SELECT; driver rowcount for DML |
| `exec_time_ms` | number | required | total ms for `/query`; per-statement cumulative time for sequential result sets; 2-decimal rounded |
| `error` | string \| null | default `null` | |
| `affected_rows` | integer \| null | default `null` | DML only |
| `insert_id` | integer \| null | default `null` | DML only, normally 0 |
| `truncated` | boolean | default `false` | never true for `/query`; set by sequential |
| `execution_id` | string \| null | default `null` | echo of request id; composite for sequential |
| `timings` | `QueryTimings` \| null | default `null` | present for `/query`, null for sequential |

**`ScriptQueryError`** (`models/query.py:61-66`): all five fields are required
strings: `code`, `problem`, `cause`, `fix`, `docs_url`.

**`ScriptQueryResult`** (`models/query.py:69-78`)

| Field | JSON type | Required/default |
|-------|-----------|------------------|
| `ok` | boolean | required |
| `execution_id` | string | required |
| `statements_executed` | integer | required |
| `affected_rows` | integer | required |
| `exec_time_ms` | number | required |
| `failed_statement_index` | integer \| null | default `null` |
| `failed_statement_preview` | string \| null | default `null` |
| `rolled_back` | boolean | default `false` |
| `error` | `ScriptQueryError` \| null | default `null` |

**`SequentialScriptResultSet`** (`models/query.py:93-97`): required
`statement_index` integer, `result_set_index` integer, `sql` string, `result`
`QueryResult`.

**`SequentialScriptResult`** (`models/query.py:100-108`)

| Field | JSON type | Required/default |
|-------|-----------|------------------|
| `ok` | boolean | required |
| `execution_id` | string | required |
| `statement_count` | integer | required |
| `statements_executed` | integer | required |
| `exec_time_ms` | number | required |
| `failed_statement_index` | integer \| null | default `null` |
| `error` | string \| null | default `null` |
| `result_sets` | array[`SequentialScriptResultSet`] | default `[]` |

**`ScriptQueryValidationResult`** (`models/query.py:111-117`)

| Field | JSON type | Required/default |
|-------|-----------|------------------|
| `ok` | boolean | required |
| `statement_count` | integer | required |
| `operation_counts` | object (`string → integer`) | required; `{}` on early errors, otherwise contains `INSERT`, `UPDATE`, `DELETE` (zeros included) |
| `rejected_statement_index` | integer \| null | default `null` |
| `rejected_statement_preview` | string \| null | default `null` |
| `error` | `ScriptQueryError` \| null | default `null` |

**`CellUpdateResult`** (`models/query.py:128-132`): required `ok` boolean,
`affected_rows` integer, `sql_executed` string; `error` string \| null default
null.

**`RowInsertResult`** (`models/query.py:141-146`)

| Field | JSON type | Required/default |
|-------|-----------|------------------|
| `ok` | boolean | required |
| `insert_id` | integer \| null | default `null` |
| `affected_rows` | integer | default 0 |
| `sql_executed` | string | default `""` |
| `error` | string \| null | default `null` |

**`RowUpdateResult`** (`models/query.py:156-160`) and **`RowDeleteResult`**
(`models/query.py:178-182`): required `ok` boolean, `affected_rows` integer,
`sql_executed` string; `error` string \| null default null.

**`QueryKillResult`** (`models/query.py:185-189`): `ok` boolean required;
`error` string \| null default null, but the kill endpoints serialize with
`exclude_unset`, so the key is absent on success.

---

## 9. Scope, acting identity, and presence

### 9.1 Session fields used

`SessionRead` exposes `default_db`, `query_limit`, `selected_databases`,
`managed_selected_databases`, `managed` (`lagun/models/session.py:34-49`). The
query layer uses:

- `default_db` — fallback current database for `/query`, `/query/script*`;
  passed to the pool at creation.
- `query_limit` — default row limit when the request omits `limit` (the session
  creation default is 100, `lagun/models/session.py:17`).
- `selected_databases` / `managed_selected_databases` / `managed` — scope, via
  `effective_scope`.
- `name`, `host`, `port` only for admin display/pool metadata, not query logic.

### 9.2 Effective scope (`lagun/api/scope.py:39-57`)

- `ceiling = managed_selected_databases` if `session.managed`, else empty.
- `chosen = selected_databases` (for a managed session the store has already
  replaced this with the acting user's per-user narrowing; see
  `lagun/db/session_store.py:272-285` and the middleware installing the acting
  username at `lagun/main.py:209-220`).
- If the ceiling is empty: return `chosen` if non-empty, else `None`
  (unrestricted).
- If the ceiling is non-empty: return `chosen ∩ ceiling` when `chosen` is
  non-empty, else the ceiling. The intersection may be empty, which denies every
  named database (not unrestricted); a statement with no database reference and
  no current DB can still run, because `require_db_scope` returns early for a
  null/empty database.
- `require_db_scope(session, db)` returns immediately for a falsey `db`;
  otherwise 403 unless `db` is an exact member of the effective set. There is
  no case folding and no system-schema exemption here.

### 9.3 Per-endpoint scope rules

| Endpoint | Initial checks | Raw-statement checks |
|----------|----------------|----------------------|
| `/query` | only if `req.database` truthy **or** the statement does not name its own schema → `require_db_scope(effective_db)` | `_require_statement_scope` with `current_db = effective_db`; exempts information_schema/performance_schema/sys for *reads/references*, but target writes still call `require_db_scope` directly |
| `/query/script/validate` | **unconditional** `require_db_scope(req.database or default_db)` | per-statement `_script_scope_error` (target schema vs scope, no exemptions) |
| `/query/script` | same as validate | same as validate |
| `/query/script/sequential` | only if `req.database` truthy → `require_db_scope(req.database)` | per statement: `if req.database or not statement_names_its_own_schema: require_db_scope(current_database)`; then `_require_statement_scope`; `USE` updates `current_database` in order |
| cell/row-update/row-insert/rows | `require_db_scope(req.database)` (required field) | none; table is fully qualified from the request |

Differences are contractual:

- `/query` with a fully qualified statement and an out-of-scope `default_db`
  is allowed: the default is skipped because the statement names its own
  schema, then every referenced schema is checked. `SELECT 1` with an
  out-of-scope default is 403.
- `/query/script` and `/validate` reject an out-of-scope `default_db` even for
  fully qualified statements.
- Sequential is like `/query` for the default (qualified statements skip it),
  but unlike `/query` it applies scope checks to every statement up front and
  treats violations as HTTP 403 rather than in-band errors.
- `CALL` on a scoped session is 403 on both `/query` and sequential because it
  is write-like and fail-closed; on an unrestricted session it is allowed.

### 9.4 Acting username

`request_username(request)` (`lagun/auth.py:15-22`) returns `None` when
`LAGUN_LDAP_CONFIG` is unset, and otherwise requires `request.state.user` to be
a non-empty string (401 otherwise). Query.py calls it:

- `/query` at entry (owner of the execution);
- both normal kill endpoints (owner filter);
- `/query/script` and `/query/script/sequential` when registering display
  details (after validation/scope/active checks);
- `/query/script/{id}` kill (owner check).

Cell-update, row-update, row-insert and rows-delete never call it; they only use
the session's resolved scope.

### 9.5 Presence

`query.py` does not import or read `lagun/api/presence.py`. There is no presence
TTL, heartbeat, or tab-presence interaction in any query endpoint. `tab_id` is
accepted solely to label the execution in the admin active-query view; it is
not validated against presence, not used for cancellation, and disappears from
the registry when the execution finishes. Presence is an independent endpoint
family.

---

## 10. Configuration constants

| Variable | Default | Parse/effect | Used by |
|----------|---------|--------------|---------|
| `LAGUN_QUERY_MAX_RUNTIME_SECONDS` | `30` (float) | `float(os.getenv(...))`; invalid value crashes startup; deadline uses `max(0.1, value)` | `/query`, cell/update/insert, row delete |
| `LAGUN_QUERY_MAX_RESULT_ROWS` | `1_000_000` | `int`, invalid → default, then `max(1, value)` (`limits.py:8-19`); request model max and limit cap | `/query`, sequential |
| `LAGUN_BULK_MAX_STATEMENTS` | `3000` | `int`, no fallback | transactional/sequential |
| `LAGUN_BULK_MAX_BODY_BYTES` | `2 * 1024 * 1024` | `int`, no fallback; checks the `sql` string only | transactional `sql`, sequential `sql` |
| `LAGUN_BULK_MAX_STATEMENT_BYTES` | `64 * 1024` | `int`, no fallback; per statement after split/trim | transactional validation |
| `LAGUN_BULK_LOCK_WAIT_TIMEOUT_SECONDS` | `5` | `int`; `SET SESSION innodb_lock_wait_timeout` | transactional script |
| `LAGUN_BULK_MAX_RUNTIME_SECONDS` | `120` | `int`; bulk elapsed checks and sequential outer timeout | both scripts |
| `LAGUN_IMPORT_MAX_STATEMENT_BYTES` | `64 * 1024 * 1024` | `int`; splitter per-statement limit | both script parsers (despite the name) |
| `LAGUN_DB_POOL_MAX_SIZE` | `10` | int, min 1 | pool |
| `LAGUN_DB_GLOBAL_CONNECTION_LIMIT` | `100` | int, min 1 | pool |
| `LAGUN_DB_ACQUIRE_TIMEOUT_SECONDS` | `10` | float, min 0.1 → 503 | pool |
| `LAGUN_DB_POOL_IDLE_SECONDS` | `900` | float, min 1 | pool reaper |
| `LAGUN_DB_POOL_REAP_INTERVAL_SECONDS` | `60` | float, min 1 | pool reaper |
| `LAGUN_DB_POOL_CLOSE_GRACE_SECONDS` | `5` | float, min 0.1 | pool shutdown |
| `LAGUN_LDAP_CONFIG` | unset | presence of this env enables LDAP identity | auth |
| `LAGUN_ADMIN_USERS` | empty | comma list, lowercased | admin |

Other environment variables are out of scope.

---

## 11. Exact error catalogue

### 11.1 Script error codes

`docs_url = "/docs/bulk-execution#" + code.lower().replace("_", "-")`
(`query.py:140-147`).

| Code | Trigger | `problem` | `cause` | `fix` |
|------|---------|-----------|---------|-------|
| `INVALID_REQUEST` | exactly one of non-empty `sql` / `statements` is required, but both or neither are present | `Provide exactly one script input.` | `The request must include either sql or statements.` | `Send pasted SQL in the sql field.` |
| `BODY_TOO_LARGE` | `sql` UTF-8 length > body limit | `Large write script is too large.` | `The submitted SQL body exceeds the server byte limit.` | `Split the script into smaller batches.` |
| `PARSE_ERROR` | splitter raises | `The SQL script could not be parsed.` | `str(SqlScriptError)` | `Fix the quoted string, comment, delimiter, or statement size and retry.` |
| `EMPTY_SCRIPT` | no statements | `No SQL statements were found.` | `The submitted script is empty.` | `Add INSERT, UPDATE, or DELETE statements.` |
| `TOO_MANY_STATEMENTS` | count > max | `Large write script is over the {N} statement limit.` | `The script contains {count} statements.` | `Split the script into smaller batches.` |
| `STATEMENT_TOO_LARGE` | statement bytes > per-statement limit | `A statement is too large for large write script execution.` | `Statement {idx+1} exceeds the per-statement byte limit.` | `Split or shrink this statement.` |
| `UNSUPPORTED_STATEMENT` (kind) | kind not I/U/D | `Large write scripts only accept INSERT, UPDATE, and DELETE.` | `Statement {idx+1} starts with {kind or 'unknown SQL'}.` | `Run mixed scripts with the normal query path or remove unsupported statements.` |
| `UNSUPPORTED_INSERT` | INSERT without `VALUES` | `Large write scripts only accept INSERT ... VALUES.` | `Statement {idx+1} is not an INSERT ... VALUES form.` | `Rewrite it as INSERT ... VALUES or run it normally.` |
| `UNSUPPORTED_STATEMENT` (form) | `/*!` or forbidden keyword/ON DUPLICATE | `This write form is not eligible for large write script execution.` | `Statement {idx+1} uses SQL outside the supported write grammar.` | `Use simple INSERT VALUES, UPDATE ... WHERE, or DELETE ... WHERE statements.` |
| `UNSUPPORTED_STATEMENT` (target) | `target_table` is None | `Large write scripts only accept simple single-table writes.` | `Statement {idx+1} target table could not be parsed unambiguously.` | `Use simple INSERT INTO table, UPDATE table SET, or DELETE FROM table WHERE forms.` |
| `MISSING_WHERE` | UPDATE/DELETE without any `WHERE` word in the comment/literal-stripped text | `{kind} statements need WHERE in large write scripts.` | `Statement {idx+1} has no detectable WHERE clause.` | `Add a WHERE clause or run the statement manually.` |
| `NO_DATABASE_SELECTED` | unqualified target and no current DB | `Large write scripts need a selected database.` | `Unqualified table names cannot be checked without a current database.` | `Select a database or qualify each table as database.table.` |
| `NONTRANSACTIONAL_TABLE` | target engine in the six-name set | `Large write scripts cannot guarantee rollback for this table.` | `Statement {idx+1} targets {database}.{table}, which uses the non-transactional {engine.lower()} engine.` | `Convert the table to InnoDB or run this script manually after accepting that rollback is not guaranteed.` |
| `OUT_OF_SCOPE_DATABASE` | target schema not in effective scope | `Large write script targets a database this connection cannot use.` | `Statement {idx+1} targets {resolved}, which is outside this connection's allowed databases.` | `Remove the statement, or ask an administrator to extend this connection's allowed databases.` |
| `BULK_ALREADY_RUNNING` | session already has an active script | `A large write script is already active for this session.` | `Only one large write script may run per session.` | `Wait for the active run to finish or cancel it.` |
| `MAX_RUNTIME_EXCEEDED` | TimeoutError in transactional execution | `Large write script exceeded the max runtime and was rolled back.` | `Statement {(failed_idx or 0)+1} failed: {exc}` | `Split the script into smaller batches or raise LAGUN_BULK_MAX_RUNTIME_SECONDS.` |
| `LOCK_WAIT_TIMEOUT` | errno 1205 or message contains "lock wait timeout" | `Large write script could not finish because a row was locked.` | same `Statement ... failed: {exc}` form | `Try again later, reduce the script, or run during a quieter window.` |
| `SCRIPT_EXECUTION_FAILED` | any other execution error | `Large write script failed and was rolled back.` | same form | `Fix the failing statement and run the script again.` |

`{N}`/`{count}`/`{idx+1}` are decimal. `failed_idx` is zero-based; `(None or 0)+1`
is 1, so a setup failure reports `Statement 1 failed: ...`.

### 11.2 Sequential plain error strings

| Trigger | Exact `error` |
|---------|---------------|
| `sql` body > limit | `The submitted SQL script exceeds the server byte limit.` |
| statement count > max | `The SQL script exceeds the {N} statement limit.` |
| no statements | `No SQL statements were found.` |
| splitter error | `str(SqlScriptError)` (e.g. `unterminated quoted value starting on line 3`, `DELIMITER directive requires a non-whitespace terminator`) |
| script already active | `A script is already running for this session.` |
| deadline | `Script exceeded the {N}-second execution limit. Earlier statement effects may already be committed.` |
| cancelled | `Script cancelled. Earlier statement effects may already be committed.` |
| other failure | `{str(exc)}. Earlier statement effects may already be committed.` |
| dirty transaction at end | `The script ended with a transaction open or autocommit off, so its uncommitted statements were rolled back. Add COMMIT or leave autocommit on.` |

If `str(exc)` already ends with a period, the concatenation still adds another
period and space (the code does not normalise punctuation).

### 11.3 Row-write strings

| Trigger | Exact text |
|---------|------------|
| missing key columns | `The row key must include {cols} to target exactly one row.` |
| NULL in a discovered key | `A NULL row-key value cannot identify exactly one row.` |
| empty key on keyless table | `A row key is required to target a row.` |
| empty `updates` | `No changes were supplied.` |
| invalid identifier | `Invalid identifier: {repr(name)}` from `quote_ident` |
| row-delete timeout | `Delete exceeded the {N}-second limit and was rolled back.` |
| other DB error | driver message via `str(exc)` |

### 11.4 Query strings

| Trigger | Exact text |
|---------|------------|
| cancellation flag observed | `Query cancelled` |
| deadline | `Query exceeded the {N}-second execution limit` (`:g`) |
| dirty connection after statement | `Lagun reset the shared connection because this statement left a transaction open or autocommit off, so the change cannot be committed from this tab. Run the transaction and its writes as one script.` |
| other | driver message via `str(exc)` |

---

## 12. Traps for the Rust rewrite

1. **The row cap is not a cap on fetched rows in `/query`.** It only controls
   textual LIMIT injection. A user-supplied `LIMIT`, a statement with no
   limit grammar (`SHOW`, `DESC`, `EXPLAIN`, `CALL`), a top-level `INTO`, or a
   trailing unterminated line comment can return more/arbitrarily many rows.
   `truncated` is always false on `/query`.
2. **LIMIT injection is textual, not AST-based.** `SELECT ... FOR UPDATE` gets
   the limit inserted before the lock clause; a comment after the lock clause
   produces invalid SQL; a trailing `--`/`#` comment can swallow the appended
   limit.
3. **Trailing-semicolon stripping is one `rstrip(";")` pass.** `SELECT 1; ;`
   leaves one semicolon and fails as a multi-statement query; `SELECT 1;;;`
   works. Multi-statement mode is disabled on the connection.
4. **`/query` returns only the first result set** of a multi-result `CALL`.
   Sequential returns all sets and drains them.
5. **Column metadata is name-only.** Do not add type/nullability/flags fields;
   do preserve duplicate names and empty names in order.
6. **Large-integer handling applies only to cell values.** Values with
   `abs(v) > 9_007_199_254_740_991` become decimal strings; exactly the
   boundary stays a number. `insert_id` and `affected_rows` are always JSON
   numbers and can lose precision in the browser.
7. **Value formatting:** `DECIMAL` is a string (scale preserved); `TIME` is
   MySQL text with six fractional digits when nonzero; `JSON` columns are text,
   not parsed; `BIT` is `0x...`; zero dates stay raw strings; `DATETIME`
   microseconds are six digits only when nonzero.
8. **NaN/Infinity must fail the response** (Starlette uses
   `allow_nan=False`); don't silently emit `NaN` as invalid JSON.
9. **Boolean cells:** PyMySQL returns ints for TINYINT(1). If the Rust driver
   yields bools, serialize 0/1 to match the Python contract, not `true`/`false`.
10. **Case sensitivity is inconsistent by design:** row-key presence checks
    lowercase names; binary-data-type lookup is case-sensitive; scope
    membership is case-sensitive except the three exempt system schemas are
    compared lowercase; engine names are uppercased. Do not normalise all
    identifiers globally.
11. **`effective_scope` empty is not unrestricted.** A non-empty managed
    ceiling intersected with a non-empty user list can produce an empty set,
    which denies every *named* database. Only a falsey ceiling plus a falsey
    chosen list means unrestricted. A schema-less statement with no current DB
    can still pass because `require_db_scope` ignores falsey names.
12. **Scope rules differ by endpoint.** `/query` skips the default-DB check for
    fully schema-qualified statements; `/query/script` and `/validate` do not;
    sequential checks every statement up front and uses HTTP 403 instead of
    in-band script errors. `CALL` is fail-closed (403) on scoped sessions.
13. **Row writes are autocommitted single statements** (except the batched
    delete, which explicitly begins a transaction). The `commit()` after a
    single UPDATE/INSERT is a no-op on an autocommit connection; a timeout
    cannot roll back a statement that already completed. Row-delete is atomic
    across the key list.
14. **Cell/update/insert timeouts return `error: ""`**, not a deadline message.
    Row delete has the special "Delete exceeded..." text.
15. **Keyless edits use `LIMIT 1`.** They match every supplied column by
    equality/`IS NULL`; duplicate rows mean an arbitrary one changes. A table
    with only a nullable unique index is treated as keyless. A NULL value in a
    discovered key is refused; a NULL value in a keyless key is allowed.
16. **Row-write SQL order follows JSON object insertion order** (updates, SET
    columns, WHERE columns). `serde_json`'s default map orders keys and would
    break `test_row_insert`'s expected `name, age` order and display SQL; use an
    order-preserving map (`indexmap`) or retain the raw order.
17. **Row-write display SQL is not the executed SQL.** Values are escaped for
    display (`CONVERT(0x... USING utf8mb4)` for backslash/NUL/0x1a strings;
    `0x...` for bytes; `NULL`; `1/0` for bool) while execution uses bound
    parameters. `%s` inside a value must not be treated as a placeholder.
18. **`quote_ident` rejects empty/NUL** with `Invalid identifier: {repr}`; empty
    `database`/`table`/`column` values fail the row write (after the session is
    resolved and scope check returns for the falsey database).
19. **Bulk validation's raw `"/*!"` check is not comment-aware.** An INSERT
    whose string value contains `/*!` is rejected. The other keyword checks are
    comment/literal-aware.
20. **Bulk target patterns require whitespace/end after the table name.**
    `INSERT INTO t(...)` does not resolve and is rejected by bulk validation,
    although MySQL accepts it.
21. **The bulk body limit only measures the `sql` string.** The `statements`
    array path has no total size limit (only 3000 × 64 KiB). JSON escaping is
    not counted.
22. **The sequential splitter's per-statement limit is
    `LAGUN_IMPORT_MAX_STATEMENT_BYTES` (64 MiB), not the bulk 64 KiB.** The
    overall 2 MiB SQL check usually dominates, but the two endpoints differ.
23. **`DELIMITER` handling is sequential-only.** `split_sql_script` uses
    `mysql_delimiter=False`, so the transactional path treats `DELIMITER` as
    SQL and rejects it. Sequential recognises directives only before SQL
    content on the current statement; a malformed line is a parse error, not a
    statement.
24. **Script error codes are not all backend codes.** The SPA synthesises
    `CANCELLED_ROLLED_BACK` and `OUTCOME_UNKNOWN` on fetch abort/transport
    failure (`frontend/src/components/editor/TabContent.tsx:900-925`); the
    Python backend never emits them. A cancelled transactional script usually
    comes back as `SCRIPT_EXECUTION_FAILED`/`LOCK_WAIT_TIMEOUT`.
25. **Many failures are HTTP 200 with `ok:false` or `error`.** Query SQL errors,
    bulk validation/execution, row writes and kill failures are in-band. Only
    auth/session/scope/request-validation/pool errors are HTTP status errors.
    `validate` does not wrap unexpected DB errors and can return 500.
26. **Kill endpoints swallow HTTPExceptions** from the kill connection lookup
    into `{"ok": false, "error": "404: ..."}` with status 200. They also do not
    look up the session at all when there is nothing to kill.
27. **Kill authorization differs:** normal kill-by-id returns `ok:true` for
    someone else's/nonexistent id; script kill returns `ok:false, "No active
    large write script"`. Session-wide normal kill filters by owner; script
    kill checks the details owner.
28. **A queued transactional bulk script cannot be cancelled:**
    `kill script` returns `"Large write script is starting"` because there is
    no task stored for that endpoint. A queued sequential script is cancelled
    via `task.cancel()`.
29. **`execution_id` can be empty for `ScriptQueryRequest` but not for
    `QueryRequest`/`SequentialScriptRequest`.** The bulk endpoints allow any
    string, including very long ids; sequential/query enforce 1..128 and the
    character pattern.
30. **`mode` is a required-const default that is never read.** Only
    `"transaction"` validates; absent defaults to it; null/other is 422.
31. **Python rounding and formatting:** `exec_time_ms`/timings use
    `round(..., 2)` (banker's rounding on ties); timeout text for `/query` uses
    `:g` (six significant digits, exponent for large), while sequential uses
    plain stringification of the configured value. Match the produced text, not
    a generic `{:.2}` or `{}` format. JSON floats use Python's shortest
    round-trip spelling; Rust's `serde_json`/ryu can spell an exponent
    differently (`1e+20` vs `1e20`). The JSON value is equivalent, but byte-level
    golden tests would differ.
32. **`restore_connection_state` only resets transaction/autocommit.** A raw
    `USE` or `SET SESSION` can persist on the pooled connection; the next
    `/query` re-runs `USE effective_db` only when `effective_db` is truthy.
    Sequential always closes its connection, so its settings never leak.
33. **`QueryTimings.metadata_ms` must be `null` server-side.** The grid
    frontend fills it in client-side for table loads.
34. **GZip applies above 1 KiB.** Do not treat compressed bytes as a different
    contract; tests check `Content-Encoding: gzip` for a large SELECT.
35. **Empty SQL and comment-only SQL are executed, not short-circuited.**
    `/query` sends `""`/comments to MySQL and returns the server error in
    `error`; it does not return success with zero rows. The bulk endpoints have
    explicit empty-script errors.
