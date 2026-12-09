# Lagun core backend: behavioural specification for the Rust rewrite

Scope: sessions, config export/import, admin, presence, audit, authentication,
HTTP middleware, static/SPA serving, SQLite store, crypto and CLI.

Source of truth: the Python backend in `/Users/puppyseal/Documents/code_repos/lagun`
at `pyproject.toml:7` (`0.3.3`). Reference runtime measured while writing:
FastAPI 0.115.14, Starlette 0.46.2, Pydantic 2.12.5, cryptography 46.0.5,
aiosqlite 0.22.1. Optional LDAP gate: `ldapgate` 0.2.1
(`.venv/lib/python3.12/site-packages/ldapgate/`).

Citations are `path:line` relative to the Python checkout. ldapgate citations
named `ldapgate/*.py` are relative to
`.venv/lib/python3.12/site-packages/ldapgate/`. Where framework behaviour
rather than application code defines the contract, the framework and version
are named. Every exact user-visible string below is copied from the Python
source, including em dashes (U+2014) and capitalisation.

Conventions: "LDAP mode" means `LAGUN_LDAP_CONFIG` is a non-empty string
(`lagun/auth.py:11-12`). "Local mode" means it is unset or empty. JSON responses
use `application/json` (no charset). Timestamps written to SQLite are
`datetime.now(timezone.utc).isoformat()`, i.e. `YYYY-MM-DDTHH:MM:SS[.ffffff]+00:00`
with microseconds present unless exactly zero.

---

## 0. Route surface

| Method | Path | Handler auth | Success |
|---|---|---|---|
| GET | `/api/v1/sessions` | LDAP identity if LDAP mode | 200 `list[SessionRead]` |
| POST | `/api/v1/sessions` | LDAP identity if LDAP mode | 201 `SessionRead` |
| GET | `/api/v1/sessions/{session_id}` | LDAP identity + session access if LDAP mode | 200 `SessionRead` |
| PUT | `/api/v1/sessions/{session_id}` | same | 200 `SessionRead` |
| DELETE | `/api/v1/sessions/{session_id}` | same | 204 empty body |
| POST | `/api/v1/sessions/probe` | LDAP identity if LDAP mode | 200 `TestResult` |
| POST | `/api/v1/sessions/{session_id}/test` | LDAP identity + session access if LDAP mode | 200 `TestResult` |
| GET | `/api/v1/config/server` | none in handler; LDAP gate still applies in LDAP mode | 200 `ServerConfig` |
| POST | `/api/v1/config/export` | blocked with 403 in LDAP mode | 200 JSON file attachment |
| POST | `/api/v1/config/import` | blocked with 403 in LDAP mode | 200 `ImportResult` |
| GET | `/api/v1/admin/overview` | admin | 200 `AdminOverview` |
| GET | `/api/v1/admin/connections` | admin | 200 `AdminConnectionsResponse` |
| GET | `/api/v1/admin/users` | admin | 200 `AdminUsersResponse` |
| POST | `/api/v1/admin/users` | admin | 200 `AdminUserAddResult` |
| DELETE | `/api/v1/admin/users/{username}` | admin | 200 `AdminUserRemovalResult` |
| GET | `/api/v1/admin/activity` | admin | 200 `AdminActivityResponse` |
| GET | `/api/v1/admin/queries` | admin | 200 `AdminQueriesResponse` |
| GET | `/api/v1/admin/presence` | admin | 200 `AdminPresenceResponse` |
| GET | `/api/v1/admin/retention` | admin | 200 `AdminRetention` |
| POST | `/api/v1/admin/retention/purge` | admin | 200 `AdminPurgeResult` |
| POST | `/api/v1/presence` | LDAP identity if LDAP mode, else `"local"` | 200 `PresenceAck` |
| DELETE | `/api/v1/presence/{client_id}` | same | 200 `{"ok": true}` |
| GET | `/healthz` | public, JSON | 200 `{"status":"ok"}` |
| GET | `/readyz` | public, JSON | 200 `{"status":"ready"}` or 503 `{"status":"starting"}` |
| GET | `/favicon.svg` | public (gate static path) | 200 SVG or 404 JSON |
| GET | `/THIRD_PARTY_LICENSES.txt` | public (gate static path) | 200 text or 404 JSON |
| GET | `/assets/*` | no handler auth; LDAP gate applies; mounted only if static dir has `assets/` | static file |

Routers are mounted under `/api/v1` in this order: sessions, query, schema,
table_ops, export, import_data, config, admin, presence (`lagun/main.py:441-451`).
The SPA catch-all is registered last (`lagun/main.py:603`). `/docs`, `/redoc`
and `/openapi.json` exist only when `LAGUN_DEV` is truthy at import time
(`lagun/main.py:108-118`); in production those paths fall through to the SPA
catch-all.

---

## 1. Application startup, middleware and HTTP plumbing

### 1.1 Logging and app construction

- At module import, if `LAGUN_LOG_FILE` is set, `logging.basicConfig(level=INFO,
  format="%(asctime)s %(levelname)-8s %(name)s %(message)s", datefmt="%H:%M:%S",
  handlers=[StreamHandler, FileHandler(path, encoding="utf-8")])` is called
  (`lagun/main.py:45-59`). `basicConfig` has no `force=True`: it is a no-op if
  the root logger already has handlers.
- The FastAPI app is a module-level singleton titled `Lagun API`, versioned from
  `lagun.__version__` (`lagun/main.py:109-118`). `lagun.__version__` reads
  installed package metadata, then `pyproject.toml`, then `"0.0.0+unknown"`
  (`lagun/__init__.py:8-29`).
- All middleware is registered at import time; `Starlette.add_middleware`
  inserts at index 0, so later registrations become outermost.

### 1.2 Middleware order (outermost to innermost)

| Order | Middleware | Condition |
|---|---|---|
| 1 | Starlette `ServerErrorMiddleware` | always (framework) |
| 2 | ldapgate `LDAPAuthMiddleware` | `LAGUN_LDAP_CONFIG` set |
| 3 | `CORSMiddleware` | `LAGUN_DEV` truthy |
| 4 | `add_app_security_headers` | always |
| 5 | `add_request_id` | always |
| 6 | `reject_cross_site_writes` | always |
| 7 | `ldap_connection_access_and_audit` | always |
| 8 | `GZipMiddleware` | always |
| 9 | Starlette `ExceptionMiddleware` | always (framework) |
| 10 | Router / routes | always |

Registration order is: gzip (`lagun/main.py:119`), audit/access (`:209-210`),
cross-site (`:347-348`), request id (`:395-396`), security headers (`:413-414`),
CORS (`:428-439`), then ldapgate's middleware during `_configure_ldap`
(`:575-600`). Because each registration is inserted at index 0 and the stack is
built in reverse, the table above is the request order.

Consequences that are part of the contract:

- The LDAP gate sees an unauthenticated request before any application
  middleware. Its 401/302/413/421 responses do **not** get the app's CSP,
  request-id header or audit row; they get ldapgate's own security headers.
- Starlette exception handlers run inside all user middleware. A response from
  `DatabaseConnectionError`, `HostNotAllowedError`, `CredentialDecryptError` or
  FastAPI's 404/405/422 handlers still passes back through gzip, audit,
  cross-site, request-id, security-header and CORS layers.
- Audit timing covers body buffering, the LDAP-gate/access checks and dispatch
  until response headers are produced (not the streaming body).
- An unhandled exception becomes `ServerErrorMiddleware`'s plain-text
  `500 Internal Server Error`; it is outside the audit middleware, so it is not
  audited and has no app security headers.

### 1.3 Gzip

`GZipMiddleware(minimum_size=1024, compresslevel=5)` (`lagun/main.py:119`).
Reference Starlette semantics: compress only when `Accept-Encoding` contains
the substring `gzip`; do not compress if the response already has
`Content-Encoding`, if `Content-Type` starts with `text/event-stream`, or if a
single non-streaming body is shorter than 1024 bytes. At >= 1024 bytes, gzip
level 5 is applied, `Vary: Accept-Encoding` is added, `Content-Encoding: gzip`
and the new `Content-Length` are set. For a streaming body with `more_body`, the
first chunk >=1024 triggers compression and `Content-Length` is removed. The
reference middleware does not parse `q=0`; `gzip;q=0` still compresses.

### 1.4 CORS (development only)

When `LAGUN_DEV` is truthy (`bool(os.getenv(...))`; any non-empty string,
including `"0"`), CORS is added with `allow_origins=["http://localhost:5173",
"http://127.0.0.1:5173"]`, `allow_credentials=True`, `allow_methods=["*"]`,
`allow_headers=["*"]` (`lagun/main.py:428-439`). There is no CORS middleware in
production. `LAGUN_DEV` also enables `/docs`, `/redoc`, `/openapi.json` and the
extra same-origin allowances `localhost:5173` and `127.0.0.1:5173`
(`lagun/main.py:338-339`).

### 1.5 Security headers and cache policy

`add_app_security_headers` runs on every response and, unless the request path
starts with `/_auth/`, uses `setdefault` to add (`lagun/main.py:413-425`):

| Header | Value |
|---|---|
| `Content-Security-Policy` | `default-src 'self'; base-uri 'self'; connect-src 'self'; font-src 'self' data:; form-action 'self'; frame-ancestors 'none'; img-src 'self' data:; object-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'` |
| `X-Content-Type-Options` | `nosniff` |
| `Referrer-Policy` | `same-origin` |
| `X-Frame-Options` | `DENY` |

The constants are at `lagun/main.py:92-105`. The value is exactly the
space-joined string above with no trailing semicolon.

If the path starts with `/assets/`, `Cache-Control: public, max-age=31536000,
immutable` is also set via `setdefault` (`lagun/main.py:423-424`). The SPA shell
response sets its own `Cache-Control: no-cache, must-revalidate` and the
security middleware does not overwrite it (`lagun/main.py:104, 610-612`).

`setdefault` means a handler or `FileResponse` that already set one of these
headers wins. API responses otherwise have no `Cache-Control` in local mode. In
LDAP mode ldapgate adds `Cache-Control: no-store, no-cache, must-revalidate,
max-age=0` and `Pragma: no-cache` to responses that do not already have them
(see 1.13).

`/_auth/` is exempt from all four app headers even when LDAP is disabled and no
ldapgate route exists. A request such as `GET /_auth/login` in local mode is
answered by the SPA catch-all without CSP/XFO.

### 1.6 Request id

`add_request_id` (`lagun/main.py:395-410`):

- Reads `X-Request-ID`. It is accepted verbatim only if it matches
  `^[A-Za-z0-9._:-]{1,64}$`; otherwise a fresh `uuid.uuid4().hex[:12]` is used
  (`lagun/main.py:310-322`).
- Stores it on `request.state.request_id`.
- Sets the response header with `setdefault`, so a handler that set
  `X-Request-ID` keeps its value.
- For status >= 500 logs an error on logger `lagun`:
  `request <id> <METHOD> <path> -> <status>`.

The id is not stored in SQLite.

### 1.7 Cross-site write rejection

`reject_cross_site_writes` (`lagun/main.py:347-392`) runs before the audit/LDAP
application middleware.

Applies when the method is one of `POST`, `PUT`, `PATCH`, `DELETE` **and** the
path starts with `/api/` (`/api/v1` included, not only `/api/v1`).

Decision:

1. If `Sec-Fetch-Site` is present:
   - Allowed values: `same-origin`, `same-site`, `none`.
   - Any other value (for example `cross-site`) → 403
     `{"detail":"Cross-origin request rejected"}`.
   - If the value is `same-site` and an `Origin` header is present, apply the
     origin check below; a missing `Origin` is allowed.
2. If `Sec-Fetch-Site` is absent and an `Origin` header is present, apply the
   origin check.
3. No `Origin` and no `Sec-Fetch-Site` → allowed (curl, server-to-server).

Origin check (`_origin_allowed`, `lagun/main.py:325-344`): parse the origin with
`urlsplit`, take `.netloc`, require non-empty, and compare it **exactly** against
a set containing:

- the request `Host` header value (empty string included),
- the first comma-separated value of `X-Forwarded-Host`, stripped,
- when `LAGUN_DEV` is truthy: `localhost:5173` and `127.0.0.1:5173`.

Scheme, path and query are ignored. Comparison is case-sensitive. A parse
failure returns false. Failure yields 403 with detail
`Cross-origin request rejected`.

The reference tests cover direct cross-origin (`tests/api/test_security_hardening.py:17-24`),
`Sec-Fetch-Site` (`:27-34`), same-origin (`:36-42`), proxied same-origin
(`:45-76`), no-Origin (`:93-96`) and same-site cross-origin (`:99-121`).

### 1.8 Audit and session-access middleware

`ldap_connection_access_and_audit` (`lagun/main.py:209-220`) is the application
wrapper around `_handle_audited_request` (`:223-279`). It runs whether or not
LDAP is enabled.

Identity and acting-user context:

- `username = request.state.user` only when `ldap_enabled()` is true, else
  `None` (`lagun/main.py:212`). Anything other than the ldapgate-installed
  string is not consulted.
- The username is installed into the `lagun_acting_username` contextvar for the
  request and reset in `finally` (`lagun/main.py:216-220`,
  `lagun/db/session_store.py:44-67`). It is `None` in local mode and in every
  non-request context.

Session id extraction: regex `^/api/v1/sessions/([^/]+)(?:/|$)` on the request
path; the literal segment `probe` is mapped to no session id
(`lagun/main.py:224-229`). So `/api/v1/sessions/{id}/query` is associated with
`{id}`, `/api/v1/sessions/probe` is not, and a path without a segment is not.

Audit predicate (`_should_audit_request`, `lagun/main.py:197-206`) is true only
when all hold:

- a non-empty username (therefore never in local mode),
- path starts with `/api/v1/`,
- path does not start with `/api/v1/presence`,
- and not (`GET` and path starts with `/api/v1/admin/`).

Therefore GET admin polling is not audited, but admin mutations are. GETs
elsewhere are audited. Presence is never audited. Static, SPA, `/healthz`,
`/readyz`, `/api` (no trailing slash) and `/api/v1` (no trailing slash) are not
audited.

