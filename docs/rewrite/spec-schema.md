# Schema browsing and table DDL — behavioral specification

**Baseline:** `lagun` Python checkout, commit `4e7aced83f411d6ae74aa1facf403ced4824f5c0` (2026-12-05, release 0.3.3). All `file:line` citations below are for that tree.

**Scope:** the schema-browser endpoints in `lagun/api/schema.py`, the DDL/table endpoints in `lagun/api/table_ops.py`, their Pydantic models in `lagun/models/schema.py`, and the shared helpers they call in `lagun/db/utils.py`, `lagun/db/row_key.py`, `lagun/api/scope.py`, `lagun/db/pool.py`, `lagun/db/session_store.py`, and `lagun/main.py`. Query execution, row writes, import/export, connection CRUD and LDAP policy are out of scope except where they define an error shape used here. Neither `schema.py` nor `table_ops.py` imports `lagun/api/sql_analysis.py`; their SQL is built directly from the constants and helpers cited below.

**Contract rule:** the React SPA is unchanged. Every status code, JSON field name/type, null, array order, and SQL string in a response is part of the contract. "Exact" below means byte-for-byte for generated SQL, including spaces and newlines.

---

## 1. Shared request pipeline

### 1.1 Mounting and middleware

- All routers are included under `/api/v1` (`lagun/main.py:442-446`); schema routes themselves have no extra prefix (`lagun/api/schema.py:17`, `lagun/api/table_ops.py:31`). Example: `GET /api/v1/sessions/{session_id}/databases/{db}/tables`.
- Responses are ordinary FastAPI JSON. GZip is enabled for bodies at least 1024 bytes (`lagun/main.py:119`); decompressed bodies are the contract.
- State-changing requests (`POST`, `PUT`, `PATCH`, `DELETE` under `/api/`) pass through a cross-site-write filter (`lagun/main.py:347-392`). A request with no `Origin` header is allowed (CLI/server callers); `Sec-Fetch-Site` is authoritative when present; a `same-site` request with a foreign `Origin` is rejected. Rejection is `403` with `{"detail":"Cross-origin request rejected"}` (`lagun/main.py:368-391`). A Rust port must keep this for SPA writes.
- In LDAP mode, the middleware checks session ownership before the handler runs; an inaccessible or missing session returns `404 {"detail":"Session not found"}` (`lagun/main.py:209-279`, especially `254-261`). In normal local mode there is no authentication at this layer.
- The shared pool connects with `charset="utf8mb4"`, `autocommit=True`, `local_infile=False`, multi-statements disabled, and `db=session.default_db or ""` (`lagun/db/pool.py:260-279`). An unknown saved `default_db` therefore fails the first acquire (`502`) before any schema query runs; the endpoints themselves never issue `USE`.

### 1.2 Validation and error precedence

FastAPI/Pydantic validate path parameters, query parameters, and the JSON body **before** calling the handler. This is observable: a `POST .../tables` with a body missing `columns[*].type` returns `422` even when the session id does not exist. Only after validation does the handler run its own checks.

Order for these routes:

1. **Route existence.** Unknown paths fall through to the SPA catch-all, which returns `404 {"detail":"Not found"}` for `api/...` (`lagun/main.py:603-606`).
2. **LDAP ownership**, if LDAP is enabled: `404 {"detail":"Session not found"}` before validation (`lagun/main.py:254-261`).
3. **FastAPI/Pydantic validation**: `422` with a `detail` array (see §1.3). This can beat the handler's `404`/`403` in local mode.
4. **Session lookup** in the handler: `404 {"detail":"Session not found"}` (`lagun/api/schema.py:26,80,94,105,149,164,197,221`; `lagun/api/table_ops.py:50-52`).
5. **Database scope check**: `403` with the scope message (§1.3). Batch table listing checks every requested database in request order (`lagun/api/schema.py:84-85`).
6. **Pool acquisition**: `502`/`503`/`403` from the pool/network layer (§1.3).
7. **Identifier quoting and value validation**: `quote_ident`, `validate_*`, `escape_string_literal` raise `ValueError`; **there is no exception handler for `ValueError`**, so this becomes a `500` (§1.3).
8. **SQL execution**: driver errors (unknown table, syntax error, permission denied, duplicate key, lock timeout, …) are also uncaught and become `500` (§1.3). DDL failures are *not* returned as `{"ok": false}`.

Two deliberate exceptions to the order:

- `POST .../primary-key` with an empty `columns` list returns `400` **before** the session lookup/pool (`lagun/api/table_ops.py:244-246`). Pydantic still rejects a missing/non-list `columns` first with `422`.
- The batch tables endpoint computes/deduplicates its list, then returns a manual `422 {"detail":"No databases requested"}` **after** the session lookup but before scope checks (`lagun/api/schema.py:78-83`).

### 1.3 Error shapes

| Status | Trigger | Body / headers |
|---|---|---|
| `400` | `POST .../primary-key` with `{"columns":[]}` | `{"detail":"At least one column is required for primary key"}` (`lagun/api/table_ops.py:244-246`) |
| `403` | Database outside session scope | `{"detail":"Database '<db>' is not in this connection's allowed databases."}` — `<db>` interpolated raw, single quotes, apostrophe in `connection's` (`lagun/api/scope.py:36,83`) |
| `403` | Cross-site write | `{"detail":"Cross-origin request rejected"}` (`lagun/main.py:368-391`) |
| `403` | Host outside `LAGUN_ALLOWED_DB_HOSTS` | `{"detail": "<HostNotAllowedError text>"}` (`lagun/main.py:305-307`) |
| `404` | Missing session / LDAP-inaccessible session | `{"detail":"Session not found"}` (`lagun/api/schema.py:26`; `lagun/main.py:260`) |
| `422` | FastAPI body/query/path validation | `{"detail":[{"type":...,"loc":[...],"msg":...,"input":...}, ...]}`. FastAPI 0.115.14/Pydantic 2.12.5 add `input`, and sometimes `ctx`, beyond the OpenAPI `ValidationError` shape (`pyproject.toml:38,45`). Example observed: `{"detail":[{"type":"missing","loc":["body","columns",0,"type"],"msg":"Field required","input":{"name":"c"}}]}`. |
| `422` | Batch list empty after blank filtering | `{"detail":"No databases requested"}` (`lagun/api/schema.py:83`) |
| `502` | Could not open/acquire a database connection | `{"detail":"Could not connect to {host}:{port} as {username} for '{session_name}': {cause}"}` (`lagun/db/pool.py:45-47,282-290`; handler `lagun/main.py:282-286`) |
| `503` | Pool capacity wait exceeded | `{"detail":"Database is busy. Try again after active queries finish."}` plus `Retry-After: 1` (`lagun/db/pool.py:101-108`; handler `lagun/main.py:289-295`) |
| `500` | Credential decryption failure | `{"detail":"<CredentialDecryptError text>"}` (`lagun/main.py:298-302`) — the only JSON `500` here |
| `500` | `ValueError` from quoting/validation, Pydantic response-model failure, or any PyMySQL execution error | **Plain text** `Internal Server Error`, content type `text/plain; charset=utf-8`, no JSON detail. Only the four handlers in `lagun/main.py:282-307` are registered; none catches these. |
| `500` | Driver error during DDL/ANALYZE/SHOW | Same plain-text `500`; DDL failures are not converted to a JSON result. |

The SPA's `errorMessageFromBody` treats a non-JSON 5xx body as a proxy/crash failure and shows `HTTP 500 Internal Server Error` rather than a DB message (`frontend/src/api/client.ts:49-66`). Returning a JSON `detail` on these `500`s would change what users see.

### 1.4 Session scope semantics

Scope lives in `lagun/api/scope.py`; these endpoints use `require_db_scope` and `filter_databases`, not `clamp_to_ceiling`.

```text
ceiling = managed ? set(session.managed_selected_databases or []) : {}
chosen  = set(session.selected_databases or [])

effective_scope =
    if ceiling is empty:  chosen if chosen non-empty else None   # unrestricted
    else:                 (chosen & ceiling) if chosen non-empty else ceiling
```

(`lagun/api/scope.py:39-57`; module docstring `1-28`.)

- `None` means unrestricted. An empty `frozenset` is possible for a managed session when the user's non-empty narrowing has an empty intersection with the admin ceiling; then nothing is allowed. `filter_databases` returns `[]`, and every `require_db_scope` call returns `403`.
- Membership is **exact, case-sensitive** Python string membership (`lagun/api/scope.py:82,91`). It does not consult the server's case rules.
- `require_db_scope(session, db)` returns immediately for a falsy `db` (`lagun/api/scope.py:79-80`). Route `{db}` segments are non-empty, and the batch endpoint drops blanks before checking, so this is not a reachable bypass here.
- `filter_databases` preserves the input order and does not deduplicate (`lagun/api/scope.py:86-91`).

---

## 2. Schema endpoints

All schema endpoints are `GET`; successful responses are `200`. Every one starts with `get_session(session_id)` and returns `404` if the session was deleted (`lagun/db/session_store.py:525-535`). Database-scoped endpoints then call `require_db_scope` before acquiring a pool.

### 2.0 Summary

| # | Method | Path | Success body | SQL source |
|---|---|---|---|---|
| 1 | GET | `/sessions/{session_id}/databases` | `string[]` | `SHOW DATABASES` (`schema.py:30`) |
| 2 | GET | `/sessions/{session_id}/tables?databases=…` | `{ [schema: string]: TableInfo[] }` | `information_schema.TABLES` (`schema.py:44-51`) |
| 3 | GET | `/sessions/{session_id}/databases/{db}/tables` | `TableInfo[]` | same helper (`schema.py:97-98`) |
| 4 | GET | `/sessions/{session_id}/databases/{db}/tables/{table}/columns` | `ColumnInfo[]` | `information_schema.COLUMNS` (`schema.py:110-118`) |
| 5 | GET | `/sessions/{session_id}/databases/{db}/tables/{table}/row-key` | `RowKeyInfo` | `information_schema.STATISTICS` via `select_row_key` (`schema.py:154`; `row_key.py:21-28`) |
| 6 | GET | `/sessions/{session_id}/databases/{db}/tables/{table}/indexes` | `IndexInfo[]` | `information_schema.STATISTICS` (`schema.py:169-175`) |
| 7 | GET | `/sessions/{session_id}/databases/{db}/functions` | `string[]` | `information_schema.ROUTINES` (`schema.py:202-208`) |
| 8 | GET | `/sessions/{session_id}/databases/{db}/tables/{table}/create_sql` | `{"create_sql": string}` | `SHOW CREATE TABLE` (`schema.py:226-230`) |

### 2.1 `GET /sessions/{session_id}/databases` — list databases

Handler `list_databases` (`lagun/api/schema.py:22-36`).

- No query parameters or body.
- Executes exactly `SHOW DATABASES` (`schema.py:30`), fetches all rows. The server itself privilege-filters this list; the app does not use `information_schema.SCHEMATA`.
- Filters out system schemas **before** scope filtering:

  ```python
  [r[0] for r in rows if r[0].lower() not in SYSTEM_DBS]
  ```

  `SYSTEM_DBS = frozenset({"information_schema", "performance_schema", "sys", "mysql"})` (`lagun/db/utils.py:7`). The comparison lowercases the returned name, so `MYSQL` is excluded too. No other schema (`ndbinfo`, `innodb`, etc.) is excluded.
- Then `filter_databases` applies the session scope (§1.4). A scoped session sees only the intersection; an unrestricted session sees the whole non-system list.
- Response is `string[]`, in the order returned by `SHOW DATABASES`, preserved by the comprehension/filter. There is no sort and no deduplication in the app. (`SHOW DATABASES` normally returns sorted names, but do not rely on that as an app guarantee.)
- System schemas are hidden from this listing only. They remain reachable by exact name through the table/function endpoints when scope allows; e.g. an unrestricted session may call `/databases/mysql/tables` or `/databases/information_schema/tables`.
- `404` missing session; `502`/`503` if the pool cannot be acquired; `500` for `SHOW DATABASES` driver failure. A `200 []` is valid when scope hides everything.

### 2.2 `GET /sessions/{session_id}/tables` — batch table metadata

Handler `list_tables_for_databases` (`lagun/api/schema.py:68-87`), helper `_fetch_tables` (`39-65`).

**Request.** Query parameter `databases`, a list of strings, required, `min_length=1`, `max_length=256` (`schema.py:19,71`). The wire form is repeated keys, not a comma-separated value:

```text
?databases=app&databases=analytics
```

The frontend uses `URLSearchParams.append` for each name (`frontend/src/api/client.ts:227-233`). FastAPI parses repeated plain keys into a list; a single `databases=app,analytics` is one string, and `databases[]=app` is not recognized as this parameter. Missing, zero-item, or 257-item lists are rejected by FastAPI with `422` before the handler runs (`schema.py:71`; test `tests/api/test_schema.py:72-82`). The 256 limit is applied **before** deduplication, so 257 references to the same name still `422`.

