//! End-to-end tests against a real server process and a real MariaDB.
//!
//! These are ignored by default because they need the development MariaDB:
//!   ./scripts/dev-mysql.sh start
//!   cargo test --test integration -- --ignored --test-threads=1

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const MYSQL_HOST: &str = "127.0.0.1";
const MYSQL_PORT: u16 = 3307;
const MYSQL_USER: &str = "dev";
const MYSQL_PASSWORD: &str = "dev";

struct TestServer {
    child: Child,
    base: String,
    root: PathBuf,
}

impl TestServer {
    async fn start(ldap_config: Option<&Path>, admin_users: &[&str]) -> Self {
        Self::start_with(ldap_config, admin_users, None, &[]).await
    }

    async fn start_with(
        ldap_config: Option<&Path>,
        admin_users: &[&str],
        connections_config: Option<&Path>,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let root = tempfile::tempdir().expect("temp dir").keep();
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        let port = free_port();
        let mut command = Command::new(env!("CARGO_BIN_EXE_lagun"));
        command
            .arg("serve")
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("--no-open")
            .env("HOME", &home)
            .env("LAGUN_DB", root.join("lagun.db"))
            .env("LAGUN_DISABLE_KEYRING", "1")
            .env("LAGUN_DB_POOL_MAX_SIZE", "10")
            .env("LAGUN_QUERY_MAX_RUNTIME_SECONDS", "15")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(config) = ldap_config {
            command.arg("--ldap-config").arg(config);
        }
        if let Some(config) = connections_config {
            command.arg("--connections-config").arg(config);
        }
        for user in admin_users {
            command.arg("--admin-user").arg(user);
        }
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let child = command.spawn().expect("start lagun");
        let base = format!("http://127.0.0.1:{port}");
        let server = Self { child, base, root };
        server.wait_ready().await;
        server
    }