A request rejected by the outer cross-site middleware never reaches this
middleware and therefore gets no audit row, even in LDAP mode. Validated routes,
access/config gate responses, and exception-handler responses do get one.

Body details (`lagun/main.py:122-188`):

- Read only when audited and `Content-Type` starts with `application/json`.
  The body is read before dispatch so the handler can still read it.
- Empty body → `details = None`.
- Decode UTF-8 with replacement. If `json.loads` fails, store the literal
  `[unparseable request body omitted]` (then cap it); raw bytes are never
  stored.
- Otherwise recursively walk the JSON value. For every object key whose
  lowercased string contains any of `pass`, `secret`, `token`, `key`, `auth`,
  `cookie`, `credential`, replace its entire value with `"***"` without
  recursing into that value. Lists are traversed; scalars are unchanged.
  Matching is substring-based, so `monkey`, `author` and `client_secret` all
  match.
- Serialise with `json.dumps(..., ensure_ascii=False, separators=(",", ":"))`.
- Cap at 16,384 **characters** (Python `len`, code points). If longer, keep the
  first 16,384 and append `[truncated]` (no separator), producing up to 16,395
  characters (`lagun/main.py:144-172`).
- A body-read exception yields `details = None`; auditing must not fail the
  request.
- Query strings, path segments and non-JSON bodies are not redacted. The stored
  target includes the raw query string (see below).

Pre-dispatch gates (order matters; both run only with a non-empty username):

1. If the path is exactly `/api/v1/config/export` or
   `/api/v1/config/import` → 403
   `{"detail":"Connection config import/export is disabled in LDAP mode"}`.
2. Else if a session id was extracted and
   `session_store.can_access_session(session_id, username)` is false → 404
   `{"detail":"Session not found"}`.
3. Else dispatch.

Both gates happen before route/body validation and before handler auth checks.

Audit target (`_audit_target`, `lagun/main.py:191-194`): `request.url.path`, plus
`?` + `request.url.query` when the query is non-empty. The raw query string
(including percent-encoding) is preserved. The path is the ASGI path the server
decoded.

Recording (`lagun/main.py:230, 264-279`; `lagun/db/session_store.py:714-743`):

- `started = time.monotonic()` before body read; after the response,
  `duration_ms = round((time.monotonic()-started)*1000, 2)` (Python round,
  half-even).
- Writes one `audit_events` row with `occurred_at` generated at insert time,
  `username`, `method`, `path` target, extracted `session_id`, `details`,
  `status_code` of the returned response (including gate 403/404 and handler
  errors), and `duration_ms`.
- If the record call raises, it is swallowed; the store itself logs a warning at
  most once per `LAGUN_AUDIT_WRITE_WARNING_INTERVAL_SECONDS` (default 60) and
  includes `(N earlier failures suppressed)` when applicable
  (`lagun/db/session_store.py:686-711`).
- A 500 produced by `ServerErrorMiddleware` is outside this middleware and gets
  no row.

### 1.9 Exception handlers

These app-wide handlers are registered at `lagun/main.py:282-307` and return
compact JSON `{"detail": "..."}`:

| Exception | Status | Extra |
|---|---|---|
| `DatabaseConnectionError` | 502 | detail `str(exc)` |
| `DatabaseCapacityError` | 503 | `Retry-After: 1` |
| `CredentialDecryptError` | 500 | detail is the exact master-key message (6.9) |
| `HostNotAllowedError` | 403 | detail `Connections to this host are not allowed by this server's configuration.` |

They run inside all user middleware, so their responses are audited when the
request qualifies and carry the normal app headers.

### 1.10 404, 405 and validation shapes

Reference responses were exercised against the ASGI app:

| Situation | Status | Body | Headers |
|---|---|---|---|
| GET an unknown path starting `api/` | 404 | `{"detail":"Not found"}` | app security headers |
| Non-GET an unknown path (catch-all is GET-only) | 405 | `{"detail":"Method Not Allowed"}` | `Allow: GET` |
| GET an unknown non-`api/` path | 200 | SPA `index.html` (or unbuilt JSON, 1.12) | shell cache headers |
| Missing static file under `/assets/` | 404 | `{"detail":"Not Found"}` | framework/Starlette |
| Known path, wrong method (e.g. `POST /healthz`) | 405 | `{"detail":"Method Not Allowed"}` | `Allow: GET` |
| Missing `/favicon.svg` or licences file | 404 | `{"detail":"Not found"}` | app headers |
| Handler raises `HTTPException(404, "Session not found")` | 404 | `{"detail":"Session not found"}` | app headers |
| Request validation failure | 422 | `{"detail":[...]}` | app headers |

Note the inconsistent casing: the SPA catch-all and favicon/licence handlers use
`Not found`; Starlette's static 404 uses `Not Found`; 405 uses
`Method Not Allowed`. FastAPI's `APIRoute` does not add HEAD for GET-only
routes, so HEAD requests to them return 405 with `Allow: GET` and an empty body
(reference FastAPI 0.115.14).

422 body is a Pydantic v2 error array. Each element has
`type`, `loc`, `msg`, `input`, and optionally `ctx`. Examples produced by this
backend:

```json
{"detail":[{"type":"missing","loc":["body","name"],"msg":"Field required","input":{}}]}
{"detail":[{"type":"string_too_long","loc":["body","name"],"msg":"String should have at most 100 characters","input":"xxx...","ctx":{"max_length":100}}]}
{"detail":[{"type":"greater_than_equal","loc":["query","limit"],"msg":"Input should be greater than or equal to 1","input":"0","ctx":{"ge":1}}]}
```

`loc` starts with `body`, `query` or `path`. Invalid JSON uses
`type:"json_invalid"`, `loc:["body",<character offset>]`, `msg:"JSON decode
error"`, `ctx:{"error":"..."}`. A JSON array where an object is expected uses
`type:"model_attributes_type"`. Error order follows field declaration order.

Important ordering: middleware gates run before validation, but a handler's own
auth/404/policy checks run after validation. Thus in LDAP mode an inaccessible
session id returns middleware 404 even if the body is invalid; in local mode
`PUT /api/v1/sessions/{missing}` with an invalid body returns 422, not 404.
Admin authorization is inside the handlers, so an invalid `limit` or body gives
422 before the admin 403.

Trailing slashes are not redirected when the catch-all matches first: `GET
/api/v1/sessions/` is 404 `{"detail":"Not found"}` and `POST /api/v1/sessions/`
is 405. The SPA/api catch-all matches all paths for GET, so Starlette's
`redirect_slashes` never fires for those paths.

### 1.11 Health probes

- `GET /healthz` → 200 `{"status":"ok"}`. It does no database check
  (`lagun/main.py:454-457`).
- `GET /readyz` → 503 `{"status":"starting"}` until lifespan startup has
  completed, then 200 `{"status":"ready"}`; shutdown clears the flag before
  pools close (`lagun/main.py:62-63, 84-89, 460-465`).
- Both are `include_in_schema=False`, GET-only, and are added to ldapgate's
  public static paths so probes work without login (1.13).

### 1.12 Static files, SPA fallback, favicon and licences

Static directory selection at import (`lagun/main.py:468-489`):

1. Prefer `Path(__file__).parent / "static"` if it exists and contains at least
   one entry.
2. Else use `importlib.resources.files("lagun").joinpath("static")` as a path if
   it exists and is non-empty.
3. Else `_static = None`.

Mount: if `_static / "assets"` exists, mount `StaticFiles(directory=...)` at
`/assets` with name `assets` (`lagun/main.py:492-499`). The mount exists even if
the assets directory is empty. Reference Starlette `StaticFiles` has
`html=False`, `follow_symlink=False`, and returns a framework 404 for missing
files. Because the cache rule keys on the request path, even a missing
`/assets/...` 404 carries `Cache-Control: public, max-age=31536000, immutable`
(`lagun/main.py:423-424`); clients should not cache the 404 itself. When the
`assets` directory does not exist, the mount is not registered and
`GET /assets/...` falls through to the SPA catch-all (shell 200, or the unbuilt
JSON), not a 404 (`lagun/main.py:492-499, 603-613`).

`GET /favicon.svg` (`lagun/main.py:502-508`): if `_static/favicon.svg` exists,
return `FileResponse(..., media_type="image/svg+xml")`; otherwise 404
`{"detail":"Not found"}`. No explicit cache-control.

`GET /THIRD_PARTY_LICENSES.txt` (`lagun/main.py:511-523`): if the file exists,
`FileResponse(..., media_type="text/plain; charset=utf-8")`; otherwise 404
`{"detail":"Not found"}`. This route exists so the notices are reachable even
though they ship in the wheel.

SPA catch-all `GET /{full_path:path}` (`lagun/main.py:603-613`):

- If `full_path.startswith("api/")` → 404 `{"detail":"Not found"}`. This is the
  only reason unknown API paths return JSON rather than the shell. Note `/api`
  (no slash) and `/apifoo` do not match and get the shell.
- Else if a static directory is configured and `index.html` exists →
  `FileResponse(index.html, headers={"Cache-Control":"no-cache,
  must-revalidate"})`. Reference `FileResponse` supplies `text/html;
  charset=utf-8`, `ETag` and `Last-Modified`. Status 200.
- Else return a plain Python dict rendered as JSON with **status 200**:
  `{"detail":"Frontend not built. Run: cd frontend && npm run build"}`.

The catch-all is GET-only, so non-GET unknown paths are 405 (1.10). `/assets`
(no trailing slash) is not covered by the `/assets/` cache rule.

### 1.13 LDAP gate

Enabled at import when `LAGUN_LDAP_CONFIG` is non-empty
(`lagun/main.py:575-600`). The application imports `ldapgate.config.load_config`
and `ldapgate.middleware.add_ldap_auth`; a missing package aborts import with:

```
ldapgate is not installed but LAGUN_LDAP_CONFIG is set. Install it with: pip install 'lagun[ldap]' or pip install -e /path/to/ldapgate
```

A malformed ldapgate YAML aborts import with the loader's exception (uvicorn then
exits 1).

Configuration adjustments made by Lagun (`lagun/main.py:526-553`):

- If `config.proxy.session_cookie_name` is exactly the ldapgate default
  `ldapgate_session`, change it to `lagun_session`. A custom name is left alone.
- Append to `config.proxy.static_paths`, preserving existing entries and order,
  only if missing: `/favicon.svg`, `/favicon.ico`,
  `/THIRD_PARTY_LICENSES.txt`, `/healthz`, `/readyz`. The SPA/`/assets` bundle
  is deliberately not public.
- Write `LAGUN_LDAP_IDLE_TIMEOUT` as `str(proxy.idle_timeout or 0)`
  (`lagun/main.py:591-593`).
- If `proxy.max_body_size < import_data.IMPORT_MAX_FILE_BYTES + 1 MiB`, log a
  warning naming `proxy.max_body_size`, the required bytes and the import size
  (`lagun/main.py:556-572`). This warning uses the **data import** limit
  (default 1 GiB), not the 5 MiB config-import limit.
- Pass `lagun/templates/login.html` as the login template and register the
  shared session manager with `configure_live_policy` for admin mutations
  (`lagun/main.py:587-597`).

Gate request behaviour (ldapgate 0.2.1, `ldapgate/middleware.py:88-268`):

1. If `proxy.secure_cookies` is true and the effective scheme is not `https`:
   421 `text/plain; charset=utf-8` `HTTPS required`.
2. Skip all auth for `proxy.login_path`, `proxy.logout_path`, and any path that
   equals a `static_paths` entry or starts with `<entry.rstrip('/')>/`. The five
   Lagun paths above therefore bypass auth exactly and as prefixes. Default
   login/logout paths are `/_auth/login` and `/_auth/logout`.
3. Try HTTP Basic if `Authorization` starts with `Basic `. A present but invalid
   Basic header → 401 with empty body and `WWW-Authenticate: Basic
   realm="LDAPGate"`. Successful Basic auth yields the username.
4. Else verify the session cookie (signed token, absolute `session_ttl`, optional
   idle timeout, optional client-IP/User-Agent binding, revocation list,
   max-sessions policy). Cookie base name is `lagun_session`;
   with secure cookies the wire name is `__Host-lagun_session`. Cookie is
   HttpOnly, Path=/, SameSite from config (default lax), Secure when configured,
   and `Partitioned` when Secure and the Starlette version supports it
   (`ldapgate/proxy.py:436-472`).
5. No identity:
   - If `Accept` does not contain `text/html` → 401, empty body,
     `WWW-Authenticate: Basic realm="LDAPGate"`.
   - Else 302 to `<login_path>?redirect=<urlencoded original path[?raw query]>`.
6. If `Content-Length` is present: negative or > `proxy.max_body_size` → 413
   `text/plain; charset=utf-8` `Request body too large`; non-integer → 400
   `text/plain; charset=utf-8` `Invalid Content-Length`. Static/login paths skip
   this check.
7. On success set `request.state.user = username`; set the configured user
   header (default `X-Forwarded-User`) to the username with CR/LF stripped;
   delete the inbound `Authorization` header and every inbound `X-Forwarded-*`;
   set `X-Forwarded-For` to the direct client IP, `X-Forwarded-Proto`, and
   `X-Forwarded-Host` to the original Host when it is safe/trusted.
8. Add gate security headers if absent: `X-Frame-Options: DENY`,
   `X-Content-Type-Options: nosniff`,
   `Referrer-Policy: strict-origin-when-cross-origin`,
   `Cache-Control: no-store, no-cache, must-revalidate, max-age=0`,
   `Pragma: no-cache`, `Permissions-Policy: camera=(), microphone=(),
   geolocation=(), interest-cohort=()`. Add COOP on https and HSTS when secure
   cookies plus `hsts_max_age > 0`. Add a fallback CSP only if the response has
   none. Because the gate is outermost, app-set CSP/Referrer/XFO win, while the
   gate's `Cache-Control`/`Pragma`/`Permissions-Policy` appear on API responses
   that did not set them (so API responses in LDAP mode are no-store).

Login/logout router (ldapgate 0.2.1 `ldapgate/proxy.py:1193-1304`), mounted at the
configured paths:

