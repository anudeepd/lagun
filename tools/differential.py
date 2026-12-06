#!/usr/bin/env python3
"""Compare the Rust server against the Python server over HTTP.

Run both servers against the same MariaDB, then:

    python3 tools/differential.py \
        --python http://127.0.0.1:8081 \
        --rust http://127.0.0.1:8080

The script creates its own session and scratch schemas on each server, drives a
suite of requests, normalizes ids and timings, and reports every difference.
Exit status is non-zero when any case differs.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import urllib.error
import urllib.request
import uuid

UUID_RE = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", re.I)
ISO_RE = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:\d\d)")
DYNAMIC_KEYS = {
    "id",
    "source_id",
    "created_at",
    "updated_at",
    "seen_at",
    "exported_at",
    "kdf_salt",
    "password_enc",
    "fingerprint",
    "next_cursor",
    "next_before_id",
    "execution_id",
    "observed_at",
    "age_seconds",
    "elapsed_ms",
    "exec_time_ms",
    "latency_ms",
    "total_ms",
    "pool_wait_ms",
    "setup_ms",
    "execute_ms",
    "fetch_ms",
    "value_serialize_ms",
    "metadata_ms",
    "timings",
    "session_id",
}


class Client:
    def __init__(self, base: str, label: str):
        self.base = base.rstrip("/")
        self.label = label
        self.session_id = ""
        self.database = f"parity_{label}_{uuid.uuid4().hex[:10]}"

    def request(self, method: str, path: str, body=None, headers=None):
        data = None
        request_headers = dict(headers or {})
        if body is not None:
            data = json.dumps(body).encode()
            request_headers["content-type"] = "application/json"
        request = urllib.request.Request(
            self.base + path, data=data, method=method, headers=request_headers
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                return response.status, response.read()
        except urllib.error.HTTPError as error:
            return error.code, error.read()

    def json(self, method: str, path: str, body=None, headers=None):
        status, raw = self.request(method, path, body, headers)
        try:
            return status, json.loads(raw)
        except ValueError:
            return status, raw.decode(errors="replace")


def normalize(value, meta: dict):
    if isinstance(value, dict):
        return {
            key: ("<dynamic>" if key in DYNAMIC_KEYS else normalize(item, meta))
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [normalize(item, meta) for item in value]
    if isinstance(value, str):
        text = value
        for session in meta["sessions"]:
            text = text.replace(session, "<session>")
        for database in meta["databases"]:
            text = text.replace(database, "<db>")
        text = UUID_RE.sub("<uuid>", text)
        text = ISO_RE.sub("<timestamp>", text)
        return text
    if isinstance(value, float):
        return round(value, 2)
    return value


class Suite:
    def __init__(self, python: Client, rust: Client):
        self.clients = {"python": python, "rust": rust}
        self.failures = 0
        self.cases = 0

    def case(self, name, method, path, body=None, headers=None, raw=False):
        results = {}
        for label, client in self.clients.items():
            real_path = path.replace("<session>", client.session_id).replace("<db>", client.database)
            status, payload = client.json(method, real_path, body, headers)
            results[label] = (status, payload)
        self.compare(name, results, raw=raw)

    def compare(self, name, results, raw=False):
        self.cases += 1
        python_status, python_body = results["python"]
        rust_status, rust_body = results["rust"]
        if name == "session list":
            python_body = [item for item in python_body if str(item.get("name", "")).startswith("parity-")]
            rust_body = [item for item in rust_body if str(item.get("name", "")).startswith("parity-")]
            for item in python_body + rust_body:
                item["name"] = "<name>"
        meta = {
            "sessions": [client.session_id for client in self.clients.values()],
            "databases": [client.database for client in self.clients.values()],
        }
        if raw:
            python_body = str(python_body)
            rust_body = str(rust_body)
            for session in meta["sessions"]:
                python_body = python_body.replace(session, "<session>")
                rust_body = rust_body.replace(session, "<session>")
            for database in meta["databases"]:
                python_body = python_body.replace(database, "<db>")
                rust_body = rust_body.replace(database, "<db>")
        else:
            python_body = normalize(python_body, meta)
            rust_body = normalize(rust_body, meta)
        if python_status == rust_status and python_body == rust_body:
            print(f"ok    {name}")
            return
        self.failures += 1
        print(f"FAIL  {name}")
        if python_status != rust_status:
            print(f"      status python={python_status} rust={rust_status}")
        if python_body != rust_body:
            print(f"      python: {json.dumps(python_body, ensure_ascii=False)[:1200]}")
            print(f"      rust:   {json.dumps(rust_body, ensure_ascii=False)[:1200]}")

    def setup(self):
        for label, client in self.clients.items():
            status, body = client.json("GET", "/api/v1/sessions")
            assert status == 200, (label, status, body)
            for session in body:
                if session["name"] == f"parity-{label}":
                    client.request("DELETE", f"/api/v1/sessions/{session['id']}")
            status, session = client.json(
                "POST",
                "/api/v1/sessions",
                {
                    "name": f"parity-{label}",
                    "host": "127.0.0.1",
                    "port": 3307,
                    "username": "dev",
                    "password": "dev",
                    "default_db": "dev",
                },
            )
            assert status == 201, (label, status, session)
            client.session_id = session["id"]
            client.request("POST", f"/api/v1/sessions/{client.session_id}/query", {"sql": f"DROP DATABASE IF EXISTS `{client.database}`"})
            client.request("POST", f"/api/v1/sessions/{client.session_id}/query", {"sql": f"CREATE DATABASE `{client.database}`"})
            client.request(
                "POST",
                f"/api/v1/sessions/{client.session_id}/query",
                {
                    "sql": (
                        f"CREATE TABLE `{client.database}`.items ("
                        "id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(40), "
                        "price DECIMAL(10,2), payload VARBINARY(8), created DATETIME)"
                    )
                },
            )
            client.request(
                "POST",
                f"/api/v1/sessions/{client.session_id}/query",
                {
                    "sql": (
                        f"INSERT INTO `{client.database}`.items "
                        "(name, price, payload, created) VALUES "
                        "('a', 1.25, 0x00ff, '2024-01-02 03:04:05'), "
                        "('b,c', 2.50, NULL, '2024-02-03 04:05:06')"
                    )
                },
            )

    def teardown(self):
        for label, client in self.clients.items():
            client.request(
                "POST",
                f"/api/v1/sessions/{client.session_id}/query",
                {"sql": f"DROP DATABASE IF EXISTS `{client.database}`"},
            )
            client.request("DELETE", f"/api/v1/sessions/{client.session_id}")

    def run(self):
        self.setup()
        try:
            self.case("healthz", "GET", "/healthz")
            self.case("readyz", "GET", "/readyz")
            self.case("server config", "GET", "/api/v1/config/server")
            self.case("session list", "GET", "/api/v1/sessions")
            self.case(
                "session create without name",
                "POST",
                "/api/v1/sessions",
                {"name": "", "username": "dev"},
            )
            self.case(
                "session create bad port",
                "POST",
                "/api/v1/sessions",
                {"name": "x", "username": "dev", "port": 0},
            )
            self.case("missing session", "GET", "/api/v1/sessions/nope")
            self.case("databases", "GET", "/api/v1/sessions/<session>/databases")
            self.case("tables", "GET", "/api/v1/sessions/<session>/databases/<db>/tables")
            self.case("columns", "GET", "/api/v1/sessions/<session>/databases/<db>/tables/items/columns")
            self.case("row key", "GET", "/api/v1/sessions/<session>/databases/<db>/tables/items/row-key")
            self.case("indexes", "GET", "/api/v1/sessions/<session>/databases/<db>/tables/items/indexes")
            self.case("create sql", "GET", "/api/v1/sessions/<session>/databases/<db>/tables/items/create_sql")
            self.case("functions", "GET", "/api/v1/sessions/<session>/databases/<db>/functions")
            self.case(
                "select one",
                "POST",
                "/api/v1/sessions/<session>/query",
                {"sql": "SELECT 1 AS n"},
            )
            self.case(
                "select values",
                "POST",
                "/api/v1/sessions/<session>/query",
                {"sql": "SELECT id, name, price, payload, created FROM items ORDER BY id"},
            )
            self.case(
                "select error",
                "POST",
                "/api/v1/sessions/<session>/query",
                {"sql": "SELECT missing FROM items"},
            )
            # Documented divergence: the Python driver silently runs only the
            # first statement. The Rust server rejects the request instead. The
            # SPA splits scripts before sending, so this path is unreachable
            # from the UI.
            print("skip  multiple statements rejected (documented divergence)")
            self.case(
                "transaction left open",
                "POST",
                "/api/v1/sessions/<session>/query",
                {"sql": "BEGIN"},
            )
            self.case(
                "cell update",
                "POST",
                "/api/v1/sessions/<session>/cell-update",
                {
                    "database": "<db>",
                    "table": "items",
                    "primary_key": {"id": 1},
                    "column": "name",
                    "new_value": "renamed",
                },
            )
            self.case(
                "row update",
                "POST",
                "/api/v1/sessions/<session>/row-update",
                {
                    "database": "<db>",
                    "table": "items",
                    "primary_key": {"id": 1},
                    "updates": {"price": 9.99},
                },
            )
            self.case(
                "row insert",
                "POST",
                "/api/v1/sessions/<session>/row-insert",
                {
                    "database": "<db>",
                    "table": "items",
                    "values": {"name": "three", "price": 3.75},
                },
            )
            self.case(
                "rows delete",
                "DELETE",
                "/api/v1/sessions/<session>/rows",
                {
                    "database": "<db>",
                    "table": "items",
                    "primary_keys": [{"id": 2}],
                },
            )
            self.case(
                "script validate",
                "POST",
                "/api/v1/sessions/<session>/query/script/validate",
                {
                    "execution_id": "validate-1",
                    "sql": "INSERT INTO items (name) VALUES ('x'); UPDATE items SET price = 1 WHERE name = 'x'",
                },
            )
            self.case(
                "script execute",
                "POST",
                "/api/v1/sessions/<session>/query/script",
                {
                    "execution_id": "script-1",
                    "sql": "INSERT INTO items (name) VALUES ('script'); UPDATE items SET price = 4 WHERE name = 'script'",
                },
            )
            self.case(
                "sequential script",
                "POST",
                "/api/v1/sessions/<session>/query/script/sequential",
                {
                    "execution_id": "seq-1",
                    "sql": "SELECT 1 AS a; SELECT 2 AS b",
                },
            )
            self.case(
                "presence update",
                "POST",
                "/api/v1/presence",
                {"client_id": "c1", "active_tab_id": "t1", "tabs": []},
            )
            self.case("presence delete", "DELETE", "/api/v1/presence/c1")
            self.case("admin forbidden", "GET", "/api/v1/admin/overview")

            for format_name in ("insert", "csv", "delete"):
                results = {}
                for label, client in self.clients.items():
                    status, raw = client.request(
                        "POST",
                        f"/api/v1/sessions/{client.session_id}/export",
                        {"database": client.database, "table": "items", "format": format_name},
                    )
                    results[label] = (status, raw.decode(errors="replace"))
                self.compare(f"export {format_name}", results, raw=True)

            preview = {}
            csv_body = "name,price\nnew,7.50\n"
            boundary = "----parity"
            for label, client in self.clients.items():
                body = (
                    f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"x.csv\"\r\n"
                    "Content-Type: text/csv\r\n\r\n"
                    f"{csv_body}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"config\"\r\n\r\n"
                    + json.dumps(
                        {"database": client.database, "format": "csv", "table": "items"}
                    )
                    + f"\r\n--{boundary}--\r\n"
                ).encode()
                request = urllib.request.Request(
                    client.base
                    + f"/api/v1/sessions/{client.session_id}/import/preview",
                    data=body,
                    method="POST",
                    headers={
                        "content-type": f"multipart/form-data; boundary={boundary}"
                    },
                )
                try:
                    with urllib.request.urlopen(request, timeout=30) as response:
                        preview[label] = (response.status, json.loads(response.read()))
                except urllib.error.HTTPError as error:
                    preview[label] = (error.code, error.read().decode(errors="replace"))
            self.compare("import preview", preview)
        finally:
            self.teardown()
        print(f"\n{self.cases - self.failures}/{self.cases} cases matched")
        return self.failures


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--python", default="http://127.0.0.1:8081")
    parser.add_argument("--rust", default="http://127.0.0.1:8080")
    args = parser.parse_args()
    suite = Suite(Client(args.python, "py"), Client(args.rust, "rs"))
    return 1 if suite.run() else 0


if __name__ == "__main__":
    sys.exit(main())