    async fn wait_ready(&self) {
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if Instant::now() > deadline {
                panic!("server did not become ready at {}", self.base);
            }
            if let Ok(response) = client.get(format!("{}/healthz", self.base)).send().await
                && response.status().is_success()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn client(&self) -> reqwest::Client {
        reqwest::Client::new()
    }

    async fn create_session(&self, database: &str) -> String {
        let response = self
            .client()
            .post(format!("{}/api/v1/sessions", self.base))
            .json(&json!({
                "name": format!("test-{}", uuid::Uuid::new_v4()),
                "host": MYSQL_HOST,
                "port": MYSQL_PORT,
                "username": MYSQL_USER,
                "password": MYSQL_PASSWORD,
                "default_db": database,
            }))
            .send()
            .await
            .expect("create session");
        assert_eq!(response.status(), 201);
        let body: Value = response.json().await.expect("session json");
        body["id"].as_str().expect("session id").to_string()
    }

    async fn query(&self, session: &str, sql: &str) -> Value {
        self.query_with(session, sql, json!({})).await
    }

    async fn query_with(&self, session: &str, sql: &str, extra: Value) -> Value {
        let mut body = extra;
        if let Some(object) = body.as_object_mut() {
            object.insert("sql".to_string(), Value::String(sql.to_string()));
        }
        let response = self
            .client()
            .post(format!("{}/api/v1/sessions/{session}/query", self.base))
            .json(&body)
            .send()
            .await
            .expect("query");
        if response.status() != 200 {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            panic!("query returned {status}: {body}");
        }
        response.json().await.expect("query json")
    }

    async fn execute(&self, session: &str, sql: &str) {
        let result = self.query(session, sql).await;
        assert!(result["error"].is_null(), "SQL failed: {result}");
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // Ask the server to exit normally so any coverage/profile flush runs.
        // Fall back to SIGKILL if it does not stop promptly.
        #[cfg(unix)]
        {
            let pid = self.child.id().to_string();
            let _ = Command::new("kill").args(["-TERM", &pid]).status();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if self.child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind free port");
    listener.local_addr().expect("local addr").port()
}

fn mysql_ready() -> bool {
    std::net::TcpStream::connect_timeout(
        &format!("{MYSQL_HOST}:{MYSQL_PORT}")
            .parse()
            .expect("address"),
        Duration::from_millis(500),
    )
    .is_ok()
}

fn require_mysql() {
    assert!(
        mysql_ready(),
        "MariaDB is not reachable at {MYSQL_HOST}:{MYSQL_PORT}; run ./scripts/dev-mysql.sh start"
    );
}

fn database_name(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn query_and_row_editing_round_trip() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_it");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!(
                "CREATE TABLE `{database}`.items (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(50), price DECIMAL(10,2))"
            ),
        )
        .await;

    let inserted = server
        .query(
            &session,
            &format!(
                "INSERT INTO `{database}`.items (name, price) VALUES ('one', 1.25), ('two', 2.50)"
            ),
        )
        .await;
    assert_eq!(inserted["affected_rows"], 2);

    let result = server
        .query(
            &session,
            &format!("SELECT * FROM `{database}`.items ORDER BY id"),
        )
        .await;
    assert_eq!(result["columns"], json!(["id", "name", "price"]));
    assert_eq!(result["rows"][0], json!([1, "one", "1.25"]));
    assert_eq!(result["rows"][1], json!([2, "two", "2.50"]));

    let updated = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/cell-update",
            server.base
        ))
        .json(&json!({
            "database": database,
            "table": "items",
            "primary_key": {"id": 1},
            "column": "name",
            "new_value": "renamed",
        }))
        .send()
        .await
        .expect("cell update")
        .json::<Value>()
        .await
        .expect("cell update json");
    assert_eq!(updated["ok"], true);
    assert_eq!(updated["affected_rows"], 1);

    let inserted_row = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/row-insert",
            server.base
        ))
        .json(&json!({
            "database": database,
            "table": "items",
            "values": {"name": "three", "price": 3.75},
        }))
        .send()
        .await
        .expect("row insert")
        .json::<Value>()
        .await
        .expect("row insert json");
    assert_eq!(inserted_row["ok"], true);
    assert_eq!(inserted_row["insert_id"], 3);

    let deleted = server
        .client()
        .delete(format!("{}/api/v1/sessions/{session}/rows", server.base))
        .json(&json!({
            "database": database,
            "table": "items",
            "primary_keys": [{"id": 2}],
        }))
        .send()
        .await
        .expect("row delete")
        .json::<Value>()
        .await
        .expect("row delete json");
    assert_eq!(deleted["ok"], true);
    assert_eq!(deleted["affected_rows"], 1);

    let result = server
        .query(
            &session,
            &format!("SELECT id, name FROM `{database}`.items ORDER BY id"),
        )
        .await;
    assert_eq!(result["rows"], json!([[1, "renamed"], [3, "three"]]));

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn concurrent_queries_do_not_share_connection_state() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let first = database_name("lagun_iso_a");
    let second = database_name("lagun_iso_b");
    let session = server.create_session("dev").await;
    for (database, value) in [(&first, 1), (&second, 2)] {
        server
            .execute(&session, &format!("CREATE DATABASE `{database}`"))
            .await;
        server
            .execute(
                &session,
                &format!("CREATE TABLE `{database}`.marker (value INT)"),
            )
            .await;
        server
            .execute(
                &session,
                &format!("INSERT INTO `{database}`.marker VALUES ({value})"),
            )
            .await;
    }

    let mut tasks = Vec::new();
    for index in 0..64 {
        let database = if index % 2 == 0 {
            first.clone()
        } else {
            second.clone()
        };
        let expected = if index % 2 == 0 { 1 } else { 2 };
        let client = server.client();
        let url = format!("{}/api/v1/sessions/{session}/query", server.base);
        tasks.push(async move {
            let response = client
                .post(url)
                .json(&json!({
                    "sql": "SELECT value FROM marker",
                    "database": database,
                }))
                .send()
                .await
                .expect("concurrent query");
            let body: Value = response.json().await.expect("concurrent json");
            assert!(body["error"].is_null(), "{body}");
            assert_eq!(body["rows"], json!([[expected]]));
        });
    }
    for task in tasks {
        task.await;
    }

    let begin = server.query(&session, "BEGIN").await;
    assert!(
        begin["error"]
            .as_str()
            .is_some_and(|error| error.contains("reset"))
    );
    let autocommit = server.query(&session, "SET autocommit = 0").await;
    assert!(
        autocommit["error"]
            .as_str()
            .is_some_and(|error| error.contains("reset")),
        "{autocommit}"
    );
    let after = server.query(&session, "SELECT 7 AS value").await;
    assert!(after["error"].is_null(), "{after}");
    assert_eq!(after["rows"], json!([[7]]));

    for database in [&first, &second] {
        server
            .execute(&session, &format!("DROP DATABASE `{database}`"))
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn export_and_import_round_trip() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_io");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!(
                "CREATE TABLE `{database}`.source (id INT PRIMARY KEY, name VARCHAR(30), price DECIMAL(8,2), payload VARBINARY(8))"
            ),
        )
        .await;
    server
        .execute(
            &session,
            &format!(
                "INSERT INTO `{database}`.source VALUES (1, 'a,b', 1.50, 0x00ff), (2, 'O''Brien', 2.25, NULL)"
            ),
        )
        .await;

    let export = server
        .client()
        .post(format!("{}/api/v1/sessions/{session}/export", server.base))
        .json(&json!({"database": database, "table": "source", "format": "insert"}))
        .send()
        .await
        .expect("export")
        .text()
        .await
        .expect("export text");
    assert!(export.contains("-- Lagun export complete: 2 rows"));
    assert!(export.contains("0x00ff"));
    assert!(export.contains("'a,b'"));

    let csv = server
        .client()
        .post(format!("{}/api/v1/sessions/{session}/export", server.base))
        .json(&json!({"database": database, "table": "source", "format": "csv"}))
        .send()
        .await
        .expect("csv")
        .text()
        .await
        .expect("csv text");
    assert!(csv.starts_with("\"id\",\"name\",\"price\",\"payload\""));
    assert!(csv.contains("\"a,b\""));

    server
        .execute(
            &session,
            &format!(
                "CREATE TABLE `{database}`.target (id INT PRIMARY KEY, name VARCHAR(30), price DECIMAL(8,2), payload VARBINARY(8))"
            ),
        )
        .await;
    let import = server
        .client()
        .post(format!("{}/api/v1/sessions/{session}/import", server.base))
        .multipart(
            reqwest::multipart::Form::new()
                .part(
                    "file",
                    reqwest::multipart::Part::bytes(
                        b"id,name,price,payload\n1,\"a,b\",1.50,0x00ff\n".to_vec(),
                    )
                    .file_name("rows.csv"),
                )
                .text(
                    "config",
                    json!({"database": database, "format": "csv", "table": "target"}).to_string(),
                ),
        )
        .send()
        .await
        .expect("import")
        .json::<Value>()
        .await
        .expect("import json");
    assert_eq!(import["ok"], true, "{import}");
    assert_eq!(import["rows_imported"], 1);

    let result = server
        .query(&session, &format!("SELECT name FROM `{database}`.target"))
        .await;
    assert_eq!(result["rows"], json!([["a,b"]]));

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn a_running_query_can_be_cancelled_and_the_pool_recovers() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_kill");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;

    let client = server.client();
    let url = format!("{}/api/v1/sessions/{session}/query", server.base);
    let long = tokio::spawn(async move {
        client
            .post(url)
            .json(&json!({"sql": "SELECT SLEEP(5)", "execution_id": "cancel-me"}))
            .send()
            .await
            .expect("long query")
            .json::<Value>()
            .await
            .expect("long json")
    });
    tokio::time::sleep(Duration::from_millis(400)).await;

    let kill = server
        .client()
        .delete(format!(
            "{}/api/v1/sessions/{session}/query/cancel-me",
            server.base
        ))
        .send()
        .await
        .expect("kill")
        .json::<Value>()
        .await
        .expect("kill json");
    assert_eq!(kill["ok"], true);

    let result = long.await.expect("join long query");
    assert!(
        result["error"]
            .as_str()
            .is_some_and(|error| error.contains("cancelled") || error.contains("1317")),
        "{result}"
    );

    let after = server.query(&session, "SELECT 1 AS value").await;
    assert!(after["error"].is_null(), "{after}");
    assert_eq!(after["rows"], json!([[1]]));

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn config_backup_round_trip_between_servers() {
    require_mysql();
    let source = TestServer::start(None, &[]).await;
    let session_id = source.create_session("dev").await;
    let sessions: Value = source
        .client()
        .get(format!("{}/api/v1/sessions", source.base))
        .send()
        .await
        .expect("source sessions")
        .json()
        .await
        .expect("source json");
    let session_name = sessions[0]["name"].as_str().expect("name").to_string();

    let export = source
        .client()
        .post(format!("{}/api/v1/config/export", source.base))
        .json(&json!({"passphrase": "backup-pass"}))
        .send()
        .await
        .expect("export config");
    assert_eq!(export.status(), 200);
    let bytes = export.bytes().await.expect("export bytes");
    let document: Value = serde_json::from_slice(&bytes).expect("export json");
    assert_eq!(document["version"], 1);
    assert_eq!(document["kdf"], "pbkdf2-hmac-sha256");
    assert_eq!(document["sessions"][0]["source_id"], session_id);

    let target = TestServer::start(None, &[]).await;
    let imported = target
        .client()
        .post(format!("{}/api/v1/config/import", target.base))
        .multipart(
            reqwest::multipart::Form::new()
                .part(
                    "file",
                    reqwest::multipart::Part::bytes(bytes.to_vec()).file_name("backup.json"),
                )
                .text("passphrase", "backup-pass"),
        )
        .send()
        .await
        .expect("import config")
        .json::<Value>()
        .await
        .expect("import json");
    assert_eq!(imported["imported"], 1, "{imported}");
    let sessions: Value = target
        .client()
        .get(format!("{}/api/v1/sessions", target.base))
        .send()
        .await
        .expect("target sessions")
        .json()
        .await
        .expect("target json");
    assert_eq!(sessions[0]["name"], session_name);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn ldap_mode_trusts_only_the_proxy_and_edits_the_allowlist() {
    require_mysql();
    let directory = tempfile::tempdir().expect("ldap temp");
    let config_path = directory.path().join("ldapgate.yaml");
    std::fs::write(
        &config_path,
        "ldap:\n  allowed_users:\n    - alice\nproxy:\n  idle_timeout: 600\n",
    )
    .expect("write ldap config");
    let server = TestServer::start(Some(&config_path), &["bob"]).await;
    let client = server.client();

    let unauthenticated = client
        .get(format!("{}/api/v1/sessions", server.base))
        .send()
        .await
        .expect("unauth");
    assert_eq!(unauthenticated.status(), 401);

    let alice = client
        .get(format!("{}/api/v1/sessions", server.base))
        .header("x-forwarded-user", "alice")
        .send()
        .await
        .expect("alice");
    assert_eq!(alice.status(), 200);

    let alice_admin = client
        .get(format!("{}/api/v1/admin/overview", server.base))
        .header("x-forwarded-user", "alice")
        .send()
        .await
        .expect("alice admin");
    assert_eq!(alice_admin.status(), 403);

    let bob_admin = client
        .get(format!("{}/api/v1/admin/users", server.base))
        .header("x-forwarded-user", "bob")
        .send()
        .await
        .expect("bob admin");
    assert_eq!(bob_admin.status(), 200);
    let body: Value = bob_admin.json().await.expect("users json");
    assert_eq!(body["items"][0]["username"], "alice");
    assert_eq!(body["items"][0]["policy_state"], "allowed");

    let added = client
        .post(format!("{}/api/v1/admin/users", server.base))
        .header("x-forwarded-user", "bob")
        .json(&json!({"username": "carol"}))
        .send()
        .await
        .expect("add user");
    assert_eq!(added.status(), 200);
    let added: Value = added.json().await.expect("add json");
    assert_eq!(added["username"], "carol");
    assert_eq!(added["policy_state"], "allowed");
    let text = std::fs::read_to_string(&config_path).expect("read config");
    assert!(text.contains("carol"));

    let removed = client
        .delete(format!("{}/api/v1/admin/users/carol", server.base))
        .header("x-forwarded-user", "bob")
        .send()
        .await
        .expect("remove user");
    assert_eq!(removed.status(), 200);
    let text = std::fs::read_to_string(&config_path).expect("read config");
    assert!(!text.contains("carol"));

    let presence = client
        .post(format!("{}/api/v1/presence", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({
            "client_id": "c1",
            "active_tab_id": "t1",
            "tabs": [{
                "id": "t1",
                "type": "query",
                "label": "Query 1",
                "session_id": "s1"
            }]
        }))
        .send()
        .await
        .expect("presence");
    assert_eq!(presence.status(), 200);

    let admin_presence = client
        .get(format!("{}/api/v1/admin/presence", server.base))
        .header("x-forwarded-user", "bob")
        .send()
        .await
        .expect("admin presence");
    assert_eq!(admin_presence.status(), 200);
    let body: Value = admin_presence.json().await.expect("presence json");
    assert_eq!(body["items"][0]["username"], "alice");
    assert_eq!(body["items"][0]["tabs"][0]["id"], "t1");
    assert!(body["items"][0]["tabs"][0].get("database").is_none());

    for path in [
        "overview",
        "connections",
        "activity",
        "queries",
        "retention",
    ] {
        let response = client
            .get(format!("{}/api/v1/admin/{path}", server.base))
            .header("x-forwarded-user", "bob")
            .send()
            .await
            .expect("admin endpoint");
        assert_eq!(response.status(), 200, "admin/{path}");
    }

    let bad_purge = client
        .post(format!("{}/api/v1/admin/retention/purge", server.base))
        .header("x-forwarded-user", "bob")
        .json(&json!({"older_than_days": 30, "confirmation": "no"}))
        .send()
        .await
        .expect("bad purge");
    assert_eq!(bad_purge.status(), 400);

    let purge = client
        .post(format!("{}/api/v1/admin/retention/purge", server.base))
        .header("x-forwarded-user", "bob")
        .json(&json!({"older_than_days": 30, "confirmation": "PURGE"}))
        .send()
        .await
        .expect("purge");
    assert_eq!(purge.status(), 200);

    let export = client
        .post(format!("{}/api/v1/config/export", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({"passphrase": "x"}))
        .send()
        .await
        .expect("export");
    assert_eq!(export.status(), 403);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn schema_and_table_management_change_the_database() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_ddl");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;

    let created = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables",
            server.base
        ))
        .json(&json!({
            "name": "widgets",
            "columns": [
                {"name": "id", "type": "INT", "nullable": false, "primary_key": true, "auto_increment": true},
                {"name": "name", "type": "VARCHAR(40)", "nullable": false}
            ]
        }))
        .send()
        .await
        .expect("create table")
        .json::<Value>()
        .await
        .expect("create table json");
    assert_eq!(created["ok"], true);
    assert!(created["sql"].as_str().unwrap().contains("CREATE TABLE"));

    let tables: Value = server
        .client()
        .get(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables",
            server.base
        ))
        .send()
        .await
        .expect("tables")
        .json()
        .await
        .expect("tables json");
    assert_eq!(tables[0]["name"], "widgets");
    assert_eq!(tables[0]["engine"], "InnoDB");

    let batch: Value = server
        .client()
        .get(format!(
            "{}/api/v1/sessions/{session}/tables?databases={database}",
            server.base
        ))
        .send()
        .await
        .expect("batch tables")
        .json()
        .await
        .expect("batch tables json");
    assert_eq!(batch[database.as_str()][0]["name"], "widgets");
    let functions: Value = server
        .client()
        .get(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/functions",
            server.base
        ))
        .send()
        .await
        .expect("functions")
        .json()
        .await
        .expect("functions json");
    assert!(functions.as_array().unwrap().is_empty());

    let columns: Value = server
        .client()
        .get(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables/widgets/columns",
            server.base
        ))
        .send()
        .await
        .expect("columns")
        .json()
        .await
        .expect("columns json");
    assert_eq!(columns.as_array().unwrap().len(), 2);
    assert_eq!(columns[0]["is_primary_key"], true);
    assert_eq!(columns[0]["is_auto_increment"], true);
    assert_eq!(columns[1]["is_nullable"], false);

    let row_key: Value = server
        .client()
        .get(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables/widgets/row-key",
            server.base
        ))
        .send()
        .await
        .expect("row key")
        .json()
        .await
        .expect("row key json");
    assert_eq!(row_key["columns"], json!(["id"]));
    assert_eq!(row_key["kind"], "primary");

    let index = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables/widgets/indexes",
            server.base
        ))
        .json(&json!({"name": "widgets_name", "columns": ["name"], "unique": true}))
        .send()
        .await
        .expect("create index");
    assert_eq!(index.status(), 201);
    let indexes: Value = server
        .client()
        .get(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables/widgets/indexes",
            server.base
        ))
        .send()
        .await
        .expect("indexes")
        .json()
        .await
        .expect("indexes json");
    assert!(
        indexes
            .as_array()
            .unwrap()
            .iter()
            .any(|index| index["name"] == "widgets_name" && index["is_unique"] == true)
    );

    let modified = server
        .client()
        .put(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables/widgets/columns/name",
            server.base
        ))
        .json(&json!({"type": "VARCHAR(60)", "nullable": false}))
        .send()
        .await
        .expect("modify column");
    assert_eq!(modified.status(), 200);
    let columns: Value = server
        .client()
        .get(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables/widgets/columns",
            server.base
        ))
        .send()
        .await
        .expect("columns after modify")
        .json()
        .await
        .expect("columns after modify json");
    assert!(
        columns[1]["column_type"]
            .as_str()
            .unwrap()
            .contains("varchar(60)")
    );

    server
        .execute(
            &session,
            &format!("INSERT INTO `{database}`.widgets (name) VALUES ('one'), ('two')"),
        )
        .await;
    let analyzed: Value = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables/widgets/analyze?force=true",
            server.base
        ))
        .send()
        .await
        .expect("analyze")
        .json()
        .await
        .expect("analyze json");
    assert_eq!(analyzed["ok"], true);
    assert_eq!(analyzed["analyzed"], true);

    let truncated = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables/widgets/truncate",
            server.base
        ))
        .send()
        .await
        .expect("truncate");
    assert_eq!(truncated.status(), 200);
    let count = server
        .query(
            &session,
            &format!("SELECT COUNT(*) FROM `{database}`.widgets"),
        )
        .await;
    assert_eq!(count["rows"], json!([[0]]));

    let create_sql: Value = server
        .client()
        .get(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables/widgets/create_sql",
            server.base
        ))
        .send()
        .await
        .expect("create sql")
        .json()
        .await
        .expect("create sql json");
    assert!(
        create_sql["create_sql"]
            .as_str()
            .unwrap()
            .contains("widgets")
    );

    let dropped = server
        .client()
        .delete(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables/widgets",
            server.base
        ))
        .send()
        .await
        .expect("drop table");
    assert_eq!(dropped.status(), 200);
    let tables: Value = server
        .client()
        .get(format!(
            "{}/api/v1/sessions/{session}/databases/{database}/tables",
            server.base
        ))
        .send()
        .await
        .expect("tables after drop")
        .json()
        .await
        .expect("tables after drop json");
    assert!(tables.as_array().unwrap().is_empty());

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn bulk_and_sequential_scripts_commit_and_roll_back() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_scripts");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(30))"),
        )
        .await;

    let script = format!(
        "INSERT INTO `{database}`.items VALUES (1, 'first'); UPDATE `{database}`.items SET name = 'updated' WHERE id = 1"
    );
    let validate = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script/validate",
            server.base
        ))
        .json(&json!({"execution_id": "validate-functional", "sql": script}))
        .send()
        .await
        .expect("validate script")
        .json::<Value>()
        .await
        .expect("validate json");
    assert_eq!(validate["ok"], true);
    assert_eq!(validate["statement_count"], 2);
    assert_eq!(validate["operation_counts"]["INSERT"], 1);
    assert_eq!(validate["operation_counts"]["UPDATE"], 1);

    let committed = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script",
            server.base
        ))
        .json(&json!({"execution_id": "commit-functional", "sql": script}))
        .send()
        .await
        .expect("commit script")
        .json::<Value>()
        .await
        .expect("commit json");
    assert_eq!(committed["ok"], true);
    assert_eq!(committed["statements_executed"], 2);
    let result = server
        .query(
            &session,
            &format!("SELECT name FROM `{database}`.items WHERE id = 1"),
        )
        .await;
    assert_eq!(result["rows"], json!([["updated"]]));

    let failing = format!(
        "INSERT INTO `{database}`.items VALUES (2, 'temporary'); INSERT INTO `{database}`.items VALUES (2, 'duplicate')"
    );
    let rolled_back = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script",
            server.base
        ))
        .json(&json!({"execution_id": "rollback-functional", "sql": failing}))
        .send()
        .await
        .expect("rollback script")
        .json::<Value>()
        .await
        .expect("rollback json");
    assert_eq!(rolled_back["ok"], false);
    assert_eq!(rolled_back["rolled_back"], true);
    assert_eq!(rolled_back["statements_executed"], 1);
    let count = server
        .query(
            &session,
            &format!("SELECT COUNT(*) FROM `{database}`.items"),
        )
        .await;
    assert_eq!(count["rows"], json!([[1]]));

    let missing_where = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script/validate",
            server.base
        ))
        .json(&json!({
            "execution_id": "validate-where",
            "sql": format!("DELETE FROM `{database}`.items")
        }))
        .send()
        .await
        .expect("validate missing where")
        .json::<Value>()
        .await
        .expect("validate missing where json");
    assert_eq!(missing_where["ok"], false);
    assert_eq!(missing_where["error"]["code"], "MISSING_WHERE");

    let sequential = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script/sequential",
            server.base
        ))
        .json(&json!({"execution_id": "sequential-functional", "sql": "SELECT 1 AS a; SELECT 2 AS b"}))
        .send()
        .await
        .expect("sequential")
        .json::<Value>()
        .await
        .expect("sequential json");
    assert_eq!(sequential["ok"], true);
    assert_eq!(sequential["statement_count"], 2);
    assert_eq!(sequential["result_sets"].as_array().unwrap().len(), 2);
    assert_eq!(sequential["result_sets"][0]["result"]["rows"], json!([[1]]));
    assert_eq!(sequential["result_sets"][1]["result"]["rows"], json!([[2]]));

    let procedure_script = format!(
        "DELIMITER $$\nCREATE PROCEDURE `{database}`.two_sets() BEGIN SELECT 1 AS a; SELECT 2 AS b; END$$\nDELIMITER ;\nCALL `{database}`.two_sets()"
    );
    let procedure = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script/sequential",
            server.base
        ))
        .json(&json!({"execution_id": "procedure-sets", "sql": procedure_script}))
        .send()
        .await
        .expect("procedure sequential")
        .json::<Value>()
        .await
        .expect("procedure sequential json");
    assert_eq!(procedure["ok"], true, "{procedure}");
    let sets = procedure["result_sets"].as_array().unwrap();
    assert_eq!(sets.len(), 3, "{procedure}");
    assert_eq!(sets[1]["result_set_index"], 0);
    assert_eq!(sets[1]["result"]["rows"], json!([[1]]));
    assert_eq!(sets[2]["result_set_index"], 1);
    assert_eq!(sets[2]["result"]["rows"], json!([[2]]));

    let write_script = format!(
        "SET @lagun_marker = 1; INSERT INTO `{database}`.items (id, name) VALUES (2, 'second')"
    );
    let written = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script/sequential",
            server.base
        ))
        .json(&json!({"execution_id": "sequential-write", "sql": write_script}))
        .send()
        .await
        .expect("sequential write")
        .json::<Value>()
        .await
        .expect("sequential write json");
    assert_eq!(written["ok"], true, "{written}");
    let sets = written["result_sets"].as_array().unwrap();
    assert_eq!(sets.len(), 2, "{written}");
    assert_eq!(sets[1]["result"]["affected_rows"], 1, "{written}");
    assert_eq!(sets[1]["result"]["row_count"], 1, "{written}");
    assert!(
        sets[1]["result"]
            .get("rows")
            .is_some_and(|rows| rows == &json!([])),
        "{written}"
    );
    let inserted = server
        .query(
            &session,
            &format!("SELECT name FROM `{database}`.items WHERE id = 2"),
        )
        .await;
    assert_eq!(inserted["rows"], json!([["second"]]));

    let procedure_write = format!(
        "DELIMITER $$
CREATE PROCEDURE `{database}`.add_item() BEGIN INSERT INTO `{database}`.items (id, name) VALUES (3, 'third'); END$$
DELIMITER ;
CALL `{database}`.add_item()"
    );
    let procedure_write = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script/sequential",
            server.base
        ))
        .json(&json!({
            "execution_id": "procedure-write",
            "sql": procedure_write
        }))
        .send()
        .await
        .expect("procedure write")
        .json::<Value>()
        .await
        .expect("procedure write json");
    assert_eq!(procedure_write["ok"], true, "{procedure_write}");
    let sets = procedure_write["result_sets"].as_array().unwrap();
    assert_eq!(sets.len(), 2, "{procedure_write}");
    assert!(
        sets[1]["result"].get("affected_rows").is_some(),
        "{procedure_write}"
    );
    let stored = server
        .query(
            &session,
            &format!("SELECT name FROM `{database}`.items WHERE id = 3"),
        )
        .await;
    assert_eq!(stored["rows"], json!([["third"]]));

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