- `GET login_path`: 200 HTML login page; accepts `redirect` and `error` query
  parameters, sanitises both; renders CSRF token and per-response CSP nonce.
  The page is `lagun/templates/login.html` with `app_name` from
  `proxy.app_name`.
- `POST login_path`: requires safe Origin **and** Referer against Host
  (403 with empty body otherwise); rejects form bodies > 65,536 bytes with 413;
  validates CSRF tied to client IP; rate-limits per IP/username; requires
  non-empty username/password; LDAP bind; checks `ldap.allowed_users` using
  `.lower()` membership. On success revokes an existing cookie, creates a new
  session cookie, 302 to a safe local `redirect` (default `/`). On failure
  re-renders the login page with 200 and a safe error message. Errors include
  `Invalid username or password`, `Username and password required`, `Too many
  failed attempts. Please try again later.`, `Invalid form submission`.
- `POST logout_path`: requires safe Origin/Referer (403 otherwise), revokes the
  cookie, clears it (`Max-Age=0`), 302 to `login_path`.
- Wrong methods on these paths get 405.

The app's own audit/access middleware only sees authenticated requests that
reach it (static/login/logout are bypassed by the gate).

---

## 2. Sessions API

### 2.1 Models and validation

`SessionCreate` (`lagun/models/session.py:10-19`):

| Field | Type | Required/default | Constraints |
|---|---|---|---|
| `name` | string | required | 1..100 characters |
| `host` | string | `"localhost"` | none |
| `port` | integer | 3306 | 1..65535 |
| `username` | string | required | min 1 character |
| `password` | string | `""` | none |
| `default_db` | string/null | null | none |
| `query_limit` | integer | 100 | 1..`LAGUN_QUERY_MAX_RESULT_ROWS` (default 1,000,000) |
| `ssl_enabled` | bool | false | none |
| `selected_databases` | list[string] | `[]` | element type only; order/duplicates preserved |

`SessionUpdate` (`lagun/models/session.py:22-31`) makes every field optional.
There is no distinction between "omitted" and "null" in the stored update for
scalar fields, but `sent_fields = data.model_dump(exclude_unset=True)` **does**
distinguish them for managed-field locking and pool invalidation
(`lagun/api/sessions.py:86`).

`SessionRead` (`lagun/models/session.py:34-51`) returns exactly, in order:
`id`, `name`, `host`, `port`, `username`, `default_db`, `query_limit`,
`ssl_enabled`, `selected_databases`, `managed_selected_databases`, `created_at`,
`updated_at`, `managed`, `is_default`. It never includes `password_enc`,
`owner_username`, `config_key` or `shared_user_count`.

`TestResult` (`lagun/models/session.py:54-59`) returns `ok`, `server_version`,
`latency_ms`, `databases` (default `[]`), `error`; all keys are serialised, with
nulls for unset optional values. `ProbeRequest` (`:62-67`) has `host` default
`localhost`, `port` default 3306/1..65535, `username` required but with **no
min_length**, `password` default `""`, `ssl_enabled` default false.

All Pydantic models ignore unknown keys.

### 2.2 `GET /api/v1/sessions`

- Calls `request_username(request)`. In LDAP mode a missing/empty
  `request.state.user` raises 401 `{"detail":"LDAP user identity is missing"}`
  (`lagun/auth.py:15-22`). In local mode the result is `None`.
- With a username: `list_sessions_for_user(username)`.
- Without a username: `list_sessions()`, which returns every row; the
  `owner_username` argument of `list_sessions` is unused
  (`lagun/db/session_store.py:315-322`).
- Order in both cases: `is_default DESC, name ASC` (SQLite BINARY collation:
  case-sensitive UTF-8 byte order). No tie-breaker; duplicate names have no
  guaranteed relative order.
- Per-user query (`lagun/db/session_store.py:504-522`): `DISTINCT` rows where
  `owner_username = ?` OR (`managed = 1` AND a `shared_session_access` row for
  the user exists AND no `hidden_shared_sessions` row for the user exists).
  Private connections owned by another user are absent. Managed rows are
  loaded with the acting user's `selected_databases` from
  `session_user_scope` (empty list if no row); the shared row column is not
  returned to that user.
- In local mode ownership is ignored entirely.

### 2.3 `POST /api/v1/sessions`

Order of operations (`lagun/api/sessions.py:65-70`):

1. Pydantic validation (422 on failure).
2. `require_host_allowed(data.host)` → 403 if the egress policy rejects the
   host (6.8 / `lagun/db/net_policy.py:56-61`).
3. `create_session(data, owner_username=request_username(request))`.

Store behaviour (`lagun/db/session_store.py:551-577`):

- `id = str(uuid.uuid4())` (lowercase hyphenated UUIDv4). No collision retry.
- `now = datetime.now(timezone.utc).isoformat()`; both `created_at` and
  `updated_at` get exactly this string.
- `password_enc = encrypt_password(password)` (Fernet, 6.9).
- Insert: `owner_username` is the acting LDAP user or NULL; `managed = 0`;
  `config_key` NULL; `is_default = 0`; `managed_selected_databases = '[]'`;
  `selected_databases = json.dumps(list)` (Python default separators: comma +
  space; ASCII-escaped non-ASCII).
- Commit, then return `get_session(id)`; the response applies per-user scope
  only for managed rows, so a newly created private row returns its list as
  stored.
- Status 201. On success the response fields are those of `SessionRead`;
  `created_at`/`updated_at` are serialised by Pydantic as RFC 3339 with `Z` for
  UTC and a six-digit fraction when the microsecond is non-zero (e.g.
  `2026-12-06T06:09:10.254067Z`).

### 2.4 `GET /api/v1/sessions/{session_id}`

- `get_session`; missing → 404 `{"detail":"Session not found"}`
  (`lagun/api/sessions.py:73-78`).
- The id is an arbitrary path string, not validated as a UUID.
- In LDAP mode the audit middleware has already checked access; in local mode
  every row is accessible.
- For a managed row and a non-null acting username, `selected_databases` is
  replaced by the user's `session_user_scope` value (empty when absent)
  (`lagun/db/session_store.py:272-287, 525-535`).
- `created_at`/`updated_at` parse via `datetime.fromisoformat` and serialise as
  above.

### 2.5 `PUT /api/v1/sessions/{session_id}`

Handler (`lagun/api/sessions.py:81-113`), in order:

1. Pydantic validation of the body (422 before the 404).
2. Load the session; missing → 404 `Session not found`.
3. `sent_fields = set(data.model_dump(exclude_unset=True))`; explicitly sent
   nulls are in this set.
4. If `data.host is not None`, run `require_host_allowed(data.host)` → 403.
5. If the stored row is `managed`:
   - For each field in order `name`, `host`, `port`, `username`, `password`,
     `default_db`, `query_limit`, `ssl_enabled`: if present in `sent_fields`
     (even with value null), 403 with exactly
     `Field '<field>' is locked: managed in connections.yaml — ask an admin to change.`
   - If `selected_databases` is non-null, compute
     `outside_ceiling(session, list)`: entries not in
     `managed_selected_databases`, de-duplicated preserving first occurrence.
     An empty ceiling means "no administrator restriction", so nothing is
     outside. If extras exist, 403:
     `Selected databases must stay within the administrator's allowed list: a, b.`
     where the extras are sorted lexicographically and joined with `, `.
     A user may send `[]` (means "all the administrator allows"); it is always
     allowed.
6. If `sent_fields` intersects `{host, port, username, password, default_db,
   ssl_enabled}`, call `pool.close_pool(session_id)` **before** the update.
   This includes no-op nulls. `selected_databases` alone does not close the
   pool. Pool close waits up to `LAGUN_DB_POOL_CLOSE_GRACE_SECONDS` (default 5)
   for leased connections, then force-terminates them
   (`lagun/db/pool.py:297-319`).
7. `update_session`.

Store update (`lagun/db/session_store.py:580-635`):

- Fields are copied only when the value is not `None`. There is therefore no
  way through this API to clear `default_db`; sending `null` is a no-op (but may
  still trigger the managed lock or pool close). `password = ""` is a real
  update and stores an encryption of the empty string.
- If no scalar fields are present and `selected_databases` is `None`, return the
  current session immediately; no `updated_at` change, no write.
- `per_user = acting_username != None AND selected_databases != None`; then, if
  true, query `managed` and keep `per_user` only for a managed row.
- If `selected_databases` is present and not per-user, add it to the row update
  as `json.dumps(list)`.
- If any row fields are updated, add `updated_at = now UTC isoformat` and run
  one `UPDATE sessions SET ... WHERE id = ?`.
- If per-user, upsert `session_user_scope(session_id, username,
  selected_databases)` with `ON CONFLICT ... DO UPDATE`. This is a write even
  when only the scope changed; in that case the `sessions` row is not touched,
  so `updated_at` does **not** move.
- Commit, then return `get_session` (scope applied for the acting user).

Response 200 `SessionRead`. The managed response's
`managed_selected_databases` is the ceiling from the row; `selected_databases`
is the user's narrowing.

### 2.6 `DELETE /api/v1/sessions/{session_id}`

Handler (`lagun/api/sessions.py:116-129`):

1. `username = request_username(request)` (401 in LDAP if identity missing;
   local mode None).
2. If `username` is non-null **and** `is_managed_session(id)` is true:
   `hide_shared_session(id, username)` inserts `(session_id, username)` into
   `hidden_shared_sessions` with `INSERT OR IGNORE`, returns 204 immediately.
   The handler does not re-check access; in the running LDAP app the audit
   middleware's `can_access_session` gate (1.8) has already rejected callers who
   cannot see the session, so an HTTP caller reaching this point is an allowed
   user. The handler does not verify the session still exists beyond
   `is_managed_session`, does not delete the row, and does not close the pool.
3. Otherwise `delete_session(id)`; false → 404 `Session not found`.
4. On successful deletion, `pool.close_pool(id)` (same grace/force behaviour).

`delete_session` (`lagun/db/session_store.py:638-654`) deletes the `sessions`
row and all `session_user_scope` rows for the id, commits, and if a row was
deleted invalidates the in-process ANALYZE throttle for that session. It does
**not** delete `shared_session_access`, `hidden_shared_sessions` or
`audit_events`. Audit rows remain by design.

Status 204, no body. Reference FastAPI still emits `Content-Type:
application/json` on this 204; Rust may omit it, but clients must accept both.
A DELETE is audited when LDAP is on (method != GET), including 204/403/404
results.

In local mode `username` is always None, so even a managed row is really
deleted, not hidden.

### 2.7 `POST /api/v1/sessions/probe`

Purpose: test an unsaved connection and list databases (`lagun/api/sessions.py:243-251`).

Only `POST /api/v1/sessions/probe` is the probe route. `GET
/api/v1/sessions/probe` matches the generic `GET /sessions/{session_id}` route
with id `"probe"` and returns 404 `Session not found` in practice (UUIDs cannot
equal `probe`); the audit middleware deliberately skips the access check for
that literal id (`lagun/main.py:224-229`).

Order:

1. `ProbeRequest` validation (422).
2. `require_host_allowed(host)` → 403.
3. Acquire `_probe_semaphore` (max 3 concurrent; waits without timeout).
4. Check the per-caller rate limit.
5. Connect/probe.

Rate limit (`lagun/api/sessions.py:143-172`): sliding 60-second window, maximum
60 probes per caller. Caller key is the LDAP username when present, else
`request.client.host`, else `"unknown"`. Probe and the saved-session test share
the same windows and budget. A rejected call returns 429
`{"detail":"Too many probe requests. Please wait before trying again."}` with no
`Retry-After`. The timestamp list is pruned on each call; if more than 1024
callers are tracked, entries whose newest timestamp is older than 60 s are
evicted. State is in-process, not persisted, per worker.

Connection (`_probe_connection`, `lagun/api/sessions.py:202-240`):

- `ssl_ctx = ssl.create_default_context()` when `ssl_enabled`, else `None`.
- `aiomysql.connect(host, port, user=username, password, connect_timeout=5,
  ssl=ssl_ctx)`. No database is selected. aiomysql defaults apply otherwise.
- On success: run `SELECT VERSION()` (first column), then `SHOW DATABASES`;
  return databases whose lowercased name is not in
  `{information_schema, performance_schema, sys, mysql}`
  (`lagun/db/utils.py:7`). `latency_ms` covers connect plus both queries,
  rounded to 2 decimals.
- On any exception: log a warning with host/port and the raw exception, then
  return `ok=false`, `latency_ms` measured so far rounded, `databases=[]`,
  `error` as below. The connection is always closed when established.
- `_probe_detail_allowed()` is true only when `LAGUN_ALLOWED_DB_HOSTS` is empty
  **and** LDAP is disabled; then `error = str(exc)`. Otherwise errors are
  categorised (`lagun/api/sessions.py:175-199`):
  - timeout → `Timed out while connecting.`
  - `socket.gaierror` → `Host name could not be resolved.`
  - `ssl.SSLError` → `TLS handshake failed.`
  - first arg 1045 → `The server rejected these credentials.`
  - 1044 → `The account is not allowed to use that database.`
  - 2005 → `Host name could not be resolved.`
  - 2002 or 2003 → `The server did not accept the connection.`
  - anything else → `The connection could not be established.`
- Response is always 200 with `TestResult`; a failed connection is not an HTTP
  error. Example failure body:
  `{"ok":false,"server_version":null,"latency_ms":2.41,"databases":[],"error":"..."}`.

SSL on saved pools: pool creation repeats the same decision — when
`session.ssl_enabled`, `ssl.create_default_context()` is passed as aiomysql's
`ssl=`; there is no CA override, hostname-verification switch, or `ssl_mode`
option. Pools connect with `charset="utf8mb4"`, `autocommit=True`, `minsize=0`,
`maxsize=max(1, LAGUN_DB_POOL_MAX_SIZE)`, `connect_timeout=10`,
`pool_recycle=1800`, and `local_infile=False`
(`lagun/db/pool.py:256-277`). `ssl_enabled` is only a boolean; no other TLS
settings are stored or exported.

The probe endpoint does not apply any `selected_databases` scope; it is an
unsaved session.

