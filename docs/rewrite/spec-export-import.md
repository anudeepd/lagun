# Export, import, and large-write behavior

Behavioral specification for the Rust rewrite of Lagun's FastAPI backend, derived
from the Python checkout at `/Users/puppyseal/Documents/code_repos/lagun`.
All citations are to that checkout. The target keeps the `/api/v1` HTTP surface
and the existing React SPA byte-for-byte compatible.

Source modules:

- `lagun/api/export.py` (817 lines)
- `lagun/api/import_data.py` (759 lines)
- `lagun/api/sql_script.py` (statement splitter used by both)
- `lagun/db/utils.py` (`quote_ident`, `escape_value`, `format_mysql_time`)
- `lagun/api/scope.py` (database allowlist)
- `lagun/api/sql_analysis.py` (scope and statement classification)
- `lagun/api/query.py` (large-write endpoints; section 3 is a compatibility summary)
- `lagun/models/query.py` (large-write request/response models)
- `lagun/limits.py` (`LAGUN_QUERY_MAX_RESULT_ROWS`)

## Endpoint inventory

| Method | Path | Request body | Success body |
|---|---|---|---|
| POST | `/api/v1/sessions/{session_id}/export` | JSON `ExportRequest` | streamed file, 200 |
| POST | `/api/v1/sessions/{session_id}/export/download` | `multipart/form-data` field `config` (JSON string) | streamed file, 200 |
| POST | `/api/v1/sessions/{session_id}/import/preview` | multipart fields `file`, `config` (JSON string) | JSON `PreviewResult` |
| POST | `/api/v1/sessions/{session_id}/import` | multipart fields `file`, `config` (JSON string) | JSON `ImportResult` |
| POST | `/api/v1/sessions/{session_id}/query/script/validate` | JSON `ScriptQueryRequest` | JSON `ScriptQueryValidationResult` |
| POST | `/api/v1/sessions/{session_id}/query/script` | JSON `ScriptQueryRequest` | JSON `ScriptQueryResult` |
| POST | `/api/v1/sessions/{session_id}/query/script/sequential` | JSON `SequentialScriptRequest` | JSON `SequentialScriptResult` |
| DELETE | `/api/v1/sessions/{session_id}/query/script/{execution_id}` | none | JSON `QueryKillResult` |
| DELETE | `/api/v1/sessions/{session_id}/rows` | JSON `RowDeleteRequest` | JSON `RowDeleteResult` |

The export routes are mounted under the `/api/v1` prefix in
`lagun/main.py:442-448`. The import routes are defined at
`lagun/api/import_data.py:727-759`; export routes at
`lagun/api/export.py:500-519`; large-write routes at
`lagun/api/query.py:972-1019, 1261-1265, 1505-1539, 1860`.

The backend has **no JSON export format**. `format` accepts only `insert`,
`delete`, `delete+insert`, and `csv` (`lagun/api/export.py:418-432`). The SPA's
`json` option is built client-side only when exporting already-loaded grid rows;
it never reaches this API (`frontend/src/components/table/ExportDialog.tsx:100-110, 400-410`).
There is also no request field for selected columns, a row limit, or a WHERE
filter. Columns come from the SQL result set (or `SELECT *` for a table), and a
WHERE filter can only be supplied through `sql` or `pk_values`.

---

## 1. Export

### 1.1 Request transport and validation order

`POST /sessions/{id}/export` takes the request as an `application/json` body
model (`ExportRequest`). FastAPI validates the body before the handler runs, so
an invalid body returns 422 even for a nonexistent session
(`lagun/api/export.py:500-506`; FastAPI request-model behavior).

`POST /sessions/{id}/export/download` takes a multipart form field named
`config` whose value is a JSON document; the handler parses it with
`ExportRequest.model_validate_json` (`lagun/api/export.py:509-519`). The
response is identical to the inline route. A malformed or invalid config returns
422 with `detail` equal to `ValidationError.errors(include_context=False)`
(`lagun/api/export.py:515-518`). A missing `config` field is a normal FastAPI
multipart 422 before the handler.

Handler validation order for both routes (`lagun/api/export.py:522-543`):

1. Session lookup. Missing session -> 404 `{"detail":"Session not found"}`.
2. Both `sql` and a truthy `table` -> 400
   `Provide either 'table' or 'sql', not both`. A Pydantic model-level error can
   fire before this handler check; notably `sql` + `format=delete` is 422
   `DELETE exports require a table` even when `table` is also present.
3. `require_db_scope(session, req.database)` -> 403 if outside the allowlist.
4. If `sql` is set and the session has a finite scope, every schema referenced
   by the SQL must be in scope, except MySQL introspection schemas.
5. Parse/validate the SQL or build the table SELECT.
6. `get_pool(session_id)`.
7. Build the generator and acquire an export concurrency slot.

For the inline route, step 1 happens after FastAPI body validation. For the
download route, step 1 happens after manual config parsing. Thus the order of
404/422 differs between routes; see section 6.

The 403 message is exactly
`Database '{db}' is not in this connection's allowed databases.`
(`lagun/api/scope.py:36, 77-83`). Scope membership is an exact, case-sensitive
string comparison; only the introspection-exemption check lowercases the schema
name (`lagun/api/export.py:533-537`; `lagun/api/sql_analysis.py:45-48`).

### 1.2 `ExportRequest` model

Defined at `lagun/api/export.py:418-478`. Extra JSON fields are ignored by
Pydantic's default configuration. Pydantic's lax coercion applies to the JSON
body: numeric strings are accepted for `batch_size`, and booleans/numbers have
the usual Pydantic v2 coercions. Rust deserialization must decide whether to
match that laxness; the SPA sends correctly typed values.

| Field | Type | Default | Constraints / semantics |
|---|---|---|---|
| `database` | string | required | Passed through `quote_ident`; must be non-empty and contain no NUL (`export.py:475`; `db/utils.py:10-21`). Leading/trailing spaces are legal. |
| `table` | string or null | `null` | If truthy, passed through `quote_ident` (`export.py:476-477`). Empty string is treated as absent by the handler. |
| `sql` | string or null | `null` | Raw SELECT text. Mutually exclusive with a truthy `table` at the handler, not at model validation. |
| `format` | `"insert" \| "delete" \| "delete+insert" \| "csv"` | `"insert"` | Literal; anything else is 422. No JSON. |
| `batch_size` | integer | `500` | 1..10,000 inclusive (`export.py:423`). Fetch size is `min(batch_size, 1000)` (`export.py:577`). Does not cap total rows. |
| `insert_mode` | `"batch" \| "single"` | `"single"` | Used by insert and delete+insert; ignored by delete and csv. |
| `include_schema` | boolean | `false` | Qualifies emitted SQL target and comment label; does not change the filename. |
| `exclude_auto_increment` | boolean | `false` | Only effective for a table export with a non-empty `table`; no-op for raw SQL (`export.py:404-415`). |
| `pk_values` | array of objects or null | `null` | Each object is `{column: JSON value}`; scalar values are the intended case, but Pydantic accepts nested values and `escape_value` then falls back to Python `str()`. Requires a table; must be non-empty; each object non-empty; at most 10,000 objects; total key count at most 50,000; every key passed through `quote_ident` (`export.py:463-474`). Used to build `WHERE (c1 = v1 AND ...) OR (...)`. |
| `csv_delimiter` | string | `","` | At most 1 character; must not be empty (`export.py:434-446`). Must differ from a non-empty `csv_quotechar` and a non-empty `csv_escapechar` (`export.py:455-460`). |
| `csv_quotechar` | string | `"\""` | At most 1 character; empty disables quoting (`export.py:434-439`). |
| `csv_escapechar` | string | `""` | At most 1 character; empty means default behavior (`export.py:434-439`). |
| `csv_lineterminator` | string | `"\r\n"` | Exactly one of `"\r\n"`, `"\n"`, `"\r"` (`export.py:448-453`). |
| `csv_encoding` | `"utf-8" \| "utf-8-sig" \| "ascii"` | `"utf-8"` | Literal. `utf-8-sig` writes a UTF-8 BOM; `ascii` replaces unencodable characters with `?`. |

Model-level messages (`lagun/api/export.py:455-478`):

- `csv_delimiter and csv_quotechar must differ`
- `csv_escapechar and csv_delimiter must differ`
- `DELETE exports require a table` (raised whenever `sql` is set and format is
  `delete` or `delete+insert`, even if `table` was also supplied; the message is
  misleading but exact)
- `pk_values require a table`
- `pk_values must contain non-empty key objects`
- `pk_values cannot contain more than 10,000 rows`
- `pk_values contains too many key columns`
- `Invalid identifier: {name!r}` from `quote_ident`

Field-validator messages:

- `must be 0 or 1 characters` for delimiter/quote/escape too long
- `delimiter must not be empty`
- `must be CRLF, LF, or CR`
- invalid `format` is the Pydantic literal error
  `Input should be 'insert', 'delete', 'delete+insert' or 'csv'`

Pydantic wraps field/model `ValueError`s as `msg` prefixed with `Value error, `.
Example observed with FastAPI 0.115.14 / Pydantic 2.12.5:

```json
{"detail":[{"type":"value_error","loc":["body","csv_delimiter"],
"msg":"Value error, delimiter must not be empty","input":"",
"ctx":{"error":{}}}]}
```

For the manual download/import parsers, `ctx` is omitted and a Pydantic `url`
field is present, e.g.:

```json
{"detail":[{"type":"value_error","loc":["csv_delimiter"],
"msg":"Value error, delimiter must not be empty","input":"",
"url":"https://errors.pydantic.dev/2.12/v/value_error"}]}
```

Do not depend on the exact `url` or `ctx` representation for the SPA; it only
displays the message. It does depend on status 422 and the `detail` shape.

### 1.3 Building the SELECT

If `sql` is supplied (`lagun/api/export.py:539-562`):

1. `split_sql_script(req.sql)` splits on semicolons outside quotes/comments with
   `mysql_delimiter=False` (`lagun/api/sql_script.py:261-266`).
2. A `SqlScriptError` becomes 400
   `Invalid export query: {error}`.
3. The script must split into exactly one statement; otherwise 400
   `Export query must contain one SELECT statement`.
4. The stripped statement must not contain the literal `/*!` anywhere; otherwise
   400 `Export query must not contain an executable comment`.
5. It must match `^SELECT\b` case-insensitively after stripping; otherwise 400
   `Only SELECT statements are allowed for export`. Leading comments therefore
   fail this test, because the statement is only whitespace-stripped.
6. Ordinary comments are removed with
   `/\*.*?\*/ | --(?=[\s\x00-\x1f])[^\n]* | #[^\n]*` and the result scanned for
   `INTO OUTFILE`/`INTO DUMPFILE`; match -> 400
   `Export query must not write server-side files (INTO OUTFILE / INTO DUMPFILE)`
   (`export.py:44-45, 553-559`). `--(` is not a comment, matching MySQL's rule.
7. The uncommented text is scanned for `LOAD_FILE(`, `SLEEP(`, or `BENCHMARK(`
   (case-insensitive, optional whitespace before `(`); match -> 400
   `SQL contains disallowed functions` (`export.py:46-48, 560-561`).
8. The stripped original text (comments retained) is executed as the SELECT.
   No `LIMIT` is added and no row count is enforced. If the caller's SQL has a
   `LIMIT`, MySQL applies it; otherwise the entire result set streams.

This is a narrow syntactic refusal, not a safety proof. A stored function with
side effects, a write inside a different construct, or `/*!` inside a string
literal is not modeled. The `/*!` check is a raw substring search, so even
`SELECT '/*!'` is rejected.

If `table` is supplied (`lagun/api/export.py:563-572`):

```sql
SELECT * FROM `database`.`table`
```

No `ORDER BY` is added; row order is whatever the server returns. Then, if
`pk_values` is not null, append:

```sql
 WHERE (`c1` = v1 AND `c2` IS NULL) OR (`c1` = v2 ...)
```

Values are serialized with `escape_value`, column names with `quote_ident`
(`export.py:137-151, 352-355, 567-572`). `None` becomes `IS NULL`; otherwise
`= {escape_value(value)}`. Key order follows the JSON object's insertion order
in Python; Rust must use an order-preserving map if byte equality matters.

If neither is supplied: 400 `Provide either 'table' or 'sql'`
(`export.py:573-574`).

The target table label and SQL identifier:

- `tbl = req.table or "exported_data"` for insert/CSV; `"tbl"` fallback exists
  inside delete generators but is unreachable through a validated request.
- `_target_table_sql` emits `` `table` `` by default and
  `` `database`.`table` `` when `include_schema` is true.
- `_target_table_label` emits `table` or `database.table` for the comment line.
- Backticks inside identifiers are doubled by `quote_ident`; NUL and empty names
  are rejected (`db/utils.py:10-21`).
- Filenames always include the database, regardless of `include_schema`.

### 1.4 Auto-increment exclusion

Only when `exclude_auto_increment` is true **and** `req.table` is truthy
(`lagun/api/export.py:404-415`). Before opening the streaming cursor, a separate
short-lived pooled connection queries:

```sql
SELECT COLUMN_NAME
FROM information_schema.COLUMNS
WHERE TABLE_SCHEMA=%s AND TABLE_NAME=%s
  AND EXTRA LIKE '%auto_increment%'
ORDER BY ORDINAL_POSITION
```

