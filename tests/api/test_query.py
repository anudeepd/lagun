"""Integration tests for the query API."""

import asyncio


async def test_select_all(client, session_id, test_db):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT * FROM users",
            "database": test_db,
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["error"] is None
    assert "id" in data["columns"]
    assert "name" in data["columns"]
    assert len(data["rows"]) == 2
    assert data["row_count"] == 2


async def test_query_reports_detailed_timings_and_compresses_large_results(
    client, session_id, test_db
):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        headers={"Accept-Encoding": "gzip"},
        json={
            "sql": "SELECT REPEAT('x', 5000) AS payload",
            "database": test_db,
            "execution_id": "timing-query-1",
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["execution_id"] == "timing-query-1"
    assert data["exec_time_ms"] == data["timings"]["total_ms"]
    assert data["timings"]["metadata_ms"] is None
    for field in (
        "pool_wait_ms",
        "setup_ms",
        "execute_ms",
        "fetch_ms",
        "value_serialize_ms",
        "total_ms",
    ):
        assert data["timings"][field] >= 0
    assert r.headers["content-encoding"] == "gzip"


async def test_request_specific_query_cancellation(client, session_id, test_db):
    running = asyncio.create_task(
        client.post(
            f"/api/v1/sessions/{session_id}/query",
            json={
                "sql": "SELECT SLEEP(5)",
                "database": test_db,
                "execution_id": "cancel-query-1",
            },
        )
    )
    await asyncio.sleep(0.05)

    cancelled = await client.delete(
        f"/api/v1/sessions/{session_id}/query/cancel-query-1"
    )
    assert cancelled.status_code == 200
    assert cancelled.json()["ok"] is True

    result = await asyncio.wait_for(running, timeout=2)
    assert result.status_code == 200
    assert result.json()["execution_id"] == "cancel-query-1"
    assert result.json()["rows"] == []
    assert result.json()["error"] is not None


async def test_select_auto_limit(client, session_id, test_db):
    """A SELECT without LIMIT should have one appended automatically."""
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT * FROM users",
            "database": test_db,
            "limit": 1,
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["error"] is None
    assert len(data["rows"]) == 1


async def test_select_with_existing_limit_not_doubled(client, session_id, test_db):
    """A SELECT that already has LIMIT should not get another one appended."""
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT * FROM users LIMIT 1",
            "database": test_db,
        },
    )
    assert r.status_code == 200
    assert len(r.json()["rows"]) == 1


async def test_insert_returns_affected_rows(client, session_id, test_db):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "INSERT INTO users (name, age) VALUES ('Charlie', 35)",
            "database": test_db,
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["error"] is None
    assert data["affected_rows"] == 1
    assert data["insert_id"] is not None


async def test_script_query_executes_ordered_writes_in_one_transaction(
    client, session_id, test_db
):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query/script",
        json={
            "execution_id": "bulk-ok-1",
            "database": test_db,
            "sql": (
                "INSERT INTO users (name, age) VALUES ('Charlie', 35);"
                "UPDATE users SET age = 36 WHERE name = 'Charlie';"
                "DELETE FROM users WHERE name = 'Bob';"
            ),
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is True
    assert data["statements_executed"] == 3
    assert data["affected_rows"] == 3
    assert data["rolled_back"] is False

    r2 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT name, age FROM users ORDER BY name",
            "database": test_db,
        },
    )
    assert r2.json()["rows"] == [["Alice", 30], ["Charlie", 36]]


async def test_script_query_rolls_back_on_failure(client, session_id, test_db):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query/script",
        json={
            "execution_id": "bulk-fail-1",
            "database": test_db,
            "sql": (
                "INSERT INTO users (name, age) VALUES ('Charlie', 35);"
                "INSERT INTO users (no_such_column) VALUES (1);"
            ),
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is False
    assert data["statements_executed"] == 1
    assert data["failed_statement_index"] == 1
    assert data["rolled_back"] is True

    r2 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT COUNT(*) FROM users WHERE name = 'Charlie'",
            "database": test_db,
        },
    )
    assert r2.json()["rows"][0][0] == 0