### 2.8 `POST /api/v1/sessions/{session_id}/test`

Order (`lagun/api/sessions.py:254-276`):

1. Load the session; missing → 404 `Session not found`.
2. `require_host_allowed(session.host)` → 403.
3. `password = get_session_password(id)` (decrypt current ciphertext; a
   changed master key raises `CredentialDecryptError` → 500;
   `lagun/db/session_store.py:538-548`). A deleted-between race gives `None`,
   used as `""`.
4. Acquire the semaphore, then rate-limit the caller (same shared budget as
   probe).
5. Probe the **stored** host/port/username/password/ssl flag with the same
   `_probe_connection` logic and 5-second connect timeout.
6. If the result has a non-empty `databases` list, replace it with
   `filter_databases(session, result.databases)`, preserving the probe order
   and keeping only the effective scope (6.7). If the probe failed, the empty
   list is left as is.
7. Return 200 `TestResult`; connection failures are `ok=false`, not HTTP errors.

The session object here is loaded with the acting user's per-user scope in LDAP
mode.

### 2.9 Shared/managed connections and hidden sessions

- Managed rows are created/updated only by `sync_connections_config` (6.4).
  They have `managed=1`, `config_key` set, `owner_username` NULL, a ceiling in
  `managed_selected_databases`, and access rows in `shared_session_access`.
- List visibility and access require an access row and the absence of a hidden
  row (`lagun/db/session_store.py:504-522, 657-665`).
- A hidden row is permanent for that username; no endpoint un-hides. The sync
  loader does not clear `hidden_shared_sessions` or `shared_session_access`
  removal semantics beyond replacing the access rows for the profiles it
  processes.
- Removing a profile from `connections.yaml` does not delete its row, its
  access rows, or its hidden rows; the profile remains visible/usable to its
  previously allowed users.
- A legacy private row with `owner_username = NULL` (created in local mode) is
  invisible and inaccessible to every LDAP user: no user owns it and it is not
  managed.
- Database scope semantics are defined in 6.7.

### 2.10 Error summary

| Status | Exact detail / condition |
|---|---|
| 401 | `LDAP user identity is missing` — LDAP mode, no non-empty `request.state.user`, raised by `request_username` (`lagun/auth.py:15-22`) |
| 403 | `Connections to this host are not allowed by this server's configuration.` — host allowlist (`lagun/db/net_policy.py:56-61`) |
| 403 | `Field '<field>' is locked: managed in connections.yaml — ask an admin to change.` — managed row, field explicitly sent (`lagun/api/sessions.py:92-97`) |
| 403 | `Selected databases must stay within the administrator's allowed list: <sorted, comma-joined extras>.` (`lagun/api/sessions.py:98-107`) |
| 404 | `Session not found` — missing row, or LDAP access gate (`lagun/api/sessions.py:77, 85, 128, 258`; `lagun/main.py:255-261`) |
| 422 | Pydantic validation array (1.10; `lagun/models/session.py:10-31`) |
| 429 | `Too many probe requests. Please wait before trying again.` — 61st probe/test in 60 s for one caller (`lagun/api/sessions.py:156-163`) |
| 500 | `Stored credentials cannot be decrypted — the master key changed since they were saved. Re-enter the password for this connection.` — test endpoint (`lagun/db/crypto.py:85-99`) |

A failed probe or test of the database is 200 with `ok=false`, not an HTTP
error. A host-policy rejection is 403 before the probe budget is consumed.

---

## 3. Config API

### 3.1 `GET /api/v1/config/server`

Response model `ServerConfig` (`lagun/models/config.py:7-13`), handler
`lagun/api/config.py:33-50`:

| Field | Value |
|---|---|
| `ldap_enabled` | `bool(os.getenv("LAGUN_LDAP_CONFIG"))` at request time |
| `ldap_idle_timeout` | `int(os.getenv("LAGUN_LDAP_IDLE_TIMEOUT","0"))`; invalid → 0; if LDAP disabled → forced 0; otherwise `max(0, value)`, seconds |
| `is_admin` | `ldap_enabled AND is_admin_user(request.state.user)`; false when LDAP disabled or no user |
| `query_max_result_rows` | `QUERY_MAX_RESULT_ROWS` from `LAGUN_QUERY_MAX_RESULT_ROWS` (default 1,000,000), read at import (`lagun/limits.py:8-19`) |

It reads `request.state.user` directly, not `request_username`, so a missing
identity is not a 401. `LAGUN_LDAP_IDLE_TIMEOUT` is normally written by Lagun
from the ldapgate YAML at import (`lagun/main.py:591-593`), not set by the
operator.

### 3.2 `POST /api/v1/config/export`

Request: JSON `{"passphrase": "..."}` (`ExportRequest`,
`lagun/api/config.py:57-58`). Missing field → 422. Empty string → 400
`{"detail":"A passphrase is required to protect the exported passwords"}`.
In LDAP mode the audit middleware blocks this path with 403 before validation
(1.8).

Envelope (`lagun/api/config.py:86-147`):

```json
{
  "version": 1,
  "exported_at": "<UTC isoformat with +00:00>",
  "kdf": "pbkdf2-hmac-sha256",
  "kdf_salt": "<standard base64 of 16 random bytes, padded>",
  "kdf_iterations": 600000,
  "sessions": [ ... ]
}
```

- Exactly one 16-byte salt per export (`secrets.token_bytes(16)`), standard
  Base64 with padding. All session passwords are encrypted with one key derived
  from `passphrase + salt` (PBKDF2-HMAC-SHA256, 32 bytes, 600,000 iterations,
  urlsafe-Base64 encoded into a Fernet key; `lagun/db/crypto.py:102-131`).
- `list_sessions_raw()` reads **all** rows, ordered by `name` ascending, and
  includes `password_enc` (`lagun/db/session_store.py:826-836`). Managed rows
  are exported too. `selected_databases` is the row's own column, not the
  acting user's per-user narrowing. `owner_username`, `managed`, `config_key`
  and `is_default` are not exported.
- Per session, fields in order: `source_id` (= row id), `name`, `host`, `port`,
  `username`, `password_enc` (Fernet token under the export key),
  `default_db`, `query_limit`, `ssl_enabled` (JSON bool),
  `selected_databases` (parsed JSON array; `[]` if the column is empty/null).
  A row whose stored password cannot be decrypted with the current master key
  aborts the request with 500 via `CredentialDecryptError` before any temp file
  is written.
- The pretty JSON document is written by `json.dump(payload, tmp, indent=2,
  ensure_ascii=False)` to a `NamedTemporaryFile(suffix=".json", delete=False)`.
  No trailing newline. `ensure_ascii=False` means literal UTF-8 in names.
- Filename: `lagun_sessions_YYYYMMDD_HHMMSS.json`, from the current UTC time.
- Response: `FileResponse(tmp_path, media_type="application/json",
  filename=filename, headers={"Content-Disposition":"attachment;
  filename=\"<filename>\""})`, with a background task unlinking the temp file.
  Observed headers: `Content-Disposition: attachment; filename="..."`,
  `Content-Type: application/json`, `Content-Length`, plus Starlette
  `ETag`/`Last-Modified`. Status 200. Despite the declared `response_model`,
  the file body is not validated against `SessionExport`.

### 3.3 `POST /api/v1/config/import`

Multipart form: file field `file` (required `UploadFile`) and `passphrase`
(required `Form`). Missing fields → 422. Empty passphrase → 400
`{"detail":"A passphrase is required to decrypt the imported passwords"}`.
Blocked with 403 in LDAP mode by middleware.

Validation order (`lagun/api/config.py:165-253`):

1. Read at most `5 MiB + 1` bytes; more than 5 MiB → 413
   `{"detail":"File too large (max 5 MB)"}`. Exactly 5 MiB is accepted.
2. UTF-8 decode + `json.loads`. Failure → 400
   `{"detail":"Invalid JSON: <Python exception text>"}`.
3. Root must be a JSON object → otherwise 400
   `{"detail":"Invalid export: root value must be an object"}`.
4. `version` must equal 1 (Python `!=` comparison) → otherwise 400
   `{"detail":"Unsupported export version: <value>"}` (Python stringification,
   e.g. `None`, `99`). Python equality also accepts JSON `1.0` and `true` here.
5. `kdf` must equal `"pbkdf2-hmac-sha256"` → else 400
   `{"detail":"Unsupported password key derivation"}`.
6. `kdf_iterations` must equal 600000 → else 400
   `{"detail":"Unsupported password key derivation parameters"}`. Python
   equality also accepts `600000.0`; it does not accept `true`.
7. `kdf_salt` must be a standard-Base64 string accepted by
   `base64.b64decode(..., validate=True)` → decode error gives
   `{"detail":"Malformed kdf_salt: <exc>"}`; decoded length must be 16 → else
   400 `{"detail":"Malformed kdf_salt: expected 16 bytes"}`.
8. `sessions` must be a list → else 400
   `{"detail":"Invalid export: sessions must be an array"}`.
9. **Preparation phase (no writes).** For each list entry:
   - non-object → `skipped += 1`, continue;
   - decrypt `entry["password_enc"]` with `decrypt_with_passphrase(..., passphrase,
     salt)`; any `InvalidToken` aborts the whole import with 400
     `{"detail":"Wrong passphrase — could not decrypt passwords"}`, and because
     this phase precedes writes, nothing has been created;
   - `source_id = entry.get("source_id")` if it is a non-empty string, else
     null;
   - build `SessionCreate` with:
     `name = entry["name"]` (missing → skip),
     `host = entry.get("host", "localhost")`,
     `port = entry.get("port", 3306)`,
     `username = entry.get("username", "")`,
     `password = decrypted plaintext`,
     `default_db = entry.get("default_db")`,
     `query_limit = entry.get("query_limit", 100)`,
     `ssl_enabled = bool(entry.get("ssl_enabled", False))`,
     `selected_databases = entry.get("selected_databases", [])`.
     Defaults apply only when the key is **absent**; an explicit `null` for
     `host`/`port`/`username`/`query_limit`/`selected_databases` fails model
     validation and is skipped. `ssl_enabled` uses Python truthiness, so
     `"false"`, `1`, etc. become true/false accordingly. `SessionCreate`
     enforces its normal constraints (name 1..100, port 1..65535, username
     min 1, query_limit 1..max, list[str]); any validation/other exception
     except `InvalidToken` → `skipped += 1`.
10. **Write phase.** For each prepared `(source_id, SessionCreate)`:
    - duplicate if `source_id` is non-null and `get_session(source_id)` returns
      a row (any row, managed included); otherwise duplicate if the exact tuple
      `(name, host, port, username)` equals any row returned by
      `list_sessions()` (`lagun/api/config.py:150-162`);
    - duplicate → `skipped += 1`;
    - else `create_session(session)` **without an owner** (owner_username
      NULL), unmanaged, no config key, selected list as imported; any exception
      → `skipped += 1`; success → `imported += 1`.

Return 200 `{"imported": N, "skipped": M}`. `skipped` includes non-objects,
invalid entries, duplicates (including duplicates within the same payload,
because each earlier entry has already been written), and store failures.
Imported sessions get fresh UUIDs and `created_at == updated_at == now`; the
export's `source_id`, timestamps, owner and managed flags are not preserved.
Import does **not** call `require_host_allowed`; a saved session may be created
with a host outside the egress allowlist and will only be blocked when used.

---

## 4. Admin API

### 4.1 Admin authorization

Every admin handler calls `request_admin_username(request)` as its first
statement (`lagun/auth.py:35-45`):

1. If LDAP is disabled → 403
   `{"detail":"Admin console requires LDAP authentication and LAGUN_ADMIN_USERS."}`
   (trailing period).
2. Elif `request.state.user` is missing/not a non-empty string → 401
   `{"detail":"LDAP user identity is missing"}`.
3. Elif `username.strip().lower()` is not in `admin_users()` → 403
   `{"detail":"Administrator access denied"}`.

`admin_users()` is `LAGUN_ADMIN_USERS` split on `,`, each value stripped,
lowercased, non-empty, de-duplicated, sorted (`lagun/auth.py:25-28`). It is read
per call. In a real LDAP deployment the ldapgate middleware has already
authenticated; these handler checks are still authoritative.

Validation precedes these handler checks (1.10). Admin DB errors still use the
app exception handlers.

`_observed_at()` is `int(datetime.now(timezone.utc).timestamp())` — whole Unix
seconds, floor (`lagun/api/admin.py:58-59`).

### 4.2 `GET /api/v1/admin/overview`

Response `AdminOverview` (`lagun/models/admin.py:31-40`), handler
`lagun/api/admin.py:62-82`:

| Field | Meaning |
|---|---|
| `connection_count` | all rows in `sessions` |
| `managed_connection_count` | `managed = 1` count |
| `private_connection_count` | `managed = 0` count |
| `audit_event_count` | audit rows with `occurred_at >= now-24h` |
| `audit_user_count` | `COUNT(DISTINCT username)` over the same window |
| `live_user_count` | distinct `username` values in in-memory presence (case-sensitive) |
| `active_query_count` | length of `query.list_active_queries()` |
| `window_hours` | always 24 |
| `observed_at` | Unix seconds |

Counts are separate SQL aggregates, not derived from a page
(`lagun/db/session_store.py:460-473, 476-489`). The 24-hour cutoff is a rolling
UTC timestamp with microseconds. `list_presence()` also purges expired presence
as a side effect.

### 4.3 `GET /api/v1/admin/connections`

Query parameters: `after` optional string; `limit` integer default 100,
1..500 inclusive; outside range → 422 (`lagun/api/admin.py:85-105`).

Order: `s.managed DESC, s.is_default DESC, s.name ASC, s.id ASC`
(`lagun/db/session_store.py:353-355`). So all managed rows precede private
rows; within each group defaults first; names ascending; UUID string breaks
ties. The reference test expects managed default `Echo`, managed `Zulu`, then
private `Alpha`, `Bravo`, `Bravo`, `Charlie`, `Echo`
(`tests/api/test_admin_http.py:197-205`).