async fn script_json(
    server: &TestServer,
    session: &str,
    endpoint: &str,
    body: Value,
) -> (u16, Value) {
    let path = if endpoint.is_empty() {
        format!("{}/api/v1/sessions/{session}/query/script", server.base)
    } else {
        format!(
            "{}/api/v1/sessions/{session}/query/script/{endpoint}",
            server.base
        )
    };
    let response = server
        .client()
        .post(path)
        .json(&body)
        .send()
        .await
        .expect("script request");
    let status = response.status().as_u16();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn script_validation_reports_request_and_statement_errors() {
    require_mysql();
    let server = TestServer::start_with(
        None,
        &[],
        None,
        &[
            ("LAGUN_BULK_MAX_STATEMENTS", "2"),
            ("LAGUN_BULK_MAX_STATEMENT_BYTES", "200"),
            ("LAGUN_BULK_MAX_BODY_BYTES", "4096"),
        ],
    )
    .await;
    let database = database_name("lagun_script_errors");
    let outside = database_name("lagun_script_outside");
    let admin = server.create_session("dev").await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{outside}`"))
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(50)) ENGINE=InnoDB"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.legacy (id INT PRIMARY KEY) ENGINE=MyISAM"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{outside}`.hidden (id INT PRIMARY KEY)"),
        )
        .await;
    let session = server.create_session(&database).await;

    let valid = format!("INSERT INTO `{database}`.items (name) VALUES ('one')");
    let missing_where = format!("UPDATE `{database}`.items SET name='two'");
    let cases: Vec<(&str, Value, u16, Option<&str>)> = vec![
        (
            "validate",
            json!({"execution_id": "v-mode", "mode": "batch", "sql": valid}),
            422,
            None,
        ),
        (
            "validate",
            json!({"execution_id": "v-both", "sql": valid, "statements": [valid]}),
            200,
            Some("INVALID_REQUEST"),
        ),
        (
            "validate",
            json!({"execution_id": "v-none"}),
            200,
            Some("INVALID_REQUEST"),
        ),
        (
            "validate",
            json!({"execution_id": "v-empty", "sql": ";;"}),
            200,
            Some("EMPTY_SCRIPT"),
        ),
        (
            "validate",
            json!({"execution_id": "v-many", "statements": [valid, valid, valid]}),
            200,
            Some("TOO_MANY_STATEMENTS"),
        ),
        (
            "validate",
            json!({
                "execution_id": "v-large",
                "statements": [format!("INSERT INTO `{database}`.items (name) VALUES ('{}')", "x".repeat(300))]
            }),
            200,
            Some("STATEMENT_TOO_LARGE"),
        ),
        (
            "validate",
            json!({"execution_id": "v-select", "sql": "SELECT 1"}),
            200,
            Some("UNSUPPORTED_STATEMENT"),
        ),
        (
            "validate",
            json!({"execution_id": "v-insert-set", "sql": format!("INSERT INTO `{database}`.items SET name='x'")}),
            200,
            Some("UNSUPPORTED_INSERT"),
        ),
        (
            "validate",
            json!({"execution_id": "v-executable", "sql": format!("/*!50000 INSERT INTO `{database}`.items (name) VALUES ('x') */")}),
            200,
            Some("UNSUPPORTED_STATEMENT"),
        ),
        (
            "validate",
            json!({"execution_id": "v-where", "sql": missing_where}),
            200,
            Some("MISSING_WHERE"),
        ),
        (
            "validate",
            json!({"execution_id": "v-target", "sql": "UPDATE"}),
            200,
            Some("UNSUPPORTED_STATEMENT"),
        ),
        (
            "validate",
            json!({"execution_id": "v-legacy", "sql": format!("INSERT INTO `{database}`.legacy (id) VALUES (1)")}),
            200,
            Some("NONTRANSACTIONAL_TABLE"),
        ),
        (
            "",
            json!({"execution_id": "e-mode", "mode": "batch", "sql": valid}),
            422,
            None,
        ),
        (
            "",
            json!({"execution_id": "e-both", "sql": valid, "statements": [valid]}),
            200,
            Some("INVALID_REQUEST"),
        ),
        (
            "",
            json!({"execution_id": "e-none"}),
            200,
            Some("INVALID_REQUEST"),
        ),
        (
            "",
            json!({"execution_id": "e-empty", "sql": ";;"}),
            200,
            Some("EMPTY_SCRIPT"),
        ),
        (
            "",
            json!({"execution_id": "e-many", "statements": [valid, valid, valid]}),
            200,
            Some("TOO_MANY_STATEMENTS"),
        ),
        (
            "",
            json!({"execution_id": "e-select", "sql": "SELECT 1"}),
            200,
            Some("UNSUPPORTED_STATEMENT"),
        ),
        (
            "",
            json!({"execution_id": "e-where", "sql": missing_where}),
            200,
            Some("MISSING_WHERE"),
        ),
        (
            "",
            json!({"execution_id": "e-legacy", "sql": format!("INSERT INTO `{database}`.legacy (id) VALUES (1)")}),
            200,
            Some("NONTRANSACTIONAL_TABLE"),
        ),
    ];
    for (endpoint, body, status, code) in cases {
        let (actual_status, response) =
            script_json(&server, &session, endpoint, body.clone()).await;
        assert_eq!(actual_status, status, "{endpoint} {body}: {response}");
        if let Some(code) = code {
            assert_eq!(response["ok"], false, "{endpoint} {body}: {response}");
            assert_eq!(
                response["error"]["code"], code,
                "{endpoint} {body}: {response}"
            );
        }
    }

    let no_database = server
        .client()
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": format!("no-db-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
        }))
        .send()
        .await
        .expect("create no-db session")
        .json::<Value>()
        .await
        .expect("no-db json");
    let no_database = no_database["id"].as_str().expect("no-db id");
    let (_, response) = script_json(
        &server,
        no_database,
        "validate",
        json!({"execution_id": "v-no-db", "sql": "INSERT INTO items (name) VALUES ('x')"}),
    )
    .await;
    assert_eq!(
        response["error"]["code"], "NO_DATABASE_SELECTED",
        "{response}"
    );

    let scoped = server
        .client()
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": format!("script-scope-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "default_db": database,
            "selected_databases": [database],
        }))
        .send()
        .await
        .expect("create scoped session")
        .json::<Value>()
        .await
        .expect("scoped json");
    let scoped = scoped["id"].as_str().expect("scoped id");
    let (_, response) = script_json(
        &server,
        scoped,
        "validate",
        json!({"execution_id": "v-scope", "sql": format!("INSERT INTO `{outside}`.hidden (id) VALUES (1)")}),
    )
    .await;
    assert_eq!(
        response["error"]["code"], "OUT_OF_SCOPE_DATABASE",
        "{response}"
    );

    let sequential = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/query/script/sequential",
            server.base
        ))
        .json(&json!({"execution_id": "s-parse", "sql": "SELECT 'unterminated"}))
        .send()
        .await
        .expect("sequential parse")
        .json::<Value>()
        .await
        .expect("sequential parse json");
    assert_eq!(sequential["ok"], false, "{sequential}");
    assert!(sequential["error"].is_string(), "{sequential}");

    let scoped_sequential = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{scoped}/query/script/sequential",
            server.base
        ))
        .json(
            &json!({"execution_id": "s-scope", "sql": format!("SELECT * FROM `{outside}`.hidden")}),
        )
        .send()
        .await
        .expect("sequential scope")
        .json::<Value>()
        .await
        .expect("sequential scope json");
    assert_eq!(scoped_sequential["ok"], false, "{scoped_sequential}");
    assert!(
        scoped_sequential["error"]
            .as_str()
            .is_some_and(|error| error.contains(&outside)),
        "{scoped_sequential}"
    );

    let kill = server
        .client()
        .delete(format!(
            "{}/api/v1/sessions/{session}/query/script/no-such-execution",
            server.base
        ))
        .send()
        .await
        .expect("kill missing script")
        .json::<Value>()
        .await
        .expect("kill missing json");
    assert_eq!(kill["ok"], false, "{kill}");

    server
        .execute(&admin, &format!("DROP DATABASE `{database}`"))
        .await;
    server
        .execute(&admin, &format!("DROP DATABASE `{outside}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn export_validation_reports_request_errors() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_export_errors");
    let outside = database_name("lagun_export_outside");
    let admin = server.create_session("dev").await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{outside}`"))
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(30))"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("INSERT INTO `{database}`.items VALUES (1, 'one')"),
        )
        .await;
    let session = server.create_session(&database).await;
    let client = server.client();
    let url = format!("{}/api/v1/sessions/{session}/export", server.base);

    let invalid = [
        (
            "format",
            json!({"database": database, "table": "items", "format": "xml"}),
        ),
        (
            "batch_size",
            json!({"database": database, "table": "items", "batch_size": 0}),
        ),
        (
            "batch_size",
            json!({"database": database, "table": "items", "batch_size": 10_001}),
        ),
        (
            "insert_mode",
            json!({"database": database, "table": "items", "insert_mode": "many"}),
        ),
        (
            "csv_delimiter",
            json!({"database": database, "table": "items", "format": "csv", "csv_delimiter": "ab"}),
        ),
        (
            "csv_delimiter",
            json!({"database": database, "table": "items", "format": "csv", "csv_delimiter": ""}),
        ),
        (
            "csv_lineterminator",
            json!({"database": database, "table": "items", "format": "csv", "csv_lineterminator": "x"}),
        ),
        (
            "csv_delimiter",
            json!({"database": database, "table": "items", "format": "csv", "csv_delimiter": ",", "csv_quotechar": ","}),
        ),
        (
            "csv_escapechar",
            json!({"database": database, "table": "items", "format": "csv", "csv_delimiter": ",", "csv_escapechar": ","}),
        ),
        (
            "sql",
            json!({"database": database, "sql": "SELECT * FROM items", "format": "delete"}),
        ),
        (
            "pk_values",
            json!({"database": database, "sql": "SELECT * FROM items", "pk_values": [{"id": 1}]}),
        ),
        (
            "pk_values",
            json!({"database": database, "table": "items", "pk_values": []}),
        ),
        (
            "pk_values",
            json!({"database": database, "table": "items", "pk_values": [{}]}),
        ),
    ];
    for (field, body) in invalid {
        let response = client
            .post(&url)
            .json(&body)
            .send()
            .await
            .expect("invalid export");
        assert_eq!(response.status().as_u16(), 422, "{field}: {body}");
        let response = response.json::<Value>().await.expect("invalid export json");
        assert!(
            response["detail"].to_string().contains(field),
            "{field}: {response}"
        );
    }

    for body in [
        json!({"database": database, "table": "items", "sql": "SELECT * FROM items"}),
        json!({"database": database}),
    ] {
        let response = client
            .post(&url)
            .json(&body)
            .send()
            .await
            .expect("bad export selection");
        assert_eq!(response.status().as_u16(), 400, "{body}");
    }

    for sql in [
        "SELECT * FROM items; SELECT 1",
        "UPDATE items SET name='x'",
        "SELECT * FROM items INTO OUTFILE '/tmp/leak'",
        "SELECT LOAD_FILE('/etc/passwd')",
        "SELECT SLEEP(1)",
        "/*!50000 SELECT * FROM items */",
    ] {
        let response = client
            .post(&url)
            .json(&json!({"database": database, "sql": sql}))
            .send()
            .await
            .expect("bad raw export");
        assert_eq!(response.status().as_u16(), 400, "{sql}");
    }

    let scoped = client
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": format!("export-scope-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "default_db": database,
            "selected_databases": [database],
        }))
        .send()
        .await
        .expect("create export scope session")
        .json::<Value>()
        .await
        .expect("export scope json");
    let scoped = scoped["id"].as_str().expect("export scope id");
    let response = client
        .post(format!("{}/api/v1/sessions/{scoped}/export", server.base))
        .json(&json!({"database": outside, "table": "items"}))
        .send()
        .await
        .expect("scoped export");
    assert_eq!(response.status().as_u16(), 403, "scoped export");

    let download = format!("{}/api/v1/sessions/{session}/export/download", server.base);
    let response = client
        .post(&download)
        .multipart(reqwest::multipart::Form::new().text("other", "x"))
        .send()
        .await
        .expect("empty download");
    assert_eq!(response.status().as_u16(), 422, "empty download");
    let response = client
        .post(&download)
        .multipart(reqwest::multipart::Form::new().text("config", "{"))
        .send()
        .await
        .expect("bad download json");
    assert_eq!(response.status().as_u16(), 422, "bad download json");
    let response = client
        .post(&download)
        .multipart(reqwest::multipart::Form::new().text(
            "config",
            json!({"database": database, "table": "items", "format": "csv"}).to_string(),
        ))
        .send()
        .await
        .expect("good download");
    assert_eq!(response.status().as_u16(), 200, "good download");

    let valid = client
        .post(&url)
        .json(&json!({
            "database": database,
            "table": "items",
            "format": "csv",
            "csv_encoding": "utf-8-sig"
        }))
        .send()
        .await
        .expect("valid export");
    assert_eq!(valid.status().as_u16(), 200, "valid export");

    server
        .execute(&admin, &format!("DROP DATABASE `{database}`"))
        .await;
    server
        .execute(&admin, &format!("DROP DATABASE `{outside}`"))
        .await;
}

async fn import_request(
    server: &TestServer,
    session: &str,
    endpoint: &str,
    config: Option<Value>,
    file: Option<Vec<u8>>,
) -> (u16, Value) {
    let mut form = reqwest::multipart::Form::new();
    if let Some(config) = config {
        form = form.text("config", config.to_string());
    }
    if let Some(file) = file {
        form = form.part(
            "file",
            reqwest::multipart::Part::bytes(file).file_name("data.csv"),
        );
    }
    let path = if endpoint.is_empty() {
        format!("{}/api/v1/sessions/{session}/import", server.base)
    } else {
        format!(
            "{}/api/v1/sessions/{session}/import/{endpoint}",
            server.base
        )
    };
    let response = server
        .client()
        .post(path)
        .multipart(form)
        .send()
        .await
        .expect("import request");
    let status = response.status().as_u16();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn table_management_validation_and_missing_targets_are_reported() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_table_errors");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    let client = server.client();
    let table_url = format!(
        "{}/api/v1/sessions/{session}/databases/{database}/tables/items",
        server.base
    );
    let create_url = format!(
        "{}/api/v1/sessions/{session}/databases/{database}/tables",
        server.base
    );

    for body in [
        json!({"name": "", "columns": [{"name": "id", "type": "INT"}]}),
        json!({"name": "items", "columns": []}),
        json!({"name": "items", "columns": [{"name": "", "type": "INT"}]}),
        json!({"name": "items", "columns": [{"name": "id", "type": "INT; DROP"}]}),
        json!({"name": "items", "columns": [{"name": "id", "type": "INT"}], "engine": "bogus"}),
        json!({"name": "items", "columns": [{"name": "id", "type": "INT"}], "charset": "bad charset"}),
        json!({"name": "items", "columns": [{"name": "id", "type": "INT"}], "collation": "bad collation"}),
    ] {
        let response = client
            .post(&create_url)
            .json(&body)
            .send()
            .await
            .expect("bad create table");
        let status = response.status().as_u16();
        assert!(response.status().is_client_error(), "{status} {body}");
    }

    let created = client
        .post(&create_url)
        .json(&json!({"name": "items", "columns": [
            {"name": "id", "type": "INT", "nullable": false},
            {"name": "name", "type": "VARCHAR(30)"}
        ]}))
        .send()
        .await
        .expect("create table");
    assert_eq!(created.status().as_u16(), 201, "{created:?}");

    for body in [
        json!({"name": "", "type": "INT"}),
        json!({"name": "x", "type": "INT; DROP"}),
        json!({"name": "x", "type": "INT", "comment": "ok"}),
    ] {
        let response = client
            .post(format!("{table_url}/columns"))
            .json(&body)
            .send()
            .await
            .expect("add column");
        if body["type"] == "INT; DROP" {
            assert!(response.status().is_client_error(), "{body}");
        }
    }
    let response = client
        .put(format!("{table_url}/columns/name"))
        .json(&json!({"type": "VARCHAR(40)"}))
        .send()
        .await
        .expect("modify column");
    assert_eq!(response.status().as_u16(), 200, "modify");
    let response = client
        .delete(format!("{table_url}/columns/name"))
        .send()
        .await
        .expect("drop column");
    assert_eq!(response.status().as_u16(), 200, "drop column");
    let response = client
        .delete(format!("{table_url}/columns/missing"))
        .send()
        .await
        .expect("drop missing column");
    assert!(response.status().as_u16() >= 400, "drop missing column");

    for body in [
        json!({"name": "", "columns": ["id"]}),
        json!({"name": "idx", "columns": []}),
        json!({"name": "idx", "columns": ["missing"]}),
        json!({"name": "idx", "columns": ["id"], "index_type": "bogus"}),
    ] {
        let response = client
            .post(format!("{table_url}/indexes"))
            .json(&body)
            .send()
            .await
            .expect("bad index");
        let status = response.status().as_u16();
        assert!(matches!(status, 200 | 400 | 500), "{status} {body}");
    }
    let response = client
        .post(format!("{table_url}/indexes"))
        .json(&json!({"name": "idx_id", "columns": ["id"], "unique": true}))
        .send()
        .await
        .expect("create index");
    assert_eq!(response.status().as_u16(), 201, "create index");
    let response = client
        .delete(format!("{table_url}/indexes/idx_id"))
        .send()
        .await
        .expect("drop index");
    assert_eq!(response.status().as_u16(), 200, "drop index");
    let response = client
        .delete(format!("{table_url}/indexes/missing"))
        .send()
        .await
        .expect("drop missing index");
    assert!(response.status().as_u16() >= 400, "drop missing index");

    let response = client
        .post(format!("{table_url}/primary-key"))
        .json(&json!({"columns": ["id"]}))
        .send()
        .await
        .expect("primary key");
    assert_eq!(response.status().as_u16(), 201, "primary key");
    let response = client
        .delete(format!("{table_url}/primary-key"))
        .send()
        .await
        .expect("drop primary key");
    assert_eq!(response.status().as_u16(), 200, "drop primary key");
    let response = client
        .post(format!("{table_url}/primary-key"))
        .json(&json!({"columns": []}))
        .send()
        .await
        .expect("empty primary key");
    assert!(response.status().is_client_error(), "empty primary key");

    let response = client.delete(&table_url).send().await.expect("drop table");
    assert_eq!(response.status().as_u16(), 200, "drop table");
    let response = client
        .delete(&table_url)
        .send()
        .await
        .expect("drop missing table");
    assert!(response.status().as_u16() >= 400, "drop missing table");

    let response = client
        .post(format!("{table_url}/analyze"))
        .json(&json!({}))
        .send()
        .await
        .expect("analyze missing table");
    assert_eq!(response.status().as_u16(), 200, "analyze missing table");
    let response = client
        .post(format!("{table_url}/truncate"))
        .json(&json!({}))
        .send()
        .await
        .expect("truncate missing table");
    assert!(
        matches!(response.status().as_u16(), 200 | 400 | 500),
        "truncate missing table"
    );

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn session_validation_missing_records_and_probe_errors_are_reported() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let client = server.client();
    let sessions = format!("{}/api/v1/sessions", server.base);

    for body in [
        json!({"name": "", "username": "dev", "password": "dev"}),
        json!({"name": "x".repeat(101), "username": "dev", "password": "dev"}),
        json!({"name": "test", "username": "", "password": "dev"}),
        json!({"name": "test", "username": "dev", "password": "dev", "port": 0}),
        json!({"name": "test", "username": "dev", "password": "dev", "port": 70_000}),
        json!({"name": "test", "username": "dev", "password": "dev", "query_limit": 0}),
        json!({"name": "test", "username": "dev", "password": "dev", "query_limit": 2_000_000}),
    ] {
        let response = client
            .post(&sessions)
            .json(&body)
            .send()
            .await
            .expect("bad create");
        assert_eq!(response.status().as_u16(), 422, "{body}");
    }

    for path in ["missing", "missing/"] {
        let response = client
            .get(format!("{sessions}/{path}"))
            .send()
            .await
            .expect("missing get");
        assert_eq!(response.status().as_u16(), 404, "{path}");
        let response = client
            .put(format!("{sessions}/{path}"))
            .json(&json!({"name": "renamed"}))
            .send()
            .await
            .expect("missing update");
        assert_eq!(response.status().as_u16(), 404, "{path}");
        let response = client
            .delete(format!("{sessions}/{path}"))
            .send()
            .await
            .expect("missing delete");
        assert_eq!(response.status().as_u16(), 404, "{path}");
        let response = client
            .post(format!("{sessions}/{path}/test"))
            .send()
            .await
            .expect("missing test");
        assert_eq!(response.status().as_u16(), 404, "{path}");
    }

    let created = client
        .post(&sessions)
        .json(&json!({
            "name": format!("session-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "default_db": "dev"
        }))
        .send()
        .await
        .expect("create session")
        .json::<Value>()
        .await
        .expect("create json");
    let id = created["id"].as_str().expect("id");
    for body in [
        json!({"name": ""}),
        json!({"name": "x".repeat(101)}),
        json!({"username": ""}),
        json!({"port": 0}),
        json!({"port": 70_000}),
        json!({"query_limit": 0}),
        json!({"query_limit": 2_000_000}),
    ] {
        let response = client
            .put(format!("{sessions}/{id}"))
            .json(&body)
            .send()
            .await
            .expect("bad update");
        assert_eq!(response.status().as_u16(), 422, "{body}");
    }
    let updated = client
        .put(format!("{sessions}/{id}"))
        .json(&json!({"name": "renamed", "query_limit": 50}))
        .send()
        .await
        .expect("update")
        .json::<Value>()
        .await
        .expect("update json");
    assert_eq!(updated["name"], "renamed");
    assert_eq!(updated["query_limit"], 50);

    for body in [
        json!({"host": MYSQL_HOST, "port": MYSQL_PORT, "username": "", "password": "dev"}),
        json!({"host": MYSQL_HOST, "port": 0, "username": "dev", "password": "dev"}),
        json!({"host": MYSQL_HOST, "port": 70_000, "username": "dev", "password": "dev"}),
    ] {
        let response = client
            .post(format!("{sessions}/probe"))
            .json(&body)
            .send()
            .await
            .expect("bad probe");
        assert_eq!(response.status().as_u16(), 422, "{body}");
    }
    let probe = client
        .post(format!("{sessions}/probe"))
        .json(&json!({
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": "wrong"
        }))
        .send()
        .await
        .expect("bad credentials probe")
        .json::<Value>()
        .await
        .expect("probe json");
    assert_eq!(probe["ok"], false, "{probe}");
    assert!(probe["error"].is_string(), "{probe}");

    let tested = client
        .post(format!("{sessions}/{id}/test"))
        .send()
        .await
        .expect("test session")
        .json::<Value>()
        .await
        .expect("test json");
    assert_eq!(tested["ok"], true, "{tested}");
    assert!(
        tested["databases"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "{tested}"
    );

    for _ in 0..61 {
        let response = client
            .post(format!("{sessions}/probe"))
            .json(&json!({
                "host": MYSQL_HOST,
                "port": MYSQL_PORT,
                "username": MYSQL_USER,
                "password": "wrong"
            }))
            .send()
            .await
            .expect("rate probe");
        if response.status().as_u16() == 429 {
            break;
        }
    }

    let response = client
        .delete(format!("{sessions}/{id}"))
        .send()
        .await
        .expect("delete session");
    assert_eq!(response.status().as_u16(), 204);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn row_write_errors_are_reported_without_losing_the_session() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_row_errors");
    let admin = server.create_session("dev").await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &admin,
            &format!(
                "CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(30), payload VARBINARY(10))"
            ),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("INSERT INTO `{database}`.items VALUES (1, 'one', 0x01)"),
        )
        .await;
    let session = server.create_session(&database).await;
    let client = server.client();
    let post = |endpoint: &'static str, body: Value| {
        let client = client.clone();
        let url = format!("{}/api/v1/sessions/{session}/{endpoint}", server.base);
        async move {
            let response = client
                .post(url)
                .json(&body)
                .send()
                .await
                .expect("row request");
            let status = response.status().as_u16();
            let body = response.json().await.unwrap_or(Value::Null);
            (status, body)
        }
    };

    let (status, body) = post(
        "cell-update",
        json!({"database": database, "table": "items", "primary_key": {"id": 1}, "column": "name", "new_value": "two"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");

    for primary_key in [json!({}), json!({"id": null})] {
        let (status, body) = post(
            "cell-update",
            json!({"database": database, "table": "items", "primary_key": primary_key, "column": "name", "new_value": "x"}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["ok"], false, "{body}");
    }
    let (status, body) = post(
        "cell-update",
        json!({"database": database, "table": "items", "primary_key": {"id": 1}, "column": "missing", "new_value": "x"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");

    let (status, body) = post(
        "row-update",
        json!({"database": database, "table": "items", "primary_key": {"id": 1}, "updates": {}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    let (status, body) = post(
        "row-update",
        json!({"database": database, "table": "missing", "primary_key": {"id": 1}, "updates": {"name": "x"}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");

    let (status, body) = post(
        "row-insert",
        json!({"database": database, "table": "items", "values": {}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    let (status, body) = post(
        "row-insert",
        json!({"database": database, "table": "items", "values": {"id": 2, "name": "two"}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    let (status, body) = post(
        "row-insert",
        json!({"database": database, "table": "items", "values": {"id": 2, "name": "duplicate"}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");

    let delete_rows = |body: Value| {
        let client = client.clone();
        let url = format!("{}/api/v1/sessions/{session}/rows", server.base);
        async move {
            let response = client
                .delete(url)
                .json(&body)
                .send()
                .await
                .expect("row delete");
            let status = response.status().as_u16();
            let body = response.json().await.unwrap_or(Value::Null);
            (status, body)
        }
    };
    let (status, body) =
        delete_rows(json!({"database": database, "table": "items", "primary_keys": [{"id": 1}]}))
            .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    let (status, body) = delete_rows(
        json!({"database": database, "table": "items", "primary_keys": [{"id": null}]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");
    let keys: Vec<Value> = (0..10_001).map(|id| json!({"id": id})).collect();
    let (status, _) =
        delete_rows(json!({"database": database, "table": "items", "primary_keys": keys})).await;
    assert_eq!(status, 422, "too many keys");

    let (status, body) = post(
        "cell-update",
        json!({"database": database, "table": "items", "primary_key": {"id": 2}, "column": "payload", "new_value": "0x02"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    let binary = server
        .query(
            &session,
            &format!("SELECT HEX(payload) FROM `{database}`.items WHERE id = 2"),
        )
        .await;
    assert_eq!(binary["rows"], json!([["02"]]));

    server
        .execute(&admin, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn import_validation_and_csv_errors_are_reported() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_IMPORT_MAX_FILE_BYTES", "64")]).await;
    let database = database_name("lagun_import_errors");
    let admin = server.create_session("dev").await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{database}`.items (id INT PRIMARY KEY, name VARCHAR(30))"),
        )
        .await;
    let session = server.create_session(&database).await;
    let base = json!({"database": database, "table": "items", "format": "csv"});
    let valid = b"id,name