async def test_script_query_delete_only(client, session_id, test_db):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query/script",
        json={
            "execution_id": "bulk-delete-only-1",
            "database": test_db,
            "sql": "DELETE FROM users WHERE name = 'Bob';DELETE FROM users WHERE name = 'Alice';",
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is True
    assert data["statements_executed"] == 2
    assert data["affected_rows"] == 2

    r2 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT COUNT(*) FROM users",
            "database": test_db,
        },
    )
    assert r2.json()["rows"][0][0] == 0


async def test_sequential_script_keeps_session_settings_for_all_statements(
    client, session_id, test_db
):
    for sql in (
        "CREATE TABLE seq_parent (id INT PRIMARY KEY) ENGINE=InnoDB",
        "CREATE TABLE seq_child (id INT PRIMARY KEY, parent_id INT, "
        "CONSTRAINT fk_seq_child_parent FOREIGN KEY (parent_id) "
        "REFERENCES seq_parent(id)) ENGINE=InnoDB",
    ):
        created = await client.post(
            f"/api/v1/sessions/{session_id}/query",
            json={"sql": sql, "database": test_db},
        )
        assert created.json()["error"] is None

    result = await client.post(
        f"/api/v1/sessions/{session_id}/query/script/sequential",
        json={
            "execution_id": "sequence-fk-checks-1",
            "database": test_db,
            "sql": (
                "SET FOREIGN_KEY_CHECKS=0;"
                "SET SESSION unique_checks=0;"
                "SET @bulk_session_value=42;"
                "SELECT @bulk_session_value AS value;"
                "INSERT INTO seq_child (id, parent_id) VALUES (1, 999);"
                "SET SESSION unique_checks=1;"
                "SET FOREIGN_KEY_CHECKS=1;"
            ),
        },
    )
    assert result.status_code == 200
    data = result.json()
    assert data["ok"] is True
    assert data["statements_executed"] == 7
    assert any(item["result"]["rows"] == [[42]] for item in data["result_sets"])

    session_value = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={"sql": "SELECT @bulk_session_value AS value", "database": test_db},
    )
    assert session_value.json()["rows"] == [[None]]

    child_rows = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={"sql": "SELECT * FROM seq_child", "database": test_db},
    )
    assert child_rows.json()["rows"] == [[1, 999]]

    rejected = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "INSERT INTO seq_child (id, parent_id) VALUES (2, 999)",
            "database": test_db,
        },
    )
    assert rejected.json()["error"] is not None


async def test_sequential_script_creates_and_calls_delimited_procedure(
    client, session_id, test_db
):
    result = await client.post(
        f"/api/v1/sessions/{session_id}/query/script/sequential",
        json={
            "execution_id": "sequence-procedure-1",
            "database": test_db,
            "sql": (
                "DELIMITER $$\n"
                "CREATE PROCEDURE seq_result_proc()\n"
                "BEGIN\n"
                "  SELECT 'from procedure' AS message;\n"
                "  SELECT 2 AS sequence_number;\n"
                "END$$\n"
                "DELIMITER ;\n"
                "CALL seq_result_proc();"
            ),
        },
    )
    assert result.status_code == 200
    data = result.json()
    assert data["ok"] is True
    assert data["statement_count"] == 2
    call_results = [
        result_set
        for result_set in data["result_sets"]
        if result_set["statement_index"] == 1
    ]
    assert [result_set["result_set_index"] for result_set in call_results] == [0, 1]
    assert [result_set["result"]["rows"] for result_set in call_results] == [
        [["from procedure"]],
        [[2]],
    ]


async def test_sequential_script_reports_partial_effects_on_failure(
    client, session_id, test_db
):
    created = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "CREATE TABLE seq_partial (id INT PRIMARY KEY) ENGINE=InnoDB",
            "database": test_db,
        },
    )
    assert created.status_code == 200, created.text
    assert created.json()["error"] is None, created.text

    result = await client.post(
        f"/api/v1/sessions/{session_id}/query/script/sequential",
        json={
            "execution_id": "sequence-partial-1",
            "database": test_db,
            "sql": (
                "INSERT INTO seq_partial (id) VALUES (1);"
                "INSERT INTO seq_partial (no_such_column) VALUES (2);"
                "INSERT INTO seq_partial (id) VALUES (3);"
            ),
        },
    )
    assert result.status_code == 200, result.text
    data = result.json()
    assert data["ok"] is False
    assert data["statements_executed"] == 1
    assert data["failed_statement_index"] == 1
    assert any(item["result"]["error"] for item in data["result_sets"])

    rows = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={"sql": "SELECT id FROM seq_partial", "database": test_db},
    )
    assert rows.json()["rows"] == [[1]]