Each item (`AdminConnection`, `lagun/models/admin.py:9-28`) has, in order:
`id`, `name`, `host`, `port`, `username`, `default_db`, `query_limit`,
`ssl_enabled` (bool), `created_at`, `updated_at` (**raw DB strings**, including
`+00:00`), `selected_databases` (row column, parsed), `managed_selected_databases`
(parsed), `managed`, `is_default`, `owner_username` (nullable), `config_key`
(nullable), `shared_user_count` (count of `shared_session_access` rows for the
id). It never includes `password_enc`. The row's `selected_databases` is not
replaced with a per-user scope for the admin.

Cursor:

- Encoded only when the page has at least one item and `len(items) == limit`
  (`lagun/db/session_store.py:450-457`). A full final page therefore returns a
  cursor; the next request returns an empty page and `next_cursor: null`.
- Encoding (`lagun/db/session_store.py:358-361`):
  `base64.urlsafe_b64encode(json.dumps([managed, is_default, name, id]).encode()).decode()`.
  `json.dumps` uses its default separators (`", "`, `": "`) and default
  `ensure_ascii=True`, so booleans are `true`/`false`, non-ASCII names become
  `\uXXXX` escapes, and the Base64 includes `=` padding.
- Decoding (`:364-379`): add `=` padding to a multiple of 4, urlsafe-decode,
  `json.loads`; require a list of exactly 4 elements, elements 0 and 1 actual
  Python bools (0/1 rejected), elements 2 and 3 strings. Any failure →
  `ValueError`, mapped by the handler to 400 `{"detail":"Invalid cursor"}`
  (including `"not a cursor"`, `"a"`, wrong length/type).
- Resuming predicate for mixed sort directions: `(managed < ?) OR (managed = ?
  AND is_default < ?) OR (managed = ? AND is_default = ? AND name > ?) OR
  (managed = ? AND is_default = ? AND name = ? AND id > ?)`, with the cursor
  values bound in that order (`:391-416`).
- Response: `{"items": [...], "next_cursor": <string|null>,
  "observed_at": <unix seconds>}`.

### 4.4 `GET /api/v1/admin/users`

Builds the LDAP policy view (`lagun/api/admin.py:108-159`):

- `LDAPPolicyStore(os.getenv("LAGUN_LDAP_CONFIG")).snapshot` runs in a worker
  thread. Snapshot reads the raw file, computes SHA-256 hex of the bytes, parses
  YAML, requires a top-level mapping `ldap` with a list `allowed_users`,
  strips each entry, drops empty strings, and returns
  `{"fingerprint": <64 hex>, "allowed_users": [..]}` (`lagun/ldap_policy.py:61-97`).
- `allowed` is the set of `casefold()` values of the snapshot names.
- Display names: for each allowed name in file order, stripped, first spelling
  per casefold key wins.
- Presence entries are added: stripped username, first spelling per casefold
  key; `active_clients += 1` per presence record; `active_tabs += len(tabs)`.
- Items are sorted by the casefolded key; each is
  `{"username": display, "active_clients": int, "active_tabs": int,
  "policy_state": "allowed"|"observed"}`. A user only seen in presence has
  `observed`; an allowed user with no presence has zero counts.
- Response: `{"items": [...], "fingerprint": <raw-file sha256>,
  "observed_at": <unix seconds>}`.

Errors: `PolicyConflict` → 409 with `str(exc)`; every other `PolicyError`
(including `PolicyUnavailable` and malformed YAML) → 503 with `str(exc)`
(`lagun/api/admin.py:148-150`). A missing/symlinked/unreadable policy file is
therefore 503, not 400.

### 4.5 `POST /api/v1/admin/users` and `DELETE /api/v1/admin/users/{username}`

Add request (`AdminUserCreate`, `lagun/api/admin.py:49-52`):
`username` string 1..128, `expected_fingerprint` optional string max 128.
Remove request body is optional `{"expected_fingerprint": "..."}`; omission or
`null` means no optimistic check.

Username normalisation (`lagun/api/admin.py:141-145`): `username.strip().casefold()`;
then `valid_username` requires non-empty, length <= 128, no `\x00`
(`lagun/ldap_policy.py:165-166`). Failure → 400
`{"detail":"Invalid LDAP username"}`. This happens **after** the admin gate.

Remove only: if the normalised name is in the casefolded `admin_users()` set →
409 `{"detail":"Administrator users cannot be removed"}`. This prevents
removing an admin from the allowlist through the API.

Mutation (`lagun/ldap_policy.py:99-162`), run in a worker thread:

1. Acquire the process-wide `threading.Lock`, then open
   `<dir>/.<filename>.lock` in append mode, chmod 0600, and take an exclusive
   `fcntl.flock`. Lock failure → `PolicyUnavailable("LDAP configuration lock is unavailable")`.
2. Re-read the file. Reject a symlink with
   `"LDAP configuration symlinks are not supported"`; read failure
   `"LDAP configuration cannot be read"`.
3. Compute SHA-256 of the raw bytes. If `expected_fingerprint` is truthy and
   differs → `PolicyConflict("LDAP configuration changed; reload policy before
   retrying")`.
4. Parse with `yaml.safe_load`; require a mapping at `ldap` and a list at
   `ldap.allowed_users`. Empty/missing file, top-level non-mapping, missing
   `ldap` mapping or non-list `allowed_users` → `PolicyError` (503).
5. Normalise the current list: `str(item).strip()` for every item, drop empties.
   Add: if no item has the same `casefold()`, append the normalised username.
   Remove: drop every item whose `casefold()` matches.
6. Replace `document["ldap"]["allowed_users"]` with that list. Render with
   `yaml.safe_dump(document, sort_keys=False, allow_unicode=True)` encoded as
   UTF-8. Comments, anchors and original formatting are lost; mapping order is
   preserved; non-string scalars are now strings.
7. Backup: copy the original bytes to
   `<filename>.bak-<time.time_ns()>-<old_fingerprint[:12]>` in the same
   directory; chmod to `(original mode & 0o600) or 0o600`; backups accumulate.
8. Write the new bytes to a temp file in the same directory named
   `.<filename>.<random>`, chmod to `(original mode & 0o600) or 0o600`, flush and
   `fsync`, then `os.replace` over the original. Any OSError →
   `PolicyUnavailable("LDAP configuration could not be replaced safely")`.
   Temp file is removed on failure; the new fingerprint is SHA-256 of the
   rendered bytes.
9. Apply `apply_live_allowlist(list(mutation.allowed_users))` to the loaded
   ldapgate config (mutates `config.ldap.allowed_users`) and then call the live
   session manager's `restore_user_sessions(username)` (add) or
   `revoke_user_sessions(username)` (remove), in a worker thread, if the method
   exists. `revoke_user_sessions` returns an int (0 if the manager has no
   method). Errors from these live-update calls are not mapped to a
   PolicyError; they propagate as 500 after the file was already rewritten.

Responses (`lagun/api/admin.py:180-222`):

```json
{"ok":true,"username":"<normalised>","policy_state":"allowed",
 "restart_required":false,"fingerprint":"<new 64-hex>"}
```

```json
{"ok":true,"username":"<normalised>","policy_state":"removed",
 "restart_required":false,"revoked_sessions":<int>,
 "fingerprint":"<new 64-hex>"}
```

`restart_required` is always false. Adding an already-allowed user and
removing an absent user still re-serialise the YAML and return success.

### 4.6 `GET /api/v1/admin/activity`

Query parameters (`lagun/api/admin.py:225-254`):

| Param | Type/default | Notes |
|---|---|---|
| `username` | string/null | stripped; empty → no filter; case-insensitive substring |
| `path` | string/null | stripped; empty → no filter; case-insensitive substring of full path+query |
| `since` | string/null | no format validation; `occurred_at >= since` lexicographically |
| `search` | string/null | stripped; empty → no filter; substring in username/method/path/COALESCE(details,'') |
| `status_code` | int 100..599/null | exact |
| `before_id` | int >= 1/null | keyset `id < before_id` |
| `limit` | int 1..500/default 100 | |

All non-null filters are ANDed. `LIKE` uses `ESCAPE '\'` with `\`, `%` and `_`
escaped in the input, and applies `LOWER()` to both sides
(`lagun/db/session_store.py:746-797`). Note SQLite's `LOWER` only folds ASCII.
Rows are ordered `id DESC`, limit applied last.

Items (`AuditEvent`, `lagun/models/admin.py:82-91`) in order: `id`,
`occurred_at`, `username`, `method`, `path`, `session_id` (nullable `details`
nullable), `status_code`, `duration_ms`. `details` is the redacted JSON string
stored by the audit middleware (already capped), not re-parsed.

`next_before_id = items[-1]["id"]` if `len(items) == limit`, else null. Response
`{"items":[...], "next_before_id": <int|null>, "observed_at": <unix seconds>}`.
A full final page therefore yields a cursor and the next page is empty.

### 4.7 `GET /api/v1/admin/queries`

Response `{"items": query.list_active_queries(), "observed_at": seconds}`
(`lagun/api/admin.py:257-260`). Each item is validated into `ActiveQuery`
(`lagun/models/admin.py:101-113`) with fields `session_id`, `execution_id`,
`username`, `database` (nullable), `tab_id` (nullable), `sql`, `started_at`,
`elapsed_ms`, `state` (`queued`|`running`), `kind` (`query`|`bulk`). The live
query layer may compute extra keys; the response model drops them. Query-layer
details are out of this spec.

### 4.8 `GET /api/v1/admin/presence`

`{"items": presence.list_presence(), "stale_after_seconds": 45,
"observed_at": seconds}` (`lagun/api/admin.py:263-270`). `list_presence` purges
expired records first (section 5).

### 4.9 Retention

`GET /api/v1/admin/retention?older_than_days=30` (`lagun/api/admin.py:273-288`):
`older_than_days` int default 30, 7..3650 inclusive. Response
`{"older_than_days": n, "minimum_age_days": 7, "eligible_count": count,
"observed_at": seconds}` where `eligible_count` is
`COUNT(*) FROM audit_events WHERE occurred_at < (now - n days).isoformat()`
(strict `<`, rolling UTC).

`POST /api/v1/admin/retention/purge` (`lagun/api/admin.py:291-301`), body
`PurgeRequest` (`:41-46`): `older_than_days` int required 7..3650;
`confirmation` string 1..32. If `confirmation != "PURGE"` (exact uppercase) →
400 `{"detail":"Type PURGE to confirm audit cleanup"}`. Otherwise:

- Delete rows with `occurred_at < (now - days).isoformat()`, capture rowcount.
- Commit, count remaining rows.
- If `deleted > 0` and `deleted >= 0.25 * (deleted + remaining)`, run `VACUUM`
  (returns freed pages to the filesystem).
- Always run `PRAGMA wal_checkpoint(TRUNCATE)`.
- Return `{"deleted": n, "older_than_days": n, "observed_at": seconds}`
  (`lagun/db/session_store.py:800-823`).

No automatic retention job exists; only this endpoint and `lagun audit purge`.

### 4.10 Error summary

| Status | Exact detail / condition |
|---|---|
| 400 | `Invalid cursor` — any `after` decode/shape failure (`lagun/api/admin.py:92-97`) |
| 400 | `Invalid LDAP username` — normalised empty/too long/NUL (`lagun/api/admin.py:141-145`) |
| 400 | `Type PURGE to confirm audit cleanup` — confirmation != `PURGE` (`lagun/api/admin.py:291-295`) |
| 401 | `LDAP user identity is missing` (`lagun/auth.py:15-22`) |
| 403 | `Admin console requires LDAP authentication and LAGUN_ADMIN_USERS.` — LDAP disabled (`lagun/auth.py:35-41`) |
| 403 | `Administrator access denied` — authenticated but not in the allowlist (`lagun/auth.py:42-44`) |
| 409 | `Administrator users cannot be removed` (`lagun/api/admin.py:197-198`) |
| 409 | `LDAP configuration changed; reload policy before retrying` — expected fingerprint mismatch (`lagun/ldap_policy.py:107-110`) |
| 503 | Policy file unavailable: `LDAP configuration path is not configured`, `LDAP configuration lock is unavailable`, `LDAP configuration symlinks are not supported`, `LDAP configuration cannot be read`, `PyYAML is required for LDAP policy mutation`, `LDAP configuration could not be rendered`, `LDAP configuration could not be replaced safely` (`lagun/ldap_policy.py:48-59, 61-87, 123-134, 157-160`) |
| 503 | `LDAP configuration is not valid YAML`, `LDAP configuration must contain a mapping at ldap`, `LDAP policy mutation requires ldap.allowed_users to be a list` (`lagun/ldap_policy.py:71-88`) |
| 422 | Pydantic validation (query or body), including limits outside 1..500, status_code outside 100..599, before_id < 1, retention outside 7..3650 (`lagun/api/admin.py:225-235, 273-278`) |

A `PolicyConflict` is 409; every other `PolicyError` (including malformed YAML)
is 503 (`lagun/api/admin.py:148-150`). An error raised by the live
restore/revoke call after a successful rewrite is an unmapped 500.

---

## 5. Presence API

In-memory only; never written to SQLite (`lagun/api/presence.py:39-50`). Each
process/worker has its own map; records do not survive restart and are not
shared between workers.

### 5.1 Request

`POST /api/v1/presence` body `PresenceUpdate` (`lagun/api/presence.py:33-36`):

| Field | Type | Constraints |
|---|---|---|
| `client_id` | string | 1..128, required |
| `active_tab_id` | string/null | max 128, no min |
| `tabs` | list | max 100, default `[]` |

Each tab `PresenceTab` (`:20-30`):

| Field | Type | Constraints |
|---|---|---|
| `id` | string | 1..128 |
| `type` | string | 1..32 |
| `label` | string | required, max 200 |
| `session_id` | string | 1..128 |
| `database` | string/null | max 128 |
| `table` | string/null | max 128 |
| `view` | string/null | max 32 |
| `global_search` | string/null | max 1000 |
| `where_filter` | string/null | max 32000 |
| `row_limit` | int/null | 1..`QUERY_MAX_RESULT_ROWS` |

All length limits count Unicode characters (Pydantic), not bytes. Unknown keys
are ignored. There is no validation that `active_tab_id` exists in `tabs`, that
`session_id` exists, or that `row_limit` matches a stored session.

Identity: `request_username(request) or "local"` (`lagun/api/presence.py:53-54`).
In LDAP mode a missing `request.state.user` → 401 `LDAP user identity is
missing`; in local mode the key is `"local"`.

### 5.2 Write and delete

`POST` (`:57-73`):

- `now = time.time()` (epoch float); `seen_at = datetime.now(timezone.utc).isoformat()`.
- Tabs are stored as `tab.model_dump(exclude_none=True)`: declared keys with
  null values omitted, required keys and non-null optionals present, unknown
  keys already discarded. Field order is model declaration order.
- Under an `asyncio.Lock`, replace `_records[(username, client_id)]` with the
  new record. Assigning an existing key keeps the original insertion position
  in the dict.
- Response 200 `{"ok": true, "seen_at": "<isoformat +00:00>"}`.

`DELETE /api/v1/presence/{client_id}` (`:76-84`): remove
`(username_or_local, client_id)` under the lock; always 200 `{"ok": true}`,
including when absent. No ownership check beyond the username key.

### 5.3 Read, TTL and admin view

`list_presence()` (`:87-103`):

- `cutoff = time.time() - 45`; delete records with `seen_epoch < cutoff`
  (strict; a record exactly at the cutoff survives).
- Return surviving records in dict insertion order (not sorted):
  `username`, `client_id`, `active_tab_id` (nullable), `tabs` (verbatim stored
  dicts), `seen_at`, `age_seconds = round(max(0, now - seen_epoch), 1)`.
- Pruning happens only when this function is called (admin overview/users/
  presence). A stale record remains in memory until one of those reads.

`PRESENCE_TTL_SECONDS = 45` is exported (`:17, 106`). Admin
`/admin/presence` returns this value as `stale_after_seconds`.
`/admin/overview` counts distinct raw usernames from this list; `/admin/users`
counts clients and tabs per casefolded username (4.4).

Presence is excluded from auditing (`lagun/main.py:197-206`).

---

## 6. SQLite store, encryption and managed config

### 6.1 Path, lifecycle, pragmas and permissions

- Path: `LAGUN_DB`, expanded with `~`, default `~/.lagun/lagun.db`
  (`lagun/db/session_store.py:23-25`). Python resolves it on every call; the app
  does not freeze it at import. A test-only `_DB_PATH` override exists
  (`:28-37`) and is irrelevant to the rewrite.
- `_connect()` opens a new `aiosqlite` connection per operation with
  `timeout=max(1, LAGUN_SQLITE_BUSY_SECONDS)` (`:32, 40-41`).
- `init_db()` (`:217-228`):
  - `mkdir(parents=True, exist_ok=True, mode=0o700)` on the DB parent. Only the
    leaf directory is created with mode 0700; intermediate directories use the
    normal umask.
  - On the init connection only: `PRAGMA journal_mode=WAL`,
    `PRAGMA synchronous=NORMAL`,
    `PRAGMA busy_timeout=int(max(1, busy_seconds)*1000)`.
  - Run migrations.
- Because `synchronous` and `busy_timeout` are per-connection, the reference
  app's later connections do not re-apply `synchronous=NORMAL`; they rely on
  SQLite's default synchronous mode and the `sqlite3.connect(timeout=...)`
  busy timeout. WAL is persistent in the database file. A Rust implementation
  should apply the intended values on every pooled connection, but must not
  assume the file carries them.
- The SQLite DB file itself is not chmodded; it gets the process umask
  (commonly 0644). `-wal`/`-shm` siblings are created by SQLite with normal
  permissions. The key file and policy files have explicit modes (6.9, 4.5).
- No foreign keys, triggers, or `ON DELETE` actions.

### 6.2 Schema

Fresh databases are created by migration 1 (`lagun/db/session_store.py:70-142`).
Final tables:

```sql
CREATE TABLE sessions (
    id                  TEXT PRIMARY KEY,
    name                TEXT NOT NULL,
    host                TEXT NOT NULL DEFAULT 'localhost',
    port                INTEGER NOT NULL DEFAULT 3306,
    username            TEXT NOT NULL,
    password_enc        TEXT NOT NULL,
    default_db          TEXT,
    query_limit         INTEGER NOT NULL DEFAULT 100,
    ssl_enabled         INTEGER NOT NULL DEFAULT 0,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL,
    selected_databases  TEXT NOT NULL DEFAULT '[]',
    managed_selected_databases TEXT NOT NULL DEFAULT '[]',
    owner_username      TEXT,
    managed             INTEGER NOT NULL DEFAULT 0,
    config_key          TEXT,
    is_default          INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE shared_session_access (
    session_id TEXT NOT NULL,
    username TEXT NOT NULL,
    PRIMARY KEY (session_id, username)
);

CREATE TABLE hidden_shared_sessions (
    session_id TEXT NOT NULL,
    username TEXT NOT NULL,
    PRIMARY KEY (session_id, username)
);

CREATE TABLE audit_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    occurred_at TEXT NOT NULL,
    username TEXT NOT NULL,
    method TEXT NOT NULL,
    path TEXT NOT NULL,
    session_id TEXT,
    details TEXT,
    status_code INTEGER NOT NULL,
    duration_ms REAL NOT NULL
);