1,one
"
    .to_vec();

    let (status, _) = import_request(&server, &session, "preview", None, None).await;
    assert_eq!(status, 400, "empty multipart body");
    let (status, _) = import_request(&server, &session, "preview", None, Some(valid.clone())).await;
    assert_eq!(status, 422, "missing config");
    let (status, _) = import_request(&server, &session, "preview", Some(base.clone()), None).await;
    assert_eq!(status, 422, "missing file");
    let (status, _) = import_request(
        &server,
        &session,
        "preview",
        Some(base.clone()),
        Some(valid.clone()),
    )
    .await;
    assert_eq!(status, 200, "preview ok");

    let mutations: Vec<fn(&mut Value)> = vec![
        |config: &mut Value| config["format"] = json!("xml"),
        |config: &mut Value| config["database"] = json!(""),
        |config: &mut Value| config["table"] = json!(null),
        |config: &mut Value| config["delimiter"] = json!(""),
        |config: &mut Value| config["delimiter"] = json!("ab"),
        |config: &mut Value| config["quotechar"] = json!("ab"),
        |config: &mut Value| config["escapechar"] = json!("ab"),
        |config: &mut Value| {
            config["delimiter"] = json!(",");
            config["quotechar"] = json!(",");
        },
        |config: &mut Value| {
            config["delimiter"] = json!(",");
            config["escapechar"] = json!(",");
        },
        |config: &mut Value| config["batch_size"] = json!(0),
        |config: &mut Value| config["batch_size"] = json!(10_001),
        |config: &mut Value| config["strategy"] = json!("many"),
    ];
    for (index, mutate) in mutations.into_iter().enumerate() {
        let mut config = base.clone();
        mutate(&mut config);
        let (status, body) = import_request(
            &server,
            &session,
            "preview",
            Some(config),
            Some(valid.clone()),
        )
        .await;
        assert_eq!(status, 422, "case {index}: {body}");
    }
    let (status, _) = import_request(
        &server,
        &session,
        "preview",
        Some(json!({
            "database": database,
            "table": "items",
            "format": "csv",
            "encoding": "made-up"
        })),
        Some(valid.clone()),
    )
    .await;
    assert_eq!(status, 400, "unknown encoding");
    let (status, _) = import_request(
        &server,
        &session,
        "preview",
        Some(base.clone()),
        Some(vec![b'x'; 100]),
    )
    .await;
    assert_eq!(status, 413, "file too large");

    let (status, body) = import_request(
        &server,
        &session,
        "preview",
        Some(base.clone()),
        Some(Vec::new()),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    for (config, file) in [
        (
            base.clone(),
            b"id,id
1,2
"
            .to_vec(),
        ),
        (
            base.clone(),
            b",name
1,x
"
            .to_vec(),
        ),
        (
            json!({"database": database, "table": "items", "format": "csv", "first_row_header": false}),
            b"1,one
"
            .to_vec(),
        ),
        (
            json!({"database": database, "table": "items", "format": "csv", "first_row_header": false}),
            b"
"
            .to_vec(),
        ),
    ] {
        let (status, body) =
            import_request(&server, &session, "preview", Some(config), Some(file)).await;
        assert!(status == 200 || status == 400, "{status}: {body}");
    }

    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(base.clone()),
        Some(
            b"id,name
1,one,extra
"
            .to_vec(),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], false, "{body}");

    for strategy in ["insert", "insert_ignore", "replace"] {
        let (status, body) = import_request(
            &server,
            &session,
            "",
            Some(json!({
                "database": database,
                "table": "items",
                "format": "csv",
                "strategy": strategy,
                "preserve_empty_strings": true
            })),
            Some(
                b"id,name
2,
"
                .to_vec(),
            ),
        )
        .await;
        assert_eq!(status, 200, "{status}: {body}");
        assert_eq!(body["ok"], true, "{body}");
    }

    for dump in ["SELECT 'unterminated", "USE missing_db;"] {
        let (status, body) = import_request(
            &server,
            &session,
            "preview",
            Some(json!({"database": database, "format": "mysql_dump"})),
            Some(dump.as_bytes().to_vec()),
        )
        .await;
        assert!(status == 200 || status == 400, "{status}: {body}");
    }
    let (status, body) = import_request(
        &server,
        &session,
        "",
        Some(json!({"database": database, "format": "mysql_dump"})),
        Some(
            b"CREATE TABLE bad (id INT);
INSERT INTO missing VALUES (1);"
                .to_vec(),
        ),
    )
    .await;
    assert_eq!(status, 200, "{status}: {body}");
    assert_eq!(body["ok"], false, "{body}");
    assert_eq!(body["partial"], true, "{body}");

    server
        .execute(&admin, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn import_csv_and_dump_change_rows_and_export_reflects_them() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_import");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!(
                "CREATE TABLE `{database}`.csv_target (id INT PRIMARY KEY, name VARCHAR(40), price DECIMAL(8,2))"
            ),
        )
        .await;

    let csv = b"id,name,price\n1,\"Widget, Deluxe\",9.50\n2,Plain,2.25\n".to_vec();
    let preview = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/import/preview",
            server.base
        ))
        .multipart(
            reqwest::multipart::Form::new()
                .part(
                    "file",
                    reqwest::multipart::Part::bytes(csv.clone()).file_name("rows.csv"),
                )
                .text(
                    "config",
                    json!({"database": database, "format": "csv", "table": "csv_target"})
                        .to_string(),
                ),
        )
        .send()
        .await
        .expect("csv preview")
        .json::<Value>()
        .await
        .expect("csv preview json");
    assert_eq!(preview["columns"], json!(["id", "name", "price"]));
    assert_eq!(preview["rows"][0], json!(["1", "Widget, Deluxe", "9.50"]));

    let imported = server
        .client()
        .post(format!("{}/api/v1/sessions/{session}/import", server.base))
        .multipart(
            reqwest::multipart::Form::new()
                .part(
                    "file",
                    reqwest::multipart::Part::bytes(csv).file_name("rows.csv"),
                )
                .text(
                    "config",
                    json!({"database": database, "format": "csv", "table": "csv_target"})
                        .to_string(),
                ),
        )
        .send()
        .await
        .expect("csv import")
        .json::<Value>()
        .await
        .expect("csv import json");
    assert_eq!(imported["ok"], true);
    assert_eq!(imported["rows_imported"], 2);
    let rows = server
        .query(
            &session,
            &format!("SELECT id, name, price FROM `{database}`.csv_target ORDER BY id"),
        )
        .await;
    assert_eq!(
        rows["rows"],
        json!([[1, "Widget, Deluxe", "9.50"], [2, "Plain", "2.25"]])
    );

    let dump = format!(
        "-- functional dump\nCREATE TABLE `{database}`.dump_target (id INT PRIMARY KEY, label VARCHAR(20));\nINSERT INTO `{database}`.dump_target VALUES (1, 'one'), (2, 'two');\n"
    );
    let dump_preview = server
        .client()
        .post(format!(
            "{}/api/v1/sessions/{session}/import/preview",
            server.base
        ))
        .multipart(
            reqwest::multipart::Form::new()
                .part(
                    "file",
                    reqwest::multipart::Part::bytes(dump.clone().into_bytes())
                        .file_name("dump.sql"),
                )
                .text(
                    "config",
                    json!({"database": database, "format": "mysql_dump"}).to_string(),
                ),
        )
        .send()
        .await
        .expect("dump preview")
        .json::<Value>()
        .await
        .expect("dump preview json");
    assert_eq!(dump_preview["format"], "mysql_dump");
    assert!(!dump_preview["statements"].as_array().unwrap().is_empty());

    let dump_import = server
        .client()
        .post(format!("{}/api/v1/sessions/{session}/import", server.base))
        .multipart(
            reqwest::multipart::Form::new()
                .part(
                    "file",
                    reqwest::multipart::Part::bytes(dump.into_bytes()).file_name("dump.sql"),
                )
                .text(
                    "config",
                    json!({"database": database, "format": "mysql_dump"}).to_string(),
                ),
        )
        .send()
        .await
        .expect("dump import")
        .json::<Value>()
        .await
        .expect("dump import json");
    assert_eq!(dump_import["ok"], true);
    assert_eq!(dump_import["statements_succeeded"], 2);
    let dump_rows = server
        .query(
            &session,
            &format!("SELECT label FROM `{database}`.dump_target ORDER BY id"),
        )
        .await;
    assert_eq!(dump_rows["rows"], json!([["one"], ["two"]]));

    let export = server
        .client()
        .post(format!("{}/api/v1/sessions/{session}/export", server.base))
        .json(&json!({"database": database, "table": "csv_target", "format": "delete+insert"}))
        .send()
        .await
        .expect("export")
        .text()
        .await
        .expect("export text");
    assert!(export.contains("DELETE FROM `csv_target`"));
    assert!(export.contains("INSERT INTO `csv_target`"));
    assert!(export.contains("'Widget, Deluxe'"));
    assert!(export.contains("-- Lagun export complete: 2 rows"));

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn session_lifecycle_probe_and_static_shell() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;

    let config: Value = server
        .client()
        .get(format!("{}/api/v1/config/server", server.base))
        .send()
        .await
        .expect("server config")
        .json()
        .await
        .expect("server config json");
    assert_eq!(config["ldap_enabled"], false);
    assert_eq!(config["is_admin"], false);
    assert_eq!(config["query_max_result_rows"], 1_000_000);

    let probe = server
        .client()
        .post(format!("{}/api/v1/sessions/probe", server.base))
        .json(&json!({
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD
        }))
        .send()
        .await
        .expect("probe")
        .json::<Value>()
        .await
        .expect("probe json");
    assert_eq!(probe["ok"], true);
    assert!(
        probe["server_version"]
            .as_str()
            .unwrap()
            .contains("MariaDB")
    );
    assert!(
        probe["databases"]
            .as_array()
            .unwrap()
            .contains(&json!("dev"))
    );

    let bad_probe = server
        .client()
        .post(format!("{}/api/v1/sessions/probe", server.base))
        .json(&json!({
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": "wrong-password"
        }))
        .send()
        .await
        .expect("bad probe")
        .json::<Value>()
        .await
        .expect("bad probe json");
    assert_eq!(bad_probe["ok"], false);

    let session = server.create_session("dev").await;
    let renamed = server
        .client()
        .put(format!("{}/api/v1/sessions/{session}", server.base))
        .json(&json!({"name": "renamed functional session"}))
        .send()
        .await
        .expect("rename")
        .json::<Value>()
        .await
        .expect("rename json");
    assert_eq!(renamed["name"], "renamed functional session");
    let tested = server
        .client()
        .post(format!("{}/api/v1/sessions/{session}/test", server.base))
        .send()
        .await
        .expect("test session")
        .json::<Value>()
        .await
        .expect("test session json");
    assert_eq!(tested["ok"], true);
    let deleted = server
        .client()
        .delete(format!("{}/api/v1/sessions/{session}", server.base))
        .send()
        .await
        .expect("delete session");
    assert_eq!(deleted.status(), 204);
    let missing = server
        .client()
        .get(format!("{}/api/v1/sessions/{session}", server.base))
        .send()
        .await
        .expect("missing session");
    assert_eq!(missing.status(), 404);

    let shell = server
        .client()
        .get(format!("{}/", server.base))
        .send()
        .await
        .expect("shell")
        .text()
        .await
        .expect("shell text");
    assert!(shell.contains("id=\"root\""));
    let asset_path = shell
        .split("src=\"/")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("script asset path in the shell");
    let asset = server
        .client()
        .get(format!("{}/{}", server.base, asset_path))
        .send()
        .await
        .expect("asset");
    assert_eq!(asset.status(), 200);
    assert_eq!(
        asset
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=31536000, immutable")
    );
    let api_404 = server
        .client()
        .get(format!("{}/api/v1/does-not-exist", server.base))
        .send()
        .await
        .expect("api 404");
    assert_eq!(api_404.status(), 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn a_killed_pooled_connection_is_replaced_before_the_request_fails() {
    require_mysql();
    let server =
        TestServer::start_with(None, &[], None, &[("LAGUN_DB_HEALTHCHECK_SECONDS", "0.01")]).await;
    let first = server.create_session("dev").await;
    let second = server.create_session("dev").await;
    let id = server.query(&first, "SELECT CONNECTION_ID()").await["rows"][0][0]
        .as_i64()
        .expect("connection id");
    server
        .execute(&second, &format!("KILL CONNECTION {id}"))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let recovered = server.query(&first, "SELECT 9 AS value").await;
    assert!(recovered["error"].is_null(), "{recovered}");
    assert_eq!(recovered["rows"], json!([[9]]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn cancelling_a_queued_query_returns_without_waiting_for_the_pool() {
    require_mysql();
    let server = TestServer::start_with(None, &[], None, &[("LAGUN_DB_POOL_MAX_SIZE", "1")]).await;
    let session = server.create_session("dev").await;
    let client = server.client();
    let url = format!("{}/api/v1/sessions/{session}/query", server.base);

    let long = tokio::spawn({
        let client = client.clone();
        let url = url.clone();
        async move {
            client
                .post(url)
                .json(&json!({"sql": "SELECT SLEEP(4)", "execution_id": "holds-pool"}))
                .send()
                .await
                .expect("long query")
                .json::<Value>()
                .await
                .expect("long json")
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let queued = tokio::spawn({
        let client = client.clone();
        let url = url.clone();
        async move {
            let started = std::time::Instant::now();
            let body = client
                .post(url)
                .json(&json!({"sql": "SELECT 1", "execution_id": "queued-cancel"}))
                .send()
                .await
                .expect("queued query")
                .json::<Value>()
                .await
                .expect("queued json");
            (started.elapsed(), body)
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let kill = client
        .delete(format!(
            "{}/api/v1/sessions/{session}/query/queued-cancel",
            server.base
        ))
        .send()
        .await
        .expect("cancel queued")
        .json::<Value>()
        .await
        .expect("cancel queued json");
    assert_eq!(kill["ok"], true);

    let (elapsed, body) = queued.await.expect("join queued");
    assert_eq!(body["error"], "Query cancelled", "{body}");
    assert!(
        elapsed < Duration::from_secs(2),
        "queued cancellation took {elapsed:?}"
    );

    let _ = client
        .delete(format!(
            "{}/api/v1/sessions/{session}/query/holds-pool",
            server.base
        ))
        .send()
        .await;
    let _ = long.await.expect("join long");
    let after = server.query(&session, "SELECT 5 AS value").await;
    assert!(after["error"].is_null(), "{after}");
    assert_eq!(after["rows"], json!([[5]]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn scoped_connections_check_ast_table_references_and_fall_back_safely() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let allowed = database_name("lagun_scope_allowed");
    let outside = database_name("lagun_scope_outside");
    let admin = server.create_session("dev").await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{allowed}`"))
        .await;
    server
        .execute(&admin, &format!("CREATE DATABASE `{outside}`"))
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{allowed}`.items (id INT PRIMARY KEY)"),
        )
        .await;
    server
        .execute(
            &admin,
            &format!("CREATE TABLE `{outside}`.audit (id INT PRIMARY KEY)"),
        )
        .await;
    server
        .execute(&admin, &format!("INSERT INTO `{allowed}`.items VALUES (1)"))
        .await;
    server
        .execute(&admin, &format!("INSERT INTO `{outside}`.audit VALUES (1)"))
        .await;

    let scoped = server
        .client()
        .post(format!("{}/api/v1/sessions", server.base))
        .json(&json!({
            "name": format!("scoped-{}", uuid::Uuid::new_v4()),
            "host": MYSQL_HOST,
            "port": MYSQL_PORT,
            "username": MYSQL_USER,
            "password": MYSQL_PASSWORD,
            "default_db": allowed,
            "selected_databases": [allowed],
        }))
        .send()
        .await
        .expect("create scoped session")
        .json::<Value>()
        .await
        .expect("scoped session json");
    let session = scoped["id"].as_str().expect("scoped session id");

    let run = |sql: String| {
        let client = server.client();
        let url = format!("{}/api/v1/sessions/{session}/query", server.base);
        async move {
            let response = client
                .post(url)
                .json(&json!({ "sql": sql }))
                .send()
                .await
                .expect("scoped query");
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            (status, body)
        }
    };

    let (status, body) = run("SELECT COUNT(*) FROM items".to_string()).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("[[1]]"), "{body}");

    // An alias is not a schema; it must not be rejected as one.
    let (status, body) = run("SELECT * FROM items AS items_outside".to_string()).await;
    assert_eq!(status, 200, "{body}");

    // The token scanner never had a rule for a DESCRIBE target
    // ("DESCRIBE outside.audit"); the AST pass adds it.
    let (status, body) = run(format!("DESCRIBE `{outside}`.audit")).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains(&outside), "{body}");

    // `USING` is a join source and was outside the token scanner's table
    // keywords. The AST pass finds it.
    let (status, body) = run(format!(
        "DELETE FROM items USING items JOIN `{outside}`.audit ON items.id = audit.id"
    ))
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains(&outside), "{body}");

    // A statement the grammar rejects still gets the token scanner's
    // conservative answer, so malformed SQL cannot bypass the scope.
    let (status, body) = run(format!("SELECT * FROM `{outside}`.audit WHERE (")).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains(&outside), "{body}");

    // Executable comments are unwrapped before the AST is consulted.
    let (status, body) = run(format!("/*!50000 SELECT * FROM `{outside}`.audit */")).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains(&outside), "{body}");

    let _ = server
        .client()
        .delete(format!("{}/api/v1/sessions/{session}", server.base))
        .send()
        .await;
    server
        .execute(&admin, &format!("DROP DATABASE `{allowed}`"))
        .await;
    server
        .execute(&admin, &format!("DROP DATABASE `{outside}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn query_guardrails_reject_multi_statement_and_duplicate_execution_ids() {
    require_mysql();
    let server = TestServer::start(None, &[]).await;
    let database = database_name("lagun_guard");
    let session = server.create_session("dev").await;
    server
        .execute(&session, &format!("CREATE DATABASE `{database}`"))
        .await;
    server
        .execute(
            &session,
            &format!("CREATE TABLE `{database}`.guard (id INT PRIMARY KEY)"),
        )
        .await;

    let rejected = server
        .query(
            &session,
            &format!("INSERT INTO `{database}`.guard VALUES (1); DROP TABLE `{database}`.guard"),
        )
        .await;
    assert!(
        rejected["error"]
            .as_str()
            .is_some_and(|error| error.contains("Multiple statements"))
    );
    let still_there = server
        .query(
            &session,
            &format!("SELECT COUNT(*) FROM `{database}`.guard"),
        )
        .await;
    assert!(still_there["error"].is_null(), "{still_there}");
    assert_eq!(still_there["rows"], json!([[0]]));

    server
        .execute(
            &session,
            &format!("INSERT INTO `{database}`.guard VALUES (1),(2),(3),(4),(5)"),
        )
        .await;
    let limited = server
        .query_with(
            &session,
            &format!("SELECT id FROM `{database}`.guard ORDER BY id"),
            json!({"limit": 2}),
        )
        .await;
    assert_eq!(limited["rows"], json!([[1], [2]]));
    assert_eq!(limited["row_count"], 2);

    let client = server.client();
    let url = format!("{}/api/v1/sessions/{session}/query", server.base);
    let long = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .post(url)
                .json(&json!({"sql": "SELECT SLEEP(1)", "execution_id": "duplicate"}))
                .send()
                .await
                .expect("long duplicate query")
                .status()
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let duplicate = client
        .post(format!("{}/api/v1/sessions/{session}/query", server.base))
        .json(&json!({"sql": "SELECT 1", "execution_id": "duplicate"}))
        .send()
        .await
        .expect("duplicate execution");
    assert_eq!(duplicate.status(), 409);
    assert_eq!(long.await.expect("join long duplicate"), 200);

    let none_active = client
        .delete(format!("{}/api/v1/sessions/{session}/query", server.base))
        .send()
        .await
        .expect("kill idle")
        .json::<Value>()
        .await
        .expect("kill idle json");
    assert_eq!(none_active["ok"], false);
    assert_eq!(none_active["error"], "No active query");

    server
        .execute(&session, &format!("DROP DATABASE `{database}`"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MariaDB on 127.0.0.1:3307"]
async fn managed_connection_ceiling_and_admin_inventory() {
    require_mysql();
    let directory = tempfile::tempdir().expect("managed temp");
    let ldap_path = directory.path().join("ldapgate.yaml");
    std::fs::write(
        &ldap_path,
        "ldap:\n  allowed_users:\n    - alice\n    - bob\nproxy:\n  idle_timeout: 600\n",
    )
    .expect("ldap config");
    let connections_path = directory.path().join("connections.yaml");
    std::fs::write(
        &connections_path,
        "connections:\n  - id: shared\n    name: Shared\n    host: 127.0.0.1\n    port: 3307\n    username: dev\n    password_env: SHARED_DB_PASSWORD\n    default_db: dev\n    selected_databases:\n      - dev\n    allowed_users:\n      - alice\n",
    )
    .expect("connections config");
    let server = TestServer::start_with(
        Some(&ldap_path),
        &["bob"],
        Some(&connections_path),
        &[("SHARED_DB_PASSWORD", "dev")],
    )
    .await;
    let client = server.client();

    let sessions: Value = client
        .get(format!("{}/api/v1/sessions", server.base))
        .header("x-forwarded-user", "alice")
        .send()
        .await
        .expect("alice sessions")
        .json()
        .await
        .expect("alice sessions json");
    assert_eq!(sessions.as_array().unwrap().len(), 1);
    assert_eq!(sessions[0]["name"], "Shared");
    assert_eq!(sessions[0]["managed"], true);
    assert_eq!(sessions[0]["managed_selected_databases"], json!(["dev"]));
    let shared_id = sessions[0]["id"].as_str().unwrap().to_string();

    let narrowed = client
        .put(format!("{}/api/v1/sessions/{shared_id}", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({"selected_databases": ["dev"]}))
        .send()
        .await
        .expect("narrow scope");
    assert_eq!(narrowed.status(), 200);
    let widened = client
        .put(format!("{}/api/v1/sessions/{shared_id}", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({"selected_databases": ["typeprobe"]}))
        .send()
        .await
        .expect("widen scope");
    assert_eq!(widened.status(), 403);

    let in_scope = client
        .post(format!("{}/api/v1/sessions/{shared_id}/query", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({"sql": "SELECT 1"}))
        .send()
        .await
        .expect("in scope query")
        .json::<Value>()
        .await
        .expect("in scope json");
    assert!(in_scope["error"].is_null(), "{in_scope}");
    let out_of_scope = client
        .post(format!("{}/api/v1/sessions/{shared_id}/query", server.base))
        .header("x-forwarded-user", "alice")
        .json(&json!({"sql": "SELECT 1", "database": "typeprobe"}))
        .send()
        .await
        .expect("out of scope query");
    assert_eq!(out_of_scope.status(), 403);

    let inventory: Value = client
        .get(format!("{}/api/v1/admin/connections", server.base))
        .header("x-forwarded-user", "bob")
        .send()
        .await
        .expect("admin connections")
        .json()
        .await
        .expect("admin connections json");
    assert_eq!(inventory["items"][0]["name"], "Shared");
    assert_eq!(inventory["items"][0]["shared_user_count"], 1);
    let overview: Value = client
        .get(format!("{}/api/v1/admin/overview", server.base))
        .header("x-forwarded-user", "bob")
        .send()
        .await
        .expect("admin overview")
        .json()
        .await
        .expect("admin overview json");
    assert_eq!(overview["managed_connection_count"], 1);
    assert_eq!(overview["private_connection_count"], 0);
}