async def test_sequential_call_limits_and_drains_every_result_set(
    client, session_id, test_db, monkeypatch
):
    from lagun.api import query as query_api

    monkeypatch.setattr(query_api, "_QUERY_MAX_RESULT_ROWS", 3)
    response = await client.post(
        f"/api/v1/sessions/{session_id}/query/script/sequential",
        json={
            "execution_id": "bounded-procedure",
            "database": test_db,
            "limit": 2,
            "sql": (
                "DELIMITER $$\n"
                "CREATE PROCEDURE bounded_proc(OUT answer INT) BEGIN "
                "SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3; "
                "SELECT 4 AS n UNION ALL SELECT 5; SET answer=42; END$$\n"
                "DELIMITER ;\n"
                "CALL bounded_proc(@answer); SELECT @answer;"
            ),
        },
    )
    data = response.json()
    assert data["ok"] is True, data
    row_results = [
        item["result"] for item in data["result_sets"] if item["result"]["columns"]
    ]
    assert [result["rows"] for result in row_results] == [[[1], [2]], [[4]], []]
    assert all(result["truncated"] for result in row_results)
    assert data["statements_executed"] == 3


async def test_sequential_call_out_parameters_survive_until_following_select(
    client, session_id, test_db
):
    response = await client.post(
        f"/api/v1/sessions/{session_id}/query/script/sequential",
        json={
            "execution_id": "procedure-out",
            "database": test_db,
            "sql": (
                "CREATE PROCEDURE answer_proc(OUT answer INT) SET answer=42;"
                "CALL answer_proc(@answer); SELECT @answer;"
            ),
        },
    )
    data = response.json()
    assert data["ok"] is True, data
    assert data["result_sets"][-1]["result"]["rows"] == [[42]]


async def test_sequential_timeout_stops_before_following_write(
    client, session_id, test_db, monkeypatch
):
    from lagun.api import query as query_api

    monkeypatch.setattr(query_api, "_BULK_MAX_RUNTIME_SECONDS", 0.1)
    response = await asyncio.wait_for(
        client.post(
            f"/api/v1/sessions/{session_id}/query/script/sequential",
            json={
                "execution_id": "sleep-timeout",
                "database": test_db,
                "sql": "SELECT SLEEP(10); INSERT INTO users(name) VALUES ('should not run');",
            },
        ),
        2,
    )
    data = response.json()
    assert data["ok"] is False
    assert data["statements_executed"] == 0
    assert "execution limit" in data["error"]
    rows = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={"database": test_db, "sql": "SELECT name FROM users ORDER BY id"},
    )
    assert rows.json()["rows"] == [["Alice"], ["Bob"]]


async def test_running_sequential_cancellation_skips_following_writes(
    client, session_id, test_db, mysql_server
):
    import aiomysql
    from lagun.api import query as query_api

    running = asyncio.create_task(
        client.post(
            f"/api/v1/sessions/{session_id}/query/script/sequential",
            json={
                "execution_id": "running-sequence-cancel",
                "database": test_db,
                "sql": "SELECT SLEEP(10); INSERT INTO users(name) VALUES ('should not run');",
            },
        )
    )
    conn = await aiomysql.connect(
        host=mysql_server.host,
        port=mysql_server.port,
        user=mysql_server.admin_user,
        password=mysql_server.admin_password,
        autocommit=True,
    )
    try:
        async with asyncio.timeout(5):
            while True:
                async with conn.cursor() as cur:
                    await cur.execute("SHOW FULL PROCESSLIST")
                    thread_id = query_api._active_script_queries.get(
                        session_id, {}
                    ).get("running-sequence-cancel")
                    if any(
                        row[0] == thread_id
                        and row[7]
                        and row[7].startswith("SELECT SLEEP(10)")
                        for row in await cur.fetchall()
                    ):
                        break
                await asyncio.sleep(0.01)
        cancelled = await client.delete(
            f"/api/v1/sessions/{session_id}/query/script/running-sequence-cancel"
        )
        assert cancelled.json()["ok"] is True, cancelled.text
        response = await asyncio.wait_for(running, 2)
        assert response.json()["ok"] is False
        assert "cancelled" in response.json()["error"].lower()
        assert response.json()["statements_executed"] == 0
        async with conn.cursor() as cur:
            await cur.execute(f"SELECT name FROM `{test_db}`.users ORDER BY id")
            assert await cur.fetchall() == (("Alice",), ("Bob",))
    finally:
        conn.close()
        if not running.done():
            running.cancel()
            await asyncio.gather(running, return_exceptions=True)