**Handler algorithm** (`schema.py:78-87`):

```text
s = get_session(session_id); if none -> 404
requested = []
seen = {}
for db in databases:                 # exact strings, first occurrence wins
    if db in seen: continue
    seen.add(db)
    if db != "": requested.append(db)
if requested is empty: -> 422 "No databases requested"
for db in requested: require_db_scope(s, db)   # first out-of-scope -> 403
pool = get_pool(session_id)
return fetch_tables(pool, requested)
```

- Deduplication is by exact string and preserves first-occurrence order (`dict.fromkeys` at `schema.py:81`). Blank strings are removed **after** deduplication; `["", "app", ""]` becomes `["app"]`; `[""]` becomes `[]` and produces the manual `422` (`test_api_coverage_edges.py:37-41`).
- Scope checks are all-or-nothing: one out-of-scope name aborts the request with `403`, and no data is returned for the valid names. The error names the first offending database in request order (`schema.py:84-85`; test `test_schema.py:85-116`).
- No system-schema exclusion is applied here. `databases=mysql` succeeds if scope permits it and the MySQL user can see it.

**SQL** (`schema.py:44-51`), parameterised with one `%s` per requested schema:

```sql
SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE, ENGINE,
       TABLE_ROWS, DATA_LENGTH, TABLE_COMMENT
FROM information_schema.TABLES
WHERE TABLE_SCHEMA IN (%s, ...)
ORDER BY TABLE_SCHEMA, TABLE_NAME
```

**Grouping** (`schema.py:53-64`):

```python
grouped = {schema: [] for schema in schemas}       # requested order
for row in rows:
    grouped[row[0]].append(TableInfo(
        name=row[1], table_type=row[2], engine=row[3],
        row_count=row[4], data_length=row[5], comment=row[6] or "",
    ))
```

Consequences:

- The response object has **one key per requested schema, in requested order**, including schemas that do not exist or have no tables. Their value is `[]` (`test_schema.py:33-58`).
- Each array is ordered by `TABLE_SCHEMA, TABLE_NAME` as returned by the server. MySQL/MariaDB use a case-insensitive collation for these `information_schema` columns, so table-name order is generally dictionary order ignoring case; ties differing only in case have no guaranteed order.
- `TABLE_TYPE` is passed through: `BASE TABLE`, `VIEW`, and on some servers `SYSTEM VIEW`. `ENGINE` is nullable (views return `NULL`). `TABLE_ROWS`/`DATA_LENGTH` are integers or null. `comment` is `TABLE_COMMENT` or `""` when null; MariaDB reports `VIEW` as the table comment for views.
- `TABLE_ROWS` for InnoDB is a sampling estimate, not `COUNT(*)`; `DATA_LENGTH` is bytes.
- If the server returns a `TABLE_SCHEMA` value that differs byte-for-byte from the requested spelling, `grouped[row[0]]` can raise `KeyError` → `500`. This is server/case dependent; use the server-returned spelling (see §9.1).

### 2.3 `GET /sessions/{session_id}/databases/{db}/tables` — one schema

Handler `list_tables` (`lagun/api/schema.py:90-98`).

- Does `get_session` → `404`, `require_db_scope` → `403`, `get_pool`, then `_fetch_tables(pool, [db])` and returns `grouped[db]` (`schema.py:96-98`).
- Same SQL, ordering, and `TableInfo` mapping as §2.2.
- A non-existent database, or a database with no tables, returns `200 []`. There is no existence check and no `404`.
- No system-schema exclusion; no pagination.

### 2.4 `GET …/tables/{table}/columns` — column metadata

Handler `list_columns` (`lagun/api/schema.py:101-133`).

**SQL** (`schema.py:110-118`), fully parameterised:

```sql
SELECT COLUMN_NAME, DATA_TYPE, COLUMN_TYPE,
       IS_NULLABLE, COLUMN_DEFAULT, COLUMN_KEY,
       EXTRA, COLUMN_COMMENT
FROM information_schema.COLUMNS
WHERE TABLE_SCHEMA = %s AND TABLE_NAME = %s
ORDER BY ORDINAL_POSITION
```

**Mapping** (`schema.py:120-131`):

| Response field | Source / normalization |
|---|---|
| `name` | `COLUMN_NAME` raw |
| `data_type` | `DATA_TYPE` raw (base type, e.g. `varchar`, `int`, `enum`) |
| `column_type` | `COLUMN_TYPE` raw (full type, e.g. `varchar(255)`, `int unsigned`, `enum('a','b')`) |
| `is_nullable` | `IS_NULLABLE == "YES"` exactly |
| `column_default` | `COLUMN_DEFAULT` raw, `str` or `null`; no unquoting/normalization |
| `is_primary_key` | `COLUMN_KEY == "PRI"` exactly |
| `is_auto_increment` | `"auto_increment" in (EXTRA or "").lower()` (substring test) |
| `extra` | `EXTRA or ""` raw |
| `comment` | `COLUMN_COMMENT or ""` raw |

- Ordering is `ORDINAL_POSITION` ascending. Generated and invisible columns are included; they are not filtered.
- A missing table/schema returns `200 []`; no existence check.
- The endpoint does **not** expose `CHARACTER_SET_NAME`, `COLLATION_NAME`, `GENERATION_EXPRESSION`, `ORDINAL_POSITION`, `PRIVILEGES`, or `SRS_ID`; `COLUMN_COMMENT` appears only as `comment`. See §5 for the consequences.
- A `column_default` of SQL `NULL` is JSON `null`. MariaDB may return quoted string defaults (e.g. `'pending'`) and unquoted expression defaults (e.g. `current_timestamp()`); MySQL 8 differs. These are passed through byte-for-byte; see §5.4 and §9.3.

### 2.5 `GET …/tables/{table}/row-key` — addressable row key

Handler `get_row_key` (`lagun/api/schema.py:136-157`); selection logic in `lagun/db/row_key.py:37-69`.

**SQL** (`row_key.py:21-28`), parameterised:

```sql
SELECT INDEX_NAME, COLUMN_NAME, NULLABLE
FROM information_schema.STATISTICS
WHERE TABLE_SCHEMA = %s
  AND TABLE_NAME = %s
  AND NON_UNIQUE = 0
ORDER BY INDEX_NAME, SEQ_IN_INDEX
```

**Algorithm** (`row_key.py:44-69`):

```text
indexes = ordered map index_name -> list[(column_name, nullable)]
for row in rows:
    indexes[index_name].append((column_name, str(nullable or "")))

candidates = []
for index_name, parts in indexes:
    if any part.column_name is null:            skip   # functional key part
    if any part.nullable.upper() == "YES":      skip   # UNIQUE allows NULL rows
    names = tuple(str(column_name) for each part)
    is_primary = index_name.upper() == "PRIMARY"
    candidates.append((0 if is_primary else 1, len(names), index_name,
                       RowKey(columns=names, kind="primary" if is_primary else "unique")))

if no candidates: return None
return min(candidates, key=(is_primary_rank, length, index_name))
```

- Prefer the primary key (rank 0) over any unique index (rank 1), regardless of column count. Then prefer the **shortest** candidate. Then the lexicographically smallest index name (Python code-point order).
- Any index part with `COLUMN_NAME IS NULL` (MySQL functional index) disqualifies the whole index; the data grid cannot supply an expression value (`row_key.py:40-42,53-54`).
- Any part whose `STATISTICS.NULLABLE` uppercases to `YES` disqualifies the index. MySQL/MariaDB allow multiple NULLs in a UNIQUE index, so a nullable unique key cannot identify one row (`row_key.py:3-7,55-56`). Empty string (the normal “not nullable” value) is accepted.
- The primary key is identified by name case-insensitively (`index_name.upper() == "PRIMARY"`), then `kind` is `"primary"`; every other candidate is `"unique"` (`row_key.py:58-64`).
- If nothing qualifies, the handler returns `RowKeyInfo()` → exactly `{"columns": [], "kind": null}` (`schema.py:155-157`; test `test_schema.py:177-198`).
- A missing table returns the same empty object with `200` (the `information_schema` query yields no rows).
- Example: `users` with `id INT AUTO_INCREMENT PRIMARY KEY` → `{"columns":["id"],"kind":"primary"}` (`test_schema.py:153-158`); a `UNIQUE` `email VARCHAR NOT NULL` with no PK → `{"columns":["email"],"kind":"unique"}` (`test_schema.py:161-174`).

### 2.6 `GET …/tables/{table}/indexes` — index metadata

Handler `list_indexes` (`lagun/api/schema.py:160-190`).

**SQL** (`schema.py:169-175`), parameterised:

```sql
SELECT INDEX_NAME, COLUMN_NAME, NON_UNIQUE, INDEX_TYPE
FROM information_schema.STATISTICS
WHERE TABLE_SCHEMA = %s AND TABLE_NAME = %s
ORDER BY INDEX_NAME, SEQ_IN_INDEX
```

**Grouping** (`schema.py:178-190`):

```text
index_map = ordered map name -> {name, columns: [], is_unique, index_type}
for (name, col, non_unique, idx_type) in rows:
    if name not seen: create entry with is_unique=(non_unique == 0), index_type=idx_type
    append col to entry.columns
return [IndexInfo(**entry) for entry in index_map.values()]
```

- `is_unique` is `NON_UNIQUE == 0` (`schema.py:186`). `INDEX_TYPE` is the server's string (`BTREE`, `HASH`, `FULLTEXT`, `SPATIAL`, and server-specific values). The first row for an index supplies `is_unique`/`index_type`; all rows for an index agree.
- Ordering is `INDEX_NAME, SEQ_IN_INDEX`; group insertion order follows that order, and columns follow `SEQ_IN_INDEX`. On a MariaDB probe, `i_btree, i_ft2, i_hash, i_pre, PRIMARY` came back in that order: **`PRIMARY` is not forced first**. Do not sort to put it first.
- Missing table/schema → `200 []`.
- Functional indexes (MySQL 8): `COLUMN_NAME` is `NULL`; `columns` becomes `[null]`, and `IndexInfo(columns: list[str])` raises a Pydantic validation error → `500` (plain text). Row-key deliberately skips these; the indexes endpoint does not (`schema.py:188,190`; `row_key.py:53-54`). See §6.
- Prefix indexes: `SUB_PART` is not selected; a `INDEX idx (name(10))` is represented simply as `{"name":"idx","columns":["name"],...}`. Prefix length is lost.
- Descending parts (`COLLATION='D'`), invisible/ignored indexes (`IS_VISIBLE`/`IGNORED`), index comments, and index algorithms beyond `INDEX_TYPE` are not selected and cannot be represented.

### 2.7 `GET /sessions/{session_id}/databases/{db}/functions` — stored function names

Handler `list_functions` (`lagun/api/schema.py:193-210`).

**SQL** (`schema.py:202-208`), parameterised:

```sql
SELECT ROUTINE_NAME
FROM information_schema.ROUTINES
WHERE ROUTINE_SCHEMA = %s AND ROUTINE_TYPE = 'FUNCTION'
ORDER BY ROUTINE_NAME
```

- Returns `string[]` of routine names only; no signature, return type, definer, or body.
- Only `FUNCTION` routines; stored procedures are excluded. Built-in functions are not listed.
- Ordered by `ROUTINE_NAME` under the server collation; no app sort.
- Missing/empty schema returns `200 []`. No system-schema exclusion; scope is enforced on `db`.

### 2.8 `GET …/tables/{table}/create_sql` — table/view DDL

Handler `get_create_sql` (`lagun/api/schema.py:213-230`).

**SQL** (`schema.py:226-228`), identifiers interpolated after `quote_ident`:

```sql
SHOW CREATE TABLE `<db>`.`<table>`
```

- `quote_ident` doubles embedded backticks (§4.1).
- Reads the first row; returns `{"create_sql": row[1] if row else ""}` (`schema.py:230`). `row[0]` is the object name and is discarded.
- The string is exactly what the server returned: newlines, backticked identifiers, version comments, `AUTO_INCREMENT=N`, partitions, foreign keys, checks, table options, etc. No semicolon is appended and no normalization is done.
- For a **view**, `SHOW CREATE TABLE` works and returns `CREATE ALGORITHM=… DEFINER=… SQL SECURITY … VIEW …`; on MariaDB the result has four columns (`View`, `Create View`, `character_set_client`, `collation_connection`) and `row[1]` is still the DDL. The `DEFINER` clause is returned verbatim; it is not redacted (`create_sql` test only checks the table case: `tests/api/test_schema.py:201-208`).
- A missing table/view raises a driver error (1146/…), which is uncaught → `500` plain text. A theoretical empty result returns `{"create_sql": ""}`.
- Response model is `CreateSqlResult` (`lagun/models/schema.py:111-112`).