(`export.py:358-393`). The returned names are removed from the output column
list. Values are still selected by position: `_kept_indexes` computes indices
from the unfiltered result columns, so no name-keyed remapping occurs
(`export.py:131-135, 319-324`). The metadata lookup uses the export deadline and
its own lease; a failure logs
`Failed to resolve auto-increment columns for %s.%s; export aborted` and
re-raises (`export.py:394-401`). The lookup deliberately happens before the
streaming lease so a pool of size 1 can complete the export
(`export.py:358-375`; test `tests/api/test_export.py:525-553`).

For `format=delete`, auto-increment filtering is not applied. For
`delete+insert`, the DELETE half still uses primary-key values from unfiltered
rows; only the INSERT column list and values drop the AI columns.

### 1.5 Concurrency gate

A process-global `asyncio.Semaphore` caps concurrent streams
(`lagun/api/export.py:61-70, 201-219`). The slot is acquired after all preflight
validation and `get_pool`, immediately before returning the response. It is
released by `_ExportStreamResponse.__call__`'s `finally`, including when the body
raises or the client disconnects (`export.py:222-263`). Consequently:

- At most `LAGUN_EXPORT_MAX_CONCURRENCY` exports hold a pooled connection and
  server-side cursor at once. Default 3; minimum 1. It is per process/worker.
- A request waits at most `LAGUN_EXPORT_QUEUE_TIMEOUT_SECONDS` (default 10,
  clamped minimum 0.1) for a slot.
- On expiry the response is HTTP 503:

```json
{"detail":"Server is busy exporting. Try again shortly."}
Retry-After: 5
```

(`export.py:210-219`). The slot is not consumed by 4xx validation failures
because acquisition happens last.

A pool-capacity failure is separate: the global exception handler returns 503
with `Retry-After: 1` and `{"detail": "Database is busy. Try again after active queries finish."}`
(`lagun/main.py:289-296`; `lagun/db/pool.py:101-108`). For exports, `get_pool` is
called before the response, but the actual pooled connection is acquired inside
the body generator. A capacity failure at that point is already after HTTP 200
and is therefore rendered as a text/plain failure marker, or as a silent CSV
truncation, not as a 503.

### 1.6 Streaming, deadline, and markers

Starlette sends `http.response.start` before pulling the first body chunk
(`export.py:222-237`). Therefore all database work after the handler returns
cannot change the HTTP status. The body is a `StreamingResponse`; SQL chunks are
Python `str` encoded as UTF-8 by Starlette, CSV chunks are already bytes. There
is no `Content-Length`; HTTP framing is chunked or HTTP/2. The app's
`GZipMiddleware` (minimum 1024 bytes, level 5) may gzip the stream when the
client accepts it (`lagun/main.py:119`); the byte contract below is the
decompressed body.

The deadline starts inside the generator, before the optional AI metadata
lookup, at `time.monotonic() + LAGUN_EXPORT_MAX_RUNTIME_SECONDS` (default 300 s).
Every database execute/fetch is bounded by the remaining budget, floored at
0.1 s; expiry raises `_ExportTimeout`
(`export.py:175-198, 283-302, 581-585, 642-645, 673-676, 727-729`). The error
message is:

```
Export exceeded the {seconds:g}-second limit after {exported} rows
```

For the default this is `Export exceeded the 300-second limit after N rows`.
`exported` is the count of rows already fetched into the current batch before
the failing await; it may include rows that were never written. The connection
that timed out is discarded, not returned to the pool (`export.py:266-280`).

The deadline is checked:

- before each `fetchmany` (`export.py:283-288`),
- inside each database await via the remaining timeout,
- not during string formatting, CSV encoding, or socket sends.

A slow client therefore holds its lease and slot past the nominal deadline while
Starlette awaits `send`; the bulkhead bounds how many such leases exist, not how
long one lasts (`export.py:61-64, 222-263`).

SQL formats append a completion line after a fully successful stream:

```
-- Lagun export complete: {exported} rows\n
```

(`export.py:154-161`). This is emitted even for zero rows. If the body raises
after headers have gone out, `_ExportStreamResponse` appends, for `text/plain`
only:

```
-- Lagun export FAILED: {error}\n
```

as a final body chunk, then re-raises the original exception (`export.py:164-172,
239-263`). It is a byte chunk, not a rewritten line: if the failure happens
mid-row, the marker can follow a partial token rather than start at a line
boundary. If the generator fails before its first chunk, the SQL body is just
that FAILED line; the CSV body is empty. CSV passes `failure_marker=None`, so a
failed/truncated CSV has no in-band marker; the only signals are a truncated row
set, a transport error, or a missing expected row count. The SPA checks the SQL
completion regex
`/\n-- Lagun export complete: \d+ rows\n$/` and scans the last 64 KiB for the
FAILED marker (`frontend/src/components/table/ExportDialog.tsx:216-295`). The
scan is a plain `indexOf`, so a data value that itself contains
`-- Lagun export FAILED: ` can be mistaken for an export failure.

Chunking is not a contract. SQL generators buffer strings in a `StringIO` and
flush after a row when `buf.tell() >= 256*1024` characters (`export.py:60,
598-613`). `StringIO.tell()` counts Unicode characters, not bytes. A single row
larger than 256 KiB is flushed after that row. `delete+insert` in batch mode
builds one buffer per fetch batch and yields it whole without the 256 KiB check
(`export.py:709-724`). CSV buffers likewise, and may emit a header plus rows in
one chunk. Clients must treat chunk boundaries as arbitrary.

### 1.7 INSERT format

`insert_mode="single"` (default). Exact layout:

```
-- Lagun export: {label}
-- Format: INSERT (single)
<blank line>
INSERT INTO {target_sql} ({quoted_columns}) VALUES ({values});
...
-- Lagun export complete: {N} rows
```

Each row is one statement, one line ending `\n`. `target_sql` is `` `table` ``
or `` `database`.`table` ``. `quoted_columns` is a comma+space-separated list of
backticked result column names, in result order. `values` is a comma+space list
from `escape_value`.

`insert_mode="batch"`:

```
-- Lagun export: {label}
-- Format: INSERT (batch)
<blank line>
INSERT INTO {target} ({columns}) VALUES
(row1),
(row2),
...
(row_batch_size);
INSERT INTO ...   # if more rows
...
-- Lagun export complete: {N} rows
```

The first row of each statement is preceded by the `INSERT ... VALUES` header
and a newline; subsequent rows are preceded by `,\n`. When the counter reaches
`req.batch_size`, the current row is followed by `;\n` and the counter resets.
The counter persists across database fetch batches, so a 5,000-row batch spans
five 1,000-row fetches (`export.py:614-640`). If the stream ends with a partial
statement, it gets the final `;\n`. No statement is emitted for zero rows.

If every column is filtered out by `exclude_auto_increment`, `columns` is empty
and the emitted statement is ``INSERT INTO `t` () VALUES ();`` (or
`VALUES ()` with no values), which is generally invalid MySQL. The code does not
special-case this (`export.py:319-324, 599-640`).

### 1.8 DELETE format

Header:

```
-- Lagun export: {label}
-- Format: DELETE
<blank line>
```

Then one line per row:

```
DELETE FROM {target_sql} WHERE {predicates};\n
```

The predicate columns are the table's primary-key columns from
`information_schema.KEY_COLUMN_USAGE` with `CONSTRAINT_NAME='PRIMARY'`, ordered by
`ORDINAL_POSITION` (`export.py:338-349, 646-655`). If there is no primary key,
all result columns are used. `_where_clause` resolves each key column by position
with `cols.index(name)` (first occurrence), skips names not present in the
result, and joins parts with ` AND ` (`export.py:137-151`). A NULL value becomes
`` `col` IS NULL ``; anything else becomes `` `col` = {escape_value(value)} ``
(`export.py:352-355`). If no parts survive, the output is invalid SQL
(`DELETE FROM `t` WHERE ;`); the code does not guard this.

`DELETE` is emitted for a table export only. A validated request cannot combine
`sql` with `delete`/`delete+insert`; that is a 422 model error (see 1.2).
`include_schema` affects both the target and the label. Every line ends `\n`.
The completion marker follows immediately after the last line.

### 1.9 DELETE+INSERT format

Header:

```
-- Lagun export: {label}
-- Format: DELETE+INSERT ({insert_mode})
<blank line>
```

Single mode: for each row, a `DELETE ...;` line immediately followed by an
`INSERT ...;` line, both `\n`-terminated (`export.py:689-708`). No blank line
between them.

Batch mode: for each **database fetch batch** (not each `batch_size` group),
emit all `DELETE` lines for that batch, then one multi-row `INSERT` over that
batch:

```
DELETE FROM {target} WHERE ...;
DELETE FROM {target} WHERE ...;
INSERT INTO {target} ({columns}) VALUES
(row1),
(row2);
```

`fetch_size = min(req.batch_size, 1000)`, so `batch_size=5000` produces one
INSERT per 1,000 rows, not per 5,000 (`export.py:577, 709-724`). If the buffer
is large, the whole batch is yielded as one chunk. The completion marker follows
the last batch.

### 1.10 CSV format

For CSV, `include_schema` and `insert_mode` are ignored; `batch_size` only sets
the database fetch size (capped at 1,000), not a CSV row grouping. CSV is built
with Python's `csv.writer` over a `StringIO`, with these exact kwargs
(`lagun/api/export.py:727-744`):

- `delimiter = req.csv_delimiter`
- `lineterminator = req.csv_lineterminator`
- If `csv_quotechar` is non-empty:
  - `quoting = csv.QUOTE_ALL`
  - `quotechar = csv_quotechar`
  - If `csv_escapechar` is non-empty and differs from `quotechar`, also
    `escapechar = csv_escapechar` and `doublequote = False`.
  - Otherwise no `escapechar` is passed, so Python's default `doublequote=True`
    applies.
- If `csv_quotechar` is empty:
  - `quoting = csv.QUOTE_NONE`
  - `escapechar = csv_escapechar or "\\"`

Consequences:

- Default output quotes **every** field, including numeric fields, empty
  fields, and the header. Empty and NULL both become `""` when quoted.
- With `quotechar` non-empty and `escapechar` empty or equal to `quotechar`,
  embedded quotes are doubled (`"` -> `""`), and backslashes are untouched.
- With a distinct `escapechar`, embedded quotes are backslash-escaped
  (`"` -> `\"`), the escape character itself is doubled, and `doublequote` is
  off for the writer.
- With `quotechar` empty, no field is quoted. The writer escapes the delimiter,
  the quote character (even though quoting is off), CR, LF, and the escape
  character with the escape character. Default escape is `\`.
- The record terminator is exactly `csv_lineterminator`; default CRLF. It is
  written after every record, including the last. Embedded newlines inside
  fields are preserved exactly as they appeared in the value; they are not
  normalized to the record terminator.
- If the result has zero columns, `writer.writerow([])` emits only the record
  terminator (a blank line).

Header:

- Always written; there is no request field to omit it.
- Written first, from the surviving result columns in order, each passed through
  `_csv_neutralize` (`export.py:761`). This can prefix a column name with `'`.
- No header is emitted for SQL formats; SQL formats use comment lines.
- The header and rows are written into a buffer; the buffer is flushed after a
  row when `tell() >= 256*1024`, then at end of stream (`export.py:759-774`).
  The BOM, if any, is a separate first chunk.
- There is no completion or failure marker in CSV. A zero-row result is just the
  header (and BOM if requested).

Encoding (`export.py:745-748, 756-774`):

- `utf-8`: bytes are UTF-8 strict.
- `utf-8-sig`: yield `b"\xef\xbb\xbf"` before the header, then encode as UTF-8
  strict. The BOM is not repeated per chunk.
- `ascii`: encode ASCII with `errors="replace"`, so each unencodable code point
  becomes `?` (e.g. `café` -> `caf?`, `数据库` -> `???`, `🎉` -> `?`).

Response media type (`export.py:796-799`):

- `utf-8` -> `text/csv; charset=utf-8`
- `utf-8-sig` -> `text/csv; charset=utf-8` (the suffix is stripped by
  `replace("-sig","")`; BOM is in the body)
- `ascii` -> `text/csv; charset=ascii`

### 1.11 Value serialization: SQL (`escape_value`)

Defined at `lagun/db/utils.py:107-130`. Order matters.

