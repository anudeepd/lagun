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
        for user in admin_users {
            command.arg("--admin-user").arg(user);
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