---

## 3. Table and index operations

All routes use `_pool(session_id, db)` (`lagun/api/table_ops.py:49-54`): `get_session` → `404`, `require_db_scope` → `403`, `get_pool` → pool (possible `502`/`503`/host `403`). The only exception is the empty-PK `400` noted below, which runs first.

### 3.0 Summary

| Method | Path | Request body | Success | Response |
|---|---|---|---|---|
| POST | `/sessions/{id}/databases/{db}/tables` | `CreateTableRequest` | `201` | `TableDdlResult` (`ok`, `sql`) |
| DELETE | `/sessions/{id}/databases/{db}/tables/{table}` | none | `200` | `TableOperationResult` (`ok`) |
| POST | `…/tables/{table}/truncate` | none | `200` | `TableOperationResult` (`ok`) |
| POST | `…/tables/{table}/analyze?force=false` | none | `200` | `AnalyzeTableResult` (`ok`, `analyzed`, `row_count`, `data_length`) |
| POST | `…/tables/{table}/columns` | `AddColumnRequest` | `201` | `TableDdlResult` |
| PUT | `…/tables/{table}/columns/{column}` | `ModifyColumnRequest` | `200` | `TableDdlResult` |
| DELETE | `…/tables/{table}/columns/{column}` | none | `200` | `TableOperationResult` |
| POST | `…/tables/{table}/indexes` | `CreateIndexRequest` | `201` | `TableDdlResult` |
| DELETE | `…/tables/{table}/indexes/{index_name}` | none | `200` | `TableOperationResult` |
| POST | `…/tables/{table}/primary-key` | `SetPrimaryKeyRequest` | `201` | `TableDdlResult` |
| DELETE | `…/tables/{table}/primary-key` | none | `200` | `TableDdlResult` |

There are no `Location` headers. All success bodies are JSON. All DDL is executed on a pooled connection with `autocommit=True` (`lagun/db/pool.py:264-279`); there is no explicit transaction, `USE`, `IF EXISTS`, or `IF NOT EXISTS`.

### 3.1 Create table

Handler `create_table` (`lagun/api/table_ops.py:57-101`); model `CreateTableRequest`/`ColumnDef` (`lagun/models/schema.py:42-57`).

**Algorithm** (`table_ops.py:64-101`):

```text
pool = _pool(session_id, db)                 # 404 / 403 / 502 / 503
db_q = quote_ident(db)
tbl_q = quote_ident(req.name)                 # empty/NUL name -> ValueError -> 500

col_defs = []
pk_cols = []
for col in req.columns:
    name_q = quote_ident(col.name)            # empty/NUL -> 500
    col_type = validate_col_type(col.type)    # blocklist; returns raw input
    nullable = "" if col.nullable else " NOT NULL"
    auto_inc = " AUTO_INCREMENT" if col.auto_increment else ""
    default = format_default_clause(col.default)   # literal=False; column def has no literal flag
    comment = (" COMMENT '" + escape_string_literal(col.comment) + "'") if col.comment else ""
    col_defs.append("  " + name_q + " " + col_type + nullable + auto_inc + default + comment)
    if col.primary_key: pk_cols.append(name_q)

if pk_cols: col_defs.append("  PRIMARY KEY (" + ", ".join(pk_cols) + ")")

engine = validate_engine(req.engine)
charset = validate_charset(req.charset)
collation = validate_collation(req.collation)

sql = "CREATE TABLE " + db_q + "." + tbl_q + " (\n"
    + ",\n".join(col_defs)
    + "\n) ENGINE=" + engine
    + " DEFAULT CHARSET=" + charset
    + " COLLATE=" + collation
execute(sql)
return {"ok": True, "sql": sql}                # 201
```

**Exact shape** (`table_ops.py:91-96`):

```text
CREATE TABLE `<db>`.`<table>` (
  <coldef>,
  <coldef>
  [, PRIMARY KEY (`a`, `b`)]
) ENGINE=<Engine> DEFAULT CHARSET=<charset> COLLATE=<collation>
```

- Column lines are joined by `",\n"`; every line starts with exactly two spaces. There is no trailing comma after the last column unless the PK line follows it.
- If `req.columns` is empty and there is no PK, the body is `(\n\n)` → MySQL syntax error → `500`. There is no “at least one column” check.
- PK columns are collected in request column order and emitted as one `PRIMARY KEY (...)` line after all columns. Each is `quote_ident`ed. A column marked `primary_key` does not automatically become `NOT NULL` in the SQL; InnoDB/the server enforces PK nullability.
- `nullable=true` (the default) emits **no** `NULL` keyword; `nullable=false` emits ` NOT NULL`.
- `auto_increment=true` emits ` AUTO_INCREMENT`, regardless of type/key. Multiple or non-key auto-increment columns are rejected by the server (`500`).
- `default` is rendered by `format_default_clause(value, literal=false)` (`lagun/db/utils.py:158-172`); the create-table model has no `default_is_literal`, so a literal string `"NULL"` cannot be forced here (it becomes `DEFAULT NULL`), and `"CURRENT_TIMESTAMP"` becomes an expression.
- `comment` is emitted only when truthy (non-empty string); `None` and `""` omit it. The content is escaped by `escape_string_literal` (`utils.py:133-144`); an empty comment is not emitted. There is no table-level comment field, so the generated SQL has no `COMMENT=` table option.
- `engine` is validated against a nine-name allowlist and canonicalized (`utils.py:25-49`): `InnoDB`, `MyISAM`, `MEMORY`, `CSV`, `ARCHIVE`, `BLACKHOLE`, `MERGE`, `FEDERATED`, `NDB`; matching is case-insensitive and the canonical spelling is emitted.
- `charset`/`collation` are validated by `^[a-zA-Z0-9_]+$` (`utils.py:41,60-69`) and emitted raw (case preserved). There is no compatibility check that the collation belongs to the charset; the server returns an error if not.
- `type` is emitted raw (no trim, no case change, no normalization) after `validate_col_type` (`utils.py:72-88`). See §4.4.

Example (verified against the Python builder):

```sql
CREATE TABLE `d`.`t` (
  `id` INT NOT NULL AUTO_INCREMENT,
  `name` VARCHAR(20) DEFAULT 'it''s' COMMENT 'c x',
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
```

The response's `sql` is exactly this string, including the leading two spaces and the newlines (`table_ops.py:101`); tests assert fragments of it (`tests/api/test_table_ops.py:9-44`).

Failure modes: invalid identifier/type/engine/charset/collation → `500`; existing table (1050), duplicate column (1060), bad type/default/engine → `500`; missing session/scope → `404`/`403`. There is no JSON `{ok:false}` path.

### 3.2 Drop table

Handler `drop_table` (`lagun/api/table_ops.py:104-115`).

```sql
DROP TABLE `<db>`.`<table>`
```

- `_pool` first; then `quote_ident` on both names; execute; return `{"ok": true}` with `200` (`table_ops.py:111-115`).
- No `IF EXISTS`; missing table → driver error → `500`. Dropping a view errors (MariaDB 1965, MySQL 1347) → `500`; there is no drop-view endpoint.
- Response has no `sql`.

### 3.3 Truncate table

Handler `truncate_table` (`lagun/api/table_ops.py:187-198`).

```sql
TRUNCATE TABLE `<db>`.`<table>`
```