async def test_script_query_validate_rejects_update_without_where(
    client, session_id, test_db
):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query/script/validate",
        json={
            "execution_id": "bulk-bad-1",
            "database": test_db,
            "sql": "UPDATE users SET age = 99;",
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is False
    assert data["rejected_statement_index"] == 0
    assert data["error"]["code"] == "MISSING_WHERE"


async def test_script_query_rejects_nontransactional_table(client, session_id, test_db):
    await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "CREATE TABLE myisam_bulk (id INT PRIMARY KEY, name VARCHAR(20)) ENGINE=MyISAM",
            "database": test_db,
        },
    )

    r = await client.post(
        f"/api/v1/sessions/{session_id}/query/script/validate",
        json={
            "execution_id": "bulk-myisam-1",
            "database": test_db,
            "sql": "INSERT INTO myisam_bulk (id, name) VALUES (1, 'unsafe');",
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is False
    assert data["rejected_statement_index"] == 0
    assert data["error"]["code"] == "NONTRANSACTIONAL_TABLE"


async def test_invalid_sql_returns_error_field(client, session_id, test_db):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT * FROM nonexistent_table_xyz",
            "database": test_db,
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["error"] is not None


async def test_query_deadline_closes_slow_connection(
    client, session_id, test_db, monkeypatch
):
    import lagun.api.query as query_module

    monkeypatch.setattr(query_module, "_QUERY_MAX_RUNTIME_SECONDS", 0.1)
    timed_out = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={"sql": "SELECT SLEEP(1)", "database": test_db},
    )
    assert timed_out.status_code == 200
    assert "0.1-second execution limit" in timed_out.json()["error"]

    recovered = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={"sql": "SELECT 1", "database": test_db},
    )
    assert recovered.status_code == 200
    assert recovered.json()["rows"] == [[1]]


async def test_query_capacity_timeout_returns_retryable_503(
    client, session_id, monkeypatch
):
    import lagun.api.query as query_module
    from lagun.db.pool import DatabaseCapacityError

    async def saturated_pool(_session_id):
        raise DatabaseCapacityError("Database is busy.")

    monkeypatch.setattr(query_module, "get_pool", saturated_pool)
    response = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={"sql": "SELECT 1"},
    )
    assert response.status_code == 503
    assert response.headers["retry-after"] == "1"
    assert response.json()["detail"] == "Database is busy."


async def test_query_nonexistent_session(client):
    r = await client.post(
        "/api/v1/sessions/does-not-exist/query", json={"sql": "SELECT 1"}
    )
    assert r.status_code == 404


async def test_cell_update(client, session_id, test_db):
    # First, get the id of Alice
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT id FROM users WHERE name = 'Alice'",
            "database": test_db,
        },
    )
    alice_id = r.json()["rows"][0][0]

    r2 = await client.post(
        f"/api/v1/sessions/{session_id}/cell-update",
        json={
            "database": test_db,
            "table": "users",
            "column": "age",
            "new_value": 31,
            "primary_key": {"id": alice_id},
        },
    )
    assert r2.status_code == 200
    data = r2.json()
    assert data["ok"] is True
    assert data["affected_rows"] == 1

    # Verify the change persisted
    r3 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": f"SELECT age FROM users WHERE id = {alice_id}",
            "database": test_db,
        },
    )
    assert r3.json()["rows"][0][0] == 31