CREATE TABLE settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE session_user_scope (
    session_id          TEXT NOT NULL,
    username            TEXT NOT NULL,
    selected_databases  TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (session_id, username)
);
```

Physical column order in an existing `sessions` table depends on its migration
history (a fresh database gets the two selected-databases columns from the
baseline CREATE; an older release may have added them by ALTER in a different
position). The application never uses `SELECT *`: every read names its columns
(`_READ_COLUMNS`, `lagun/db/session_store.py:254`; the admin query at
`:325-349`), so Rust must match names/types/defaults, not ordinal positions.

Indexes (`lagun/db/session_store.py:135-142`):

```sql
CREATE UNIQUE INDEX sessions_config_key_unique
ON sessions(config_key) WHERE config_key IS NOT NULL;
CREATE INDEX sessions_owner_username_idx ON sessions(owner_username);
CREATE INDEX audit_events_occurred_at_idx ON audit_events(occurred_at);
```

`settings` is created but unused by this backend. `sqlite_sequence` appears
automatically for AUTOINCREMENT.

### 6.3 Migrations and `user_version`

- Current schema version: **2** (`_MIGRATIONS[-1][0]`,
  `lagun/db/session_store.py:144-173`; pinned by
  `tests/unit/test_session_store_migrations.py:175-183`).
- Version 1 statement set: the baseline `CREATE TABLE IF NOT EXISTS` for
  sessions/shared_session_access/hidden_shared_sessions/audit_events/settings,
  then `ALTER TABLE sessions ADD COLUMN` for `selected_databases`,
  `owner_username`, `managed`, `config_key`, `is_default`,
  `managed_selected_databases`, then the three indexes (`:147-157`). A fresh
  baseline already contains the two selected-databases columns, so those two
  ALTERs raise "duplicate column name"; that exact error is tolerated
  (`_apply_statement`, `:176-189`). Every other OperationalError aborts.
- Version 2 statement set: `CREATE TABLE IF NOT EXISTS session_user_scope`
  (`:158-171`).
- For each migration with target > current: explicit `BEGIN`, run statements,
  `PRAGMA user_version = <target>`, commit. On any failure: rollback and raise
  `RuntimeError("lagun.db migration <target> (<description>) failed: <error>")`
  (`:192-214`). The version change is inside the same transaction.
- If `user_version` is already greater than 2, no migrations run and the higher
  value is left untouched. There is no downgrade guard.
- Databases at version 0 with a current schema are stamped by running migration
  1 (duplicates tolerated), then migration 2.
- Startup calls `init_db` before the connections-config guard, so a failed
  startup with `LAGUN_CONNECTIONS_CONFIG` still creates/migrates the SQLite
  file (`lagun/main.py:69-80`).

### 6.4 Managed connection sync (`connections.yaml`)

`sync_connections_config(path)` (`lagun/db/connections_config.py:17-148`) runs at
startup after `init_db`; `path=None` is a no-op. Steps:

- Load YAML with `safe_load`; `None` → `{}`. Root must support `.get`; otherwise
  the exception is wrapped by main as a startup error.
- `entries = payload.get("connections", [])`; must be a list or
  `ValueError("connections.yaml: 'connections' must be a list")`.
- One SQLite connection for the whole sync; commit only at the end. An exception
  before commit leaves the transaction uncommitted (rolled back on close).
- For each entry (non-dict causes AttributeError, aborts startup):
  - `id` must be a non-empty string; `allowed_users` must be a list;
    `password_env` must be truthy. Otherwise
    `ValueError("each connection needs id, password_env, and allowed_users")`.
  - `selected_databases = entry.get("selected_databases", [])`; `None` → `[]`;
    must be a list of non-empty strings, else
    `ValueError("selected_databases must be a list of database names")`.
    Empty list is allowed but logs a warning that every non-system schema is
    available.
  - `password = os.getenv(password_env)`; unset (None) →
    `ValueError("environment variable '<name>' is not set")`. Empty string is
    accepted.
  - Look up `SELECT id, selected_databases FROM sessions WHERE config_key=?`.
  - `name = entry.get("name", key)`, `host = entry.get("host", "localhost")`,
    `port = int(entry.get("port", 3306))`,
    `username = entry.get("username", "")`,
    `default_db = entry.get("default_db")`,
    `query_limit = int(entry.get("query_limit", 100))`,
    `ssl_enabled = int(bool(entry.get("ssl_enabled", False)))`,
    `is_default = int(bool(entry.get("default", False)))`,
    `ceiling = json.dumps(selected_databases)`.
  - Existing row:
    - `chosen = json.loads(row.selected_databases or "[]")`;
      `narrowed = [db for db in chosen if db in selected_databases]` when the
      new ceiling is non-empty, else `chosen` unchanged. This preserves a
      user's narrowing only while it stays inside the administrator's ceiling
      (but note this is the row-level legacy list; per-user scopes in
      `session_user_scope` are not pruned here).
    - Update name, host, port, username, `password_enc` (fresh Fernet token),
      default_db, query_limit, ssl_enabled, is_default, selected_databases
      (`narrowed`), managed_selected_databases (`ceiling`), `managed=1` by id.
      `updated_at`, `created_at`, owner and config_key are not changed.
  - New row: UUIDv4, now UTC isoformat for both timestamps, selected_databases
    `'[]'`, ceiling, `managed=1`, `config_key=key`, owner NULL.
  - Delete all `shared_session_access` rows for the session id, then insert one
    row per non-empty string in `allowed_users`. Non-string/empty entries are
    silently dropped; duplicate names would violate the PK and abort the whole
    sync.
- No deletion of profiles absent from the YAML, no pool invalidation, no
  `require_host_allowed` check, and no range validation on `port` or
  `query_limit` (they are only `int()`-cast). A profile can therefore store a
  `query_limit` above the current request ceiling or a port outside 1..65535;
  the API will return it as stored, and connection attempts use it as given.
- `password_env` values are re-read and encrypted on every startup, so each
  sync rewrites `password_enc` (new ciphertext even for an unchanged password).

### 6.5 Session CRUD semantics

All read models parse `created_at`/`updated_at` with
`datetime.fromisoformat`; invalid stored text raises and becomes a 500.
`selected_databases` and `managed_selected_databases` parse JSON when the column
is truthy, else `[]`; invalid JSON raises.

- `list_sessions()`: `SELECT ... ORDER BY is_default DESC, name`; the
  `owner_username` parameter is ignored (`lagun/db/session_store.py:315-322`).
- `list_sessions_for_user(username)`: `DISTINCT` with joins to access/hidden;
  predicate as in 2.2; then one batched query for `session_user_scope` over all
  managed ids, replacing each managed row's `selected_databases` with the
  user's value or `[]` (`:504-522`).
- `get_session(id)`: row or None; applies `_with_user_scope` only when
  `acting_username()` is non-null and the row is managed (`:525-535, 272-287`).
- `get_session_password(id)`: returns None for a missing row; otherwise
  decrypts `password_enc` with the master key, raising `CredentialDecryptError`
  on an invalid token (`:538-548`).
- `create_session`: described in 2.3. The INSERT explicitly sets `managed=0`;
  all other optional columns get defaults (NULL owner/config_key, 0 default).
- `update_session`: described in 2.5. It does not use the `sent_fields` set;
  it decides only from non-null values. An update with only
  `selected_databases` on a managed row does not bump `updated_at`.
- `delete_session`: described in 2.6.
- `is_managed_session(id)`: `SELECT managed`; false for missing (`:668-674`).
- `can_access_session(id, username)`: owner OR (`managed=1` AND access row AND
  no hidden row); false for missing (`:657-665`).
- `hide_shared_session`: `INSERT OR IGNORE` into hidden (`:677-683`).

Timestamps: generated with Python `isoformat()`; `create` uses one string for
both; `update` uses a new one only when at least one session column changes;
managed sync does not bump it. Presence/audit/export use their own now calls
described elsewhere.

`json.dumps` for list columns uses Python defaults: `ensure_ascii=True` and
separators `(", ", ": ")`, e.g. `["a", "b"]` and `["\u65e5\u672c"]`.

### 6.6 Audit store queries

- Insert (`record_audit_event`, `lagun/db/session_store.py:714-743`): all columns
  as listed, `occurred_at = now UTC isoformat`; exceptions swallowed and warned
  as in 1.8.
- `audit_summary(since)`: `COUNT(*)`, `COUNT(DISTINCT username)`, optional
  `occurred_at >= ?` (`:476-489`).
- `count_audit_events_before(days)`: strict `occurred_at < now-days` (`:492-501`).
- `list_audit_events(...)`: filters described in 4.6; `ORDER BY id DESC LIMIT ?`
  (`:751-797`). The CLI calls it positionally as `(username, since, limit)`.
- `purge_audit_events(days)`: 4.9 / `:800-823`.
- No audit retention is automatic. Audit rows are not tied to sessions and are
  not removed on session deletion.

### 6.7 Effective database scope

`lagun/api/scope.py:36-90`:

- `chosen = selected_databases` (for a managed row, already the acting user's
  list); `ceiling = managed_selected_databases` when `managed`, else empty.
- If ceiling is empty → `effective_scope = chosen or None` (empty chosen means
  unrestricted, for both private and managed-without-ceiling).
- Else → `chosen & ceiling` if chosen non-empty, otherwise the whole ceiling.
- `filter_databases` preserves input order and drops entries outside the scope;
  unrestricted means return a copy of the whole list.
- `outside_ceiling` returns unique user entries not in a non-empty ceiling,
  preserving first occurrence; empty ceiling always returns `[]`.
- `clamp_to_ceiling` de-dupes preserving first occurrence and drops entries
  outside a non-empty ceiling.
- `require_db_scope(session, db)` does nothing for `None`/`""`; otherwise 403
  `Database '<db>' is not in this connection's allowed databases.` when the
  effective scope does not contain it. This is used by schema/query/table/export
  endpoints outside this spec.