| Python/driver value | Emitted SQL literal |
|---|---|
| `None` | `NULL` |
| `bool` | `1` or `0` (checked before `int`) |
| finite `float` | Python `repr(float)`, e.g. `1.0`, `-0.0`, `1e+20`, `1e-07` |
| non-finite `float` (`nan`, `inf`, `-inf`) | raises `ValueError("MySQL cannot represent non-finite float ...")`; aborts the stream mid-row |
| `int` | decimal `str(int)` |
| `datetime.timedelta` | `'{format_mysql_time(v)}'` |
| `bytes`/`bytearray`/`memoryview` | `0x` + lowercase hex; empty bytes become `0x` |
| `str` containing `\`, NUL, or `0x1a` | `CONVERT(0x{utf8_hex} USING utf8mb4)` |
| any other `str` | `'...'` with single quotes doubled; backslashes are not doubled because that path went to `CONVERT` |
| `Decimal`, `date`, `datetime`, `time`, list/dict/other | `str(v)` then the string rules; normally quoted |

`format_mysql_time` (`db/utils.py:91-104`) computes total microseconds from
`timedelta.days/seconds/microseconds`, applies a leading `-` for negative
totals, splits into hours/minutes/seconds, uses at least two digits for hours,
and appends `.{frac:06d}` only when microseconds are nonzero. Examples:
`1 day, 1:00:00.000005` -> `25:00:00.000005`; `-1 second` -> `-00:00:01`.
It is quoted by `escape_value`, but returned bare by the CSV cell path.

The `CONVERT(0x... USING utf8mb4)` branch exists because a bare `0x...` literal
would be a binary string and could not be converted to a target column's charset;
`CONVERT` keeps it text and is independent of `NO_BACKSLASH_ESCAPES`
(`db/utils.py:124-129`). It is chosen if the Python string contains a backslash,
NUL, or `\x1a`, regardless of the rest of the content. A Windows path therefore
exports as `CONVERT(0x433a5c... USING utf8mb4)`, not as a quoted path.

Strings are assumed to be valid Unicode. Encoding to UTF-8 for the `CONVERT`
branch can raise; CSV UTF-8 encoding can raise on lone surrogates; both surface
as mid-stream failures.

### 1.12 Value serialization: CSV (`_csv_cell`)

Defined at `lagun/api/export.py:118-128`:

| Value | Cell string before CSV quoting |
|---|---|
| `None` | `""` (empty string) |
| `bytes`/`bytearray`/`memoryview` | `0x` + lowercase hex; empty bytes -> `0x` |
| `datetime.timedelta` | `format_mysql_time(v)`, bare |
| anything else | `_csv_neutralize(str(v))` |

Thus CSV differs from SQL: `True` -> `True`, `False` -> `False`; `Decimal("12.34")`
-> `12.34`; `date` -> `2024-01-02`; `datetime` -> `2024-01-02 03:04:05[.ffffff]`;
`float("nan")` -> `nan`; `float("inf")` -> `inf`; a dict/list becomes Python's
`str()` representation and is then quoted by CSV.

`_csv_neutralize` (`export.py:96-115`):

```
if value is empty: return value
if value[0] not in ("=", "+", "-", "@", "\t", "\r"): return value
try: float(value) succeeds -> return value
except ValueError: return "'" + value
```

So `-5`, `+1.5`, `-1e6`, `-nan`, and `-inf` are treated as numeric and left
alone; `=1+1`, `+SUM(A1)`, `@cmd`, `\tpayload`, `\rpayload`, and `=CMD|...` get
a leading apostrophe. Python's `float()` accepts surrounding whitespace and
underscores, so `"\t5"` and `"\r5"` are considered numeric and are **not**
neutralized; `"\tpayload"` is. The same function is applied to header names.

CSV quoting is applied after this transformation. With default settings a NULL
and an empty string are both `""`; they are indistinguishable to the client.
With `quotechar=""`, both are an empty unquoted field.

### 1.13 Filename, headers, and response

Filename construction (`lagun/api/export.py:73-74, 776-801`):

- Each part is `_SAFE_FILENAME.sub("_", s)` where the regex is
  `[^\w.\-]` with Python Unicode `\w`; empty input becomes `export` for the
  database part or `query` for the table part.
- `db = safe(req.database)`, `tbl = safe(req.table or "query")`.
- Suffixes:
  - insert: `{db}_{tbl}_insert.sql`
  - delete: `{db}_{tbl}_delete.sql`
  - delete+insert: `{db}_{tbl}_delete_insert.sql`
  - csv: `{db}_{tbl}.csv`
- `include_schema` never changes the filename.
- The header is exactly
  `Content-Disposition: attachment; filename="{filename}"` with no RFC 5987
  `filename*` and no escaping of quotes (the sanitizer removes quotes).
- The SPA parses this with `filename="([^"]+)"`
  (`frontend/src/components/table/ExportDialog.tsx:271-274`).

Response media type:

- SQL: `text/plain; charset=utf-8` (Starlette adds the charset to the
  `text/plain` media type).
- CSV: as listed in 1.10.
- No `Content-Length`; no custom cache headers. `Content-Encoding: gzip` is
  possible via middleware.

Because `_safe_filename_part` preserves Unicode word characters, a non-Latin-1
database/table name can survive into the `Content-Disposition` header. Starlette
emits response header values as latin-1 bytes; such a name can fail at response
start. No test covers this; treat it as an inherited edge to fix deliberately or
reproduce carefully.

### 1.14 Row limits and totals

There is no total row limit on export:

- `batch_size` is a fetch/group size only, cap 10,000; actual fetch is at most
  1,000 (`export.py:53, 577`).
- `pk_values` caps the filter at 10,000 key objects / 50,000 key columns, but the
  selected result set can still contain any number of rows.
- The 300-second deadline and the 3-stream concurrency cap are the only
  server-side bounds on a table-sized export.
- SQL `LIMIT` is honored only if present in the caller's SQL; the backend never
  adds one.
- `exported` counts rows fetched and processed, not necessarily bytes written.

### 1.15 Export status summary

| Status | When |
|---|---|
| 200 | successful stream, or any failure after `http.response.start` (body marker/truncation instead) |
| 400 | both/neither table/sql; invalid SQL split; not one SELECT; executable comment; not SELECT; OUTFILE/DUMPFILE; disallowed function; unknown runtime format |
| 403 | `database` (or a SQL-referenced schema) outside the session's allowed databases |
| 404 | `Session not found` |
| 422 | inline body validation or download `config` validation |
| 502 | `DatabaseConnectionError` while calling `get_pool`, before streaming |
| 503 | export-slot queue timeout (`Retry-After: 5`) or pool capacity before streaming (`Retry-After: 1`) |
| 500 | unhandled Python exception before the stream starts |

Errors that occur after `http.response.start` (even before the first body byte)
are always status 200; see 1.6.

---

## 2. Import

### 2.1 Endpoints, multipart fields, and validation order

Both routes use FastAPI `UploadFile` and a `Form` string:

- `file`: required multipart file part. The filename and part content type are
  ignored by the backend.
- `config`: required multipart text field containing JSON.