async def test_row_insert(client, session_id, test_db):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/row-insert",
        json={
            "database": test_db,
            "table": "users",
            "values": {"name": "Dave", "age": 40},
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is True
    assert data["insert_id"] is not None
    assert data["affected_rows"] == 1
    assert (
        data["sql_executed"]
        == f"INSERT INTO `{test_db}`.`users` (`name`, `age`) VALUES ('Dave', 40)"
    )

    # Verify row was inserted
    r2 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT COUNT(*) FROM users",
            "database": test_db,
        },
    )
    assert r2.json()["rows"][0][0] == 3


async def test_row_insert_empty_values_uses_defaults(client, session_id, test_db):
    create = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "CREATE TABLE default_only (id INT AUTO_INCREMENT PRIMARY KEY, created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP)",
            "database": test_db,
        },
    )
    assert create.status_code == 200
    assert create.json()["error"] is None

    r = await client.post(
        f"/api/v1/sessions/{session_id}/row-insert",
        json={
            "database": test_db,
            "table": "default_only",
            "values": {},
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is True
    assert data["affected_rows"] == 1
    assert (
        data["sql_executed"] == f"INSERT INTO `{test_db}`.`default_only` () VALUES ()"
    )


async def test_row_insert_error_returns_attempted_sql(client, session_id, test_db):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/row-insert",
        json={
            "database": test_db,
            "table": "users",
            "values": {"age": 41},
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is False
    assert data["error"]
    assert (
        data["sql_executed"] == f"INSERT INTO `{test_db}`.`users` (`age`) VALUES (41)"
    )


async def test_row_update(client, session_id, test_db):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT id FROM users WHERE name = 'Alice'",
            "database": test_db,
        },
    )
    alice_id = r.json()["rows"][0][0]

    r2 = await client.post(
        f"/api/v1/sessions/{session_id}/row-update",
        json={
            "database": test_db,
            "table": "users",
            "primary_key": {"id": alice_id},
            "updates": {"age": 31},
        },
    )
    assert r2.status_code == 200
    data = r2.json()
    assert data["ok"] is True
    assert data["affected_rows"] == 1

    r3 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": f"SELECT age FROM users WHERE id = {alice_id}",
            "database": test_db,
        },
    )
    assert r3.json()["rows"][0][0] == 31


async def test_row_update_display_sql_allows_semicolon_value(
    client, session_id, test_db
):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT id FROM users WHERE name = 'Alice'",
            "database": test_db,
        },
    )
    alice_id = r.json()["rows"][0][0]
    value = "something;something;something:something;"

    r2 = await client.post(
        f"/api/v1/sessions/{session_id}/row-update",
        json={
            "database": test_db,
            "table": "users",
            "primary_key": {"id": alice_id},
            "updates": {"name": value},
        },
    )

    assert r2.status_code == 200
    data = r2.json()
    assert data["ok"] is True
    assert data["affected_rows"] == 1
    assert data["sql_executed"] == (
        f"UPDATE `{test_db}`.`users` SET `name` = '{value}' WHERE `id` = {alice_id}"
    )


async def test_row_update_zero_affected(client, session_id, test_db):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/row-update",
        json={
            "database": test_db,
            "table": "users",
            "primary_key": {"id": 99999},
            "updates": {"age": 31},
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is True
    assert data["affected_rows"] == 0
    assert data["error"] is None


async def test_row_update_pk_column(client, session_id, test_db):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT id FROM users WHERE name = 'Alice'",
            "database": test_db,
        },
    )
    old_id = r.json()["rows"][0][0]
    new_id = old_id + 1000

    r2 = await client.post(
        f"/api/v1/sessions/{session_id}/row-update",
        json={
            "database": test_db,
            "table": "users",
            "primary_key": {"id": old_id},
            "updates": {"id": new_id, "age": 31},
        },
    )
    assert r2.status_code == 200
    data = r2.json()
    assert data["ok"] is True
    assert data["affected_rows"] == 1

    r3 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": f"SELECT age FROM users WHERE id = {new_id}",
            "database": test_db,
        },
    )
    assert r3.json()["rows"][0][0] == 31

    r4 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": f"SELECT COUNT(*) FROM users WHERE id = {old_id}",
            "database": test_db,
        },
    )
    assert r4.json()["rows"][0][0] == 0