A managed row's `selected_databases` as stored in `sessions` is not the user's
view; per-user narrowing lives in `session_user_scope` and is overlaid on load.

### 6.8 Egress host policy

`LAGUN_ALLOWED_DB_HOSTS` is read per call (`lagun/db/net_policy.py:24-27`): split
on comma, strip, lowercase, drop empties. No entries → every host allowed.

`host_allowed` (`:30-53`):

- Candidate is stripped and lowercased; empty is rejected when an allowlist is
  configured.
- Exact string match in the list.
- Entry starting `*.` matches when the candidate ends with the entry without
  the `*` (i.e. `.suffix`); this matches subdomains but not the bare suffix.
- Else parse the candidate as an IP address; if it is not an IP, return false.
- For each entry, parse as an IP network with `strict=False`; if the candidate
  IP is in it, true. Invalid network entries are ignored.
- Otherwise false.

`require_host_allowed` raises
`HostNotAllowedError("Connections to this host are not allowed by this server's configuration.")`,
mapped to 403. It is applied to create, update (if host is non-null), probe,
saved-session test, and pool creation (`lagun/db/pool.py:254-255`), but **not**
to config import or connections.yaml sync.

### 6.9 Credential encryption and key management

`lagun/db/crypto.py`:

- Master key source: OS keyring via Python `keyring.get_password("lagun",
  "master_key")`. If a non-empty stored value exists, it is used (encoded as
  UTF-8/ASCII). Otherwise `Fernet.generate_key()` is generated and stored with
  `keyring.set_password("lagun", "master_key", key.decode())`
  (`:15-17, 33-43`).
- Any exception in that whole keyring block (module missing, backend failure,
  get or set failure) logs a warning and falls back to
  `~/.lagun/master.key` (`Path.home()`, evaluated at import). The directory is
  created with mode 0700 (leaf only); the key file is created atomically with
  `os.open(O_CREAT|O_EXCL|O_WRONLY, 0o600)` and contains the 44-byte urlsafe
  Base64 Fernet key. If the file already exists, its mode is tightened to 0600
  if any group/other bit is set (best effort), then `read_bytes().strip()` is
  used (`:54-67`). The existing-file path follows symlinks.
- The Fernet object is cached process-wide after first use (`:70-77`). Later
  changes to the keyring/file are not picked up until restart.
- `encrypt_password` returns the ASCII Fernet token; `decrypt_password`
  decodes it and returns the UTF-8 plaintext. An `InvalidToken` becomes
  `CredentialDecryptError` with exactly:
  `Stored credentials cannot be decrypted — the master key changed since they were saved. Re-enter the password for this connection.`
  (`:80-99`). Other exceptions are not wrapped.
- Fernet is the standard AES-128-CBC + HMAC-SHA256 token with a version byte,
  timestamp, random IV, and 32-byte HMAC. Decryption does not enforce a TTL.
- Passphrase KDF (`:102-131`): PBKDF2-HMAC-SHA256, 32 bytes, 600,000
  iterations, raw salt, then `base64.urlsafe_b64encode` to make a Fernet key.
  `encrypt_with_passphrase`/`decrypt_with_passphrase` are plain Fernet with
  that key; the export envelope stores the standard-Base64 raw salt, 16 bytes.
  `InvalidToken` on import means wrong passphrase and aborts the whole import.

### 6.10 Pagination and ordering summary

| Collection | Order |
|---|---|
| sessions list / per user | `is_default DESC, name ASC` |
| export raw rows | `name ASC` |
| admin connections | `managed DESC, is_default DESC, name ASC, id ASC`, keyset cursor |
| audit activity | `id DESC`, `before_id` keyset |
| presence | dict insertion order, stale pruned on read |
| admin users | casefolded username ascending |

`name` comparisons use SQLite BINARY (case-sensitive UTF-8 byte order), which
matches Rust `str` ordering. Admin cursors are opaque Base64 JSON as in 4.3;
audit cursors are raw integer ids.

---

## 7. CLI

Entry point: `lagun = lagun.cli:main` (`pyproject.toml:57-58`), a Click group.
The group's `--version` uses installed package metadata and prints
`lagun, version <version>` (Click's default template; observed
`lagun, version 0.3.2` with a stale editable install while `pyproject.toml`
said 0.3.3). It exits 0. The app's `/openapi.json` (development only) uses
`lagun.__version__`, which prefers installed metadata and otherwise reads
`pyproject.toml` (`lagun/__init__.py:8-29`).

### 7.1 `lagun serve`

Options (`lagun/cli.py:38-75`):

| Option | Type/default | Behaviour |
|---|---|---|
| `--host` | text, `127.0.0.1` | uvicorn bind host |
| `--port` | int, 8080 | uvicorn bind port |
| `--open/--no-open` | flag, open | open browser after 1.5 s |
| `--reload` | flag, false | uvicorn reload |
| `--ldap-config PATH` | existing file, resolved absolute | sets `LAGUN_LDAP_CONFIG`, prints `LDAP authentication enabled (<path>)` |
| `--admin-user TEXT` | repeatable | joins with commas into `LAGUN_ADMIN_USERS`, prints `Admin console enabled for N LDAP user(s)` |
| `--connections-config PATH` | existing file, resolved absolute | sets `LAGUN_CONNECTIONS_CONFIG` (no message) |
| `--log-file PATH` | path, no existence check | append logs; creates parent directory |

`serve` (`lagun/cli.py:76-122`):

1. Builds `url = http://<host>:<port>` with `urlunsplit` (no path/query).
2. Configures root logging: add a `StreamHandler` if the root has no handlers;
   if `--log-file`, `mkdir(parents=True, exist_ok=True)` and add a
   `FileHandler(encoding="utf-8")`; formatter
   `%H:%M:%S %(levelname)-8s %(name)s %(message)s`; root level INFO
   (`:19-35`).
3. Sets the environment variables above **before** uvicorn imports the app.
   Existing env values not covered by a flag are left untouched. Setting
   `LAGUN_LOG_FILE` also makes `lagun.main`'s import-time basicConfig a no-op
   because handlers already exist.
4. If open, starts a daemon thread that sleeps 1.5 s then calls
   `webbrowser.open(url)` (errors in the thread are not surfaced).
5. Calls `uvicorn.run("lagun.main:app", host=host, port=port, reload=reload,
   log_level="info", log_config=None)`.
6. `click.echo(f"Starting Lagun at {url}")` is printed before uvicorn starts.

No default route/path opening; no TLS options. `--reload` requires uvicorn's
reload dependency (`watchfiles`) to be installed.

Exit codes:

- 0: normal shutdown / `--help` / `--version`.
- 2: Click usage error, including a non-existent `--ldap-config` or
  `--connections-config` (`Path(exists=True)`), bad integer, unknown option.
- 3: lifespan startup failure (uvicorn `STARTUP_FAILURE`; observed with a
  malformed connections YAML: application error is logged, then exit 3).
- 1: import-time failure (bad ldapgate YAML, missing ldapgate, other unhandled
  exception) and uvicorn bind failure (`sys.exit(1)` in uvicorn).
- `--connections-config` without `--ldap-config` fails during lifespan with
  `RuntimeError("--connections-config requires --ldap-config")`; in a real
  server this is the exit-3 path (`lagun/main.py:70-71`).

### 7.2 `lagun audit`

Group options (`lagun/cli.py:134-148`): `--user TEXT` (default none),
`--since TEXT` (default none, documented as ISO date/time but not validated),
`--limit INT` default 100, range 1..10000 (Click rejects outside with exit 2).
With no subcommand:

- `init_db()` then `list_audit_events(username, since, limit)` called
  positionally.
- For each row prints:
  `<occurred_at> <username> <method> <path> status=<status_code> <duration_ms>ms`
  with Python float formatting (e.g. `3.5`, `1.0`).
- If `details` is truthy, prints a second line with two leading spaces followed
  by the stored string verbatim.
- Exit 0. It does not require LDAP, does not configure logging, and creates the
  DB if missing. Errors (invalid DB) propagate as tracebacks/exit 1.

### 7.3 `lagun audit purge`

`--older-than INT` default 90, `IntRange(1)` (minimum 1, no upper bound)
(`lagun/cli.py:151-166`). Runs `init_db()` then
`purge_audit_events(older_than)`, prints exactly
`Purged <n> audit events`, exit 0. This path allows 1..∞ days; the HTTP admin
purge requires 7..3650.

### 7.4 Release version manifests (build tooling)

The Python release helper (`scripts/release_version.py`) defines the version
discipline the Rust project should keep equivalent:

- Accepted versions are exactly stable `MAJOR.MINOR.PATCH` with no leading
  zeroes (`VERSION_RE`, `scripts/release_version.py:13`); anything else exits
  with `Expected a stable MAJOR.MINOR.PATCH version, got '<value>'`.
- `current` validates that the version in `pyproject.toml` is also present and
  equal in `frontend/package.json`, both `frontend/package-lock.json` version
  fields (the root and `packages[""]`), and exactly one `lagun` package entry in
  `uv.lock`; mismatch exits naming the map of values (`:16-49`).
- `next --bump patch|minor|major` increments the current version
  (`:56-64`); `set <version>` rewrites `pyproject.toml`'s one `[project].version`
  field and the frontend `package.json`/`package-lock.json` fields, prints
  `Synchronized version <old> -> <new>; run 'uv lock' to update uv.lock.`, and
  deliberately leaves `uv.lock` for a separate lock step (`:67-103`).
- The tests pin patch/minor/major bumps and the synchronization behaviour
  (`tests/unit/test_release_version.py:28-52`) and the non-semver rejection
  (`:55-59`).

For the Rust binary, one authoritative version should feed `lagun --version`
and, in development mode, the OpenAPI `info.version`.

---

## 8. Environment variables

### 8.1 Core variables

| Variable | Default | Type / parse | Behaviour |
|---|---|---|---|
| `LAGUN_DB` | `~/.lagun/lagun.db` | path, `expanduser` | SQLite store path; resolved per call (`lagun/db/session_store.py:23-37`). Empty string becomes `.` and fails at open. |
| `LAGUN_SQLITE_BUSY_SECONDS` | `10` | float at import; `max(1, v)` | SQLite connect timeout seconds and init `busy_timeout` ms (`:32, 41, 226`). Invalid value raises at import. |
| `LAGUN_AUDIT_WRITE_WARNING_INTERVAL_SECONDS` | `60` | float at import; `max(0, v)` | Minimum seconds between audit-write failure warnings; suppressed failures counted (`:686-711`). Invalid value raises at import. |
| `LAGUN_LOG_FILE` | unset | path | If non-empty at `lagun.main` import, log INFO to stderr plus append to this file (`lagun/main.py:45-59`). Parent must exist for this direct path; `lagun serve` creates it. |
| `LAGUN_DEV` | unset | truthy string | Any non-empty value enables docs/OpenAPI, dev CORS and the two Vite origins (`lagun/main.py:108, 338, 428-439`). |
| `LAGUN_LDAP_CONFIG` | unset | path | Non-empty enables LDAP mode, ldapgate middleware and login routes; no value means auth helpers are no-ops (`lagun/auth.py:11-12`, `lagun/main.py:575-600`). |
| `LAGUN_LDAP_IDLE_TIMEOUT` | `0` | int | Derived from ldapgate `proxy.idle_timeout` at import and exported by `GET /config/server`; invalid parses as 0, negative clamps to 0, forced 0 when LDAP disabled (`lagun/main.py:591-593`, `lagun/api/config.py:42-47`). Not an operator knob. |
| `LAGUN_ADMIN_USERS` | empty | comma-separated | Usernames allowed to use `/api/v1/admin/*`; strip/lower/dedupe/sort, read per call (`lagun/auth.py:25-28`). Empty means no admin. |
| `LAGUN_CONNECTIONS_CONFIG` | unset | path | Server-managed profiles YAML. Requires non-empty `LAGUN_LDAP_CONFIG` at lifespan start; sync errors are wrapped as `Invalid LAGUN_CONNECTIONS_CONFIG at <path>: <reason>` (`lagun/main.py:70-80`). |
| `LAGUN_ALLOWED_DB_HOSTS` | empty | comma-separated | Outbound egress allowlist: exact names, `*.suffix`, IPs, CIDRs; read per call; empty means any host (`lagun/db/net_policy.py:24-61`). |
| `LAGUN_QUERY_MAX_RESULT_ROWS` | `1000000` | int at import, min 1; invalid → default | Upper bound for session `query_limit` and presence `row_limit`; also returned by `/config/server` (`lagun/limits.py:8-19`). |
| `LAGUN_IMPORT_MAX_FILE_BYTES` | `1073741824` (1 GiB) | int at import | Data-import file limit; used by `lagun.main` only to warn about ldapgate `max_body_size` (`lagun/api/import_data.py:128-131`, `lagun/main.py:556-572`). |

### 8.2 Adjacent runtime limits (owned by other specs)