- `_pool`, quote both, execute, `{"ok": true}` `200` (`table_ops.py:194-198`).
- No `IF EXISTS`; missing table → `500`. Truncating a view fails (MariaDB reports “table doesn't exist” 1146) → `500`.
- No reset/identity options; server default behavior.
- No analyze-cache invalidation (see §3.4).

### 3.4 Analyze table

Handler `analyze_table` (`lagun/api/table_ops.py:118-169`); stats helper `_table_stats` (`172-184`).

**Request.** `POST …/tables/{table}/analyze?force=<bool>`, default `false` (`table_ops.py:124`). FastAPI/Pydantic bool parsing accepts absent (false), `true/false`, `1/0`, `on/off`, `yes/no`, case-insensitively; an empty value or unknown word is `422` (framework behavior; SPA sends `?force=false` or `?force=true`, `frontend/src/api/client.ts:256-260`).

**Constants/cache** (`table_ops.py:33-46`):

- Throttle window: `600.0` seconds.
- Automatic size skip: `DATA_LENGTH >= 1 << 30` bytes (1 GiB).
- `_last_analyze: dict[(session_id, db, table), float]` stores `time.monotonic()` at the start of an ANALYZE; it is process-global, not per user, not persisted, not shared between workers.
- `invalidate_analyze_cache(session_id=None)`: `None` clears all; a string removes only keys whose first element equals it (`table_ops.py:40-46`). It is called when a session is deleted (`lagun/db/session_store.py:645-653`) and by tests; **not** on table DDL, truncate, or session update.

**Algorithm** (`table_ops.py:136-169`):

```text
pool = _pool(session_id, db)
qualified = quote_ident(db) + "." + quote_ident(table)
key = (session_id, db, table)
now = monotonic()

if not force and (now - last_analyze.get(key, -inf)) < 600:
    analyzed = False
else:
    SELECT DATA_LENGTH FROM information_schema.TABLES
      WHERE TABLE_SCHEMA = %s AND TABLE_NAME = %s
    data_length = row[0] if row else None
    if not force and data_length is not None and data_length >= 1 GiB:
        analyzed = False
    else:
        execute("ANALYZE TABLE " + qualified)
        fetchall()                      # drain the status result set
        _last_analyze[key] = now
        analyzed = True

stats = _table_stats(pool, db, table)   # new acquire; SELECT TABLE_ROWS, DATA_LENGTH
return {"ok": True, "analyzed": analyzed, **stats}
```

- The SQL for the actual analyze is `ANALYZE TABLE` followed by the quoted qualified name (`table_ops.py:163`), exactly as shown above.
- The throttle check happens before the size/stat query; a throttled request still runs `_table_stats`, so it returns current (cached/estimated) stats with `analyzed:false` (`table_ops.py:141-145,168`; test `tests/api/test_table_ops.py:60-75`).
- `force=true` bypasses both the 600s throttle and the 1 GiB skip and always executes `ANALYZE TABLE` (`table_ops.py:141-166`). It still updates `_last_analyze`.
- `force=false` on a table whose `DATA_LENGTH` is null (e.g. a view, or no `TABLES` row) does **not** skip on size; it proceeds to `ANALYZE TABLE`. A missing table then raises 1146 → `500`. On MariaDB 13.0.2 a view returns a result set whose `Msg_type` is `Error` but does **not** raise, so `analyzed` is set true and `_table_stats` returns nulls; the endpoint never inspects the ANALYZE status rows (`table_ops.py:163-166`). MySQL may instead raise 1347 for a view (→ `500`); server behavior decides.
- The ANALYZE statement returns a result set (`Table`, `Op`, `Msg_type`, `Msg_text`); `fetchall()` drains it and the messages are discarded (`table_ops.py:164`). A Rust port must drain the result set before reusing the connection.
- `_table_stats` re-acquires a connection and reads `TABLE_ROWS`, `DATA_LENGTH` (`table_ops.py:172-184`). This means a second pool acquisition; a capacity error here can produce `503` even though ANALYZE already ran.
- Response is `AnalyzeTableResult` (`models/schema.py:102-108`): `{"ok":true,"analyzed":<bool>,"row_count":<int|null>,"data_length":<int|null>}`. Nulls are serialized explicitly. Test `test_table_ops.py:47-57` expects `row_count == 2` after forced analyze of the seeded table.
- Error paths: missing session/scope → `404`/`403`; missing table on the size/ANALYZE path → `500`; capacity → `503`; no JSON error body.
- `ANALYZE TABLE` takes metadata/table locks and can block; this is why the automatic path exists and why large tables are skipped. The cache is per process, so N workers can each analyze the same table in a window.

### 3.5 Add column

Handler `add_column` (`lagun/api/table_ops.py:288-308`); model `AddColumnRequest` (`models/schema.py:71-77`).

**Algorithm** (`table_ops.py:295-308`):

```text
pool = _pool(session_id, db)
col_q = quote_ident(req.name)
col_type = validate_col_type(req.type)
nullable = "" if req.nullable else " NOT NULL"
default = format_default_clause(req.default, literal=req.default_is_literal)
comment = (" COMMENT '" + escape_string_literal(req.comment) + "'") if req.comment else ""
sql = "ALTER TABLE " + quote_ident(db) + "." + quote_ident(table)
    + " ADD COLUMN " + col_q + " " + col_type + nullable + default + comment
execute(sql); return {"ok": True, "sql": sql}      # 201
```

Exact form:

```sql
ALTER TABLE `<db>`.`<table>` ADD COLUMN `<name>` <type>[ NOT NULL][ DEFAULT ...][ COMMENT '...']
```

- `nullable` defaults true; true omits the keyword entirely (no explicit `NULL`), false emits ` NOT NULL`.
- There is no `auto_increment`, `primary_key`, `charset`/`collation`, `on update`, or `generated` field in this model. A column is always appended at the end; no `FIRST`/`AFTER`.
- `default` uses the same renderer as create table but with `default_is_literal` (`models/schema.py:76`); `literal=true` forces a quoted string and bypasses the `NULL`/function special cases (`utils.py:158-172`).
- `comment` only when truthy; `None`/`""` omit.
- Type validation/error text and default/comment escaping are in §4.4/§4.5. Empty `name` → `500`; empty `type` passes validation and yields a syntax error → `500`.
- An existing column name → 1060 → `500`. `nullable=false` without a default on a non-empty table gets the server's implicit value behavior; no app-side handling.

### 3.6 Modify column

Handler `modify_column` (`lagun/api/table_ops.py:311-346`); model `ModifyColumnRequest` (`models/schema.py:80-86`).

**Algorithm** (`table_ops.py:319-346`):

```text
pool = _pool(session_id, db)
new_name = req.name or column                  # ""/None mean "no rename"
col_type = validate_col_type(req.type)         # required by the model
nullable = " NULL"     if req.nullable is True
           " NOT NULL" if req.nullable is False
           ""          if req.nullable is None
default = format_default_clause(req.default, literal=req.default_is_literal)
comment = (" COMMENT '" + escape_string_literal(req.comment) + "'") if req.comment else ""

if req.name and req.name != column:
    action = "CHANGE COLUMN " + quote_ident(column) + " " + quote_ident(new_name)
           + " " + col_type + nullable + default + comment
else:
    action = "MODIFY COLUMN " + quote_ident(column)
           + " " + col_type + nullable + default + comment

sql = "ALTER TABLE " + quote_ident(db) + "." + quote_ident(table) + " " + action
execute(sql); return {"ok": True, "sql": sql}   # 200
```

Exact forms:

```sql
ALTER TABLE `<db>`.`<table>` MODIFY COLUMN `<column>` <type>[ NULL| NOT NULL][ DEFAULT ...][ COMMENT '...']
ALTER TABLE `<db>`.`<table>` CHANGE COLUMN `<old>` `<new>` <type>[ NULL| NOT NULL][ DEFAULT ...][ COMMENT '...']
```

Critical semantics:

- The request is a **full column redefinition**, not a patch. Any attribute not included in the generated clause is reset by MySQL/MariaDB. Observed on MariaDB 13.0.2: modifying an `INT NOT NULL DEFAULT 7 COMMENT 'x'` column with `{"type":"INT"}` produced ``MODIFY COLUMN `a` INT``, after which `IS_NULLABLE='YES'`, `COLUMN_DEFAULT=NULL`, `COLUMN_COMMENT=''`.
- `nullable=null` (the default) emits neither `NULL` nor `NOT NULL`; MySQL treats the column as nullable by default, so **omitting nullable makes a NOT NULL column nullable**. The test explicitly asserts `"NOT NULL" not in sql` for `{"type":"INT"}` (`tests/api/test_api_coverage_edges.py:134-139`).
- `default=null` omits `DEFAULT`, dropping the existing default. `comment=null`/`""` omits `COMMENT`, dropping the existing comment. `AUTO_INCREMENT`, `ON UPDATE`, generated expressions, per-column charset/collation, and other attributes are not represented and are lost (or cause server errors) on MODIFY.
- `name` equal to the path `column` (exact string) uses `MODIFY`; a different string, including a case-only difference, uses `CHANGE` and renames. `req.name=""` or `null` means no rename because of the Python `req.name or column` and truthiness test (`table_ops.py:320,331`).
- `nullable is True`/`is False` are identity checks; Pydantic produces real booleans, and `None` takes the third branch. There is no way to request “keep current nullable”.
- The column's ordinal position is preserved by both `MODIFY` and `CHANGE` because no `FIRST`/`AFTER` is emitted.
- Empty old path column is impossible; empty new name is treated as no rename and then the old name is used, so no empty identifier is generated in that branch. `type` empty passes validation → server syntax error `500`.
- Response is `200` with `TableDdlResult`. Tests: basic modify (`tests/api/test_table_ops.py:278-290`), rename (`293-306`), dropping the PK requires first removing `AUTO_INCREMENT` via this endpoint (`194-205`).

### 3.7 Drop column

Handler `drop_column` (`lagun/api/table_ops.py:349-363`).

```sql
ALTER TABLE `<db>`.`<table>` DROP COLUMN `<column>`
```

- `_pool`, quote db/table/column, execute, `{"ok": true}` `200`.
- No `IF EXISTS`; missing column → 1091 → `500`. Dropping the last column is a server error (`500`).
- No `sql` in the response.

### 3.8 Create index

Handler `create_index` (`lagun/api/table_ops.py:201-218`); model `CreateIndexRequest` (`models/schema.py:60-64`).

**Algorithm** (`table_ops.py:207-218`):

```text
pool = _pool(session_id, db)
unique = "UNIQUE " if req.unique else ""
cols = ", ".join(quote_ident(c) for c in req.columns)
idx_q = quote_ident(req.name)
tbl_q = quote_ident(db) + "." + quote_ident(table)
idx_type = validate_index_type(req.index_type)
sql = "CREATE " + unique + "INDEX " + idx_q + " ON " + tbl_q
    + " (" + cols + ") USING " + idx_type
execute(sql); return {"ok": True, "sql": sql}      # 201
```

Exact forms:

```sql
CREATE INDEX `<name>` ON `<db>`.`<table>` (`c1`, `c2`) USING BTREE
CREATE UNIQUE INDEX `<name>` ON `<db>`.`<table>` (`c1`) USING BTREE
```

- `index_type` is validated against `{BTREE, HASH, FULLTEXT, SPATIAL}` case-insensitively and emitted canonical uppercase (`utils.py:38,52-57`). Default is `BTREE` (`models/schema.py:64`).
- **Only `BTREE` and `HASH` produce valid SQL here.** `FULLTEXT` and `SPATIAL` are index *categories* in MySQL/MariaDB syntax (`CREATE FULLTEXT INDEX …`), not `USING` algorithms. The generated `… USING FULLTEXT` / `… USING SPATIAL` is a syntax error (1064) → `500`; the SPA's Index dialog offers `FULLTEXT` (`frontend/src/components/table/IndexDialog.tsx:91-95`). Observed on MariaDB 13.0.2: `CREATE INDEX i ON t (c) USING FULLTEXT` → 1064; `USING HASH` on InnoDB was accepted.
- No check for empty `columns` (`CREATE INDEX i ON t ()` → syntax error `500`), duplicate columns, or existing name (1061 → `500`). No `IF NOT EXISTS`.
- `req.name` empty → `quote_ident` `ValueError` → `500`; empty column name → same. Validation order: columns are quoted before `index_type` is validated (`table_ops.py:210-213`), so a bad column name can win over a bad index type (both `500`).
- Response `201` with `TableDdlResult` and the exact SQL. Tests: create/drop (`tests/api/test_table_ops.py:120-151`), unique (`154-169`), composite columns (`tests/api/test_api_coverage_edges.py:44-73`).

### 3.9 Drop index

Handler `drop_index` (`lagun/api/table_ops.py:221-232`).

```sql
DROP INDEX `<index_name>` ON `<db>`.`<table>`
```

- `_pool`, quote index/db/table, execute, `{"ok": true}` `200` (`table_ops.py:228-232`).
- No `IF EXISTS`; missing index → 1091 → `500`. Dropping a primary key through this endpoint is not special-cased; it emits the ordinary `DROP INDEX` form with the name `PRIMARY` (server behavior), while the dedicated primary-key endpoint is the intended path.
- Response has no `sql`.

### 3.10 Set primary key

Handler `set_primary_key` (`lagun/api/table_ops.py:235-271`); model `SetPrimaryKeyRequest` (`models/schema.py:67-68`).

**Algorithm** (`table_ops.py:244-271`):

```text
if not req.columns: -> 400 "At least one column is required for primary key"   # before _pool
pool = _pool(session_id, db)
db_q = quote_ident(db); tbl_q = quote_ident(table)
cols = ", ".join(quote_ident(c) for c in req.columns)
sql_combined = "ALTER TABLE " + db_q + "." + tbl_q
             + " DROP PRIMARY KEY, ADD PRIMARY KEY (" + cols + ")"
sql_add_only = "ALTER TABLE " + db_q + "." + tbl_q
             + " ADD PRIMARY KEY (" + cols + ")"

try:
    execute(sql_combined); sql = sql_combined
except Exception as exc:
    msg = str(exc)
    if "1091" in msg or "can't drop 'primary'" in msg.lower():
        execute(sql_add_only); sql = sql_add_only
    else:
        raise
return {"ok": True, "sql": sql}                 # 201
```

- The table may already have a PK: the combined statement replaces it. If it has none, MySQL/MariaDB return error 1091 (“Can't DROP 'PRIMARY'”), and the handler retries with `ADD PRIMARY KEY` only. The detection is a **string** test on `str(exc)`: substring `1091` anywhere, or case-insensitive `can't drop 'primary'` (`table_ops.py:263-269`). Other failures (duplicate values, missing column 1072, auto-increment 1075, permission 1142) are re-raised → `500`; there is no fallback for them.
- On MariaDB 13.0.2 and MySQL 8, a failing combined ALTER is atomic for this statement: the old PK remains when the ADD fails (`Duplicate entry` test). Do not rely on manual rollback.
- Empty-string column names raise through `quote_ident` → `500`; duplicate columns or nullable columns with NULL data → server errors → `500`.
- Response `TableDdlResult` `201`, `sql` is whichever statement succeeded. Tests: empty list `400` and replacement containing `DROP PRIMARY KEY` (`tests/api/test_api_coverage_edges.py:125-146`), no-PK table add (`tests/api/test_table_ops.py:177-191`).

### 3.11 Drop primary key

Handler `drop_primary_key` (`lagun/api/table_ops.py:274-285`).

```sql
ALTER TABLE `<db>`.`<table>` DROP PRIMARY KEY
```

- `_pool`, quote db/table, execute, `{"ok": true, "sql": sql}` `200` (`table_ops.py:281-285`).
- No existence check; a table without a PK → 1091 → `500`.
- An `AUTO_INCREMENT` column requires a key; dropping the PK while it is the only key fails with 1075. The test removes `AUTO_INCREMENT` first via `MODIFY COLUMN` (`tests/api/test_table_ops.py:194-205`).
- Response includes `sql` (unlike drop index/drop table/truncate).

---

## 4. Identifiers, quoting, and injection

### 4.1 `quote_ident` — the only identifier escaper

`lagun/db/utils.py:10-21`:

```python
def quote_ident(name: str) -> str:
    if not name or "\x00" in name:
        raise ValueError(f"Invalid identifier: {name!r}")
    return f"`{name.replace('`', '``')}`"
```

Rules to port exactly:

- Empty string → `ValueError` (`500` at the HTTP layer). NUL (`U+0000`) anywhere → `ValueError`.
- Otherwise wrap in backticks and **double every backtick**. This is MySQL/MariaDB's only escape inside a quoted identifier; backslash, quotes, dots, spaces, hyphens, newlines and non-ASCII are legal inside backticks and are **not** escaped.
- Examples (raw name → quoted form; `tests/unit/test_utils.py:24-58`):

  ```text
  users      -> `users`
  we`ird     -> `we``ird`
  a.b        -> `a.b`        (one identifier, not two)
  a b        -> `a b`
  café       -> `café`
  ```
- The name is not trimmed, lowercased, normalized, or length-checked. The server enforces the 64-character identifier limit.
- `quote_ident` is safe for identifier positions: a payload such as `users; DROP TABLE users--` becomes `` `users; DROP TABLE users--` ``, one identifier (`tests/unit/test_utils.py:48-52`).

### 4.2 Every name that comes from a URL path

| Path name | Endpoints that receive it | Use | Escaping |
|---|---|---|---|
| `session_id` | all | session lookup, pool key, cache key | Never interpolated into SQL; SQLite parameter (`session_store.py:525-535`); cache tuple |
| `db` | all database-scoped schema and table routes | scope check; `information_schema` predicate; DDL; `SHOW CREATE` | `require_db_scope` exact raw string; then either a `%s` bind parameter (metadata SELECTs) or `quote_ident` (DDL/`SHOW CREATE`) |
| `table` | columns, row-key, indexes, create_sql, drop, truncate, analyze, add/modify/drop column, create/drop index, set/drop PK | metadata predicate; DDL; `SHOW CREATE` | `%s` bind parameter for metadata SELECTs; `quote_ident` for DDL/`SHOW CREATE` |
| `index_name` | `DELETE …/indexes/{index_name}` | `DROP INDEX` | `quote_ident` (`table_ops.py:228`) |
| `column` | `PUT/DELETE …/columns/{column}` | `CHANGE/MODIFY/DROP COLUMN` | `quote_ident` (`table_ops.py:333,338,358`) |

No other user-controlled value is interpolated as an identifier. The batch `databases` query values are bound parameters, not identifiers (`schema.py:41-51`). Body `name`/`columns` fields are identifiers and are `quote_ident`ed. Body `type`, `engine`, `charset`, `collation`, and `index_type` are not identifiers; they use the validators in §4.4.

**URL encoding caveat.** The SPA builds these paths by raw template interpolation, not `encodeURIComponent` (`frontend/src/api/client.ts:225-255,361-416`). Browsers percent-encode spaces/non-ASCII automatically, but `/`, `?`, and `#` retain URL syntax: a database/table/column name containing `/` cannot be addressed (Python's router returns 404 even for `%2F`; a raw slash is a path separator), and `?`/`#` truncate the URL. Batch query names are built with `URLSearchParams` and are encoded correctly (`client.ts:227-233`). Rust's `Path` extractor should decode exactly once and preserve the bytes; if it accepts `%2F` as an identifier where Python 404s, that is a superset, not a break for the SPA, but note the difference.

### 4.3 Body identifiers

`CreateTableRequest.name`, `ColumnDef.name`, `CreateIndexRequest.name`/`columns[]`, `SetPrimaryKeyRequest.columns[]`, `AddColumnRequest.name`, `ModifyColumnRequest.name` are all passed through `quote_ident` before interpolation. An empty name or NUL is a `ValueError` → `500`. `ModifyColumnRequest.name=""` is treated as “no rename” before quoting, so it does not raise; the old path column is used instead (`table_ops.py:320,331`).

### 4.4 Non-identifier values interpolated into DDL

These are the only values not quoted as identifiers:

1. **Column type** — `validate_col_type` (`lagun/db/utils.py:72-88`):

   ```python
   forbidden = re.compile(r"[;\'\"\\]|--")
   dangerous = re.compile(r"\b(SELECT|INSERT|UPDATE|DELETE|DROP|ALTER|CREATE|UNION|INTO|FROM|WHERE|EXEC)\b",
                          re.IGNORECASE)
   ```

   It rejects `;`, single quote, double quote, backslash, `--`, and those keywords anywhere (word-boundary, case-insensitive). It returns the input **unchanged** (no trim/case change). It is a blocklist, not an allowlist: `(`, `)`, `,`, `#`, `/*`, `*/`, `=`, digits, `@`, `$`, newlines, and `/*!` are allowed. Examples that pass: `INT`, `varchar(20)`, `DECIMAL(10,2)`, `INT UNSIGNED`, `INT(11) NOT NULL`, `INT /*x*/`, `INT # x`; examples that fail: `INT; DROP`, `ENUM('a')`, `INT --x` (`tests/unit/test_utils.py:123-146` and a local probe).
2. **Engine** — strict case-insensitive allowlist, returns canonical spelling (`utils.py:25-49`).
3. **Index type** — strict case-insensitive allowlist, returns canonical uppercase (`utils.py:38,52-57`).
4. **Charset / collation** — `^[a-zA-Z0-9_]+$`, returns raw (`utils.py:41,60-69`). Python's `re` `$` also matches immediately before a single trailing newline, so `"utf8mb4\n"` is accepted and emitted with the newline; a Rust `^[A-Za-z0-9_]+$` differs on this edge. No compatibility check with each other or with the server.
5. **Defaults and comments** — `escape_string_literal` (`utils.py:133-144`) and `format_default_clause` (`utils.py:158-172`); see §4.5.
6. **Primary/index column lists** — each element is an identifier (`quote_ident`), joined with `", "`. No emptiness/duplicate checks.

Because `type` is only blocklisted, a comma can add another column/clause to the **same** ALTER/CREATE statement (e.g. type `INT, ADD COLUMN evil INT`); semicolons are blocked, and the pool connects with `CLIENT_MULTI_STATEMENTS` cleared (`lagun/db/pool.py:260-262`), so a second statement is not possible through this value. A stricter Rust parser is safer but must still accept the SPA's custom types (`DECIMAL(10,2)`, `INT UNSIGNED`, etc.).

### 4.5 Strings: default and comment escaping

`escape_string_literal` (`lagun/db/utils.py:133-144`):

```python
if ";" in val or "--" in val or "/*" in val:
    raise ValueError(f"Value contains disallowed characters: {val!r}")
return val.replace("\\", "\\\\").replace("'", "''")
```

- Rejects any semicolon, the two-character sequence `--`, or `/*` anywhere. It does **not** reject `*/`, `#`, newlines, carriage returns, double quotes, or NUL.
- Doubles backslashes first, then single quotes. Examples: `it's` → `it''s`; `C:\Users` → `C:\\Users`; `a\'b` → `a\\''b` (`tests/unit/test_utils.py:273-288`).
- The returned value excludes the surrounding quotes; callers add `'…'`.
- This is correct for the default MySQL/MariaDB `sql_mode` (backslash escapes enabled, `NO_BACKSLASH_ESCAPES` off). The pool does not set `sql_mode`; under `NO_BACKSLASH_ESCAPES`, doubled backslashes change the stored value. The docstring acknowledges the default assumption (`utils.py:135-140`).
- A comment/default containing `;`, `--`, or `/*` therefore makes the whole DDL request `500` (plain text), not a validation `4xx`.

**Default rendering** (`format_default_clause`, `utils.py:147-172`):

```text
value is None                         -> ""
literal=True                          -> " DEFAULT '<escape(original value)>'"   # unstripped
s = value.strip()
s.upper() == "NULL"                   -> " DEFAULT " + s                         # unquoted, original case
regex matches expression              -> " DEFAULT " + (s if CURRENT_TIMESTAMP… else "(" + s + ")")
otherwise                             -> " DEFAULT '<escape(original value)>'"
```

Expression regex (`utils.py:147-151`), case-insensitive, full match:

```text
^(?:(?:CURRENT_TIMESTAMP|CURRENT_DATE|CURRENT_TIME|LOCALTIME|LOCALTIMESTAMP)(?:\((?:[0-6])?\))?|(?:UUID|RAND)\(\))$
```

`CURRENT_TIMESTAMP` (with optional `()`, `(0)`…`(6)`) is emitted **without** added parentheses; the other temporal names, `UUID()`, and `RAND()` are wrapped in parentheses.

Observed outputs (local Python probe):

| Input | `literal=False` | `literal=True` |
|---|---|---|
| `None` | `""` | `""` |
| `""` | `" DEFAULT ''"` | |
| `"NULL"` | `" DEFAULT NULL"` | `" DEFAULT 'NULL'"` |
| `"null"` | `" DEFAULT null"` | |
| `" current_timestamp "` | `" DEFAULT current_timestamp"` | |
| `"CURRENT_TIMESTAMP()"` | `" DEFAULT CURRENT_TIMESTAMP()"` | |
| `"CURRENT_TIMESTAMP(6)"` | `" DEFAULT CURRENT_TIMESTAMP(6)"` | |
| `"CURRENT_DATE"` | `" DEFAULT (CURRENT_DATE)"` | |
| `"CURRENT_DATE()"` | `" DEFAULT (CURRENT_DATE())"` | |
| `"LOCALTIME(3)"` | `" DEFAULT (LOCALTIME(3))"` | |
| `"UUID()"` / `"uuid()"` | `" DEFAULT (UUID())"` / `" DEFAULT (uuid())"` | |
| `"RAND()"` | `" DEFAULT (RAND())"` | |
| `"NOW()"` | `" DEFAULT 'NOW()'"` | |
| `"-1"`, `"0"`, `"1.5"` | `" DEFAULT '-1'"`, `" DEFAULT '0'"`, `" DEFAULT '1.5'"` | |
| `"O'Brien"` | `" DEFAULT 'O''Brien'"` | |
| `"a\\b"` | `" DEFAULT 'a\\\\b'"` | |
| `"  pending  "` | `" DEFAULT '  pending  '"` (original spacing) | |

Consequences:

- Numeric defaults are emitted as quoted strings; MySQL coerces (`DEFAULT '0'` on an INT works and stores 0). This is intentional in the current code.
- Detection trims whitespace and preserves case in the emitted expression; the fallback literal preserves the original, untrimmed value.
- `DEFAULT NULL` on a `NOT NULL` column is rejected by the server in strict modes (observed MariaDB 1067) → `500`.
- There is no boolean/numeric JSON default type; `default` is always `string | null`.

### 4.6 Internal `ValueError` texts

These are the exact Python messages; they are **not** returned in the HTTP body (the body is the plain-text `500` from §1.3). They matter if the Rust port logs the same failures or unit-tests the helpers.

| Helper | Message |
|---|---|
| `quote_ident` | `Invalid identifier: {name!r}` (`utils.py:20`) |
| `validate_engine` | `Unknown engine: {engine!r}` (`utils.py:49`) |
| `validate_index_type` | `Unknown index type: {index_type!r}` (`utils.py:57`) |
| `validate_charset` | `Invalid charset: {charset!r}` (`utils.py:62`) |
| `validate_collation` | `Invalid collation: {collation!r}` (`utils.py:68`) |
| `validate_col_type` | `Invalid column type: {col_type!r}` (`utils.py:80,87`) |
| `escape_string_literal` | `Value contains disallowed characters: {val!r}` (`utils.py:143`) |

`{x!r}` is Python `repr`: usually single-quoted, switching to double quotes when the value contains a single quote (and no double quote); a NUL appears as `\x00`. The exact format only matters for logs/unit tests, not for the HTTP body.

---

## 5. Column metadata

### 5.1 Source and mapping

The only column query is §2.4 (`lagun/api/schema.py:110-118`). It selects eight columns from `information_schema.COLUMNS` and maps them one-to-one; it does not join, cast, or post-process beyond the four normalizations listed.

| JSON field | Source column | JSON type | Normalization |
|---|---|---|---|
| `name` | `COLUMN_NAME` | string | none |
| `data_type` | `DATA_TYPE` | string | none |
| `column_type` | `COLUMN_TYPE` | string | none |
| `is_nullable` | `IS_NULLABLE` | boolean | exactly `== "YES"` |
| `column_default` | `COLUMN_DEFAULT` | string or null | none; raw server text |
| `is_primary_key` | `COLUMN_KEY` | boolean | exactly `== "PRI"` |
| `is_auto_increment` | `EXTRA` | boolean | `"auto_increment" in extra.lower()` |
| `extra` | `EXTRA` | string | `None → ""` |
| `comment` | `COLUMN_COMMENT` | string | `None → ""` |

(`lagun/api/schema.py:120-131`; model `lagun/models/schema.py:7-16`.)

### 5.2 What is *not* exposed

The endpoint never selects these; they cannot be reconstructed from the response:

- `CHARACTER_SET_NAME` / `COLLATION_NAME` — column charset/collation are **not** available. There is no table-level charset/collation field either; `information_schema.TABLES` is queried only for `TABLE_TYPE, ENGINE, TABLE_ROWS, DATA_LENGTH, TABLE_COMMENT` (`schema.py:44-49`). The only place to see charset/collation is `create_sql` (`SHOW CREATE TABLE`).
- `GENERATION_EXPRESSION` — a generated column's expression is not available; only `EXTRA` (`VIRTUAL GENERATED`, `STORED GENERATED`, and server variants) and `create_sql` reveal it.
- `ON UPDATE` — no field; it appears only inside `EXTRA` (e.g. MySQL `DEFAULT_GENERATED on update CURRENT_TIMESTAMP`, MariaDB `on update current_timestamp(6)`; observed MariaDB 13.0.2).
- `ORDINAL_POSITION` — used only for ordering, not returned.
- `PRIVILEGES`, `SRS_ID`, `COLUMN_COMMENT` beyond `comment`, etc.

If a Rust port adds fields to `ColumnInfo`/`TableInfo`, it changes the response model/OpenAPI and is not “exactly intact”. Keep the eight query columns and nine response fields.

### 5.3 Type rendering and normalization

- `data_type` is the base type as the server spells it: `int`, `varchar`, `decimal`, `enum`, `set`, `timestamp`, `json` (MariaDB reports JSON as `longtext` because JSON is an alias), `longtext`, etc.
- `column_type` is the full declaration as the server spells it: `int(11)`, `varchar(255)`, `int unsigned`, `decimal(10,2)`, `enum('a','b')`, `timestamp(6)`, `longtext`.
- The endpoint does not construct these strings from the create request; it reads what `information_schema` reports. MySQL 8.0.19+ may omit integer display widths (`int` instead of `int(11)`); MariaDB includes them. Pass through.
- `column_default` is raw. MySQL 8 generally returns a string literal without surrounding quotes; MariaDB 10.2+ returns literal defaults **with** surrounding quotes and expression defaults unquoted (observed: `'it''s'`, `'{}'`, `current_timestamp(6)`). Older servers may differ. Do not normalize: the SPA's `parseDefaultValue` consumes both quoted and unquoted forms (`frontend/src/components/table/EditColumnDialog.tsx:41-57`), but see §9.3 for the MariaDB quoting caveat on the save path.
- A default of SQL `NULL` is JSON `null`; MariaDB 13.0.2 returns SQL NULL for both “no default” and explicit `DEFAULT NULL` (verified with `COLUMN_DEFAULT IS NULL`). Other MariaDB releases (10.11/11.4 are reported to do this) return the four-character string `"NULL"` for a defaultless nullable column. The endpoint passes either through; do not treat the string `"NULL"` as SQL NULL.
- `is_auto_increment` is a substring test, so `EXTRA='auto_increment'` is true; `EXTRA='DEFAULT_GENERATED'`, `'on update CURRENT_TIMESTAMP'`, `'VIRTUAL GENERATED'`, `'STORED GENERATED'`, `'INVISIBLE'` are false. `EXTRA` may combine tokens.
- Generated and invisible columns are returned like ordinary columns; their `is_nullable`/default/extra come from `information_schema`. Example MariaDB 13.0.2: virtual `b INT AS (a+1)` → `extra='VIRTUAL GENERATED'`, `column_default=null`; invisible `d INT INVISIBLE DEFAULT 5` → `extra='INVISIBLE'`, `column_default='5'`.
- `is_primary_key` is true for every part of a composite PK (`COLUMN_KEY='PRI'` for each). It is false for `UNI`/`MUL` unique columns.
- Views' columns are returned normally (no PK/auto-increment).

### 5.4 MariaDB vs MySQL default strings in practice

A local MariaDB 13.0.2 probe of:

```sql
CREATE TABLE t1 (
  id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
  name VARCHAR(20) DEFAULT 'it''s' COMMENT 'c x',
  j JSON DEFAULT '{}',
  e ENUM('a','b') DEFAULT 'a',
  ts TIMESTAMP(6) DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6)
);
```

produced:

| Column | `COLUMN_DEFAULT` | `EXTRA` |
|---|---|---|
| `id` | `NULL` (SQL NULL) | `auto_increment` |
| `name` | `'it''s'` | `''` |
| `j` | `'{}'` | `''` |
| `e` | `'a'` | `''` |
| `ts` | `current_timestamp(6)` | `on update current_timestamp(6)` |

On MySQL 8 the same table would generally report `it's` and `{}` without quotes and `DEFAULT_GENERATED on update CURRENT_TIMESTAMP` in `EXTRA`; the endpoint does not compensate. The Rust port must return the server's exact text, not a normalized form.

---

## 6. Index metadata and row-key representation

### 6.1 Index list

Source: §2.6; SQL at `lagun/api/schema.py:169-175`; grouping at `178-190`.

Fields:

| JSON field | Source | Type | Notes |
|---|---|---|---|
| `name` | `INDEX_NAME` | string | `PRIMARY` for the PK; user names otherwise |
| `columns` | `COLUMN_NAME` per `SEQ_IN_INDEX` | string[] | raw names; may be `[null]` for a functional index → response validation `500` |
| `is_unique` | `NON_UNIQUE == 0` | boolean | `NON_UNIQUE` is 0/1 (BIGINT) |
| `index_type` | `INDEX_TYPE` | string | `BTREE`, `HASH`, `FULLTEXT`, `SPATIAL`, server-specific |

- Ordering: `INDEX_NAME`, then `SEQ_IN_INDEX`; group order is first occurrence. On MariaDB 13.0.2 with indexes `i_btree`, `i_ft2`, `i_hash`, `i_pre`, `PRIMARY`, the response order was exactly `i_btree, i_ft2, i_hash, i_pre, PRIMARY`; `PRIMARY` is not forced first.
- A multi-column index returns all columns in sequence order; a composite example is `idx_ab` → `["a","b"]` (`tests/api/test_api_coverage_edges.py:44-73`).
- `is_unique` is false for FULLTEXT/SPATIAL indexes (they are non-unique), true for PRIMARY and unique indexes.
- Missing table → `[]`.
- No `SUB_PART`, `EXPRESSION`, `COLLATION`, `IS_VISIBLE`, `IGNORED`, `INDEX_COMMENT`, `CARDINALITY`, or `PACKED` is selected.

### 6.2 How functional, prefix, descending, and invisible indexes look

- **Functional index (MySQL 8):** `STATISTICS.COLUMN_NAME` is `NULL` and `EXPRESSION` holds the expression (not selected). The index appears in `list_indexes` with a null column element; `IndexInfo` requires `list[str]`, so serialization fails with `500`. The row-key query specifically skips any index containing a null column (`lagun/db/row_key.py:40-42,53-54`), so such an index is never chosen as a row key.
- **Prefix index:** `SUB_PART` is set but ignored. `INDEX idx (name(10))` is returned as `{"name":"idx","columns":["name"],"is_unique":…,"index_type":"BTREE"}`. The prefix length is lost; a client cannot reconstruct the index definition from this response. A unique prefix index is still selected as a row key (uniqueness of the prefix implies uniqueness of the full value).
- **Descending index:** `COLLATION='D'` is ignored; it looks like an ascending index. Recreating via the create-index endpoint produces an ascending index.
- **Invisible/ignored index:** MySQL 8 `IS_VISIBLE='NO'` / MariaDB `IGNORED='YES'` are ignored; the index is listed as normal. Row-key selection also does not check visibility, so an invisible unique index can be chosen.
- **Index type values:** MariaDB and MySQL versions can report server-specific values outside the create allowlist; the list is read-only and passes them through. The create endpoint only accepts `BTREE/HASH/FULLTEXT/SPATIAL` (`utils.py:38`), and FULLTEXT/SPATIAL are not valid in its `USING` position (§3.8).

### 6.3 Row-key selection (summary)

Full algorithm in §2.5. The endpoint returns:

```json
{"columns": ["..."], "kind": "primary" | "unique"}
{"columns": [], "kind": null}
```

- Primary preferred; then shortest; then lexicographically smallest index name.
- Indexes with any functional part or any nullable part are skipped.
- A missing table returns the empty object with `200`.
- `kind` is `"primary"` only when `INDEX_NAME.upper() == "PRIMARY"`; otherwise `"unique"` (`row_key.py:58-64`).

---

## 7. Request and response models

All models are Pydantic `BaseModel` in `lagun/models/schema.py`. Pydantic v2 defaults: unknown fields are **ignored**; strings are not coerced from numbers; booleans accept JSON booleans and the usual strings (`"true"`, `"false"`, `"1"`, `"0"`, `"yes"`, `"no"`, `"on"`, `"off"`); lists require JSON arrays. The SPA always sends proper JSON types. Response models serialize fields in declaration order and **include** `null` for optional fields (no `exclude_none`).

### 7.1 Requests

#### `ColumnDef` (`models/schema.py:42-49`) — element of `CreateTableRequest.columns`

| Field | Type | Required | Default | Constraints/notes |
|---|---|---|---|---|
| `name` | string | yes | — | non-empty enforced only by `quote_ident` → `500` |
| `type` | string | yes | — | blocklist-validated; raw rendering |
| `nullable` | boolean | no | `true` | false → ` NOT NULL`; true → no keyword |
| `auto_increment` | boolean | no | `false` | ` AUTO_INCREMENT`, any type |
| `primary_key` | boolean | no | `false` | collected into one `PRIMARY KEY (...)` line |
| `default` | string \| null | no | `null` | `format_default_clause(..., literal=false)` |
| `comment` | string \| null | no | `null` | truthy only; escaped |

No `default_is_literal`, charset/collation, on-update, generated, or position field.

#### `CreateTableRequest` (`models/schema.py:52-57`)

| Field | Type | Required | Default |
|---|---|---|---|
| `name` | string | yes | — |
| `columns` | ColumnDef[] | yes | — (may be empty) |
| `engine` | string | no | `"InnoDB"` |
| `charset` | string | no | `"utf8mb4"` |
| `collation` | string | no | `"utf8mb4_unicode_ci"` |

#### `CreateIndexRequest` (`models/schema.py:60-64`)

| Field | Type | Required | Default |
|---|---|---|---|
| `name` | string | yes | — |
| `columns` | string[] | yes | — (may be empty) |
| `unique` | boolean | no | `false` |
| `index_type` | string | no | `"BTREE"` |

#### `SetPrimaryKeyRequest` (`models/schema.py:67-68`)

| Field | Type | Required | Default |
|---|---|---|---|
| `columns` | string[] | yes | — (empty → HTTP 400) |

#### `AddColumnRequest` (`models/schema.py:71-77`)

| Field | Type | Required | Default |
|---|---|---|---|
| `name` | string | yes | — |
| `type` | string | yes | — |
| `nullable` | boolean | no | `true` |
| `default` | string \| null | no | `null` |
| `default_is_literal` | boolean | no | `false` |
| `comment` | string \| null | no | `null` |

#### `ModifyColumnRequest` (`models/schema.py:80-86`)

| Field | Type | Required | Default |
|---|---|---|---|
| `name` | string \| null | no | `null` (empty string also means no rename) |
| `type` | string | **yes** | — |
| `nullable` | boolean \| null | no | `null` (omitted clause; becomes nullable) |
| `default` | string \| null | no | `null` |
| `default_is_literal` | boolean | no | `false` |
| `comment` | string \| null | no | `null` |

### 7.2 Responses

#### `ColumnInfo` (`models/schema.py:7-16`) — field order as serialized

| Field | Type | Required |
|---|---|---|
| `name` | string | yes |
| `data_type` | string | yes |
| `column_type` | string | yes |
| `is_nullable` | boolean | yes |
| `column_default` | string \| null | no (always present, may be null) |
| `is_primary_key` | boolean | yes |
| `is_auto_increment` | boolean | yes |
| `extra` | string | yes |
| `comment` | string | yes |

#### `IndexInfo` (`models/schema.py:19-23`)

| Field | Type | Required |
|---|---|---|
| `name` | string | yes |
| `columns` | string[] | yes |
| `is_unique` | boolean | yes |
| `index_type` | string | yes |

#### `RowKeyInfo` (`models/schema.py:26-30`)

| Field | Type | Required | Default |
|---|---|---|---|
| `columns` | string[] | no | `[]` |
| `kind` | `"primary"` \| `"unique"` \| null | no | `null` |

Serialized always: `{"columns":[],"kind":null}` when empty (`lagun/models/schema.py:26-30`; verified with Pydantic).

#### `TableInfo` (`models/schema.py:33-39`)

| Field | Type | Required | Notes |
|---|---|---|---|
| `name` | string | yes | raw |
| `table_type` | string | yes | `BASE TABLE` / `VIEW` / server variants |
| `engine` | string \| null | no | null for views |
| `row_count` | integer \| null | no | estimate |
| `data_length` | integer \| null | no | bytes |
| `comment` | string | yes | null → `""`; MariaDB views often `"VIEW"` |

#### `TableDdlResult` (`models/schema.py:89-93`)

| Field | Type | Required |
|---|---|---|
| `ok` | boolean | yes (always `true` on success) |
| `sql` | string | yes |

#### `TableOperationResult` (`models/schema.py:96-99`)

| Field | Type | Required |
|---|---|---|
| `ok` | boolean | yes (always `true` on success) |

#### `AnalyzeTableResult` (`models/schema.py:102-108`)

| Field | Type | Required | Default |
|---|---|---|---|
| `ok` | boolean | yes | — |
| `analyzed` | boolean | yes | — |
| `row_count` | integer \| null | no | `null` |
| `data_length` | integer \| null | no | `null` |

Serialized always includes `row_count`/`data_length` (verified: `{"ok":true,"analyzed":false,"row_count":null,"data_length":null}`).

#### `CreateSqlResult` (`models/schema.py:111-112`)

| Field | Type | Required |
|---|---|---|
| `create_sql` | string | yes |

### 7.3 Validation error envelope

The FastAPI `422` body is not one of the app models; it is generated:

```json
{"detail": [
  {"type": "missing", "loc": ["body", "columns", 0, "type"],
   "msg": "Field required", "input": {"name": "c"}}
]}
```

- `loc` starts with `"body"`, `"query"`, or `"path"`; list indices are integers.
- `type` values seen: `missing`, `string_type`, `bool_parsing`, `list_type`, `too_long`, `json_invalid`.
- `input` is the offending value; some errors add `ctx`.
- The OpenAPI `ValidationError` schema omits `input`/`ctx` (`openapi.json`), but runtime responses include them with FastAPI 0.115/Pydantic 2.12.

---

## 8. Ordering summary

| Result | Order | Citation |
|---|---|---|
| Databases | `SHOW DATABASES` order, filtered; no app sort/dedupe | `schema.py:30-36` |
| Batch object keys | requested first-occurrence order after dedupe/blank removal | `schema.py:53,81` |
| Tables | `ORDER BY TABLE_SCHEMA, TABLE_NAME`; per-schema arrays in table-name order | `schema.py:49` |
| Columns | `ORDER BY ORDINAL_POSITION` | `schema.py:116` |
| Indexes | `ORDER BY INDEX_NAME, SEQ_IN_INDEX`; group first-occurrence, columns seq order; `PRIMARY` not forced first | `schema.py:173,178-190` |
| Functions | `ORDER BY ROUTINE_NAME` | `schema.py:206` |
| Row key | primary first, then shortest, then lexicographic index name | `row_key.py:51-69` |
| Error detail array | dependency order; body/query/path errors as FastAPI emits them | framework; `schema.py:71` |

The SPA re-sorts tables for display with `localeCompare(..., sensitivity:'base')` (`frontend/src/components/schema/SchemaTree.tsx:196-201`), but server responses remain in the order above.

---

## 9. Traps and edge cases

### 9.1 Table name case sensitivity and `lower_case_table_names`

MySQL/MariaDB resolve table/database names according to `lower_case_table_names` (0 = case-sensitive on case-sensitive filesystems, 1 = store lowercase, 2 = store as given but compare case-insensitively). The API never normalizes names:

- Metadata SELECTs use `TABLE_SCHEMA = %s AND TABLE_NAME = %s`; `information_schema` string columns commonly use a case-insensitive collation, so a case-only mismatch may still return metadata.
- DDL and `SHOW CREATE TABLE` interpolate the exact quoted name; under `lower_case_table_names=0` a case mismatch is a different table and fails (`500`).
- Therefore a request can return columns/indexes but fail `create_sql`/drop/truncate for the same spelling. Always use the spelling returned by `list_tables`/`TableInfo.name`.
- Batch grouping keys on the returned `TABLE_SCHEMA` (`schema.py:55`); if the server returns a different spelling than requested, the dict lookup can raise `KeyError` → `500`. On a MariaDB 13.0.2 probe, `WHERE TABLE_SCHEMA='LAGUN_SPEC_PROBE'` returned the compared literal spelling in `TABLE_SCHEMA`; MySQL 8 may return the stored spelling. Do not assume byte equality; key by a case-insensitive/requested mapping if porting.
- Scope membership is exact and case-sensitive (`scope.py:82`), independent of the server's table-name case rules. A session scoped to `App` cannot request `app`, even if the server treats them as the same schema.
- Index names are case-insensitive in MySQL/MariaDB; `row_key` compares `INDEX_NAME.upper() == "PRIMARY"`, so a name that upper-cases to `PRIMARY` would be treated as primary. Column names are case-insensitive for lookup; responses preserve server spelling.

### 9.2 Backtick escaping and URL/path issues

- `quote_ident` only doubles backticks and rejects empty/NUL (`utils.py:10-21`). A name containing a newline/tab/control character other than NUL is quoted verbatim; MySQL may accept or reject it. Do not add “smart” escaping.
- Backticks in path names are URL-safe and survive; `quote_ident` handles them. `SHOW CREATE TABLE` returns doubled backticks inside identifiers; return that text unchanged.
- The SPA does **not** percent-encode `db`/`table`/`column` in path templates (`frontend/src/api/client.ts:225-255,361-416`). Names with `/` cannot be reached (Python returns 404 even for `%2F`), names with `?`/`#` truncate the URL, and `%` sequences may be decoded unexpectedly. Batch query names use `URLSearchParams` and are safe (`client.ts:227-233`). The Rust router should decode path segments once; accepting `%2F` as an identifier would be a superset.
- A literal `%` in an identifier is safe in Python because DDL is executed with no args (PyMySQL does not `%`-format when `args is None`), and metadata names are bind parameters. Do not treat `%` as a placeholder in the Rust SQL builder.

### 9.3 MariaDB vs MySQL metadata/default differences

- **Default representation:** MariaDB 10.2+ returns literal defaults quoted (`'pending'`, `'it''s'`, `'{}'`) and expression defaults unquoted (`current_timestamp()`, `curdate()`, `uuid()`); MySQL 8 generally returns literals unquoted and expressions in server-normalized form. MariaDB releases also differ on the no-default representation: 13.0.2 returned SQL NULL, while 10.11/11.4 are reported to return the string `"NULL"`. The API passes the text through, so the SPA sees different values by server/version (`schema.py:126`). Do not “fix” this in the rewrite.
- **Round-trip caveat:** The SPA's `parseDefaultValue` does not strip MariaDB's outer quotes (`frontend/src/components/table/EditColumnDialog.tsx:41-57`); saving a modified column then sends the quoted text as a literal, and `escape_string_literal` quotes it again. This is existing behavior caused by raw passthrough. Preserving raw values is contract-faithful; changing normalization changes the SPA's edit result.
- **`EXTRA`:** MySQL 8 may use `DEFAULT_GENERATED` and/or `on update CURRENT_TIMESTAMP`; MariaDB uses `on update current_timestamp()`/`current_timestamp(6)`. The `auto_increment` substring test is true only for real auto-increment columns (`schema.py:128`), regardless of the other tokens.
- **JSON:** MariaDB's `JSON` is `LONGTEXT` plus a `json_valid` check and accepts literal defaults (`DEFAULT '{}'`). MySQL 8's JSON type requires an expression default (`DEFAULT ('{}')` or `DEFAULT (JSON_OBJECT())`); the create/add endpoints have no literal flag for create and their expression allowlist does not include JSON functions or parenthesized literals, so `DEFAULT '{}'` is generated and MySQL rejects it (1101/1067) → `500`. A default of `JSON_OBJECT()` is quoted as a string and also rejected. There is no JSON-specific handling.
- **Functional indexes:** MySQL 8 supports them; `STATISTICS.COLUMN_NAME` is NULL and `EXPRESSION` holds the expression. MariaDB (through 13.0.2) does not support them. The indexes endpoint returns `500` on MySQL functional indexes; row-key skips them.
- **Index types:** MariaDB can report `RTREE`/other values; MySQL 8 reports `BTREE`, `HASH`, `FULLTEXT`, `SPATIAL`. The list endpoint passes them through; the create endpoint's allowlist is narrower and its `USING FULLTEXT/SPATIAL` form is invalid on both (§3.8).
- **Statistics cache:** MySQL 8 serves `TABLES.TABLE_ROWS`/`DATA_LENGTH` from a statistics cache controlled by `information_schema_stats_expiry` (default 24h); MariaDB 13.0.2 has no such variable (`ERROR 1193 Unknown system variable`). The endpoint returns whatever the follow-up SELECT reports; do not assume `ANALYZE` always changes the next read. `TABLE_ROWS` is an estimate for InnoDB.
- **`SHOW CREATE TABLE`:** Output differs by version (integer display widths, `DEFAULT` quoting/case, `COLLATE`, `CHECK` constraints, `DEFAULT ENCRYPTION`, partitions, `AUTO_INCREMENT=N`). The endpoint returns it verbatim; no cross-server normalization.
- **Zero dates:** With permissive `sql_mode`, MariaDB stores `DEFAULT '0000-00-00'` and `information_schema` returns the quoted string; MySQL 8's default strict/`NO_ZERO_DATE` modes reject such DDL. A default read from a permissive server may not be re-creatable on a strict one. No normalization or zero-date check exists.
- **`lower_case_table_names`** defaults differ by platform/version; see §9.1.

### 9.4 JSON defaults and enum rendering

- **JSON:** See §9.3. There is no `default_is_literal` on `CreateTableRequest`/`ColumnDef`; `"{}"` is always a quoted literal. On MySQL 8 this fails for JSON columns; on MariaDB it works. On add/modify, `default_is_literal=true` still produces a quoted literal, not a parenthesized expression, so it does not help MySQL JSON. The only way to create a MySQL JSON expression default through these endpoints is to smuggle a parenthesized expression into `type` (not recommended; the type allowlist rejects quotes but allows parentheses), or to run DDL through the query endpoint.
- **Enum/SET:** `column_type` reports `enum('a','b')`/`set('a','b')`. `validate_col_type` rejects the single quotes (`utils.py:78`), so the SPA's modify dialog, which sends `column.column_type` as the new type (`EditColumnDialog.tsx:129-131,178-190`), cannot save any enum/set column: `500`. The create-table dialog's common types do not include enum, but a custom type with quotes would also fail. The rewrite must either preserve this limitation or add safe enum parsing as a deliberate improvement.
- **BIT literals:** a default like `b'0'` is not preserved as a bit literal. `format_default_clause` does not recognize it, so `escape_string_literal` doubles the quote and emits `DEFAULT 'b''0'` (a string default); the server may reject that for a `BIT` column. The API has no bit-literal mode.

### 9.5 `information_schema` performance and locking

- The batch table endpoint exists to avoid one request per schema (`schema.py:73-77`); it runs one `IN (...)` query for up to 256 schemas. There is no pagination for tables, columns, indexes, or functions.
- Columns, indexes, and row-key each run a separate `information_schema` query per table; the frontend caches them (`schemaStore.ts:200-243`) but opening a new table costs up to three metadata queries plus data. `information_schema.COLUMNS`/`STATISTICS` can be expensive on MySQL 5.7/MariaDB with many tables; MySQL 8's data dictionary is faster but `TABLES` dynamic stats are cached (`information_schema_stats_expiry`).
- `ANALYZE TABLE` takes metadata/table locks and can block reads/writes; the 600s throttle and 1 GiB automatic skip are the only mitigations (`table_ops.py:33-36`). The cache is per process (multi-worker duplicates work) and is not invalidated by create/drop/truncate/alter (only session deletion, `session_store.py:649-653`). A dropped/recreated table within the window keeps the old throttle entry, so the automatic path reports `analyzed:false` and current stats without analyzing.
- `ANALYZE TABLE` may return `Msg_type=Error` without raising (observed for views on MariaDB); the handler ignores it and reports `analyzed:true` (`table_ops.py:163-166`). MySQL may raise instead. The handler does not check whether the table exists before ANALYZE; missing → 1146 → `500`.
- `SHOW CREATE TABLE` needs metadata locks and privileges (`SHOW VIEW` for views); failures are `500`.

### 9.6 `DEFINER` clauses

- `create_sql` for a view returns the server's ``CREATE ALGORITHM=… DEFINER=`user`@`host` SQL SECURITY … VIEW …`` verbatim (`schema.py:226-230`). There is no redaction, rewrite, or privilege check beyond the database user's grants. On MariaDB, `SHOW CREATE TABLE` on a view returns four columns; `row[1]` is still the DDL.
- `SHOW CREATE TABLE` for tables can include `/*!… */` version comments, partitions, foreign keys, checks, and table options; all are returned verbatim. Do not strip executable comments or re-render the DDL in Rust.
- Stored function names are listed, but no function DDL/definer is exposed by these endpoints (`schema.py:202-210`). Procedures are not listed.

### 9.7 Other traps

- **`MODIFY COLUMN` is destructive/full-redefinition.** Omitting `nullable` makes the column nullable; omitting `default`/`comment` drops them; `AUTO_INCREMENT`/`ON UPDATE`/generated/charset/collation are lost (`table_ops.py:319-346`). Use `CHANGE` vs `MODIFY` exactly as above; `name` equal to the path uses `MODIFY`.
- **`create_table` default has no literal mode.** `"NULL"` becomes unquoted `DEFAULT NULL`; `"CURRENT_TIMESTAMP"` becomes an expression; numeric strings are quoted. Add/modify have `default_is_literal`.
- **Empty lists are not pre-validated** for create-table columns, create-index columns, or create-table PK columns (the PK list is derived; no separate field). Empty columns produce server syntax errors → `500`; empty `SetPrimaryKeyRequest.columns` is the one `400`.
- **No existence checks on metadata.** Columns/indexes/row-key return `[]`/empty object for missing tables; table list returns `[]` for missing schemas; `create_sql` is the exception (`500`). Do not add `404`s.
- **DDL failures are `500` plain text**, not `{ok:false}`. The SPA displays `HTTP 500 Internal Server Error`. A Rust port that returns JSON details changes the visible contract and may leak driver text.
- **`set_primary_key` fallback is string-based.** Match error 1091 or the message `can't drop 'primary'`; other errors (duplicate values, missing column, auto-increment) must re-raise. On modern servers the combined ALTER is atomic; do not manually drop the old PK first.
- **Drop PK on an auto-increment column fails** (1075); the UI test works around it by modifying the column first (`tests/api/test_table_ops.py:194-205`).
- **Views:** metadata endpoints include them; `create_sql` works and includes DEFINER; `DROP TABLE` (1965 on MariaDB, 1347 on MySQL), `TRUNCATE` (MariaDB 1146; MySQL may differ), and `ALTER` (1347) do not behave like tables. `ANALYZE` on a MariaDB view returns a status error without raising, so the endpoint reports `analyzed:true` with null stats; MySQL may raise instead (`500`).
- **System schemas are only hidden from `/databases`.** `/databases/mysql/tables` and `/databases/information_schema/tables` work for an unrestricted session (scope permitting); the schema endpoint does no extra system check.
- **`TableInfo.comment` for a view is server-dependent** (MariaDB 13.0.2 returns `"VIEW"`); it is passed through, not blanked.
- **`ANALYZE` stats are estimates.** `TABLE_ROWS` is not exact for InnoDB; tests use a tiny table. Do not use it as a count.
- **Numeric/boolean JSON types:** `default` is a string; `nullable`/`unique`/`force` are booleans. Pydantic accepts `"false"`/`0` for booleans; serde's default bool does not. If exact client compatibility beyond the SPA matters, add a permissive bool deserializer.
- **`databases` list length** is checked before dedupe: 257 duplicates → `422`; 1 blank → manual `422` after session lookup; 1 valid + 1 blank → valid.
- **Content-type/body validation** happens before session/scope in local mode; LDAP middleware can return `404` first. Preserve this ordering if tests cover it.

---

## 10. Test traceability

The Python tests pin the following behavior; the Rust port should reproduce these cases.

| Test | What it pins |
|---|---|
| `tests/api/test_schema.py:4-13` | `/databases` includes the test DB; excludes all four system DBs |
| `tests/api/test_schema.py:16-18` | missing session → `404` |
| `tests/api/test_schema.py:21-30` | single-schema table list; `users` is `BASE TABLE`, `InnoDB` |
| `tests/api/test_schema.py:33-58` | batch keys every requested schema including absent → `[]`; ordering/grouping |
| `tests/api/test_schema.py:61-69` | repeated schema deduplicated |
| `tests/api/test_schema.py:72-82` | missing/257 databases → `422` |
| `tests/api/test_schema.py:85-116` | batch scope: out-of-scope `mysql` → `403`, no data |
| `tests/api/test_schema.py:119-136` | column order `id,name,age`; PK/auto-increment/nullability |
| `tests/api/test_schema.py:139-150` | `PRIMARY` appears, unique, contains `id` |
| `tests/api/test_schema.py:153-174` | row-key primary and unique cases |
| `tests/api/test_schema.py:177-198` | keyless/nullable-unique → `{"columns":[],"kind":null}` |
| `tests/api/test_schema.py:201-208` | `create_sql` contains `CREATE TABLE`/table/column |
| `tests/api/test_table_ops.py:9-44` | create/drop table, status 201/200, table appears/disappears |
| `tests/api/test_table_ops.py:47-57` | forced analyze: `ok`, `analyzed`, row_count, data_length |
| `tests/api/test_table_ops.py:60-75` | throttle: second automatic `analyzed:false`, stats still present; force true |
| `tests/api/test_table_ops.py:78-84` | missing session analyze → `404` |
| `tests/api/test_table_ops.py:87-95` | table listing does not populate analyze cache |
| `tests/api/test_table_ops.py:98-112` | truncate status/ok, count 0 |
| `tests/api/test_table_ops.py:120-169` | create/drop index, unique flag |
| `tests/api/test_table_ops.py:177-191` | set PK on no-PK table → 201 |
| `tests/api/test_table_ops.py:194-205` | drop PK after removing auto-increment |
| `tests/api/test_table_ops.py:213-225` | add column appears |
| `tests/api/test_table_ops.py:228-246` | expression default `CURRENT_TIMESTAMP` not quoted; read-back starts with it |
| `tests/api/test_table_ops.py:249-261` | `default_is_literal` forces quotes |
| `tests/api/test_table_ops.py:264-275` | `CURRENT_DATE`/`CURRENT_TIME` parenthesized defaults |
| `tests/api/test_table_ops.py:278-320` | modify type, rename, drop column |
| `tests/api/test_api_coverage_edges.py:13-41` | all schema routes 404 for unknown session; batch blank `422` |
| `tests/api/test_api_coverage_edges.py:44-73` | functions list; multiple index groups/order of columns |
| `tests/api/test_api_coverage_edges.py:106-146` | cache clear; size skip `analyzed:false`; empty PK `400`; omitted nullable has no `NOT NULL`; PK replacement contains `DROP PRIMARY KEY` |
| `tests/api/test_api_coverage_edges.py:163-194` | non-1091 PK failure re-raises |
| `tests/api/test_scope_enforcement.py:107-163,171-220` | every schema/DDL route rejects out-of-scope DB before pool access |
| `tests/api/test_scope_enforcement.py:905-937` | `/databases` filtered to scope; unrestricted keeps non-system list |
| `tests/unit/test_utils.py:24-58` | `quote_ident` cases (backticks, spaces, Unicode, empty/NUL) |
| `tests/unit/test_utils.py:66-146` | engine/index/charset/collation/type validation |
| `tests/unit/test_utils.py:205-288` | string/default formatting and escaping |

---

## 11. Rust port checklist

1. **Routes/statuses.** Mount all routes under `/api/v1`. Return `201` for create-table, create-index, set-PK, add-column; `200` for the rest. No `Location`.
2. **Models.** Mirror field names/types/defaults exactly. Serialize optional response fields as `null` (no `skip_serializing_if`). Do not add fields. Ignore unknown input fields. Keep struct field order for JSON key order.
3. **Batch object order.** Use `IndexMap<String, Vec<TableInfo>>` (the crate already depends on `indexmap`) and insert requested schemas in deduped request order, including absent ones with `[]`.
4. **Query extraction.** Preserve repeated `databases` values; do not comma-split. Enforce 1..=256 items before dedupe; then dedupe/blank-filter; then manual `422 "No databases requested"`. `RawQuery` + `form_urlencoded` is the safest axum approach; `Query<Vec<(String,String)>>` is also workable but verify duplicate handling. Implement Pydantic-compatible bool parsing for `force` if matching non-SPA clients matters.
5. **Validation errors.** Axum's default `Json`/`Query`/`Path` rejections are plain text; FastAPI returns `{"detail":[...]}` `422`. Add a custom extractor/rejection handler if contract tests or the SPA's error display require FastAPI's shape (`detail` array with `loc`/`msg`/`input`).
6. **Session/scope.** Port §1.4 exactly, including managed ceiling, empty-intersection `frozenset`, exact case-sensitive membership, and `filter_databases` order. Check scope before any SQL/pool acquisition.
7. **Error mapping.** To match the Python wire contract: `ValueError`/validation and SQLx query errors → `500` plain text `Internal Server Error`; pool acquisition timeout → `503` with `Retry-After: 1` and the exact detail; connection failure → `502` with the exact detail; host policy → `403`. If you choose structured JSON 500s instead, document the deliberate divergence and update the SPA-visible behavior.
8. **SQL builders.** Port `quote_ident`, `validate_col_type`, `validate_engine`, `validate_index_type`, `validate_charset`, `validate_collation`, `escape_string_literal`, and `format_default_clause` byte-for-byte. Preserve the trailing-newline quirk of Python's `$` for charset/collation (use a regex that explicitly allows one final `\n`, or reject it deliberately). Preserve the blocklist (not allowlist) for `type`; preserving it is required for current custom-type compatibility.
9. **Exact SQL strings.** Use the templates in §3.1/3.5/3.6/3.8/3.10/3.11. No trailing semicolons, no extra spaces, `",\n"` + two-space indent for create table, `", "` for column lists, `" DEFAULT "`/`" NOT NULL"` exactly as above. Return the same string in `sql`.
10. **Metadata queries.** Use bind parameters for `db`/`table` in `information_schema` SELECTs; use quoted identifiers only for DDL and `SHOW CREATE TABLE`. Preserve server row order; do not client-sort tables/indexes/functions. Map `TABLE_SCHEMA` carefully if grouping by returned value.
11. **Row-key.** Port the candidate filter/rank exactly: skip NULL column and nullable parts, prefer primary, then shortest, then index name. Return `{"columns":[],"kind":null}` for none/missing.
12. **Analyze.** Port the 600s per-process cache keyed by `(session_id, db, table)`, the 1 GiB automatic skip (`>=`), force bypass, the extra stats SELECT, and cache invalidation only on session deletion/explicit call. Drain the ANALYZE result set. Do not treat `Msg_type=Error` rows as failures if matching Python. Use `Instant`.
13. **Column metadata.** Select exactly the eight fields and apply the listed normalizations (`YES`, `PRI`, substring `auto_increment`, `extra`/`comment` null→`""`). Do not add charset/collation/generated-expression/on-update fields; clients rely on `extra`/`create_sql` for those. With sqlx, decode `TABLE_ROWS`/`DATA_LENGTH` as `Option<u64>` (BIGINT UNSIGNED) and `COLUMN_NAME` in `STATISTICS` as `Option<String>` (functional parts).
14. **Index metadata.** Select exactly four fields and group by name in server order. Handle `COLUMN_NAME IS NULL` explicitly: Python fails with `500`; decide whether to preserve that or skip/represent the expression. Preserve prefix/descending/invisible data loss as-is unless the SPA is changed.
15. **DDL semantics.** No `IF EXISTS`, no transactions, autocommit, fully qualified names, no `USE`. Match the PK fallback's 1091/message test. Match `MODIFY`'s full-redefinition and tri-state nullable behavior. Match create-table's lack of literal defaults and auto-increment/PK fields.
16. **Path decoding.** Decode each segment once; preserve names byte-for-byte. Do not normalize case or Unicode. A name containing `/` is unreachable in the Python router; matching that limitation is acceptable.
17. **Tests.** Port the cases in §10, including exact SQL fragments, nulls, ordering, 403-before-pool, 400-before-session for empty PK, 422-before-404 in local mode, and the plain-text `500`.

---

### Appendix A: Tiny response examples

```json
// GET .../databases
["app_db", "lagun_test"]

// GET .../databases/app_db/tables
[
  {"name":"users","table_type":"BASE TABLE","engine":"InnoDB",
   "row_count":2,"data_length":16384,"comment":""},
  {"name":"user_view","table_type":"VIEW","engine":null,
   "row_count":null,"data_length":null,"comment":"VIEW"}
]

// GET .../tables/users/columns
[
  {"name":"id","data_type":"int","column_type":"int(11)","is_nullable":false,
   "column_default":null,"is_primary_key":true,"is_auto_increment":true,
   "extra":"auto_increment","comment":""}
]

// GET .../tables/users/row-key
{"columns":["id"],"kind":"primary"}

// GET .../tables/users/indexes
[{"name":"PRIMARY","columns":["id"],"is_unique":true,"index_type":"BTREE"}]

// GET .../tables/users/create_sql
{"create_sql":"CREATE TABLE `users` (\n  `id` int(11) NOT NULL AUTO_INCREMENT,\n  ...\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"}

// POST .../tables/users/analyze?force=true
{"ok":true,"analyzed":true,"row_count":2,"data_length":16384}

// POST .../tables  (201)
{"ok":true,"sql":"CREATE TABLE `db`.`t` (\n  `id` INT NOT NULL,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci"}
```

### Appendix B: FastAPI/Pydantic behavior worth reproducing

- Unknown JSON fields are ignored (`BaseModel` default), not rejected.
- Missing required fields and wrong JSON types are `422`, never `400`.
- A JSON `null` for a non-optional string (`name`, `type`, `columns`) is `422`; `null` is accepted for `default`, `comment`, `name` in `ModifyColumnRequest`, and `nullable` there.
- Pydantic bool coercion accepts `"true"/"false"/"1"/"0"/"yes"/"no"/"on"/"off"`; serde's default bool does not. The SPA sends real booleans and `force=true|false`.
- Pydantic strings do not accept numbers (`name:1` → `422`); serde `String` behaves the same.
- Response models are validated on the way out; a `None` in `IndexInfo.columns` or a non-string in a required field becomes a `500` (handler-level `ValidationError` → Starlette default), not a partial response.
- `dict` response key order is insertion order; `IndexMap`/serde preserve it.
- JSON is UTF-8 and not ASCII-escaped by FastAPI's `JSONResponse`; preserve non-ASCII names in responses.