async def test_row_delete(client, session_id, test_db):
    # Get ids of both rows
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT id FROM users ORDER BY id",
            "database": test_db,
        },
    )
    ids = [row[0] for row in r.json()["rows"]]

    r2 = await client.request(
        "DELETE",
        f"/api/v1/sessions/{session_id}/rows",
        json={
            "database": test_db,
            "table": "users",
            "primary_keys": [{"id": ids[0]}],
        },
    )
    assert r2.status_code == 200
    data = r2.json()
    assert data["ok"] is True
    assert data["affected_rows"] == 1
    assert (
        data["sql_executed"] == f"DELETE FROM `{test_db}`.`users` WHERE `id` = {ids[0]}"
    )

    # Verify only one row remains
    r3 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT COUNT(*) FROM users",
            "database": test_db,
        },
    )
    assert r3.json()["rows"][0][0] == 1


async def test_row_delete_without_primary_key_uses_all_columns(
    client, session_id, test_db
):
    await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": (
                "CREATE TABLE IF NOT EXISTS no_pk_delete_users ("
                "  name VARCHAR(100),"
                "  email VARCHAR(100),"
                "  age INT"
                ")"
            ),
            "database": test_db,
        },
    )

    await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "INSERT INTO no_pk_delete_users (name, email, age) VALUES ('Alice', NULL, 30), ('Bob', 'b@example.com', 25)",
            "database": test_db,
        },
    )

    r = await client.request(
        "DELETE",
        f"/api/v1/sessions/{session_id}/rows",
        json={
            "database": test_db,
            "table": "no_pk_delete_users",
            "primary_keys": [{"name": "Alice", "email": None, "age": 30}],
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is True
    assert data["affected_rows"] == 1
    assert data["sql_executed"] == (
        f"DELETE FROM `{test_db}`.`no_pk_delete_users` "
        "WHERE `name` = 'Alice' AND `email` IS NULL AND `age` = 30 LIMIT 1"
    )

    r2 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT name FROM no_pk_delete_users ORDER BY name",
            "database": test_db,
        },
    )
    assert r2.json()["rows"] == [["Bob"]]


async def test_row_delete_large_bigint_primary_key_round_trips_as_string(
    client, session_id, test_db
):
    large_id = 9_007_199_254_740_993
    await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": (
                "CREATE TABLE IF NOT EXISTS large_id_users ("
                "  id BIGINT PRIMARY KEY,"
                "  name VARCHAR(100) NOT NULL"
                ")"
            ),
            "database": test_db,
        },
    )

    await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": f"INSERT INTO large_id_users (id, name) VALUES ({large_id}, 'Unsafe')",
            "database": test_db,
        },
    )

    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT id, name FROM large_id_users",
            "database": test_db,
        },
    )
    data = r.json()
    assert data["rows"] == [[str(large_id), "Unsafe"]]

    r2 = await client.request(
        "DELETE",
        f"/api/v1/sessions/{session_id}/rows",
        json={
            "database": test_db,
            "table": "large_id_users",
            "primary_keys": [{"id": str(large_id)}],
        },
    )
    assert r2.status_code == 200
    delete_data = r2.json()
    assert delete_data["ok"] is True
    assert delete_data["affected_rows"] == 1
    assert delete_data["sql_executed"] == (
        f"DELETE FROM `{test_db}`.`large_id_users` WHERE `id` = '{large_id}'"
    )

    r3 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT COUNT(*) FROM large_id_users",
            "database": test_db,
        },
    )
    assert r3.json()["rows"][0][0] == 0