| Variable | Default | Parse | Owner / effect |
|---|---|---|---|
| `LAGUN_DB_POOL_MAX_SIZE` | `10` | `max(1,int)` | MySQL pool per session (`lagun/db/pool.py:18`) |
| `LAGUN_DB_GLOBAL_CONNECTION_LIMIT` | `100` | `max(1,int)` | global MySQL connection slots (`:19-21`) |
| `LAGUN_DB_ACQUIRE_TIMEOUT_SECONDS` | `10` | `max(0.1,float)` | pool acquire timeout (`:22-24`) |
| `LAGUN_DB_POOL_IDLE_SECONDS` | `900` | `max(1,float)` | idle pool reaping (`:25`) |
| `LAGUN_DB_POOL_REAP_INTERVAL_SECONDS` | `60` | `max(1,float)` | reaper interval (`:26-28`) |
| `LAGUN_DB_POOL_CLOSE_GRACE_SECONDS` | `5` | `max(0.1,float)` | wait/force-close on update/delete/shutdown (`:29-31`) |
| `LAGUN_QUERY_MAX_RUNTIME_SECONDS` | `30` | float | normal query deadline (`lagun/api/query.py:100`) |
| `LAGUN_BULK_MAX_STATEMENTS` | `3000` | int | bulk script statements (`lagun/api/query.py:91`) |
| `LAGUN_BULK_MAX_BODY_BYTES` | `2097152` | int | bulk request body (`:92`) |
| `LAGUN_BULK_MAX_STATEMENT_BYTES` | `65536` | int | bulk per-statement (`:93-95`) |
| `LAGUN_BULK_LOCK_WAIT_TIMEOUT_SECONDS` | `5` | int | bulk lock wait (`:96-98`) |
| `LAGUN_BULK_MAX_RUNTIME_SECONDS` | `120` | int | bulk deadline (`:99`) |
| `LAGUN_EXPORT_MAX_RUNTIME_SECONDS` | `300` | float | streaming export deadline (`lagun/api/export.py:57-59`) |
| `LAGUN_EXPORT_MAX_CONCURRENCY` | `3` | `max(1,int)` | concurrent exports (`:66`) |
| `LAGUN_EXPORT_QUEUE_TIMEOUT_SECONDS` | `10` | `max(0.1,float)` | export queue wait (`:67-69`) |
| `LAGUN_IMPORT_MAX_FILE_BYTES` | `1073741824` | int | data import size, see 8.1 |
| `LAGUN_IMPORT_MAX_BATCH_BYTES` | `524288` | int | import batch (`lagun/api/import_data.py:131`) |
| `LAGUN_IMPORT_MAX_RUNTIME_SECONDS` | `900` | float | import deadline (`:135`) |
| `LAGUN_IMPORT_MAX_STATEMENT_BYTES` | `67108864` (64 MiB) | int, read per call | SQL script splitter limit (`lagun/api/sql_script.py:11, 25-30`) |

Invalid numeric values in these adjacent variables are not guarded and raise
where they are parsed (usually import; `LAGUN_IMPORT_MAX_STATEMENT_BYTES` is
read per call). This differs from the guarded `LAGUN_QUERY_MAX_RESULT_ROWS`
and config-server's idle timeout, which fall back to defaults.

---

## 9. Traps and compatibility notes

1. **Fernet/keyring compatibility is mandatory.** Existing databases contain
   Fernet tokens encrypted with a key stored as keyring service `lagun`,
   account `master_key`, or in `~/.lagun/master.key` (44-byte urlsafe Base64,
   trimmed on read). A Rust keyring entry with a different service/account name
   silently generates a new key, and every stored password becomes
   undecryptable (`lagun/db/crypto.py:15-67, 80-99`). Reproduce AES-128-CBC +
   HMAC-SHA256, version `0x80`, timestamp and base64url token format; do not
   enforce a TTL on decrypt.
2. **Keyring failure falls back silently except for a warning.** Once the
   fallback file is created, later keyring recovery does not migrate it. The
   key is cached per process, so rotating the file/keyring requires a restart.
   The fallback file path follows symlinks; only the admin policy file rejects
   symlinks (`lagun/db/crypto.py:33-77`).
3. **Timestamp formats differ by surface.** SQLite stores
   `...+00:00` strings; `SessionRead` re-serialises them as `...Z` (six
   fractional digits when non-zero); `/admin/connections` returns the raw
   `+00:00` strings; export `exported_at`, presence `seen_at` and audit
   `occurred_at` are raw `+00:00` strings; `observed_at` is Unix seconds.
   `python isoformat()` omits the fraction when microsecond is exactly 0
   (`lagun/db/session_store.py:554-555`; `lagun/api/config.py:121-128`;
   `lagun/api/presence.py:61-69`; `lagun/models/session.py:47-48`).
4. **SQLite pragmas are per connection.** WAL persists in the file, but
   `synchronous=NORMAL` and `busy_timeout` in `init_db` apply only to that init
   connection; later Python connections rely on `sqlite3.connect(timeout=...)`
   and SQLite defaults (`lagun/db/session_store.py:217-228, 40-41`). Do not
   assume the file carries synchronous mode.
5. **Cursor encoding is Python-specific.** Admin connection cursors are
   `urlsafe_b64encode(json.dumps([bool, bool, str, str]))` with default spaces
   and `ensure_ascii=True`; padding is present on encode and tolerated/added on
   decode. Unicode names appear as `\uXXXX`. Audit cursors are plain integers.
   Cursors are unsigned; a forged cursor only changes the page start
   (`lagun/db/session_store.py:358-379`).
6. **Username case is asymmetric.** Admin allowlist membership is
   `strip().lower()`; policy mutation compares `casefold()`; owner-column
   equality (`owner_username = ?`) is case-sensitive SQLite BINARY; audit
   substring filters use SQLite `LOWER` (ASCII-only). A user whose LDAP case
   changes can lose access to their private sessions. The admin API casefolds
   the username it writes (`lagun/auth.py:25-32`; `lagun/ldap_policy.py:111-127`;
   `lagun/db/session_store.py:504-514, 767-775`).
7. **Symlink rules are inconsistent.** `LDAPPolicyStore` rejects a symlinked
   LDAP YAML (`lagun/ldap_policy.py:64-65`); connections YAML, `LAGUN_DB`, the
   fallback master key, and static files are opened through symlinks
   (`lagun/db/connections_config.py:17-19`; `lagun/db/crypto.py:54-62`;
   `lagun/main.py:468-499`). The policy lock file is a real sibling file; no
   cleanup of backups or lock files.
8. **`default_db` cannot be cleared through PUT.** Every optional SessionUpdate
   field is skipped when null, so `{"default_db": null}` is a no-op (but still
   counts as "sent" for managed locking and closes the pool). Only an empty
   string is a real value (`lagun/api/sessions.py:86, 111-113`;
   `lagun/db/session_store.py:580-600`).
9. **Managed DELETE hides, not deletes.** In LDAP mode DELETE of a managed
   session inserts a hidden row and returns 204 without closing the pool or
   re-checking access in the handler (the audit/access middleware already
   allowed the request); the row remains for other users. Local mode deletes
   it. Hidden rows are never removed by sync or by any endpoint
   (`lagun/api/sessions.py:116-129`; `lagun/main.py:244-261`;
   `lagun/db/session_store.py:677-683`).
10. **Removed managed profiles persist.** `connections.yaml` sync only upserts;
    it never deletes a session, access rows or hidden rows for a profile that
    was removed from the file (`lagun/db/connections_config.py:65-148`).
11. **Owner-NULL private rows are invisible in LDAP mode.** Rows created in
    local mode have no owner and are not managed, so no LDAP user can list or
    access them; only the admin inventory shows them
    (`lagun/db/session_store.py:504-522, 657-665`).
12. **Auditing is LDAP-only.** Local mode never writes audit rows, even though
    the table exists and the CLI can read it. GET admin polling and all presence
    requests are excluded (`lagun/main.py:197-206, 209-220`).
13. **Audit redaction is key-based and over-broad.** Only JSON object values
    whose key contains `pass`/`secret`/`token`/`key`/`auth`/`cookie`/`credential`
    are masked (`monkey`, `author` match). Query strings and path segments are
    stored unredacted, and SQL text under `sql` is stored verbatim (only key
    names drive masking). JSON arrays/strings without secret keys pass through.
    The full body is buffered before the 16,384-character cap
    (`lagun/main.py:122-194`).
14. **Origin matching is exact on `netloc`.** No scheme/port normalisation
    beyond the literal header values; `Host` and `X-Forwarded-Host` first value
    are accepted verbatim, case-sensitively. `LAGUN_DEV` truthiness enables
    dev origins for any non-empty value (`lagun/main.py:325-344`).
15. **Production `/docs`, `/redoc`, `/openapi.json` are SPA HTML, not 404.**
    With a built frontend they return `index.html` 200; without one they return
    the unbuilt JSON with status 200 (`lagun/main.py:108-118, 603-613`).
16. **Unknown API paths and trailing slashes are catch-all 404s.** The SPA
    catch-all is GET-only and matches `api/...`, returning
    `{"detail":"Not found"}`; non-GET unknown paths get 405 with `Allow: GET`.
    `/api` and `/apifoo` are not treated as API paths
    (`lagun/main.py:603-613`).
17. **Validation precedes handler auth but not middleware gates.** Invalid
    admin bodies/query limits give 422 before the 403; invalid session bodies
    give 422 before the 404 in local mode; LDAP access/config gates still win
    because they run in middleware before routing (`lagun/main.py:223-279`;
    `lagun/api/admin.py:62-301`).
18. **Probe rate limiting is shared and in-memory.** Probe and saved-session
    test share 60/min per caller; the semaphore (3) is acquired before the rate
    check, so a burst can wait. Limits are per process and reset on restart.
    The 429 has no `Retry-After` (`lagun/api/sessions.py:143-172, 243-276`).
19. **Raw probe errors leak only in the safest mode.** Raw driver text appears
    only when both LDAP is off and no host allowlist is configured; otherwise
    categorised messages are returned. Failed probes are HTTP 200
    (`lagun/api/sessions.py:175-240`).
20. **Config import bypasses host policy and ownership.** Imported sessions are
    ownerless, unmanaged, `is_default=0`, with fresh ids/timestamps; the source
    id and managed/owner metadata are discarded. Duplicate detection is
    source-id-first, then exact `(name,host,port,username)`, and duplicates are
    skipped rather than updated. All passwords are decrypted before any write;
    an invalid token anywhere aborts the entire import with 400
    (`lagun/api/config.py:150-251`).
21. **Config export includes managed rows and the row-level scope.** It does not
    apply per-user `session_user_scope`, and one undecryptable password aborts
    the whole export with 500. The JSON file is pretty-printed with two spaces
    and `ensure_ascii=False`; the filename is UTC-second-resolution
    (`lagun/api/config.py:97-147`; `lagun/db/session_store.py:826-836`).
22. **Presence is per worker and volatile.** No SQLite persistence; restart or
    a different uvicorn worker loses records. The 45-second TTL is enforced only
    when `list_presence()` runs, so memory can hold stale records until an admin
    read (`lagun/api/presence.py:39-103`).
23. **List/export ordering is BINARY and not total.** Sessions use
    `is_default DESC, name` with no id tie-break; duplicate names have arbitrary
    relative order. Admin connections has the id tie-break; audit uses id
    (`lagun/db/session_store.py:315-322, 353-355, 794`).
24. **SQLite `LOWER` is ASCII-only.** Audit username/path/search filters and the
    Python `.lower()` pattern do not provide full Unicode case folding. Rust
    must not use Unicode case-insensitive comparison if byte-compatibility
    matters (`lagun/db/session_store.py:746-789`).
25. **JSON list columns are ASCII-escaped with Python spacing.** Existing rows
    may contain `["a", "b"]` or `["\u65e5\u672c"]`; parsing must accept both,
    and writing the same shape avoids churn in exports and fingerprints of
    stored text (not currently hashed, but visible in admin/export)
    (`lagun/db/session_store.py:243-247, 618, 632`).
26. **Policy mutation rewrites YAML.** PyYAML loses comments/anchors/formatting
    and stringifies scalar entries; the fingerprint is SHA-256 of the raw file
    bytes, and the returned fingerprint is SHA-256 of the newly rendered bytes.
    Backups accumulate as `<name>.bak-<ns>-<old-fingerprint[:12]>`
    (`lagun/ldap_policy.py:123-162`).
27. **Policy live-update errors happen after the file write.** Mutation applies
    the allowlist and then calls restore/revoke; an exception from the session
    manager propagates as 500 even though the YAML was already replaced
    (`lagun/api/admin.py:175-186, 209-222`).
28. **`LAGUN_QUERY_MAX_RESULT_ROWS` is read at import.** Changing it requires a
    process restart; existing rows may hold larger `query_limit` values than
    the new request ceiling. Presence `row_limit` and session validation use
    the same frozen value (`lagun/limits.py:8-19`;
    `lagun/models/session.py:17, 29`; `lagun/api/presence.py:30`).
29. **`LAGUN_IMPORT_MAX_FILE_BYTES` warning is about data import, not config
    import.** The config import hard limit is 5 MiB; the ldapgate body-size
    warning uses the 1 GiB data-import limit plus 1 MiB overhead
    (`lagun/api/config.py:54, 175-177`; `lagun/main.py:561-564`).
30. **204 responses may carry `Content-Type: application/json`.** FastAPI's
    reference output does; the body must be empty. Do not write a JSON body on
    a 204 (`lagun/api/sessions.py:116-129`; FastAPI 0.115.14).
31. **Static asset symlinks are not followed for escaping the directory.**
    Reference Starlette `StaticFiles(follow_symlink=False)`; files still served
    from the real tree. The favicon/licences routes do follow filesystem
    symlinks through `Path.exists`/`FileResponse`
    (`lagun/main.py:492-523`; Starlette 0.46.2).
32. **`/favicon.ico` has no dedicated route.** It is added to the LDAP public
    static paths, but a request falls through to the SPA catch-all and receives
    `index.html` (or the unbuilt JSON), not an icon
    (`lagun/main.py:544-553, 603-613`).
33. **Version sources differ.** CLI `--version` uses installed distribution
    metadata; app/OpenAPI uses `lagun.__version__` (metadata, then pyproject);
    a stale editable install can report a different version from the checkout.
    The Rust binary should expose one crate version consistently
    (`lagun/cli.py:13-16`; `lagun/__init__.py:8-29`).