Preview: `lagun/api/import_data.py:727-741`.
Apply: `lagun/api/import_data.py:744-759`.
Both return `application/json` (FastAPI's default for a Pydantic response model).

Order in both handlers:

1. `get_session(session_id)`. Missing -> 404 `{"detail":"Session not found"}`.
2. `_parse_config(config)`: `ImportConfig.model_validate_json`; failure -> 422
   with `error.errors(include_context=False)` (`import_data.py:205-209`).
3. `require_db_scope(session, cfg.database)` -> 403.
4. `_open_upload(file)` -> 413 if too large.
5. Preview branches to CSV or dump and does no database work.
6. Apply gets the pool, then CSV or dump.

Because config parsing is manual and after session lookup, an invalid config with
a nonexistent session returns 404, not 422. Missing `file`/`config` parts are
caught by FastAPI before the handler and return 422 even for a nonexistent
session.

Neither import route streams progress: the upload progress bar in the SPA is
client-side (`XMLHttpRequest`/fetch upload), and the server sends one JSON
response only after preview completes or after the import commits/rolls back.
There is no job ID, polling endpoint, or server-sent progress channel. There is
also no import-specific semaphore: an import holds one pooled connection (and
the pool's global slot) for its duration, so the pool capacity is its
concurrency gate.

### 2.2 `ImportConfig` model

Defined at `lagun/api/import_data.py:139-180`. This model is not exposed in
OpenAPI because it is parsed manually. Extra fields are ignored by Pydantic.

| Field | Type | Default | Constraints / semantics |
|---|---|---|---|
| `database` | string | required | Must be non-empty after `.strip()`; original value is retained, including surrounding spaces (`import_data.py:153-158`). Not passed through `quote_ident` at model validation. |
| `format` | `"csv" \| "mysql_dump"` | `"csv"` | Literal. |
| `table` | string or null | `null` | Required for CSV (must be truthy); ignored for dump (`import_data.py:171-174`). |
| `delimiter` | string | `","` | The two-character sequence `\t` is replaced with an actual tab by the validator (`import_data.py:160-169`). At most 1 character; must be exactly one, not empty. |
| `quotechar` | string | `"\""` | At most 1 character; may be empty. If non-empty, must differ from `delimiter`. |
| `escapechar` | string | `"\""` | At most 1 character; may be empty. If non-empty, must differ from `delimiter`. May equal `quotechar`; in that case it is not passed to Python's reader (see below). |
| `lineterminator` | string | `"\r\n"` | No validation and **unused by the CSV reader**. |
| `encoding` | string | `"utf-8"` | Any Python codec name is accepted at config time; unknown codecs fail later with 400. |
| `first_row_header` | boolean | `true` | If true, first record is the column list. If false, table columns are used. |
| `strategy` | `"insert" \| "insert_ignore" \| "replace"` | `"insert"` | SQL prefix: `INSERT`, `INSERT IGNORE`, `REPLACE`. |
| `batch_size` | integer | `500` | 1..10,000 inclusive. Rows per `executemany`; byte cap can split sooner. |
| `preserve_empty_strings` | boolean | `false` | If false, every empty CSV field becomes SQL `NULL`; if true, empty stays `''`. No other coercion. |

Validation messages (`import_data.py:153-180`):

- `database must not be empty`
- `{field_name} must be 0 or 1 characters` for delimiter/quote/escape too long
- `delimiter must be exactly one character`
- `table is required for csv imports`
- `delimiter and quotechar must differ`
- `delimiter and escapechar must differ`
- invalid `format` is the Pydantic literal error
  `Input should be 'csv' or 'mysql_dump'`

Pydantic lax coercion is visible: `"batch_size": "5"`, `5.0`, and
`"first_row_header": "true"` are accepted. Rust should either replicate this or
document the intentional narrowing.

### 2.3 Upload size and text decoding

`_open_upload` (`import_data.py:225-238`):

- If `UploadFile.size` is not `None`, use it. Otherwise seek to end and tell.
- If `total > IMPORT_MAX_FILE_BYTES`, return 413 with exactly
  `File too large ({total} bytes). Max is {IMPORT_MAX_FILE_BYTES} bytes.`
- Equality is allowed.
- Seek back to 0 and return the underlying file object and size.
- The whole multipart part must already be parsed/spooled by Starlette before
  the handler runs; the app does not stream the upload directly into MySQL.

`_open_text` (`import_data.py:241-256`):

- Normalize `encoding.lower().replace("_","-")`.
- If normalized is `utf-8` or `utf8`, peek 3 bytes for the exact UTF-8 BOM
  `EF BB BF`; if present, use `utf-8-sig` so the BOM is stripped.
- Open an `io.TextIOWrapper(..., newline="")`, so line endings are not
  translated and CSV sees the original CR/LF bytes.
- Unknown codec -> 400 `Unknown encoding '{encoding}': {error}`.
- Decode errors -> 400
  `Cannot decode file with encoding '{encoding}': {error}` at the call sites
  that wrap them. The error text is Python's codec message.
- `encoding="utf-8-sig"` also strips a BOM via the codec; `ascii` does not
  special-case a BOM and will fail on it.

### 2.4 CSV parsing rules (shared by preview and apply)

`_csv_reader_kwargs` (`import_data.py:212-222`):

```
delimiter = cfg.delimiter.replace("\\t", "\t")
kwargs = {"delimiter": delimiter}
if cfg.quotechar:
    kwargs["quotechar"] = cfg.quotechar
    if cfg.escapechar and cfg.escapechar != cfg.quotechar:
        kwargs["escapechar"] = cfg.escapechar
else:
    kwargs["quoting"] = csv.QUOTE_NONE
    kwargs["escapechar"] = cfg.escapechar or "\\"
```

The remaining Python `csv.reader` defaults apply: `doublequote=True`,
`skipinitialspace=False`, `strict=False`. Therefore:

- There is **no delimiter auto-detection**. Only the configured delimiter (or
  tab for the literal `\t`) is used. The SPA sends the chosen delimiter
  explicitly.
- `lineterminator` is not used; `\r`, `\n`, and `\r\n` all end records, and a
  quoted field may contain any of them, preserved exactly.
- A blank physical line yields a zero-field record `[]` (not a skipped line).
  In apply it fails header validation when it is the first record, or the
  field-count check later; in preview it can appear as an empty row.
- A trailing single newline after the last record does not create an extra
  record; two newlines do create an empty record.
- With the default `escapechar == quotechar`, no `escapechar` is passed to the
  reader, so doubled quotes (`""`) are the escape mechanism. A distinct
  `escapechar` is passed in addition to `doublequote=True` (Python supports
  both); `\"` and `""` can both work.
- If `quotechar` is empty, quoting is disabled and the escape character is
  `cfg.escapechar` (the default is `"`), falling back to backslash only when
  `cfg.escapechar` is empty.
- `strict=False` means an unterminated quoted field is usually accepted as the
  rest of the file, not rejected. Only field-size and certain malformed cases
  raise `csv.Error`.
- Fields are not trimmed; `"  x  "` stays `"  x  "`.
- The empty field and a quoted empty field both produce `""` (the empty Python
  string).
- `csv.field_size_limit(IMPORT_MAX_BATCH_BYTES)` is set process-wide in both
  preview and apply (`import_data.py:263, 453`). Python counts this limit in
  characters, not bytes. A field over the limit raises `csv.Error`, whose message
  is `field larger than field limit (N)`.

### 2.5 CSV preview

`_preview_csv` (`import_data.py:259-305`):

1. Seek 0; open text; set field size limit.
2. Read up to 11 records. Stop early on `StopIteration`.
3. If no records: 400 `File is empty`. (A file containing only a newline
   yields one empty record `[]`, not "empty".)
4. If `first_row_header`:
   - `columns = sampled[0]`
   - `rows = sampled[1:]` (max 10)
5. Else:
   - `columns = ["col_1", ..., "col_N"]` based on `len(sampled[0])`
   - `rows = sampled` (up to 11)
6. Truncate each column/cell longer than 500 characters to its first 500
   characters plus U+2026 `…` (result length 501). This is character count, not
   bytes. Header truncation is preview-only.
7. Return `PreviewResult(columns=..., rows=rows[:10], total_lines_sampled=len(rows), format="csv")`.

Quirks:

- Header mode: `total_lines_sampled` excludes the header, max 10.
- No-header mode: `total_lines_sampled` can be 11 while only 10 rows are
  returned, because `len(rows)` is computed before `rows[:10]`.
- Header names are not checked for emptiness or uniqueness in preview.
- Preview does not touch the database: it does not verify that `table` exists or
  that its columns match. That failure appears only on apply.
- Preview returns the parsed CSV strings as-is: it does not apply formula
  neutralization, numeric conversion, or empty-to-NULL coercion.
- A preview only reads the first 11 records; later CSV errors are invisible.
- The SPA uploads at most the first 1 MiB of the file to preview
  (`frontend/src/components/table/ImportDialog.tsx:47, 211-212`), so the
  server-side preview normally sees a sample anyway.
- `csv.Error` -> 400 `CSV parse error: {error}`.
- `UnicodeDecodeError` -> 400 `Cannot decode file with encoding '{cfg.encoding}': {error}`.
- `finally: text.detach()` leaves the underlying spooled file open for the
  framework to close.

Response shape (`PreviewResult`, `import_data.py:197-202`):

```json
{"columns":["name","age"],"rows":[["Alice","30"]],
 "total_lines_sampled":1,"format":"csv","statements":[]}
```

All five fields are always present (Pydantic does not exclude defaults).

### 2.6 CSV apply

`_batch_insert` (`import_data.py:446-601`). This is the only batching path.

1. Seek 0; set deadline (`now + LAGUN_IMPORT_MAX_RUNTIME_SECONDS`, default 900);
   open text; set field size limit.
2. Read the first record in a thread via `next(reader, None)`.
   - No record -> 400 `File is empty`.
   - `csv.Error` -> 400 `CSV parse error: {error}`.
   - `UnicodeDecodeError` -> 400 `Cannot decode file with encoding '{encoding}': {error}`.
3. Header mode:
   - `columns = first_row`
   - `_validate_columns`: non-empty after `.strip()` for every name, and exact
     duplicates rejected. Errors: 400 `CSV header columns must not be empty` /
     400 `CSV header columns must be unique`.
   - These happen before the transaction and propagate as 400, not as an
     `ImportResult`.
4. No-header mode:
   - Query `information_schema.COLUMNS` for the table, ordered by
     `ORDINAL_POSITION`, using a separate pooled connection.
   - If zero rows: 400
     `Table {database}.{table} not found or has no columns`.
   - `columns` is every table column, including auto-increment/generated
     columns. The first data record is held as `pending`.
5. Build:
   ```
   prefix = INSERT | INSERT IGNORE | REPLACE
   stmt = "{prefix} INTO `db`.`table` (`c1`, `c2`, ...) VALUES (%s, %s, ...)"
   ```
   (`import_data.py:497-504`). Identifiers are backticked/doubled via
   `quote_ident`; values are parameterized.
6. Acquire one pooled connection and an `_ImportCursor`; retain a reference to
   `cur.import_warnings` (`import_data.py:429-443, 505-507`).
7. Execute `` USE `db` ``; execute `SET autocommit=0`. Both are bounded by the
   import deadline (`import_data.py:511-517`).
8. Loop:
   - Check the deadline before each batch; expired -> `ImportTimeout`
     (`Import exceeded the ... limit after N rows`).
   - `_read_csv_batch(reader, pending, batch_size, IMPORT_MAX_BATCH_BYTES)` in a
     thread (`import_data.py:339-365, 518-527`):
     - At most `batch_size` records.
     - `row_bytes = sum(len(value.encode("utf-8")) for value in row) + len(row)`.
       This is an estimate: field bytes + one byte per field; it does not count
       CSV quoting/escapes.
     - A single record with `row_bytes > max_bytes` raises
       `CSV row exceeds the {max_bytes}-byte batch limit`.
     - If at least one record is already in the batch and adding the next would
       exceed the byte limit, that next record becomes `pending` and the batch
       ends.
     - `eof` is true only when `StopIteration` occurs while reading; reaching
       exactly `batch_size` records does not set it. A subsequent call returns
       an empty batch and eof.
   - For each record, compute the user-facing record number:
     `rows_processed + offset + (2 if first_row_header else 1)`.
     If `len(row) != len(columns)`, raise
     `CSV row {source_row} has {len(row)} fields; expected {len(columns)}`.
     This is a record index, not a physical line number; a multiline quoted
     record still counts as one.
   - `params = [_coerce_row(row, preserve_empty_strings) for row in batch]`.
     Unless `preserve_empty_strings`, every `""` becomes `None`; otherwise the
     strings are passed unchanged. No number/date/boolean parsing occurs.
   - `await cur.executemany(stmt, params)`, bounded by the deadline.
   - `rows_processed += len(batch)`.
   - `rows_imported += max(cur.rowcount, 0)`.
   - Break if `eof`.
9. `COMMIT`, bounded by the deadline.
10. On success return `ImportResult(ok=True, rows_processed=..., rows_imported=..., method="batch_insert", warnings=...)`.

aiomysql's `executemany` rewrites `INSERT`/`REPLACE` with a `VALUES (...)` form
into multi-row statements, splitting at the driver's `max_stmt_length`
(1,024,000 bytes in aiomysql 0.3.2), so one application batch can become several
server statements (call site `import_data.py:544-546`; the split is driver
behavior, not app code). The app does not control that split. If a server
statement fails, the whole transaction is rolled back.

Transaction and error handling:

- The entire CSV file is one transaction on one connection, with autocommit off
  (`import_data.py:505-553`).
- Any error in the transaction block (HTTPException, `CsvImportError`,
  `csv.Error`, `UnicodeDecodeError`, or any other Exception) triggers
  `_rollback` and returns HTTP 200 with an `ImportResult` whose `ok=false`,
  `rows_imported=0`, `method="batch_insert"`, `error=str(error)`, and
  `warnings` captured so far (`import_data.py:554-583`). `rows_processed`
  retains completed batches only; the failing batch is not counted.
- `_rollback` executes `ROLLBACK` with a 5 s timeout. If that fails or times out,
  it closes the connection and returns false. The `finally` only executes
  `SET autocommit=1` when the rollback succeeded; if the reset itself fails or
  times out, it closes the connection (`import_data.py:408-426, 584-592`).
- A failed import always reports `rows_imported=0`, even if the target tables
  are non-transactional (MyISAM/etc.) and the server did not actually undo the
  inserts. `partial` stays false for CSV. This is a real semantic gap. A COMMIT
  timeout can also have committed server-side while the response reports
  failure; the SPA has no in-band way to distinguish that case for CSV.
- A header-only CSV is not empty: it commits zero rows and returns success.
- Errors after the first record (decode errors, CSV parse errors, row width,
  DB errors) are `ImportResult` 200 responses, not 400s. Errors while reading
  the first record are 400s.
- `quote_ident` on header/table names happens before the transaction. A NUL in
  a header, table, or database name raises `ValueError` and can escape the
  handler as a 500, not an `ImportResult`; only `database` is checked for
  blankness at config time, and an empty header is rejected earlier with 400.
- Batching does not group rows into one `INSERT` at the application level; the
  driver may. `batch_size` is a maximum row count, and the byte cap can reduce
  it.

MySQL warnings:

- `_ImportCursor` overrides `_show_warnings`. If the current result has another
  result set (`_result.has_next`), warnings are not read. Otherwise it calls
  `conn.show_warnings()` and appends `"{level} {code}: {message}"` until 100
  entries. On the 101st warning it appends
  `Additional MySQL warnings omitted.` and stops (`import_data.py:429-443`).
- Warnings are returned on success and on failure (including warnings from
  batches that were later rolled back). No deduplication. For `INSERT IGNORE`,
  duplicate-key warnings appear as e.g. `Warning 1062: Duplicate entry ...`;
  `tests/api/test_import.py:162-186` checks the `1062` substring.

### 2.7 SQL dump parsing

`iter_sql_statements` (`lagun/api/sql_script.py:78-258`) is a streaming parser.
It is used with `mysql_delimiter=True` for dump import/preview. The export path
uses `split_sql_script`, which calls it with `mysql_delimiter=False`
(`sql_script.py:261-266`), so export does not honor `DELIMITER`.

Algorithm and exact behavior:

- Reads `64 * 1024` characters at a time, carries a suffix of
  `min(max(len(delimiter)-1, 2), len(data))` so a multi-character delimiter split
  across chunks is recognized.
- Default delimiter `";"`.
- `DELIMITER <token>` directive:
  - Only recognized at the start of a line, with optional leading whitespace,
    one or more spaces, a non-whitespace token, and trailing whitespace:
    regex `^\s*DELIMITER(?:\s+)(\S+)\s*$`, case-insensitive
    (`sql_script.py:12, 68-75`).
  - Only recognized while the current statement has no SQL content. Blank and
    comment-only lines do not count as content.
  - The directive line is removed from the output; the delimiter becomes the
    token; `statement_line` is set to the next line.
  - A malformed directive line raises
    `DELIMITER directive requires a non-whitespace terminator`.
  - The directive may be multi-character (`$$`, `//`, etc.). `DELIMITER ;`
    resets.
  - A `DELIMITER` token appearing inside a statement is ordinary text, not a
    directive.
- Comments:
  - `--` starts a line comment only when the second dash is followed by
    whitespace (`str.isspace`), matching MySQL's common rule
    (`sql_script.py:31-38`). `--(` is not a comment.
  - `#` starts a line comment.
  - `/* ... */` is a block comment. `/*! ... */` is still treated as a block
    comment for splitting, but its body is kept in the emitted SQL; the server
    may execute it.
  - Comments are retained in the emitted statement except for a `DELIMITER`
    directive line. Comment-only statements are dropped.
- Quotes:
  - Single, double, and backtick quotes are tracked independently.
  - Inside single/double quotes, backslash escapes the next character. Inside
    backticks, backslash does **not** escape (so a backslash before the closing
    backtick does not swallow it).
  - A doubled quote inside the same quote type is appended and does not close
    the string.
  - A newline inside a quote is legal and increments the line count.
  - EOF inside a quote -> `unterminated quoted value starting on line N`.
  - EOF inside a block comment -> `unterminated block comment starting on line N`.
- Delimiter matching occurs only outside quotes and comments. The delimiter
  itself is removed. A statement is emitted with `.strip()`, so leading/trailing
  whitespace is removed; internal whitespace and comments remain.
- `line` is the 1-based line on which the statement's content starts (after a
  `DELIMITER` directive, the next line). Blank/comment-only lines before a
  statement advance it.
- Every appended text chunk is counted in UTF-8 bytes. If the current statement
  exceeds `LAGUN_IMPORT_MAX_STATEMENT_BYTES` (default 64 MiB, read per iterator
  call), raise
  `SQL statement starting on line {statement_line} exceeds {max_bytes} bytes`.
  The limit includes comments and quoted text.
- A final statement without a trailing delimiter is emitted at EOF.

`split_sql_script` differences: no `DELIMITER` directives, reads a `StringIO`
in memory, same quote/comment/delimiter and byte-limit rules.

### 2.8 SQL dump preview

`_preview_dump` (`lagun/api/import_data.py:308-325`):

1. Seek 0; open text.
2. Create `iter_sql_statements(text)` (delimiter directives enabled).
3. Pull up to 10 statements, each `next()` in a thread.
4. For each: `{"line": item.line, "sql": _statement_preview(item.sql)}`.
5. `_statement_preview` = `" ".join(sql[:500].split())`: take the first 500
   Unicode characters, collapse every run of Python whitespace to one ASCII
   space, strip leading/trailing space. No ellipsis. A statement whose first
   500 characters are all whitespace can preview as empty.
6. Return `PreviewResult(format="mysql_dump", statements=statements)` with
   `columns=[]`, `rows=[]`, `total_lines_sampled=0`.
7. `UnicodeDecodeError` -> 400 `Cannot decode file with encoding '{encoding}': {error}`;
   `SqlScriptError` -> 400 `SQL parse error: {error}`.
8. An empty dump is not an error: it returns 200 with `statements=[]`.

Preview stops after 10 statements, so a parse error later in the file is not
reported by preview. There is **no runtime deadline** in preview despite the
README table's wording; only file-size, field-size, and statement-size limits
apply (`import_data.py:308-325` vs `README.md:98`).

### 2.9 SQL dump apply

`_mysql_dump_import` (`lagun/api/import_data.py:617-724`):

1. Seek 0; open text; deadline = now + 900 s.
2. Acquire one pooled connection and a normal cursor.
3. Execute `` USE `database` ``, bounded by the deadline.
4. Create `iter_sql_statements(text)`.
5. Loop:
   - Check the deadline before pulling the next statement.
   - Pull the next statement in a thread. `None` -> end.
   - `processed += 1`; set `error_line = item.line`.
   - Scope check `_out_of_scope_schema(item.sql, effective_scope(session))`.
     If it returns a schema, set:
     ```
     Statement targets '{schema}', which is outside this connection's allowed databases.
     ```
     set `error_statement` to the preview, and stop.
   - `_uninspectable_statement(item.sql, scope)`. If true, set:
     ```
     Statement uses dynamic SQL, whose target cannot be checked against this connection's allowed databases.
     ```
     set `error_statement` to the preview, and stop.
   - Execute the statement, bounded by the deadline.
     - Success: `succeeded += 1`; if `cur.rowcount is not None and >= 0`,
       `rows_imported += cur.rowcount`.
     - Any exception: set `error = str(exc)`, `error_statement = preview`,
       stop.
6. If no error, set `error_line = None`.
7. On error, attempt `ROLLBACK` with a 5 s timeout; ignore failure.
8. Always `conn.close()` in the finally. The dump connection is never returned
   to the shared pool because a dump may alter arbitrary session state or hold
   locks (`import_data.py:698-701`).
9. Return an `ImportResult`.

An empty dump is also not an error: it returns 200 with `ok=true`, zero
statements, and `rows_imported=0`.

There is **no transaction wrapper** and no batching. Each statement is executed
individually with the connection's current autocommit setting; DDL may commit
implicitly. A dump that issues `START TRANSACTION` and never commits has its
transaction rolled back when the connection is closed, but statements before it
may already be committed. `partial` is simply `succeeded > 0`.

Scope logic (`import_data.py:41-125`):

- For an unrestricted session (`effective_scope(session) is None`), no
  statement-level checks run: a dump can execute arbitrary SQL, including DDL
  and dynamic SQL.
- Only applied when `effective_scope(session)` is not `None`.
- `_out_of_scope_schema` considers the raw statement and the text with
  executable-comment markers unwrapped:
  - Database-level `CREATE/DROP/ALTER DATABASE|SCHEMA` with a named schema:
    reject if not in scope; in-scope is allowed; unnamed db DDL is
    uninspectable.
  - `CREATE/DROP/ALTER TABLE`, `CREATE OR REPLACE TABLE`, and temporary-table
    forms are treated as non-database DDL.
  - A table target is resolved with `target_table`; a qualified schema not in
    scope is rejected. An unqualified target returns `None` here and is handled
    by `_uninspectable_statement`.
  - Other referenced schemas are checked, with `SCOPE_REFERENCE_EXEMPT_SCHEMAS`
    (information_schema, performance_schema, sys) exempt; `mysql` is not exempt.
- `_uninspectable_statement`:
  - `PREPARE`, `EXECUTE`, `DEALLOCATE`, `CALL` are uninspectable for scoped
    sessions.
  - Database-level DDL with no determinable schema is uninspectable.
  - `MERGE` with no target and no referenced schema is uninspectable.
  - Plain unqualified INSERT/UPDATE/DELETE/REPLACE are allowed, resolving
    through the initial `USE`.
- The import does not use MySQL multi-statements; each parser statement is one
  `cur.execute`.

Error/line behavior:

- Parse errors (`SqlScriptError`, `UnicodeDecodeError`) are caught outside the
  loop. `SqlScriptError` becomes `SQL parse error: {error}`; a decode error
  becomes `str(error)`. `error_statement=None`;
  `error_line` is the first `line (\d+)` match in the exception text
  (`import_data.py:612-614, 680-687`).
- Successful execution errors (`str(exc)`) keep `error_statement` as the
  statement preview and `error_line` as that statement's start line.
- Errors before the statement loop (e.g. `USE` failure) produce
  `error_statement=None`, `error_line=None`.
- Any error result reports `rows_processed=0`, preserves `rows_imported` from
  statements that ran, and sets `partial = statements_succeeded > 0`.
- Success reports `rows_processed=0` and `rows_imported` accumulated.
- Dump import uses a normal aiomysql cursor, not `_ImportCursor`, so its
  `warnings` list is always empty.

Dump response examples:

```json
{"ok":true,"rows_processed":0,"rows_imported":2,"method":"mysql_dump",
 "error":null,"warnings":[],"statements_processed":2,
 "statements_succeeded":2,"error_statement":null,"error_line":null,
 "partial":false}
```

```json
{"ok":false,"rows_processed":0,"rows_imported":0,"method":"mysql_dump",
 "error":"(1064, \"You have an error in your SQL syntax; ...\")",
 "warnings":[],"statements_processed":3,"statements_succeeded":2,
 "error_statement":"THIS IS NOT VALID SQL","error_line":3,"partial":true}
```

The exact `error` string for a server error comes from the Python driver
(`str(exc)`), so it is driver-specific. A Rust MySQL driver will not produce the
same tuple formatting unless it is mapped deliberately.

### 2.10 Import response models

`ImportResult` (`lagun/api/import_data.py:183-194`):

| Field | Type | Default | Meaning |
|---|---|---|---|
| `ok` | boolean | required | false for any handled import failure |
| `rows_processed` | integer | required | CSV: rows in successfully completed batches before the failure; dump: always 0 |
| `rows_imported` | integer | required | CSV: sum of `max(rowcount,0)` only on success, 0 on failure; dump: sum of nonnegative rowcounts, preserved on failure |
| `method` | string | required | `"batch_insert"` or `"mysql_dump"` |
| `error` | string or null | `null` | application message or driver string |
| `warnings` | array of string | `[]` | MySQL warnings, max 100 + sentinel |
| `statements_processed` | integer | 0 | dump: statements pulled, including the failing one; CSV: 0 |
| `statements_succeeded` | integer | 0 | dump: executed successfully before failure; CSV: 0 |
| `error_statement` | string or null | `null` | dump: 500-char/whitespace-collapsed preview of the failing statement; CSV: null |
| `error_line` | integer or null | `null` | dump: 1-based statement/parser line; CSV: null |
| `partial` | boolean | false | dump: `statements_succeeded > 0`; CSV: false |

Pydantic serializes every field, including nulls and empty arrays; there is no
`exclude_none`.

`PreviewResult` (`import_data.py:197-202`):

| Field | Type | Default | Meaning |
|---|---|---|---|
| `columns` | array of string | `[]` | CSV header or generated `col_N`; empty for dump |
| `rows` | array of array of string | `[]` | up to 10 preview rows; empty for dump |
| `total_lines_sampled` | integer | 0 | CSV quirk described in 2.5; 0 for dump |
| `format` | `"csv" \| "mysql_dump"` | `"csv"` | |
| `statements` | array of objects | `[]` | dump: up to 10 `{"line": int, "sql": str}`; CSV: empty |

### 2.11 Import status codes and error messages

| Status | Condition | Detail / body |
|---|---|---|
| 404 | session missing | `Session not found` |
| 422 | multipart missing `file`/`config` | FastAPI validation body |
| 422 | `config` is invalid JSON or fails `ImportConfig` | `detail` list, no `ctx` |
| 403 | `database` outside scope | `Database '{db}' is not in this connection's allowed databases.` |
| 413 | file bytes > limit | `File too large ({total} bytes). Max is {max} bytes.` |
| 400 | CSV preview/apply empty file | `File is empty` |
| 200 | empty MySQL dump preview/apply | empty `statements` / `ok=true` |
| 400 | unknown codec | `Unknown encoding '{encoding}': {error}` |
| 400 | decode error while opening/reading first record/preview | `Cannot decode file with encoding '{encoding}': {error}` |
| 400 | CSV parser error in preview/first record | `CSV parse error: {error}` |
| 400 | CSV header empty/duplicate | `CSV header columns must not be empty` / `CSV header columns must be unique` |
| 400 | no-header table lookup empty | `Table {db}.{table} not found or has no columns` |
| 200 | CSV error after first record | `ImportResult` `ok=false`, `error` exact application/driver string |
| 200 | dump parse/scope/DB error | `ImportResult` `ok=false` with counts and line |
| 503 | pool capacity before the import transaction | `Database is busy. Try again after active queries finish.` + `Retry-After: 1` |
| 502 | database connection failure | `{"detail":"<connection error>"}` from the global handler |
| 500 | unhandled identifier/encoding/etc. | framework error; no stable body |

### 2.12 Import limits

- `LAGUN_IMPORT_MAX_FILE_BYTES`: 1 GiB default; checked after session/config/scope.
- `LAGUN_IMPORT_MAX_BATCH_BYTES`: 512 KiB default; used as the CSV field-size
  limit (characters) and the estimated batch byte limit (UTF-8 bytes + one per
  field).
- `LAGUN_IMPORT_MAX_RUNTIME_SECONDS`: 900 s default; CSV apply and dump apply only.
  Preview has no deadline.
- `LAGUN_IMPORT_MAX_STATEMENT_BYTES`: 64 MiB default; dump parser only.
- No maximum row count for CSV; no maximum statement count for a dump.
- CSV `batch_size` 1..10,000; dump has no batch size.
- CSV preview 11 records; dump preview 10 statements.

---

## 3. Large-write handling (lives in `query.py`, not export/import)

The export/import modules do not implement the large-write script endpoints.
Those live in `lagun/api/query.py`; this section is a compatibility summary so
the rewrite does not lose behavior while `docs/rewrite/spec-query.md` covers
query.py in full. The frontend calls these endpoints when a script crosses its
build-time threshold.

### 3.1 Threshold and model

The frontend threshold is 25 statements by default. `VITE_LAGUN_BULK_WRITE_THRESHOLD`
is baked in at build time; `LAGUN_BULK_WRITE_THRESHOLD` is a build-time fallback
for the same value. No large-write endpoint streams progress; the client gets
one JSON result at the end (and may cancel via the DELETE endpoint). The server
never reads either variable
(`frontend/vite.config.ts:42-44`; `frontend/src/components/editor/TabContent.tsx:57-60`;
`docs/bulk-execution.md:130-138`). The server endpoints accept any script within
the server limits, even one statement; the threshold only selects the client
path.

`ScriptQueryRequest` (`lagun/models/query.py:52-58`):

| Field | Type | Default | Constraints |
|---|---|---|---|
| `execution_id` | string | required | No min/max/pattern on this model (unlike the sequential model). Empty is accepted. |
| `database` | string or null | null | Current database; if set, scope-checked and `USE`d. |
| `sql` | string or null | null | Mutually exclusive with `statements` by truthiness after strip. |
| `statements` | array of string or null | null | Mutually exclusive with `sql`; empty strings are dropped. |
| `mode` | `"transaction"` | `"transaction"` | Literal; only one mode. |
| `tab_id` | string or null | null | 1..128 chars. |

Exactly one of `sql` and `statements` must be truthy after strip; otherwise the
endpoint returns `INVALID_REQUEST` in a 200 result (`query.py:284-314`). For
`sql`, the UTF-8 body size is capped at `LAGUN_BULK_MAX_BODY_BYTES` (2 MiB).
The `statements` array is not subject to that total; only each statement's
64 KiB cap and the 3,000-statement cap apply, so the actual JSON body can be
larger than 2 MiB if a proxy permits it (`query.py:91-95, 284-314`).

`ScriptQueryError` (`models/query.py:61-66`): `code`, `problem`, `cause`, `fix`,
`docs_url`. `docs_url` is
`/docs/bulk-execution#{code.lower().replace("_","-")}` (`query.py:140-147`).

`ScriptQueryResult` (`models/query.py:69-78`): `ok`, `execution_id`,
`statements_executed`, `affected_rows`, `exec_time_ms`, optional
`failed_statement_index`, optional `failed_statement_preview`, `rolled_back`
(default false), optional `error`.

`ScriptQueryValidationResult` (`models/query.py:111-117`): `ok`,
`statement_count`, `operation_counts` (dict string->int), optional
`rejected_statement_index`, optional `rejected_statement_preview`, optional
`error`.

### 3.2 Transactional validation

`_validate_script_statements` (`query.py:159-281`) checks in this order:

1. No statements -> `EMPTY_SCRIPT`, `operation_counts={}`.
2. More than `_BULK_MAX_STATEMENTS` (3,000) -> `TOO_MANY_STATEMENTS`,
   `operation_counts={}`.
3. For each statement, in order:
   - UTF-8 bytes > `_BULK_MAX_STATEMENT_BYTES` (64 KiB) ->
     `STATEMENT_TOO_LARGE`; rejected index is zero-based.
   - First keyword (outside comments/literals) must be INSERT, UPDATE, or
     DELETE; otherwise `UNSUPPORTED_STATEMENT`.
   - INSERT must contain `VALUES` outside comments/literals; otherwise
     `UNSUPPORTED_INSERT`.
   - Raw `/*!` anywhere, or normalized `ON DUPLICATE KEY`, `WITH`, `SELECT`,
     `CALL`, `USE`, `DROP`, `ALTER`, `CREATE`, `TRUNCATE`, `REPLACE`, `LOAD`,
     `LOCK`, `UNLOCK`, `START`, `BEGIN`, `COMMIT`, `ROLLBACK` ->
     `UNSUPPORTED_STATEMENT` ("This write form is not eligible...").
   - `target_table(statement)` must resolve; otherwise `UNSUPPORTED_STATEMENT`
     ("...simple single-table writes").
   - UPDATE/DELETE must contain `WHERE` outside comments/literals; otherwise
     `MISSING_WHERE`.
   - Increment `operation_counts[kind]`.
- The counts object starts with `INSERT`, `UPDATE`, `DELETE` keys at zero.
  On a failed statement, the counts include only statements before it.
  `EMPTY_SCRIPT`/`TOO_MANY_STATEMENTS` use `{}`.
- `rejected_statement_preview` is `re.sub(r"\s+"," ",statement).strip()[:160]`
  (`query.py:150-151`).

The validation endpoint (`POST /query/script/validate`) returns 200 with
`ScriptQueryValidationResult` for all validation failures. Order:

1. `_get_pool_or_404`: session 404 and `get_pool` 502/503 happen before parsing.
2. `require_db_scope(req.database or session.default_db)` -> 403 if outside.
3. `_statements_from_request` and `_validate_script_statements`; failures return
   200 results.
4. `_script_scope_error` for target schemas returns a 200 result with
   `OUT_OF_SCOPE_DATABASE`.
5. Acquire a pooled connection, optionally `USE` `req.database`, and check table
   engines with `_check_transactional_targets` (returns a 200 result with
   `NO_DATABASE_SELECTED`/`NONTRANSACTIONAL_TABLE`). A lease capacity/connection
   failure here is not caught and surfaces as 502/503.

`_check_transactional_targets` (`query.py:336-386`): for each target table, if
the statement has no schema and there is no current database ->
`NO_DATABASE_SELECTED`; otherwise resolve the database and query
`information_schema.TABLES` for `ENGINE`. If the table/engine is missing, it
adds an empty engine and continues (so a missing table is not caught here).
Engines considered non-transactional: MyISAM, MEMORY, CSV, ARCHIVE, BLACKHOLE,
FEDERATED (`query.py:110-118, 375-385`).

### 3.3 Transactional execution

`POST /query/script` (`query.py:1019-1232`):

1. `_get_pool_or_404`: session 404; `get_pool` connection/capacity failure
   502/503 from the global handlers. Then current database scope 403.
2. Parse/validate; return 200 `ScriptQueryResult` with error for
   `INVALID_REQUEST`, `BODY_TOO_LARGE`, `PARSE_ERROR`, validation failure, or
   `_script_scope_error`. All are `ok=false`, `exec_time_ms` measured from
   before parsing, `rolled_back=false`.
3. One active script per session. If `_active_script_queries[session_id]` is
   non-empty, return `BULK_ALREADY_RUNNING` (200). Otherwise register the
   execution ID immediately (thread ID null until connected). Details include
   user, database, tab, start time, SQL; all scripts for the session share this
   single-slot map (`query.py:1071-1094`).
4. Acquire a connection; get `CONNECTION_ID()`; store the thread ID. This
   acquire is inside the outer `try`, so a `DatabaseCapacityError` or
   `DatabaseConnectionError` here is caught by the broad `except Exception` and
   returned as HTTP 200 `SCRIPT_EXECUTION_FAILED` (not 503).
5. Optional `USE`; engine checks. A target error returns `ok=false` with
   `statements_executed=0`, `rolled_back=false`.
6. Read `@@innodb_lock_wait_timeout`; set session
   `innodb_lock_wait_timeout = LAGUN_BULK_LOCK_WAIT_TIMEOUT_SECONDS` (default 5).
7. `START TRANSACTION`.
8. For each statement:
   - If elapsed > `LAGUN_BULK_MAX_RUNTIME_SECONDS` (default 120), mark the
     statement failed and raise a timeout.
   - Execute under `asyncio.timeout(remaining, floor 0.1 s)`.
   - Increment `statements_executed`; add positive `cur.rowcount` to
     `affected_rows`.
9. `COMMIT` under the remaining deadline (floor 0.1 s).
10. On any exception inside the transaction, `ROLLBACK` with a 5 s timeout; if
    rollback fails, close the connection. Then restore the original
    `innodb_lock_wait_timeout` with a 5 s timeout, ignoring failure. Clear the
    session's active script in the finally.
11. Success: `ok=true`, `rolled_back=false`, counts, `exec_time_ms`.

Error classification (`query.py:1198-1230`):

- `TimeoutError` -> `MAX_RUNTIME_EXCEEDED`, problem
  "Large write script exceeded the max runtime and was rolled back.",
  fix mentions `LAGUN_BULK_MAX_RUNTIME_SECONDS`.
- Driver errno 1205 or text containing "lock wait timeout" -> `LOCK_WAIT_TIMEOUT`,
  problem "Large write script could not finish because a row was locked."
- Anything else -> `SCRIPT_EXECUTION_FAILED`, problem
  "Large write script failed and was rolled back."
- `cause` is `Statement {(failed_idx or 0)+1} failed: {exc}`.
- `failed_statement_index` is zero-based. If unset, it is set to
  `statements_executed` (which can equal the statement count on a COMMIT
  timeout, producing an out-of-range index).
- `failed_statement_preview` is the 160-char collapsed preview.
- `rolled_back` is `statements_executed > 0`, not a confirmation that ROLLBACK
  succeeded. A COMMIT timeout can have committed on the server while the
  response says failure; the client should verify.
- `affected_rows` sums only positive rowcounts for statements executed before
  the failure; it is not reset on failure.

The response is HTTP 200 for execution and validation errors. For
`/query/script`, HTTP errors before execution are session 404, request-body 422,
database-scope 403, and `get_pool` 502/503. A lease acquire failure inside the
execution `try` is caught as 200 `SCRIPT_EXECUTION_FAILED`. `/query/script/validate`
does not catch lease failures, so its lease capacity/connection errors surface
as 502/503. Sequential re-raises capacity/connection errors as 502/503.

Example execution failure (HTTP 200):

```json
{
  "ok": false,
  "execution_id": "bulk-fail-1",
  "statements_executed": 1,
  "affected_rows": 1,
  "exec_time_ms": 12.34,
  "failed_statement_index": 1,
  "failed_statement_preview": "INSERT INTO users (no_such_column) VALUES (1)",
  "rolled_back": true,
  "error": {
    "code": "SCRIPT_EXECUTION_FAILED",
    "problem": "Large write script failed and was rolled back.",
    "cause": "Statement 2 failed: (1054, \"Unknown column 'no_such_column' in 'field list'\")",
    "fix": "Fix the failing statement and run the script again.",
    "docs_url": "/docs/bulk-execution#script-execution-failed"
  }
}
```

Validation failures use the same 200/`ok=false` envelope with
`statement_count`, `operation_counts`, `rejected_statement_index`,
`rejected_statement_preview`, and `error` (`ScriptQueryValidationResult`).

### 3.4 Sequential scripts

`POST /query/script/sequential` (`query.py:1261-1500`) takes
`SequentialScriptRequest` (`models/query.py:81-90`): required `sql`, required
`execution_id` with 1..128 chars matching `^[A-Za-z0-9._:-]+$`, optional
`database`, optional `limit` 1..`LAGUN_QUERY_MAX_RESULT_ROWS`, optional `tab_id`
1..128.

- Body size cap 2 MiB; parse with `iter_sql_statements` so `DELIMITER` works;
  max 3,000 statements; nonempty (`query.py:317-333`).
- Scope is checked per statement, including `USE` handling. A malformed/ambiguous
  `USE` on a scoped connection raises 403
  `USE target cannot be verified against this connection's allowed databases.`
  (`query.py:1280-1305`).
- One active script per session; duplicate returns 200 with
  `error="A script is already running for this session."`.
- Executes on one connection, in order, **without a transaction wrapper and
  without rollback**. Earlier statements may remain committed; DDL may commit
  implicitly.
- Adds a row limit to result-producing statements that lack one, using
  `limit = min(req.limit or session.query_limit, LAGUN_QUERY_MAX_RESULT_ROWS)`;
  the total retained rows across all result sets is also capped by
  `LAGUN_QUERY_MAX_RESULT_ROWS` (`query.py:1318-1388`; `limits.py:16-19`).
- Handles every result set of a `CALL` via `_ScriptCursor.nextset`; result sets
  are appended to `result_sets` in order with `statement_index` and
  zero-based `result_set_index`. Each `QueryResult` has its own `truncated` flag.
- A statement with no result columns still yields a first result set with
  `columns=[]`, `rows=[]`, `row_count=affected_rows`, `affected_rows`, and
  `insert_id`; subsequent empty result sets are skipped.
- Overall runtime is bounded by `LAGUN_BULK_MAX_RUNTIME_SECONDS` including pool
  wait. On timeout/cancel/error, top-level `ok=false`, `error` is
  `"{problem}. Earlier statement effects may already be committed."`, and a
  result set with `error` is appended for the failed statement. `problem` is
  "Script cancelled", `Script exceeded the N-second execution limit`, or the
  raw exception text.
- The connection is always discarded after the script (after
  `restore_connection_state`); if the script left a transaction open or
  autocommit off, that state is rolled back and an error
  "The script ended with a transaction open or autocommit off, so its
  uncommitted statements were rolled back. Add COMMIT or leave autocommit on."
  is set when no earlier error exists (`query.py:1425-1472`).
- Cancellation: `DELETE /query/script/{execution_id}` (`query.py:1505-1539`).
  Non-owner or unknown -> `{"ok":false,"error":"No active large write script"}`.
  If the execution is registered but has no thread yet, a sequential script
  (which has a task) is cancelled and returns `{"ok":true}`; a transactional
  script has no task and returns
  `{"ok":false,"error":"Large write script is starting"}`. Otherwise Lagun
  sends `KILL QUERY thread_id` and returns `{"ok":true}`. The running sequential
  loop sees the cancellation flag and stops before the next statement. A KILLed
  query may leave earlier effects committed.

### 3.5 Bulk row delete

`DELETE /sessions/{id}/rows` (`query.py:1860-1928`) takes
`RowDeleteRequest` (`models/query.py:163-175`): `database`, `table`,
`primary_keys` array of objects, max 10,000 entries. It:

- scope-checks `database`;
- resolves the row key/unique key; every key object must include all key columns
  and no key value may be NULL when a key exists; otherwise `_RowKeyError`
  returns `ok=false` with the message;
- without a usable key, accepts any nonempty key and appends `LIMIT 1`;
- builds one `` DELETE FROM `db`.`table` WHERE ... `` per key, parameterized;
- opens one transaction (`conn.begin`), executes all deletes, commits;
- deadline `max(0.1, LAGUN_QUERY_MAX_RUNTIME_SECONDS)` default 30 s covers the
  whole transaction; timeout -> rollback, discard connection, result
  `ok=false`, error
  `Delete exceeded the {seconds:g}-second limit and was rolled back.`;
- on any error -> rollback and `ok=false`, `affected_rows=0`;
- success `affected_rows` is the sum of rowcounts;
- `sql_executed` echoes up to 50 rendered DELETE statements joined by `";\n"`;
  if more, appends `\n-- … {n} more statement(s) omitted` (`query.py:1542-1548,
  1888-1889`);
- response `RowDeleteResult` (`models/query.py:178-182`): `ok`,
  `affected_rows`, `sql_executed`, optional `error`.
- Unlike the export path, row-delete failures (including timeout and rollback)
  are HTTP 200 `ok=false` results; only session 404, request-body 422,
  database-scope 403, and `get_pool` 502/503 occur before the `try`.

---

## 4. Models and environment variables

### 4.1 Request/response model field tables

#### Export (`ExportRequest`)

See the full table in 1.2. It is a request-only model; the success response is a
stream with no Pydantic schema. The OpenAPI response documents `text/plain` and
`text/csv` string bodies (`export.py:483-497`).

#### Import (`ImportConfig`, `ImportResult`, `PreviewResult`)

`ImportConfig`: see 2.2. `ImportResult`: see 2.10. `PreviewResult`: see 2.10.

#### Large write (`models/query.py`)

| Model | Fields |
|---|---|
| `ScriptQueryRequest` | `execution_id: str` required; `database: str|null`; `sql: str|null`; `statements: list[str]|null`; `mode: "transaction" = "transaction"`; `tab_id: str|null` 1..128 |
| `ScriptQueryError` | `code: str`; `problem: str`; `cause: str`; `fix: str`; `docs_url: str` |
| `ScriptQueryResult` | `ok: bool`; `execution_id: str`; `statements_executed: int`; `affected_rows: int`; `exec_time_ms: float`; `failed_statement_index: int|null`; `failed_statement_preview: str|null`; `rolled_back: bool = false`; `error: ScriptQueryError|null` |
| `ScriptQueryValidationResult` | `ok: bool`; `statement_count: int`; `operation_counts: dict[str,int]`; `rejected_statement_index: int|null`; `rejected_statement_preview: str|null`; `error: ScriptQueryError|null` |
| `SequentialScriptRequest` | `execution_id: str` 1..128, pattern `^[A-Za-z0-9._:-]+$`; `sql: str` required; `database: str|null`; `limit: int|null` 1..`QUERY_MAX_RESULT_ROWS`; `tab_id: str|null` 1..128 |
| `SequentialScriptResultSet` | `statement_index: int`; `result_set_index: int`; `sql: str`; `result: QueryResult` |
| `SequentialScriptResult` | `ok: bool`; `execution_id: str`; `statement_count: int`; `statements_executed: int`; `exec_time_ms: float`; `failed_statement_index: int|null`; `error: str|null`; `result_sets: list[SequentialScriptResultSet] = []` |
| `QueryResult` | `columns: list[str]`; `rows: list[list[Any]]`; `row_count: int`; `exec_time_ms: float`; `error: str|null`; `affected_rows: int|null`; `insert_id: int|null`; `truncated: bool = false`; `execution_id: str|null`; `timings: QueryTimings|null` |
| `QueryTimings` | `pool_wait_ms`, `setup_ms`, `execute_ms`, `fetch_ms`, `value_serialize_ms`, `total_ms`: float = 0; `metadata_ms: float|null` |
| `QueryKillResult` | `ok: bool`; `error: str|null`; endpoint serializes with `response_model_exclude_unset=True`, so an unset `error` is omitted |
| `RowDeleteRequest` | `database: str`; `table: str`; `primary_keys: list[dict[str, Any]]`, validator max 10,000 with message `primary_keys cannot contain more than 10,000 rows` |
| `RowDeleteResult` | `ok: bool`; `affected_rows: int`; `sql_executed: str`; `error: str|null` |

`QueryResult` serialization uses `_serialize` for large integers (> 2^53-1 become
strings), timedeltas (`format_mysql_time`), date/datetime/time (`str`), Decimal
(`str`), bytes (`0x` hex), and leaves other values as-is (`query.py:1574-1589`).
This is relevant to sequential results and to the SPA.

### 4.2 Environment variables

All are read at module import except `LAGUN_IMPORT_MAX_STATEMENT_BYTES`, which is
read per parser invocation. Invalid integer/float values generally raise at
import (or when first used) and prevent the operation, except
`LAGUN_QUERY_MAX_RESULT_ROWS`, which falls back to its default on `ValueError`.

| Variable | Default | Read at | Behavior |
|---|---:|---|---|
| `LAGUN_EXPORT_MAX_RUNTIME_SECONDS` | `300` | `export.py:56-58` | `float`; no validation; deadline per stream. |
| `LAGUN_EXPORT_MAX_CONCURRENCY` | `3` | `export.py:66` | `int`; `max(1, value)`; global semaphore slots. |
| `LAGUN_EXPORT_QUEUE_TIMEOUT_SECONDS` | `10` | `export.py:67-69` | `float`; `max(0.1, value)`; 503 wait budget. |
| `LAGUN_IMPORT_MAX_FILE_BYTES` | `1073741824` (1 GiB) | `import_data.py:128-130` | `int`; no floor; 413 threshold. |
| `LAGUN_IMPORT_MAX_BATCH_BYTES` | `524288` (512 KiB) | `import_data.py:131` | `int`; CSV field limit and batch byte cap. |
| `LAGUN_IMPORT_MAX_RUNTIME_SECONDS` | `900` | `import_data.py:135` | `float`; CSV/dump apply only; preview has no deadline. |
| `LAGUN_IMPORT_MAX_STATEMENT_BYTES` | `67108864` (64 MiB) | `sql_script.py:25-28` | `int`; per dump statement, read on each iterator. |
| `LAGUN_QUERY_MAX_RESULT_ROWS` | `1000000` | `limits.py:8-19` | `int`; parse failure uses the default, otherwise `max(1, value)`; caps query/sequential limits. |
| `LAGUN_BULK_MAX_STATEMENTS` | `3000` | `query.py:91` | `int`; large-write statement count. |
| `LAGUN_BULK_MAX_BODY_BYTES` | `2097152` (2 MiB) | `query.py:92` | `int`; only the `sql` string, not `statements`. |
| `LAGUN_BULK_MAX_STATEMENT_BYTES` | `65536` (64 KiB) | `query.py:93-95` | `int`; per large-write statement. |
| `LAGUN_BULK_LOCK_WAIT_TIMEOUT_SECONDS` | `5` | `query.py:96-98` | `int`; session `innodb_lock_wait_timeout` during transactional script. |
| `LAGUN_BULK_MAX_RUNTIME_SECONDS` | `120` | `query.py:99` | `int`; transactional/sequential script deadline. |
| `LAGUN_QUERY_MAX_RUNTIME_SECONDS` | `30` | `query.py:100` | `float`; row-delete and row-write deadline (not export/import). |
| `VITE_LAGUN_BULK_WRITE_THRESHOLD` | `25` | `frontend/vite.config.ts:42-44` | Frontend build-time only; invalid/nonpositive falls back to 25. |
| `LAGUN_BULK_WRITE_THRESHOLD` | `25` | `frontend/vite.config.ts:42-44` | Frontend build-time fallback spelling; **server never reads it**. |
| `LAGUN_DB_POOL_MAX_SIZE` | `10` | `lagun/db/pool.py:18` | Shared pool size; relevant to the AI-filter single-lease rule. |

`LAGUN_IMPORT_MAX_FILE_BYTES` is the app-level check; a reverse proxy (ldapgate
`proxy.max_body_size`) must be larger than it or the proxy returns 413 first
(`README.md:135`).

### 4.3 Limit summary

| Path | Limit |
|---|---|
| Export total rows | none; 300 s deadline and 3 concurrent streams |
| Export `batch_size` | 1..10,000; fetch min(batch_size, 1000) |
| Export `pk_values` | 10,000 objects; 50,000 key columns |
| Export SQL statement | 64 MiB default; one statement only |
| Export CSV field | no app limit; value length may be large |
| Import file | 1 GiB default |
| Import CSV batch | 10,000 rows; 512 KiB estimated bytes |
| Import CSV field | 512 KiB characters (global `csv.field_size_limit`) |
| Import CSV preview | 11 records |
| Import dump statement | 64 MiB |
| Import dump preview | 10 statements |
| Import runtime | 900 s apply; none preview |
| Large write script | 3,000 statements; 2 MiB `sql`; 64 KiB/statement; 120 s |
| Large write row limit | none; one active script per session |
| Sequential result rows | `QUERY_MAX_RESULT_ROWS` total, default 1,000,000 |
| Bulk row delete | 10,000 keys; 30 s |
| Frontend large-write threshold | 25 statements (build-time) |

---

## 5. Byte-accurate examples

The SQL body is UTF-8 text with LF (`\n`) line endings only. The CSV body uses
the configured record terminator (default CRLF) and preserves embedded newlines.
`repr`-style `b'...'` strings below are exact bytes; `\n` inside them is one LF
byte, and `\r\n` is CR then LF.

### 5.1 INSERT, single mode

Columns: `id INT`, `name VARCHAR`, `note VARCHAR`. Two rows:
`(1, "O'Reilly", "a,b")`, `(2, 'say "hi"', "line1\nline2")`.

Exact body:

```python
b'-- Lagun export: users\n'
b'-- Format: INSERT (single)\n'
b'\n'
b'INSERT INTO `users` (`id`, `name`, `note`) VALUES (1, \'O\'\'Reilly\', \'a,b\');\n'
b'INSERT INTO `users` (`id`, `name`, `note`) VALUES (2, \'say "hi"\', \'line1\nline2\');\n'
b'-- Lagun export complete: 2 rows\n'
```

Rendered:

```sql
-- Lagun export: users
-- Format: INSERT (single)

INSERT INTO `users` (`id`, `name`, `note`) VALUES (1, 'O''Reilly', 'a,b');
INSERT INTO `users` (`id`, `name`, `note`) VALUES (2, 'say "hi"', 'line1
line2');
-- Lagun export complete: 2 rows
```

### 5.2 INSERT, batch mode

Same rows, `batch_size` >= 2:

```sql
-- Lagun export: users
-- Format: INSERT (batch)

INSERT INTO `users` (`id`, `name`, `note`) VALUES
(1, 'O''Reilly', 'a,b'),
(2, 'say "hi"', 'line1
line2');
-- Lagun export complete: 2 rows
```

The second row begins after `,\n`; the string value's embedded LF is real and is
not escaped.

### 5.3 DELETE

Primary key `id`; same rows:

```sql
-- Lagun export: users
-- Format: DELETE

DELETE FROM `users` WHERE `id` = 1;
DELETE FROM `users` WHERE `id` = 2;
-- Lagun export complete: 2 rows
```

If the where column value is NULL, the predicate is `` `id` IS NULL``. If no
primary key exists, all result columns are used and joined with ` AND `.

### 5.4 DELETE+INSERT, batch mode

Same rows, one fetch batch:

```sql
-- Lagun export: users
-- Format: DELETE+INSERT (batch)

DELETE FROM `users` WHERE `id` = 1;
DELETE FROM `users` WHERE `id` = 2;
INSERT INTO `users` (`id`, `name`, `note`) VALUES
(1, 'O''Reilly', 'a,b'),
(2, 'say "hi"', 'line1
line2');
-- Lagun export complete: 2 rows
```

The backend does not insert a blank line between the DELETE block and the INSERT
line (unlike the SPA's client-side builder for pre-fetched rows).

### 5.5 CSV, default options

Columns `id`, `name`, `note`, `payload`, `ts`, `gone`; rows:

- `(1, "O'Reilly", "a,b", b"\x00\xff", "2024-01-02 03:04:05", NULL)`
- `(2, 'say "hi"', "line1\nline2", b"abc", "2024-01-02", NULL)`

`csv_quotechar='"'`, `csv_escapechar=""`, `csv_lineterminator="\r\n"`.
Exact bytes:

```python
b'"id","name","note","payload","ts","gone"\r\n'
b'"1","O\'Reilly","a,b","0x00ff","2024-01-02 03:04:05",""\r\n'
b'"2","say ""hi""","line1\nline2","0x616263","2024-01-02",""\r\n'
```

Notes:

- Every field is quoted, including numbers, `NULL`, and empty cells.
- `NULL` and empty string both render as `""`.
- `0x00ff` / `0x616263` are text, not binary bytes.
- The embedded `\n` is LF, not the record CRLF.
- `O'Reilly` has no special CSV treatment; apostrophes are not quotes here.

### 5.6 CSV, distinct escape character

Same data, `csv_escapechar="\\"` (so `doublequote=False`):

```python
b'"id","name","note","payload","ts","gone"\r\n'
b'"1","O\'Reilly","a,b","0x00ff","2024-01-02 03:04:05",""\r\n'
b'"2","say \\"hi\\"","line1\nline2","0x616263","2024-01-02",""\r\n'
```

An embedded backslash would be doubled, e.g. `C:\Users` -> `"C:\\Users"` in the
field. With default settings (escapechar empty) it would remain `"C:\Users"`.

### 5.7 CSV, no quote character

`csv_quotechar=""`, `csv_escapechar="\\"`, default CRLF:

```python
b'id,name,note,payload,ts,gone\r\n'
b'1,O\'Reilly,a\\,b,0x00ff,2024-01-02 03:04:05,\r\n'
b'2,say \\"hi\\",line1\\\nline2,0x616263,2024-01-02,\r\n'
```

Here the comma is escaped (`\,`), the quote is escaped (`\"`), and the embedded
LF is escaped (`\<LF>`). The escape character itself is doubled.

### 5.8 CSV BOM and ASCII

`csv_encoding="utf-8-sig"` prepends exactly three bytes:

```python
b'\xef\xbb\xbf' + b'"id","name","note","payload","ts","gone"\r\n'
```

`csv_encoding="ascii"` has no BOM and replaces unencodable characters:

```python
b'"caf\x3f"'   # "caf?" for café
b'"???"'       # 数据库
b'"\x3f"'      # 🎉 -> ?
```

### 5.9 Value serialization matrix

`SQL literal` is from `escape_value`; `CSV cell` is before CSV quoting (default
quoting then wraps it). `NULL` is Python `None`.

| Value | SQL literal | CSV cell |
|---|---|---|
| `None` | `NULL` | (empty string) |
| `True` / `False` | `1` / `0` | `True` / `False` |
| `42` | `42` | `42` |
| `3.14` | `3.14` | `3.14` |
| `1.0` | `1.0` | `1.0` |
| `1e20` | `1e+20` | `1e+20` |
| `1e-7` | `1e-07` | `1e-07` |
| `float("nan")` | raises `ValueError` | `nan` |
| `Decimal("12.34")` | `'12.34'` | `12.34` |
| `"O'Reilly"` | `'O''Reilly'` | `O'Reilly` |
| `"a,b"` | `'a,b'` | `a,b` |
| `"line1\nline2"` | `'line1\nline2'` (real LF inside quotes) | `line1\nline2` (real LF) |
| `"say \"hi\""` | `'say "hi"'` | `say "hi"` |
| `"C:\\path"` | `CONVERT(0x433a5c70617468 USING utf8mb4)` | `C:\path` |
| `"nul\x00byte"` | `CONVERT(0x6e756c0062797465 USING utf8mb4)` | `nul\x00byte` |
| `b"\x00\xff"` | `0x00ff` | `0x00ff` |
| `b""` | `0x` (likely invalid SQL) | `0x` |
| `timedelta(days=1, seconds=3600, microseconds=5)` | `'25:00:00.000005'` | `25:00:00.000005` |
| `timedelta(seconds=-1)` | `'-00:00:01'` | `-00:00:01` |
| `date(2024,1,2)` | `'2024-01-02'` | `2024-01-02` |
| `datetime(2024,1,2,3,4,5,123456)` | `'2024-01-02 03:04:05.123456'` | `2024-01-02 03:04:05.123456` |
| `"=1+1"` | `'=1+1'` (SQL, no formula rule) | `'=1+1` (CSV neutralized) |
| `"-5"` | `'-5'` | `-5` (numeric, not neutralized) |

Python float formatting details matter: `repr(1.0) == "1.0"`,
`repr(-0.0) == "-0.0"`, `repr(1e16) == "1e+16"`, `repr(1e-5) == "1e-05"`,
`repr(0.0001) == "0.0001"`. Rust's `Display` for `f64` does not match these
(`1.0` becomes `1`, exponents lose the `+`/two-digit form); use a
Python-compatible shortest-round-trip formatter.

---

## 6. Traps for the Rust implementer

1. **No JSON export.** `format:"json"` is a 422 literal error. The SPA's JSON
   export is a client-side grid feature (`ExportDialog.tsx:400-410`); do not add
   a backend JSON format expecting the SPA to use it.

2. **Validation order differs by route.** Inline export body validation happens
   before session lookup (422 beats 404). Download config parsing also happens
   before session lookup. Import session lookup happens before `config` parsing
   (404 beats 422 for an invalid config). Missing multipart fields are framework
   422s before the handler. Preserve this ordering; tests and SPA error handling
   observe it.

3. **UTF-8 is strict, not lossy.** Import uses a strict `TextIOWrapper`; invalid
   bytes are a 400 before the first record and an `ok=false` import result after
   the first record. Do not use `String::from_utf8_lossy` on the whole file.
   Export `utf-8`/`utf-8-sig` is strict; only `ascii` uses replacement (`?`).
   CSV UTF-8 field values containing lone surrogates can fail mid-stream.

4. **BOM rules differ.** Export writes a BOM only for `csv_encoding="utf-8-sig"`,
   exactly once, as the first chunk. Import auto-strips a BOM only when the
   normalized encoding is `utf-8`/`utf8`; `ascii` does not strip it. A BOM is
   never added to SQL exports.

5. **"CSV" here is Python `csv`, not RFC 4180 or the Rust `csv` crate's
   defaults.** Default export uses `QUOTE_ALL` (quotes every field, including
   numbers and empties), CRLF records, doubled quotes, and no backslash escaping.
   Empty `quotechar` switches to `QUOTE_NONE` with a backslash default. A
   distinct escape char disables doublequote and self-escapes. Implement a
   custom writer; do not rely on a library default dialect.

6. **CSV NULL and empty are identical on the wire.** Export writes both as an
   empty field (`""` when quoted). Import maps both to `NULL` unless
   `preserve_empty_strings=true`, in which case both become `''`. CSV cannot
   round-trip the distinction in either direction. Binary is also lossy:
   export writes `0x...` text, but CSV import does not decode it back to bytes.
   Formula neutralization is one-way too: export turns `=CMD` into `'=CMD`, and
   CSV import inserts that apostrophe as part of the value; it does not strip it.

7. **Formula neutralization is a Python `float()` test.** A cell starting with
   `=`, `+`, `-`, `@`, TAB, or CR is prefixed with `'` only if Python's
   `float(cell)` raises. Python accepts surrounding whitespace, `nan`, `inf`,
   and underscores, so `"\t5"` and `"\r5"` are left alone while `"\tpayload"`
   is prefixed. Header names use the same function. Do not implement this as a
   simple "starts with - is a number" check.

8. **Float formatting must match Python `repr`/`str`.** SQL uses `repr(float)`;
   CSV uses `str(float)` (same output in Python 3). Rust's default `Display`
   drops `.0`, formats `1e20` differently, and prints exponents without the
   Python `+`/two-digit form. Use a Python-compatible shortest formatter and
   preserve `-0.0`. SQL rejects non-finite floats mid-stream; CSV emits
   `nan`/`inf`/`-inf` as text.

9. **Row counts are not "rows written".** Export increments `exported` before
   rendering a fetched batch; a formatting/encoding failure or timeout can
   report more rows than the body contains. CSV `rows_processed` counts
   completed batches only (the failing batch is excluded) and `rows_imported=0`
   on any failure. CSV `rows_imported` is a sum of driver rowcounts:
   `INSERT IGNORE` duplicates count 0, `REPLACE` may count 2 per row, and
   multi-row driver rewrites can change the per-statement count. Dump
   `rows_processed` is always 0; `rows_imported` is a sum of nonnegative
   rowcounts across all statements, including partial success.

10. **The export HTTP status is fixed at 200 before the streamed DB work.**
    `get_pool` runs before the response, but the actual connection, `USE`, SELECT,
    PK metadata, AI metadata, and row fetching happen after
    `http.response.start`. A bad database, missing table, permission error,
    pool-capacity error during the stream, or deadline expiry becomes a
    text/plain `-- Lagun export FAILED: ...` line, or a silent CSV truncation; it
    is never a 4xx/5xx. The pre-stream errors are the handler checks, `get_pool`
    failures (503/502 from the global handlers), and the 503 export-slot
    acquisition. CSV has no failure marker at all.

11. **Streaming backpressure and client disconnect.** Starlette awaits each
    `send`; a slow or stalled client blocks the generator and holds the pooled
    connection and export slot. The export deadline only wraps DB awaits and
    between-batch checks, not socket writes. Release the slot and lease on
    disconnect/finally; consider write timeouts. Do not buffer the whole export.

12. **The deadline and markers have exact formatting.** Export:
    `Export exceeded the {seconds:g}-second limit after {N} rows`;
    `-- Lagun export complete: {N} rows\n`;
    `-- Lagun export FAILED: {error}\n`. Import:
    `Import exceeded the {seconds:g}-second limit after {N} rows` or
    `... statements`. `{seconds:g}` uses Python general formatting (`300`, not
    `300.0`). The SPA's SQL validation regex requires the completion marker at
    the very end, preceded by `\n`.

13. **SQL export validation is syntactic and has false positives/negatives.**
    The raw `/*!` substring check rejects it even inside a string literal.
    Leading comments before `SELECT` are rejected because only whitespace is
    stripped. `--(` is deliberately not a comment. `INTO OUTFILE`/`DUMPFILE`
    and `LOAD_FILE`/`SLEEP`/`BENCHMARK` are blocked after comment removal; other
    side-effecting functions are not. A `SELECT` may still be huge and run for
    the full deadline.

14. **SQL dump parsing is a state machine, not `split(';')`.** It must handle
    quotes, backslash escapes in single/double quotes (not backticks), doubled
    quotes, `--` with required whitespace, `#`, block comments, executable
    comments, multi-character `DELIMITER`, chunk-boundary carry, 1-based line
    numbers, and the 64 MiB statement cap. `DELIMITER` is not honored by export
    (`split_sql_script` disables it). A parser that reads the whole 1 GiB file
    into memory will not meet the memory behavior.

15. **Dump import is not transactional.** It executes each statement on one
    connection, does not set autocommit, and closes the connection at the end.
    Earlier statements can remain committed; DDL commits implicitly; an explicit
    transaction without COMMIT is rolled back by the close. Do not wrap the dump
    in one transaction. `partial` is only "some statement succeeded".

16. **CSV import is transactionally reported but not always transactional in
    MySQL.** It sets `autocommit=0`, commits once, and rolls back on error, but
    MyISAM/other non-transactional engines ignore rollback. The response still
    says `rows_imported=0` and `partial=false`. The large-write path explicitly
    rejects non-transactional engines; CSV import does not. Do not "fix" this
    silently if byte/behavior compatibility is the bar; document it.

17. **Identifier rules differ between SQL and filenames.** `quote_ident` allows
    any non-empty string without NUL and doubles backticks. `_safe_filename_part`
    replaces every character outside Python Unicode `\w`, `.`, `-` with `_`, and
    maps empty to `export`/`query`. A table named ``we`ird`` is a valid backticked
    SQL identifier but becomes `we_ird` in the filename. Conversely, a Unicode
    letter survives filename sanitization and may not survive Starlette's
    latin-1 response-header encoding.

18. **Pydantic laxness and field presence.** Pydantic accepts numeric strings
    for integers, `5.0` for an integer, `"true"` for booleans, ignores extra
    fields, and serializes all model fields including nulls/defaults. If the Rust
    API uses strict serde, clients that worked before can get 422s, and JSON
    responses can omit fields the SPA reads. `QueryKillResult` is the exception:
    its route uses `response_model_exclude_unset=True`, so unset `error` is
    omitted.

19. **`pk_values` key order is observable.** Python dicts preserve JSON object
    order, so the generated `WHERE` predicate order follows the request. Rust's
    default `serde_json::Map` is a BTreeMap unless the `preserve_order` feature is
    enabled; using it will reorder predicates. Semantically equivalent, but not
    byte-equivalent. The same applies to a `pk_values` object's keys and any
    echoed SQL.

20. **Empty/degenerate cases produce invalid or surprising output.** Empty
    `bytes` -> `0x` (invalid SQL), all columns excluded -> `INSERT ... () VALUES ()`,
    no surviving where columns -> `DELETE ... WHERE ;`, zero-column CSV -> a
    blank record, duplicate result column names -> duplicate INSERT columns and
    CSV headers. The Python code does not guard these; the Rust port should
    match or deliberately reject, not accidentally crash mid-stream.

21. **Preview is not apply.** CSV preview reads 11 records and does not validate
    header uniqueness or field counts; dump preview reads 10 statements and does
    not validate scope or later syntax. The SPA sends only the first 1 MiB for
    preview. A preview can succeed on a file that apply rejects. Also,
    `total_lines_sampled` is 11 while `rows` has 10 for no-header files, and
    header mode's total excludes the header.

22. **Import deadlines do not cover file reading/parsing.** CSV `_read_csv_batch`
    and dump `next(iterator)` run in `asyncio.to_thread`; a single huge row or
    statement can exceed the deadline before the next check. Preview has no
    runtime deadline at all. The README's claim that preview has a 900 s deadline
    does not match the code (`README.md:98` vs `import_data.py:259-325`).

23. **Large-write limits are split across layers.** The 25-statement threshold
    is frontend build-time only; the server accepts up to 3,000 statements. The
    2 MiB body cap applies only to `sql`, not the `statements` array. The 64 KiB
    per-statement cap is separate from the 64 MiB dump/import statement cap.
    One active script per session is enforced server-side; normal queries are
    not blocked.

24. **Large-write errors are HTTP 200.** Validation failures and execution
    failures return `ScriptQueryResult`/`ScriptQueryValidationResult` with
    `ok=false` and an error object; they are not 4xx/5xx. For `/query/script`,
    the HTTP errors before execution are session 404, request-body 422,
    database-scope 403, and `get_pool` 502/503; a lease acquire failure inside
    execution is caught as a 200 `SCRIPT_EXECUTION_FAILED`. Sequential and
    validate re-raise lease capacity/connection errors as 502/503. A COMMIT
    timeout can have committed server-side while the result says
    `MAX_RUNTIME_EXCEEDED`; `rolled_back` means "statements executed > 0", not
    "the server confirmed rollback". The SPA maps a lost response to
    `OUTCOME_UNKNOWN` and a client abort to `CANCELLED_ROLLED_BACK` itself
    (`frontend/src/components/editor/TabContent.tsx:895-925`); those codes may
    not come from the server.

25. **Driver-specific text and rowcounts.** Import `error` is the Python
    `str(driver_exception)`; CSV `rows_imported` and large-write `affected_rows`
    use driver `rowcount` semantics. A Rust MySQL driver will format errors and count
    rows differently from aiomysql/PyMySQL. Preserve the application-level
    wrappers and markers; decide explicitly whether to map common MySQL errors
    to matching strings. Do not claim byte-identical driver errors without a
    mapping layer.

26. **Content-Encoding and chunking.** The app may gzip streaming bodies when
    the client sends `Accept-Encoding: gzip`; tests/clients that inspect bytes
    must decompress first. Chunk boundaries are not stable (buffer threshold,
    header/row grouping, per-fetch delete+insert buffers). Never make the SPA
    or a protocol test depend on them.

---

## 7. Minimal verification checklist for the Rust port

- Export INSERT single/batch byte-compare against the examples in section 5,
  including the completion line and LF-only endings.
- Export CSV default, distinct escape, no-quote, BOM, ASCII; run through Python
  `csv.reader` with matching dialect and round-trip the special-character corpus
  from `tests/api/test_export_special_chars.py`.
- Export formula cells: `=`, `+`, `-`, `@`, TAB, CR; numeric exceptions
  (`-5`, `+1.5`, `-1e6`, `-nan`); header neutralization.
- Export SQL values: NULL, bool, int, float/`-0.0`/exponents, Decimal, date,
  datetime, timedelta (positive/negative/>24 h), bytes (including empty),
  backslash/NUL/`\x1a`, apostrophes, embedded newlines.
- Export DELETE with PK and without PK, NULL predicates, missing PK columns,
  `include_schema`, `pk_values` with NULL and multiple keys.
- Export concurrency: fill slots, assert 503 + `Retry-After: 5`; abort a stream
  and assert slot/lease release; simulate a mid-stream failure and assert the
  FAILED marker for SQL and no marker for CSV.
- Import preview: header/no header, BOM, blank lines, 200k field truncation,
  `total_lines_sampled=11` no-header quirk, dump 10-statement cap.
- Import apply: header validation, no-header table columns, empty strings vs
  NULL, batch byte split, row-width record number with multiline fields,
  insert/insert_ignore/replace, warnings cap, rollback on batch error.
- Import dump: `DELIMITER $$`, comments, executable comments, multiline strings,
  statement line numbers, parse error after successes, scope/dynamic rejection,
  connection close behavior.
- Large write: validation codes, one-active-session rejection, rollback on
  failure, lock timeout/max runtime, sequential DELIMITER/CALL result sets,
  cancellation, row-delete echo cap.