async def test_row_update_many_in_sequence(client, session_id, test_db):
    r = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT id FROM users WHERE name = 'Alice'",
            "database": test_db,
        },
    )
    alice_id = r.json()["rows"][0][0]

    for i in range(10):
        r = await client.post(
            f"/api/v1/sessions/{session_id}/row-update",
            json={
                "database": test_db,
                "table": "users",
                "primary_key": {"id": alice_id},
                "updates": {"age": 100 + i},
            },
        )
        assert r.status_code == 200
        assert r.json()["affected_rows"] == 1

    r = await client.post(
        f"/api/v1/sessions/{session_id}/row-update",
        json={
            "database": test_db,
            "table": "users",
            "primary_key": {"id": alice_id},
            "updates": {"age": 200},
        },
    )
    assert r.status_code == 200
    assert r.json()["affected_rows"] == 1

    r2 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": f"SELECT age FROM users WHERE id = {alice_id}",
            "database": test_db,
        },
    )
    assert r2.json()["rows"][0][0] == 200


async def test_row_update_no_pk_with_null(client, session_id, test_db):
    await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": (
                "CREATE TABLE IF NOT EXISTS no_pk_users ("
                "  name VARCHAR(100),"
                "  email VARCHAR(100),"
                "  age INT"
                ")"
            ),
            "database": test_db,
        },
    )

    await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "INSERT INTO no_pk_users (name, email, age) VALUES ('Alice', NULL, 30)",
            "database": test_db,
        },
    )

    r = await client.post(
        f"/api/v1/sessions/{session_id}/row-update",
        json={
            "database": test_db,
            "table": "no_pk_users",
            "primary_key": {"name": "Alice", "email": None, "age": 30},
            "updates": {"age": 31},
        },
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is True
    assert data["affected_rows"] == 1
    assert data["sql_executed"].endswith(" LIMIT 1")

    r2 = await client.post(
        f"/api/v1/sessions/{session_id}/query",
        json={
            "sql": "SELECT age FROM no_pk_users WHERE name = 'Alice'",
            "database": test_db,
        },
    )
    assert r2.json()["rows"][0][0] == 31


async def test_script_query_kill_returns_error_when_no_active_script(
    client, session_id, test_db
):
    r = await client.delete(
        f"/api/v1/sessions/{session_id}/query/script/nonexistent-id"
    )
    assert r.status_code == 200
    data = r.json()
    assert data["ok"] is False
    assert "No active" in data["error"]


async def test_script_query_concurrent_rejected(client, session_id, test_db):
    import asyncio
    import lagun.api.query as qmod

    original = qmod._BULK_MAX_RUNTIME_SECONDS
    qmod._BULK_MAX_RUNTIME_SECONDS = 9999
    try:

        async def run_first():
            return await client.post(
                f"/api/v1/sessions/{session_id}/query/script",
                json={
                    "execution_id": "bulk-concurrent-1",
                    "database": test_db,
                    "sql": ";".join(
                        f"INSERT INTO users (name, age) VALUES ('conc-{i}', {i})"
                        for i in range(2999)
                    ),
                },
            )

        async def run_second():
            return await client.post(
                f"/api/v1/sessions/{session_id}/query/script",
                json={
                    "execution_id": "bulk-concurrent-2",
                    "database": test_db,
                    "sql": "INSERT INTO users (name, age) VALUES ('never', 0);",
                },
            )

        r1, r2 = await asyncio.gather(run_first(), run_second())
        results = sorted([r1.json(), r2.json()], key=lambda d: d["execution_id"])
        ok_results = [d for d in results if d["ok"]]
        rejected = [d for d in results if not d["ok"]]
        assert len(ok_results) >= 1
        if rejected:
            assert rejected[0]["error"]["code"] == "BULK_ALREADY_RUNNING"
    finally:
        qmod._BULK_MAX_RUNTIME_SECONDS = original


async def test_script_query_max_runtime_exceeded(client, session_id, test_db):
    import lagun.api.query as qmod

    original = qmod._BULK_MAX_RUNTIME_SECONDS
    qmod._BULK_MAX_RUNTIME_SECONDS = 0
    try:
        r = await client.post(
            f"/api/v1/sessions/{session_id}/query/script",
            json={
                "execution_id": "bulk-timeout-1",
                "database": test_db,
                "sql": "INSERT INTO users (name, age) VALUES ('will-timeout', 1);",
            },
        )
        assert r.status_code == 200
        data = r.json()
        assert data["ok"] is False
        assert data["error"]["code"] == "MAX_RUNTIME_EXCEEDED"
    finally:
        qmod._BULK_MAX_RUNTIME_SECONDS = original
